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
async fn youtube_channel_link_is_atomic_and_preserves_monitoring() {
    let db = Database::open_in_memory().unwrap();
    let now = Utc::now();
    let item = CatalogItem {
        id: "tv-explicit".into(),
        kind: MediaKind::Tv,
        title: "New series".into(),
        year: None,
        external_id: None,
        monitored: false,
        quality_profile: "default".into(),
        root_path: "/media/series".into(),
        status: "unmonitored".into(),
        metadata_json: serde_json::json!({"network":"Original network"}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_item(&item).await.unwrap();
    let mut link = ExternalIdRef {
        catalog_item_id: item.id.clone(),
        scheme: ExternalIdScheme::YouTubeChannel,
        value: "@unverified".into(),
    };
    assert!(db.upsert_external_id(&link).await.is_err());
    assert!(db.list_external_ids(&item.id).await.unwrap().is_empty());
    link.value = "UC1234567890123456789012".into();
    db.upsert_external_id(&link).await.unwrap();
    let first = db.get_catalog_item(&item.id).await.unwrap().unwrap();
    assert_eq!(first.metadata_json["is_youtube"], true);
    assert_eq!(first.metadata_json["network"], "Original network");
    assert!(!first.monitored);
    db.upsert_external_ids_batch(&[link]).await.unwrap();
    assert_eq!(db.list_external_ids(&item.id).await.unwrap().len(), 1);
    assert_eq!(
        db.get_catalog_item(&item.id)
            .await
            .unwrap()
            .unwrap()
            .updated_at,
        first.updated_at
    );
}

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
        compat_id: 0,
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
            language: None,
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
    assert_eq!(synchronous, 1); // NORMAL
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
    // The title still counts as a new show, but this is its second season.
    let returning = HorizonTitleRow {
        id: "tv:returning:998".into(),
        title: "Second Season".into(),
        normalized_title: "second season".into(),
        tvmaze_id: Some(998),
        ..premiere_show.clone()
    };
    db.horizon_upsert_title(&returning).await.unwrap();
    let premiere = HorizonEventRow {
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
    };
    db.horizon_upsert_event(&premiere).await.unwrap();
    db.horizon_upsert_event(&HorizonEventRow {
        id: "tv:returning:998:s02e01".into(),
        title_id: returning.id.clone(),
        premiere_kind: None,
        season: Some(2),
        ..premiere.clone()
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
            language: None,
            hide_in_library: false,
            sort: None,
            q: None,
        })
        .await
        .unwrap();
    assert_eq!(premieres.new_tv.len(), 1);
    assert_eq!(premieres.new_tv[0].title, "Late Month Premiere");
    assert_eq!(premieres.returning_tv.len(), 1);
    assert_eq!(premieres.returning_tv[0].title, "Second Season");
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
async fn exclusive_locking_mode_synchronous_normal_and_indexes_present() {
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
    assert_eq!(synchronous, 1); // NORMAL = 1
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
        "idx_postprocess_jobs_claim_due_active",
        "idx_youtube_videos_channel_status",
        "idx_rss_feed_items_feed_status",
        "idx_transfer_bindings_lower_hash_blocklisted",
        "idx_grab_history_lower_hash_blocklisted",
        "idx_release_blocklist_lower_hash_active",
        "idx_media_files_active_score_size",
    ] {
        assert!(index_names.contains(expected), "missing index {expected}");
    }

    let (wal_auto, cache_size, journal_limit): (i64, i64, i64) = db
        .with_conn(|conn| {
            let wal: i64 = conn
                .query_row("PRAGMA wal_autocheckpoint;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let cache: i64 = conn
                .query_row("PRAGMA cache_size;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let jlim: i64 = conn
                .query_row("PRAGMA journal_size_limit;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((wal, cache, jlim))
        })
        .await
        .unwrap();
    assert_eq!(wal_auto, 4096);
    assert_eq!(cache_size, -32768);
    assert_eq!(journal_limit, 33_554_432);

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

    // Exercise both branches of the worker's claim selector. The due-time
    // probe must not replace the ordered priority walk for runnable jobs.
    const CLAIM: &str = "SELECT CASE WHEN EXISTS (
                 SELECT 1 FROM postprocess_jobs INDEXED BY idx_postprocess_jobs_ready_module
                 WHERE module_id IN ('subtitles', 'collections') AND status IN ('queued', 'retry_wait')
                   AND dry_run = 0 AND next_run_at <= ?1
             ) THEN (
                 SELECT cand.id FROM postprocess_jobs cand INDEXED BY idx_postprocess_jobs_claim_due_v2
                 WHERE cand.status IN ('queued', 'retry_wait')
                   AND cand.dry_run = 0
                   AND cand.next_run_at <= ?1
                   AND cand.module_id IN ('subtitles', 'collections')
                   AND NOT (
                       json_valid(cand.detail_json)
                       AND json_type(cand.detail_json, '$._p09_provenance.depends_on_job_ids') = 'array'
                       AND EXISTS (
                           SELECT 1
                           FROM json_each(cand.detail_json, '$._p09_provenance.depends_on_job_ids') dep
                           JOIN postprocess_jobs pj ON pj.id = dep.value
                           WHERE pj.status IN ('planned', 'queued', 'running', 'retry_wait')
                       )
                   )
                 ORDER BY cand.priority DESC, cand.created_at ASC
                 LIMIT 1
             ) END";
    db.with_conn(|conn| {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {CLAIM}")).unwrap();
        let details: Vec<String> = stmt
            .query_map(params!["2026-12-06T00:00:00Z"], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let joined = details.join(" | ");
        assert!(
            joined.contains("idx_postprocess_jobs_ready_module")
                && joined.contains("idx_postprocess_jobs_claim_due_v2")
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
            conn.query_row(CLAIM, params![now_arg], |r| r.get(0))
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
            conn.query_row(CLAIM, params!["1999-01-01T00:00:00Z"], |r| r.get(0))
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

    // Verify PRAGMA locking_mode = EXCLUSIVE, PRAGMA synchronous = NORMAL, and no `-shm`.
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
    assert_eq!(synchronous, 1);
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
    assert_eq!(sync_mode, 1);
    assert!(!dir.path().join("monarr.db-shm").exists());
}

#[tokio::test]
async fn music_compat_id_migration_0058_to_0059_reopen_preserves_legacy_and_isolates_lidarr() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("v58.db");
    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA locking_mode = EXCLUSIVE;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;",
        )
        .unwrap();
        Database::run_migrations_up_to(&mut conn, 58).unwrap();
        assert!(migration_applied(&conn, 58).unwrap());
        assert!(!migration_applied(&conn, 59).unwrap());

        conn.execute(
            "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
             VALUES (101, 'sonarr', 'item', 'show-1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
             VALUES (202, 'sonarr', 'node', 'ep-1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
             VALUES (101, 'radarr', 'item', 'movie-1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
             VALUES (7, 'radarr', 'collection', 'col-1')",
            [],
        )
        .unwrap();
        assert!(conn
            .execute(
                "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (1, 'lidarr', 'artist', 'artist-pre')",
                [],
            )
            .is_err());
    }

    let db = Database::open(&db_path).unwrap();
    let has_59 = db
        .with_conn(|conn| migration_applied(conn, 59))
        .await
        .unwrap();
    assert!(has_59);

    // Existing stable legacy mappings remain unchanged after 0058 -> 0059 reopen.
    assert_eq!(
        db.get_or_assign_compat_id("sonarr", "item", "show-1", Some(999))
            .await
            .unwrap(),
        101
    );
    assert_eq!(
        db.get_or_assign_compat_id("sonarr", "node", "ep-1", None)
            .await
            .unwrap(),
        202
    );
    assert_eq!(
        db.get_or_assign_compat_id("radarr", "item", "movie-1", Some(888))
            .await
            .unwrap(),
        101
    );
    assert_eq!(
        db.get_or_assign_compat_id("radarr", "collection", "col-1", None)
            .await
            .unwrap(),
        7
    );

    // Lidarr entities are independent across artist/album/edition/track/track_file even with
    // identical internal_ids and compat_ids.
    for entity_kind in ["artist", "album", "edition", "track", "track_file"] {
        assert_eq!(
            db.get_or_assign_compat_id("lidarr", entity_kind, "shared-node-1", Some(1))
                .await
                .unwrap(),
            1
        );
    }

    // Same-entity preferred ID collision falls back to next available ID without affecting other entities.
    assert_eq!(
        db.get_or_assign_compat_id("lidarr", "artist", "artist-2", Some(1))
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        db.get_or_assign_compat_id("lidarr", "album", "album-2", Some(1))
            .await
            .unwrap(),
        2
    );

    // Batch assignment works for lidarr entities and preserves existing mappings.
    let artist_batch = db
        .get_or_assign_compat_ids_batch(
            "lidarr",
            "artist",
            &[
                ("shared-node-1".to_string(), Some(50)),
                ("artist-3".to_string(), Some(10)),
            ],
        )
        .await
        .unwrap();
    assert_eq!(artist_batch.get("shared-node-1"), Some(&1));
    assert_eq!(artist_batch.get("artist-3"), Some(&10));

    // Invalid domain/entity combinations and duplicate IDs/keys must be rejected.
    db.with_conn(|conn| {
        for (domain, entity_kind, internal_id) in [
            ("lidarr", "item", "bad-1"),
            ("lidarr", "node", "bad-2"),
            ("lidarr", "file", "bad-3"),
            ("lidarr", "profile", "bad-4"),
            ("lidarr", "unknown", "bad-5"),
            ("sonarr", "artist", "bad-6"),
            ("radarr", "album", "bad-7"),
            ("radarr", "track_file", "bad-8"),
            ("other", "artist", "bad-9"),
        ] {
            let res = conn.execute(
                "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (500, ?1, ?2, ?3)",
                params![domain, entity_kind, internal_id],
            );
            assert!(
                res.is_err(),
                "expected CHECK rejection for ({domain}, {entity_kind})"
            );
        }

        // Duplicate compat_id within same (domain, entity_kind)
        assert!(conn
            .execute(
                "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (1, 'lidarr', 'artist', 'artist-dup-cid')",
                [],
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (101, 'sonarr', 'item', 'show-dup-cid')",
                [],
            )
            .is_err());

        // Duplicate primary key (domain, entity_kind, internal_id)
        assert!(conn
            .execute(
                "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (999, 'lidarr', 'artist', 'shared-node-1')",
                [],
            )
            .is_err());
        Ok(())
    })
    .await
    .unwrap();

    // Reopen again and verify idempotency and unchanged mappings.
    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    reopened.run_migrations().await.unwrap();
    assert_eq!(
        reopened
            .get_or_assign_compat_id("sonarr", "item", "show-1", Some(777))
            .await
            .unwrap(),
        101
    );
    assert_eq!(
        reopened
            .get_or_assign_compat_id("radarr", "collection", "col-1", Some(777))
            .await
            .unwrap(),
        7
    );
    for entity_kind in ["artist", "album", "edition", "track", "track_file"] {
        assert_eq!(
            reopened
                .get_or_assign_compat_id("lidarr", entity_kind, "shared-node-1", Some(777))
                .await
                .unwrap(),
            1
        );
    }
    assert_eq!(
        reopened
            .get_or_assign_compat_id("lidarr", "artist", "artist-3", None)
            .await
            .unwrap(),
        10
    );
}

#[tokio::test]
async fn upsert_postprocess_job_v2_protects_active_running_lease_and_differentiates_conflicts() {
    let db = Database::open_in_memory().unwrap();
    let now = Utc::now();
    let now_s = now.to_rfc3339();
    let lease_exp = now + chrono::Duration::seconds(90);

    db.upsert_catalog_item(&CatalogItem {
        id: "mv-pp-lease".into(),
        kind: MediaKind::Movie,
        title: "Lease Guard Movie".into(),
        year: Some(2026),
        external_id: None,
        monitored: true,
        quality_profile: "HD-1080p".into(),
        root_path: PathBuf::from("/movies/lease-guard"),
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();

    db.insert_media_file(&MediaFileEntry {
        id: "mf-pp-lease".into(),
        catalog_item_id: "mv-pp-lease".into(),
        path: PathBuf::from("/movies/lease-guard/movie.mkv"),
        size_bytes: 4096,
        dev: 1,
        ino: 99,
        quality_label: "Bluray-1080p".into(),
        score: 100,
        source_info_hash: None,
        imported_at: now,
    })
    .await
    .unwrap();

    db.with_conn({
        let now_s = now_s.clone();
        move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES ('adult-pp-1', 'adult', 'Restricted', 2026, NULL, 0, 'default', '/restricted', 'available', '{}', ?1, ?1)",
                params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                 VALUES ('mf-adult-1', 'adult-pp-1', '/restricted/file.mkv', 1024, 1, 100, 'HD', 10, NULL, ?1, 0)",
                params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        }
    })
    .await
    .unwrap();

    let base_job = PostprocessJobV2Row {
        id: "pp-claimed-1".into(),
        module_id: "subtitles".into(),
        catalog_item_id: Some("mv-pp-lease".into()),
        media_file_id: Some("mf-pp-lease".into()),
        job_kind: "subtitle_fetch".into(),
        status: "queued".into(),
        priority: 50,
        attempts: 0,
        max_attempts: 5,
        next_run_at: now - chrono::Duration::seconds(10),
        started_at: None,
        finished_at: None,
        lease_owner: None,
        lease_expires_at: None,
        last_error: None,
        inode_lock_checked: true,
        dry_run: false,
        detail_json: serde_json::json!({ "pass": "initial" }),
        result_json: serde_json::json!({ "stage": "queued" }),
        created_at: now,
        updated_at: now,
    };
    db.insert_postprocess_job_v2(&base_job).await.unwrap();

    // Intentional unclaimed replay / idempotency still updates cleanly.
    let replayed = PostprocessJobV2Row {
        priority: 60,
        detail_json: serde_json::json!({ "pass": "unclaimed-replay" }),
        ..base_job.clone()
    };
    db.insert_postprocess_job_v2(&replayed).await.unwrap();

    // Real claim transitions the row to 'running' with lease_owner and lease_expires_at.
    let claim_now_s = now.to_rfc3339();
    let claim_exp_s = lease_exp.to_rfc3339();
    let claimed_id: Option<String> = db
        .with_conn(move |conn| {
            conn.query_row(
                "UPDATE postprocess_jobs
                 SET status = 'running',
                     attempts = attempts + 1,
                     started_at = COALESCE(started_at, ?1),
                     lease_owner = 'boot-a#claim-1',
                     lease_expires_at = ?2,
                     updated_at = ?1
                 WHERE id = (
                     SELECT id FROM postprocess_jobs
                     WHERE status IN ('queued', 'retry_wait')
                       AND dry_run = 0
                       AND next_run_at <= ?1
                       AND module_id IN ('subtitles')
                     ORDER BY priority DESC, created_at ASC
                     LIMIT 1
                 )
                 RETURNING id",
                params![claim_now_s, claim_exp_s],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(claimed_id.as_deref(), Some("pp-claimed-1"));

    // Competing single enqueue (v2 and v1) must be rejected without clobbering the claim.
    let competing_v2 = PostprocessJobV2Row {
        status: "queued".into(),
        priority: 10,
        dry_run: true,
        detail_json: serde_json::json!({ "pass": "clobber-single" }),
        result_json: serde_json::json!({ "stage": "clobbered" }),
        lease_owner: None,
        lease_expires_at: None,
        ..base_job.clone()
    };
    let single_err = db
        .insert_postprocess_job_v2(&competing_v2)
        .await
        .unwrap_err();
    match single_err {
        MonarrError::Policy(msg) => assert!(
            msg.contains("actively claimed"),
            "unexpected active lease conflict message: {msg}"
        ),
        other => panic!("expected Policy error for active lease conflict, got {other:?}"),
    }

    let competing_v1 = PostprocessJobRow {
        id: "pp-claimed-1".into(),
        module_id: "subtitles".into(),
        catalog_item_id: "mv-pp-lease".into(),
        media_file_id: Some("mf-pp-lease".into()),
        job_kind: "subtitle_fetch".into(),
        status: "planned".into(),
        inode_lock_checked: true,
        dry_run: true,
        detail_json: serde_json::json!({ "pass": "clobber-v1" }),
        created_at: now,
        updated_at: now,
    };
    assert!(matches!(
        db.insert_postprocess_job(&competing_v1).await,
        Err(MonarrError::Policy(_))
    ));

    // Competing batch skips the actively claimed job, writes non-conflicting jobs, and reports exact accepted count.
    let fresh_job = PostprocessJobV2Row {
        id: "pp-fresh-2".into(),
        module_id: "integrity".into(),
        detail_json: serde_json::json!({ "pass": "fresh-2" }),
        ..base_job.clone()
    };
    let batch_written = db
        .insert_postprocess_jobs_v2_batch(&[competing_v2.clone(), fresh_job])
        .await
        .unwrap();
    assert_eq!(batch_written, 1);

    let all_conflict_written = db
        .insert_postprocess_jobs_v2_batch(&[competing_v2])
        .await
        .unwrap();
    assert_eq!(all_conflict_written, 0);

    // Preserved claim and payload check.
    let jobs = db
        .list_postprocess_jobs_v2(Some("mv-pp-lease".into()))
        .await
        .unwrap();
    let claimed = jobs.iter().find(|j| j.id == "pp-claimed-1").unwrap();
    assert_eq!(claimed.status, "running");
    assert_eq!(claimed.lease_owner.as_deref(), Some("boot-a#claim-1"));
    assert!(claimed.lease_expires_at.is_some());
    assert_eq!(claimed.attempts, 1);
    assert_eq!(claimed.priority, 60);
    assert!(!claimed.dry_run);
    assert_eq!(
        claimed.detail_json,
        serde_json::json!({ "pass": "unclaimed-replay" })
    );
    assert_eq!(
        claimed.result_json,
        serde_json::json!({ "stage": "queued" })
    );

    // Competing claim is denied while the row remains running.
    let claim_now_2 = (now + chrono::Duration::seconds(5)).to_rfc3339();
    let claim_exp_2 = (now + chrono::Duration::seconds(95)).to_rfc3339();
    let competing_claim: Option<String> = db
        .with_conn(move |conn| {
            conn.query_row(
                "UPDATE postprocess_jobs
                 SET status = 'running',
                     attempts = attempts + 1,
                     started_at = COALESCE(started_at, ?1),
                     lease_owner = 'boot-b#claim-2',
                     lease_expires_at = ?2,
                     updated_at = ?1
                 WHERE id = (
                     SELECT id FROM postprocess_jobs
                     WHERE status IN ('queued', 'retry_wait')
                       AND dry_run = 0
                       AND next_run_at <= ?1
                       AND module_id IN ('subtitles')
                     ORDER BY priority DESC, created_at ASC
                     LIMIT 1
                 )
                 RETURNING id",
                params![claim_now_2, claim_exp_2],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert!(competing_claim.is_none());

    // Ownership-aware update by the current lease owner is allowed.
    let owner_update = PostprocessJobV2Row {
        status: "running".into(),
        lease_owner: Some("boot-a#claim-1".into()),
        lease_expires_at: Some(lease_exp),
        result_json: serde_json::json!({ "progress": 50 }),
        ..replayed.clone()
    };
    db.insert_postprocess_job_v2(&owner_update).await.unwrap();

    // Same-owner queued/planned replays and stale-expiry generation updates must be rejected
    // without clearing the lease or mutating the running job's payload/schedule.
    let same_owner_queued = PostprocessJobV2Row {
        status: "queued".into(),
        priority: 99,
        next_run_at: now + chrono::Duration::seconds(300),
        lease_owner: Some("boot-a#claim-1".into()),
        lease_expires_at: Some(lease_exp),
        detail_json: serde_json::json!({ "pass": "same-owner-queued" }),
        result_json: serde_json::json!({ "stage": "requeued" }),
        ..replayed.clone()
    };
    assert!(matches!(
        db.insert_postprocess_job_v2(&same_owner_queued).await,
        Err(MonarrError::Policy(ref msg)) if msg.contains("actively claimed")
    ));

    let same_owner_planned = PostprocessJobV2Row {
        status: "planned".into(),
        lease_owner: Some("boot-a#claim-1".into()),
        lease_expires_at: Some(lease_exp),
        detail_json: serde_json::json!({ "pass": "same-owner-planned" }),
        ..replayed.clone()
    };
    assert!(matches!(
        db.insert_postprocess_job_v2(&same_owner_planned).await,
        Err(MonarrError::Policy(ref msg)) if msg.contains("actively claimed")
    ));

    let same_owner_stale_expiry = PostprocessJobV2Row {
        status: "running".into(),
        priority: 5,
        lease_owner: Some("boot-a#claim-1".into()),
        lease_expires_at: Some(lease_exp - chrono::Duration::seconds(30)),
        detail_json: serde_json::json!({ "pass": "stale-expiry" }),
        result_json: serde_json::json!({ "progress": 99 }),
        ..replayed.clone()
    };
    assert!(matches!(
        db.insert_postprocess_job_v2(&same_owner_stale_expiry).await,
        Err(MonarrError::Policy(ref msg)) if msg.contains("actively claimed")
    ));

    let same_owner_batch_written = db
        .insert_postprocess_jobs_v2_batch(&[
            same_owner_queued,
            same_owner_planned,
            same_owner_stale_expiry,
        ])
        .await
        .unwrap();
    assert_eq!(same_owner_batch_written, 0);

    let still_running = db
        .list_postprocess_jobs_v2(Some("mv-pp-lease".into()))
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.id == "pp-claimed-1")
        .unwrap();
    assert_eq!(still_running.status, "running");
    assert_eq!(still_running.lease_owner.as_deref(), Some("boot-a#claim-1"));
    assert_eq!(still_running.lease_expires_at, Some(lease_exp));
    assert_eq!(still_running.priority, 60);
    assert_eq!(
        still_running.detail_json,
        serde_json::json!({ "pass": "unclaimed-replay" })
    );
    assert_eq!(
        still_running.result_json,
        serde_json::json!({ "progress": 50 })
    );

    // Original owner can still finish the job.
    let finish_now = (now + chrono::Duration::seconds(10)).to_rfc3339();
    let finished_changed = db
        .with_conn(move |conn| {
            conn.execute(
                "UPDATE postprocess_jobs
                 SET status = 'succeeded',
                     finished_at = ?1,
                     lease_owner = NULL,
                     lease_expires_at = NULL,
                     last_error = NULL,
                     result_json = '{\"done\":true}',
                     updated_at = ?1
                 WHERE id = 'pp-claimed-1'
                   AND status != 'blocked'
                   AND status = 'running'
                   AND lease_owner = 'boot-a#claim-1'",
                params![finish_now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(finished_changed, 1);

    let after_finish = db
        .list_postprocess_jobs_v2(Some("mv-pp-lease".into()))
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.id == "pp-claimed-1")
        .unwrap();
    assert_eq!(after_finish.status, "succeeded");
    assert!(after_finish.lease_owner.is_none());
    assert!(after_finish.lease_expires_at.is_none());
    assert_eq!(
        after_finish.result_json,
        serde_json::json!({ "done": true })
    );

    // Once no longer running, an intentional unclaimed replay succeeds.
    db.insert_postprocess_job_v2(&PostprocessJobV2Row {
        detail_json: serde_json::json!({ "pass": "post-finish-replay" }),
        ..base_job.clone()
    })
    .await
    .unwrap();

    // Policy hold remains differentiated from active lease conflict in both single and batch paths.
    let policy_held = PostprocessJobV2Row {
        id: "pp-policy-hold".into(),
        catalog_item_id: Some("adult-pp-1".into()),
        media_file_id: Some("mf-adult-1".into()),
        ..base_job.clone()
    };
    let policy_single_err = db
        .insert_postprocess_job_v2(&policy_held)
        .await
        .unwrap_err();
    match policy_single_err {
        MonarrError::Policy(msg) => assert!(
            msg.contains("media file unavailable for processing"),
            "unexpected policy hold message: {msg}"
        ),
        other => panic!("expected Policy error for policy hold, got {other:?}"),
    }
    let policy_batch_err = db
        .insert_postprocess_jobs_v2_batch(&[
            PostprocessJobV2Row {
                id: "pp-fresh-3".into(),
                ..base_job
            },
            policy_held,
        ])
        .await
        .unwrap_err();
    match policy_batch_err {
        MonarrError::Policy(msg) => assert!(
            msg.contains("media file unavailable for processing"),
            "unexpected batch policy hold message: {msg}"
        ),
        other => panic!("expected Policy error for batch policy hold, got {other:?}"),
    }
}

#[tokio::test]
async fn migration_0059_to_0060_invitation_grants_and_reopen() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("invite_grants.db");

    let now = "2026-12-13T00:00:00Z";
    let expires_at = "2026-12-20T00:00:00Z";

    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        Database::run_migrations_up_to(&mut conn, 59).unwrap();
        assert!(migration_applied(&conn, 59).unwrap());
        assert!(!migration_applied(&conn, 60).unwrap());

        conn.execute(
            "INSERT INTO users (id, username, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            params!["usr-1", "alice", now, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO user_invites (id, code, created_by_label, expires_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params!["inv-1", "INVITE-1", "admin", expires_at, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO user_invite_redemptions (id, invite_id, user_id, redeemed_at)
             VALUES (?1, ?2, ?3, ?4)",
            params!["red-1", "inv-1", "usr-1", now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO user_invite_redemptions (id, invite_id, user_id, redeemed_at)
             VALUES (?1, ?2, ?3, ?4)",
            params!["red-2", "inv-1", "usr-1", now],
        )
        .unwrap();
    }

    let db = Database::open(&db_path).unwrap();
    db.with_conn(move |conn| {
        assert!(migration_applied(conn, 60)?);

        // Preexisting data preserved and no implicit grants created.
        let user_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM users WHERE id = 'usr-1'", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
        let invite_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM user_invites WHERE id = 'inv-1'", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
        let redemption_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM user_invite_redemptions", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
        let grant_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM invitation_grants", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(user_count, 1);
        assert_eq!(invite_count, 1);
        assert_eq!(redemption_count, 2);
        assert_eq!(grant_count, 0);

        // Empty identifiers rejected.
        for (col_idx, bad_val) in [
            (0usize, ""),
            (1, "   "),
            (2, ""),
            (3, " "),
            (4, ""),
            (5, "  "),
            (6, ""),
        ] {
            let mut vals = [
                "grant-empty",
                "red-1",
                "inv-1",
                "usr-1",
                "srv-1",
                "rem-1",
                "lib-1",
            ];
            vals[col_idx] = bad_val;
            let res = conn.execute(
                "INSERT INTO invitation_grants (
                    id, redemption_id, invite_id, user_id, server_id, remote_user_id, library_id,
                    expires_at, state, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?9)",
                params![vals[0], vals[1], vals[2], vals[3], vals[4], vals[5], vals[6], expires_at, now],
            );
            assert!(res.is_err(), "expected empty identifier at col {col_idx} to be rejected");
        }

        // Invalid state rejected on insert.
        let bad_state_insert = conn.execute(
            "INSERT INTO invitation_grants (
                id, redemption_id, invite_id, user_id, server_id, remote_user_id, library_id,
                expires_at, state, created_at, updated_at
             ) VALUES ('grant-bad', 'red-1', 'inv-1', 'usr-1', 'srv-1', 'rem-1', 'lib-1', ?1, 'active', ?2, ?2)",
            params![expires_at, now],
        );
        assert!(bad_state_insert.is_err());

        // Insert active grant on srv-1.
        conn.execute(
            "INSERT INTO invitation_grants (
                id, redemption_id, invite_id, user_id, server_id, remote_user_id, library_id,
                expires_at, state, created_at, updated_at
             ) VALUES ('grant-1', 'red-1', 'inv-1', 'usr-1', 'srv-1', 'rem-1', 'lib-1', ?1, 'pending', ?2, ?2)",
            params![expires_at, now],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        // Invalid state rejected on update.
        let bad_state_update = conn.execute(
            "UPDATE invitation_grants SET state = 'invalid' WHERE id = 'grant-1'",
            [],
        );
        assert!(bad_state_update.is_err());

        // Duplicate active scope on same server rejected even with different redemption_id.
        let dup_active_scope = conn.execute(
            "INSERT INTO invitation_grants (
                id, redemption_id, invite_id, user_id, server_id, remote_user_id, library_id,
                expires_at, state, created_at, updated_at
             ) VALUES ('grant-dup', 'red-2', 'inv-1', 'usr-1', 'srv-1', 'rem-1', 'lib-1', ?1, 'owned', ?2, ?2)",
            params![expires_at, now],
        );
        assert!(dup_active_scope.is_err());

        // Same remote identifiers on a different server remain distinct.
        conn.execute(
            "INSERT INTO invitation_grants (
                id, redemption_id, invite_id, user_id, server_id, remote_user_id, library_id,
                expires_at, state, created_at, updated_at
             ) VALUES ('grant-srv2', 'red-1', 'inv-1', 'usr-1', 'srv-2', 'rem-1', 'lib-1', ?1, 'owned', ?2, ?2)",
            params![expires_at, now],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        // Immutable scope: mutating scope or identity columns via UPDATE is rejected.
        for stmt in [
            "UPDATE invitation_grants SET server_id = 'srv-3' WHERE id = 'grant-1'",
            "UPDATE invitation_grants SET remote_user_id = 'rem-2' WHERE id = 'grant-1'",
            "UPDATE invitation_grants SET library_id = 'lib-2' WHERE id = 'grant-1'",
            "UPDATE invitation_grants SET redemption_id = 'red-2' WHERE id = 'grant-1'",
            "UPDATE invitation_grants SET invite_id = 'inv-2' WHERE id = 'grant-1'",
            "UPDATE invitation_grants SET user_id = 'usr-2' WHERE id = 'grant-1'",
            "UPDATE invitation_grants SET id = 'grant-1b' WHERE id = 'grant-1'",
        ] {
            assert!(conn.execute(stmt, []).is_err(), "expected immutable scope failure for: {stmt}");
        }

        // Valid state transitions succeed, and revoking frees active scope while preserving history.
        conn.execute(
            "UPDATE invitation_grants SET state = 'revoked', updated_at = '2026-12-13T01:00:00Z' WHERE id = 'grant-1'",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        // Re-inserting with the same redemption_id + scope still fails due to UNIQUE(redemption_id, server_id, remote_user_id, library_id).
        let dup_redemption = conn.execute(
            "INSERT INTO invitation_grants (
                id, redemption_id, invite_id, user_id, server_id, remote_user_id, library_id,
                expires_at, state, created_at, updated_at
             ) VALUES ('grant-1-re', 'red-1', 'inv-1', 'usr-1', 'srv-1', 'rem-1', 'lib-1', ?1, 'claimed', ?2, ?2)",
            params![expires_at, now],
        );
        assert!(dup_redemption.is_err());

        // New redemption on the now-revoked scope succeeds while grant-1 history stays intact.
        conn.execute(
            "INSERT INTO invitation_grants (
                id, redemption_id, invite_id, user_id, server_id, remote_user_id, library_id,
                expires_at, state, created_at, updated_at
             ) VALUES ('grant-2', 'red-2', 'inv-1', 'usr-1', 'srv-1', 'rem-1', 'lib-1', ?1, 'claimed', ?2, ?2)",
            params![expires_at, now],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        // Deleting invite and user cascades user_invite_redemptions, but invitation_grants survive.
        conn.execute("DELETE FROM user_invites WHERE id = 'inv-1'", [])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute("DELETE FROM users WHERE id = 'usr-1'", [])
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let redemptions_after: i64 =
            conn.query_row("SELECT COUNT(*) FROM user_invite_redemptions", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(redemptions_after, 0);

        let grants_after_delete: i64 =
            conn.query_row("SELECT COUNT(*) FROM invitation_grants", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(grants_after_delete, 3);
        Ok(())
    })
    .await
    .unwrap();

    // Reopen database and verify durable retention of all grant receipts.
    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    reopened
        .with_conn(|conn| {
            assert!(migration_applied(conn, 60)?);
            let mut stmt = conn
                .prepare("SELECT id, server_id, state FROM invitation_grants ORDER BY id ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows: Vec<(String, String, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(
                rows,
                vec![
                    (
                        "grant-1".to_string(),
                        "srv-1".to_string(),
                        "revoked".to_string()
                    ),
                    (
                        "grant-2".to_string(),
                        "srv-1".to_string(),
                        "claimed".to_string()
                    ),
                    (
                        "grant-srv2".to_string(),
                        "srv-2".to_string(),
                        "owned".to_string()
                    ),
                ]
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn migration_0045_to_0060_real_offline_upgrade_preserves_tv_auth_and_transfers() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("historical_v45_upgrade.db");

    let now = "2026-10-15T12:00:00+00:00";
    let expires_at = "2026-12-31T23:59:59+00:00";
    let info_hash_active = "0123456789abcdef0123456789abcdef01234567";
    let info_hash_held = "fedcba9876543210fedcba9876543210fedcba98";
    let secret_ciphertext = vec![10u8, 20, 30, 40, 50];
    let secret_nonce = vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];

    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        Database::run_migrations_up_to(&mut conn, 45).unwrap();

        let (max_ver, applied_count): (i64, i64) = conn
            .query_row(
                "SELECT MAX(version), COUNT(*) FROM schema_migrations",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(max_ver, 45);
        assert_eq!(applied_count, 44);
        assert!(migration_applied(&conn, 45).unwrap());
        assert!(!migration_applied(&conn, 46).unwrap());
        assert!(!migration_applied(&conn, 60).unwrap());

        // Ordinary TV catalog, external ID, episode nodes, and imported media file.
        conn.execute(
            "INSERT INTO catalog_items (
                id, kind, title, year, external_id, monitored, quality_profile,
                root_path, status, metadata_json, created_at, updated_at
             ) VALUES (
                'tv-hist-1', 'tv', 'Andor', 2022, 'tt9253284', 1, 'HD-1080p',
                '/media/tv/Andor', 'partial', '{\"network\":\"Disney+\"}', ?1, ?1
             )",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO external_ids (id, catalog_item_id, scheme, value)
             VALUES ('ext-hist-1', 'tv-hist-1', 'tvdb', '393189')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO catalog_nodes (
                id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index,
                title, monitored, air_or_release_at, status, cutoff_met, domain_meta_json,
                created_at, updated_at
             ) VALUES
             (
                'tv-hist-1:s01e01', 'tv-hist-1', NULL, 'episode', 1, 1,
                'Kassa', 1, ?1, 'available', 1, '{\"episode_file_id\":\"mf-hist-1\"}', ?1, ?1
             ),
             (
                'tv-hist-1:s01e02', 'tv-hist-1', NULL, 'episode', 1, 2,
                'That Would Be Me', 1, ?1, 'wanted', 0, '{}', ?1, ?1
             )",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO media_files (
                id, catalog_item_id, path, size_bytes, dev, ino, quality_label,
                score, source_info_hash, imported_at, superseded
             ) VALUES (
                'mf-hist-1', 'tv-hist-1', '/media/tv/Andor/Season 01/S01E01.mkv',
                2147483648, 1, 4242, 'WEBDL-1080p', 210, ?1, ?2, 0
             )",
            params![info_hash_active, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO media_file_details (
                media_file_id, node_ids_json, quality_json, custom_formats_json,
                release_group, scene_name, edition, languages_json, original_file_path, updated_at
             ) VALUES (
                'mf-hist-1', '[\"tv-hist-1:s01e01\"]', '{\"quality\":\"WEBDL-1080p\"}', '[]',
                'NTb', NULL, NULL, '[\"eng\"]', NULL, ?1
             )",
            params![now],
        )
        .unwrap();

        // Persisted vault secret and auth/user session metadata.
        conn.execute(
            "INSERT INTO secrets_vault (key, ciphertext, nonce, label, hint, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "indexer:nzbgeek:api_key",
                secret_ciphertext,
                secret_nonce,
                "NZBgeek API Key",
                "...9f3a",
                now
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO users (
                id, username, email, display_name, role, auth_provider, enabled, created_at, updated_at
             ) VALUES (
                'usr-hist-1', 'operator', 'operator@example.local', 'Operator',
                'admin', 'local', 1, ?1, ?1
             )",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO user_sessions (
                id, user_id, token_hash, user_agent, ip_hint, created_at, last_seen_at, expires_at, revoked_at
             ) VALUES (
                'sess-hist-1', 'usr-hist-1', 'sha256-hist-token', 'monarr-test', '127.0.0.1',
                ?1, ?1, ?2, NULL
             )",
            params![now, expires_at],
        )
        .unwrap();

        // Minimal valid transfer attempt, active ready_to_import binding, held binding + resolution hold, and snapshot.
        let target_json = serde_json::json!({
            "id": "bind-hist-1",
            "info_hash": info_hash_active,
            "catalog_item_id": "tv-hist-1",
            "node_ids": ["tv-hist-1:s01e02"]
        })
        .to_string();
        conn.execute(
            "INSERT INTO torrent_attempts (
                job_id, driver, instance_id, info_hash, category, target_json,
                remote_id, created_at, accepted_at, generation
             ) VALUES (
                'bind-hist-1', 'qbittorrent', 'qbit-main', ?1, 'tv-sonarr', ?2,
                'rem-qbit-1', ?3, ?3, 1
             )",
            params![info_hash_active, target_json, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transfer_bindings (
                id, info_hash, catalog_item_id, node_ids_json, indexer_id, release_title,
                grab_score, grab_explanation_json, state, hnr_protected, blocklisted,
                blocklist_reason, created_at, updated_at, grab_cf_score, attempt_id
             ) VALUES
             (
                'bind-hist-1', ?1, 'tv-hist-1', '[\"tv-hist-1:s01e02\"]', 'btn',
                'Andor.S01E02.1080p.WEB-DL-NTb', 180, '{}', 'ready_to_import',
                0, 0, NULL, ?2, ?2, 25, 'bind-hist-1'
             ),
             (
                'bind-hist-hold', ?3, 'tv-hist-1', '[\"tv-hist-1:s01e02\"]', 'btn',
                'Andor.S01E02.720p.HDTV-OLD', 40, '{}', 'held',
                0, 0, NULL, ?2, ?2, 0, ''
             )",
            params![info_hash_active, now, info_hash_held],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transfer_resolution_holds (source, row_key, reason)
             VALUES ('binding', 'bind-hist-hold', 'no unique verified owner in legacy ledger')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transfers (
                info_hash, name, backend, state, is_private, tracker_domain, tracker_status,
                category, save_path, total_bytes, downloaded_bytes, uploaded_bytes, ratio,
                seed_time_secs, added_at, completed_at, updated_at, tags_json, instance_id, remote_id
             ) VALUES (
                ?1, 'Andor.S01E02.1080p.WEB-DL-NTb', 'qbittorrent', 'Completed', 1,
                'broadcasthe.net', 'working', 'tv-sonarr', '/downloads/tv', 1073741824,
                1073741824, 536870912, 0.5, 3600, ?2, ?2, ?2, '[]', 'qbit-main', 'rem-qbit-1'
             )",
            params![info_hash_active, now],
        )
        .unwrap();
    }

    // First normal Database::open migrates v45 -> v60 offline.
    let db = Database::open(&db_path).unwrap();

    let item = db.get_catalog_item("tv-hist-1").await.unwrap().unwrap();
    assert_eq!(item.kind, MediaKind::Tv);
    assert_eq!(item.title, "Andor");
    assert_eq!(item.year, Some(2022));
    assert_eq!(item.external_id.as_deref(), Some("tt9253284"));
    assert_eq!(item.quality_profile, "HD-1080p");
    assert_eq!(item.status, "partial");

    let ext_ids = db.list_external_ids("tv-hist-1").await.unwrap();
    assert_eq!(ext_ids.len(), 1);
    assert_eq!(ext_ids[0].scheme, ExternalIdScheme::Tvdb);
    assert_eq!(ext_ids[0].value, "393189");

    let tv_nodes = db.list_catalog_nodes_for_kind(MediaKind::Tv).await.unwrap();
    assert_eq!(tv_nodes.len(), 2);
    let ep1 = tv_nodes
        .iter()
        .find(|n| n.id == "tv-hist-1:s01e01")
        .unwrap();
    let ep2 = tv_nodes
        .iter()
        .find(|n| n.id == "tv-hist-1:s01e02")
        .unwrap();
    assert_eq!(ep1.status, NodeStatus::Available);
    assert!(ep1.cutoff_met);
    assert_eq!(ep2.status, NodeStatus::Wanted);
    assert!(!ep2.cutoff_met);

    let vault_blob = db
        .get_vault_secret_blob("indexer:nzbgeek:api_key")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(vault_blob.ciphertext, secret_ciphertext);
    assert_eq!(vault_blob.nonce, secret_nonce);
    assert_eq!(vault_blob.label, "NZBgeek API Key");
    assert_eq!(vault_blob.hint, "...9f3a");
    let vault_meta = db.list_vault_secrets_meta().await.unwrap();
    assert_eq!(vault_meta.len(), 1);
    assert_eq!(vault_meta[0].key, "indexer:nzbgeek:api_key");

    let bindings = db
        .list_transfer_bindings_for_item("tv-hist-1")
        .await
        .unwrap();
    assert_eq!(bindings.len(), 2);
    let active_binding = bindings.iter().find(|b| b.id == "bind-hist-1").unwrap();
    let held_binding = bindings.iter().find(|b| b.id == "bind-hist-hold").unwrap();
    assert_eq!(active_binding.state.as_str(), "ready_to_import");
    assert_eq!(held_binding.state.as_str(), "held");

    let persisted_transfers = db.list_persisted_transfers().await.unwrap();
    assert_eq!(persisted_transfers.len(), 1);
    assert_eq!(persisted_transfers[0].info_hash, info_hash_active);
    assert_eq!(persisted_transfers[0].instance_id, "qbit-main");
    assert_eq!(persisted_transfers[0].id, "rem-qbit-1");
    assert_eq!(
        persisted_transfers[0].state,
        monarr_core::TransferState::Completed
    );

    let recovery_work = db.transfer_work(true).await.unwrap();
    assert_eq!(recovery_work.len(), 1);
    assert_eq!(recovery_work[0].id, "bind-hist-1");
    assert_eq!(recovery_work[0].info_hash, info_hash_active);
    assert!(!recovery_work[0].receipt);

    assert!(db.list_postprocess_jobs_v2(None).await.unwrap().is_empty());

    let ledger_after_first: Vec<(i64, String)> = db
        .with_conn(|conn| {
            assert!(migration_applied(conn, 60)?);
            assert!(migration_applied(conn, 61)?);
            assert!(migration_applied(conn, 62)?);
            assert!(migration_applied(conn, 63)?);
            assert!(migration_applied(conn, 64)?);
            assert!(migration_applied(conn, 68)?);
            assert!(migration_applied(conn, 69)?);
            assert!(migration_applied(conn, 70)?);
            assert!(migration_applied(conn, 71)?);
            assert!(migration_applied(conn, 72)?);
            assert!(migration_applied(conn, 73)?);
            assert!(migration_applied(conn, 74)?);
            assert!(migration_applied(conn, 75)?);
            let max_ver: i64 = conn
                .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                    r.get(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(max_ver, LATEST_SCHEMA_VERSION);

            let mut stmt = conn
                .prepare("SELECT version, applied_at FROM schema_migrations ORDER BY version ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let ledger = stmt
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(ledger.len(), (LATEST_SCHEMA_VERSION - 1) as usize);

            // Auth/session & resolution hold preserved.
            let (username, role): (String, String) = conn
                .query_row(
                    "SELECT username, role FROM users WHERE id = 'usr-hist-1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(username, "operator");
            assert_eq!(role, "admin");

            let active_sessions: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM user_sessions WHERE id = 'sess-hist-1' AND revoked_at IS NULL",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(active_sessions, 1);

            let hold_reason: String = conn
                .query_row(
                    "SELECT reason FROM transfer_resolution_holds WHERE source = 'binding' AND row_key = 'bind-hist-hold'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(hold_reason, "no unique verified owner in legacy ledger");

            let claim_rev: i64 = conn
                .query_row(
                    "SELECT revision FROM transfer_claim_clock WHERE singleton = 1",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(claim_rev, 0);

            // No unexpected writes or jobs created by migration.
            for table in [
                "outbox_events",
                "arr_commands",
                "external_usenet_submissions",
                "request_reservations",
                "request_provision_jobs",
                "invitation_grants",
                "reader_pages",
                "requester_suggestion_prefs",
                "requester_watched_requests",
                "requester_dismissed_titles",
                "local_playback_stops",
            ] {
                let count: i64 = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                assert_eq!(count, 0, "unexpected rows in {table} after upgrade");
            }

            // SQLite integrity_check and foreign_key_check both pass.
            let mut ic_stmt = conn
                .prepare("PRAGMA integrity_check;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let ic_rows: Vec<String> = ic_stmt
                .query_map([], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(ic_rows, vec!["ok".to_string()]);

            let mut fk_stmt = conn
                .prepare("PRAGMA foreign_key_check;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let fk_violations: Vec<String> = fk_stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert!(fk_violations.is_empty(), "FK violations: {fk_violations:?}");

            Ok(ledger)
        })
        .await
        .unwrap();

    // Second open must be completely stable: ledger unchanged, no extra writes/jobs, checks pass.
    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    assert!(reopened
        .list_postprocess_jobs_v2(None)
        .await
        .unwrap()
        .is_empty());
    reopened
        .with_conn(move |conn| {
            let mut stmt = conn
                .prepare("SELECT version, applied_at FROM schema_migrations ORDER BY version ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let ledger_after_second: Vec<(i64, String)> = stmt
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(ledger_after_second, ledger_after_first);

            let ic: String = conn
                .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(ic, "ok");

            let mut fk_stmt = conn
                .prepare("PRAGMA foreign_key_check;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let fk_violations: Vec<String> = fk_stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert!(
                fk_violations.is_empty(),
                "FK violations on reopen: {fk_violations:?}"
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn wanted_cutoff_tv_nodes_and_page_resolve_native_packs_and_isolate_conflicts() {
    let db = Database::open_in_memory().unwrap();
    let now = Utc::now();

    for (id, title, root) in [
        ("tv-main", "Main Show", "/media/tv/Main Show"),
        ("tv-other", "Other Show", "/media/tv/Other Show"),
    ] {
        db.upsert_catalog_item(&CatalogItem {
            id: id.into(),
            kind: MediaKind::Tv,
            title: title.into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from(root),
            status: "partial".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    }

    let make_ep = |id: &str, item_id: &str, ep: i32, cutoff_met: bool, domain_meta| CatalogNode {
        id: id.into(),
        catalog_item_id: item_id.into(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(1),
        secondary_index: Some(ep),
        title: format!("Episode {ep}"),
        monitored: true,
        air_or_release_at: Some(now - chrono::Duration::days(i64::from(ep))),
        status: NodeStatus::Available,
        cutoff_met,
        domain_meta,
        created_at: now,
        updated_at: now,
    };

    db.upsert_catalog_nodes_batch(&[
        make_ep("tv-main:s01e01", "tv-main", 1, false, serde_json::json!({})),
        make_ep("tv-main:s01e02", "tv-main", 2, false, serde_json::json!({})),
        make_ep("tv-main:s01e03", "tv-main", 3, false, serde_json::json!({})),
        make_ep("tv-main:s01e04", "tv-main", 4, false, serde_json::json!({})),
        make_ep("tv-main:s01e05", "tv-main", 5, false, serde_json::json!({})),
        make_ep(
            "tv-main:s01e06",
            "tv-main",
            6,
            false,
            serde_json::json!({ "episode_file_id": "mf-legacy" }),
        ),
        make_ep(
            "tv-other:s01e01",
            "tv-other",
            1,
            true,
            serde_json::json!({}),
        ),
    ])
    .await
    .unwrap();

    let make_mf =
        |id: &str, item_id: &str, path: &str, ino: u64, quality: &str, score: i32| MediaFileEntry {
            id: id.into(),
            catalog_item_id: item_id.into(),
            path: PathBuf::from(path),
            size_bytes: 1_000_000 + ino,
            dev: 1,
            ino,
            quality_label: quality.into(),
            score,
            source_info_hash: None,
            imported_at: now,
        };

    db.insert_media_files_batch(&[
        make_mf(
            "mf-pack",
            "tv-main",
            "/media/tv/Main Show/S01E01E02.mkv",
            101,
            "WEBDL-720p",
            120,
        ),
        make_mf(
            "mf-old-superseded",
            "tv-main",
            "/media/tv/Main Show/S01E03.old.mkv",
            102,
            "SDTV",
            40,
        ),
        make_mf(
            "mf-active-replacement",
            "tv-main",
            "/media/tv/Main Show/S01E03.new.mkv",
            103,
            "WEBDL-1080p",
            210,
        ),
        make_mf(
            "mf-ambig-a",
            "tv-main",
            "/media/tv/Main Show/S01E05.a.mkv",
            104,
            "WEBDL-720p",
            100,
        ),
        make_mf(
            "mf-ambig-b",
            "tv-main",
            "/media/tv/Main Show/S01E05.b.mkv",
            105,
            "Bluray-1080p",
            300,
        ),
        make_mf(
            "mf-legacy",
            "tv-main",
            "/media/tv/Main Show/S01E06.mkv",
            106,
            "HDTV-720p",
            75,
        ),
        make_mf(
            "mf-other-malicious",
            "tv-other",
            "/media/tv/Other Show/S01E01.mkv",
            201,
            "Bluray-2160p",
            999,
        ),
    ])
    .await
    .unwrap();

    let make_details = |mf_id: &str, node_ids: Vec<&str>| MediaFileDetailsRow {
        media_file_id: mf_id.into(),
        node_ids: node_ids.into_iter().map(str::to_string).collect(),
        quality_json: serde_json::json!({}),
        custom_formats_json: serde_json::json!([]),
        release_group: None,
        scene_name: None,
        edition: None,
        languages_json: serde_json::json!([]),
        original_file_path: None,
        updated_at: now,
    };

    db.upsert_media_file_details_batch(&[
        make_details("mf-pack", vec!["tv-main:s01e01", "tv-main:s01e02"]),
        make_details("mf-old-superseded", vec!["tv-main:s01e03"]),
        make_details("mf-active-replacement", vec!["tv-main:s01e03"]),
        make_details("mf-ambig-a", vec!["tv-main:s01e05"]),
        make_details("mf-ambig-b", vec!["tv-main:s01e05"]),
        make_details(
            "mf-other-malicious",
            vec!["tv-other:s01e01", "tv-main:s01e01", "tv-main:s01e04"],
        ),
    ])
    .await
    .unwrap();

    db.mark_media_file_superseded("mf-old-superseded")
        .await
        .unwrap();

    let cutoff_rows = db.list_wanted_cutoff_tv_nodes().await.unwrap();
    assert_eq!(cutoff_rows.len(), 6);
    let unique_cutoff_ids: std::collections::HashSet<&str> =
        cutoff_rows.iter().map(|r| r.node_id.as_str()).collect();
    assert_eq!(unique_cutoff_ids.len(), 6);

    let by_node: std::collections::HashMap<&str, &WantedCutoffTvNodeRow> = cutoff_rows
        .iter()
        .map(|r| (r.node_id.as_str(), r))
        .collect();

    assert_eq!(
        (
            by_node["tv-main:s01e01"].current_quality.as_deref(),
            by_node["tv-main:s01e01"].current_score,
        ),
        (Some("WEBDL-720p"), Some(120))
    );
    assert_eq!(
        (
            by_node["tv-main:s01e02"].current_quality.as_deref(),
            by_node["tv-main:s01e02"].current_score,
        ),
        (Some("WEBDL-720p"), Some(120))
    );
    assert_eq!(
        (
            by_node["tv-main:s01e03"].current_quality.as_deref(),
            by_node["tv-main:s01e03"].current_score,
        ),
        (Some("WEBDL-1080p"), Some(210))
    );
    assert_eq!(
        (
            by_node["tv-main:s01e04"].current_quality.as_deref(),
            by_node["tv-main:s01e04"].current_score,
        ),
        (None, None)
    );
    assert_eq!(
        (
            by_node["tv-main:s01e05"].current_quality.as_deref(),
            by_node["tv-main:s01e05"].current_score,
        ),
        (None, None)
    );
    assert_eq!(
        (
            by_node["tv-main:s01e06"].current_quality.as_deref(),
            by_node["tv-main:s01e06"].current_score,
        ),
        (Some("HDTV-720p"), Some(75))
    );

    let (total, page_all) = db
        .list_sonarr_compat_wanted_page(true, now, 10, 0)
        .await
        .unwrap();
    assert_eq!(total, 6);
    assert_eq!(page_all.len(), 6);
    let unique_page_ids: std::collections::HashSet<&str> =
        page_all.iter().map(|r| r.node_id.as_str()).collect();
    assert_eq!(unique_page_ids.len(), 6);

    let page_by_node: std::collections::HashMap<&str, &SonarrCompatWantedRow> =
        page_all.iter().map(|r| (r.node_id.as_str(), r)).collect();
    assert_eq!(
        page_by_node["tv-main:s01e01"].current_quality.as_deref(),
        Some("WEBDL-720p")
    );
    assert_eq!(
        page_by_node["tv-main:s01e02"].current_quality.as_deref(),
        Some("WEBDL-720p")
    );
    assert_eq!(
        page_by_node["tv-main:s01e03"].current_quality.as_deref(),
        Some("WEBDL-1080p")
    );
    assert_eq!(page_by_node["tv-main:s01e04"].current_quality, None);
    assert_eq!(page_by_node["tv-main:s01e05"].current_quality, None);
    assert_eq!(
        page_by_node["tv-main:s01e06"].current_quality.as_deref(),
        Some("HDTV-720p")
    );

    let (total_p2, page_2) = db
        .list_sonarr_compat_wanted_page(true, now, 3, 3)
        .await
        .unwrap();
    assert_eq!(total_p2, 6);
    assert_eq!(page_2.len(), 3);
    assert_eq!(
        page_2
            .iter()
            .map(|r| (&r.node_id, &r.current_quality))
            .collect::<Vec<_>>(),
        page_all[3..6]
            .iter()
            .map(|r| (&r.node_id, &r.current_quality))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn migration_0060_to_0061_seerr_request_ids_backfill_and_reopen() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("seerr_request_ids.db");
    let now = "2026-12-13T00:00:00Z";

    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        Database::run_migrations_up_to(&mut conn, 60).unwrap();
        assert!(migration_applied(&conn, 60).unwrap());
        assert!(!migration_applied(&conn, 61).unwrap());

        // Sibling compat_id_map entries must survive 0061 intact.
        for (cid, domain, kind, iid) in [
            (101i64, "sonarr", "item", "show-1"),
            (101, "radarr", "item", "movie-1"),
            (1, "lidarr", "artist", "artist-1"),
        ] {
            conn.execute(
                "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (?1, ?2, ?3, ?4)",
                params![cid, domain, kind, iid],
            )
            .unwrap();
        }
        assert!(conn
            .execute(
                "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (1, 'seerr', 'request', 'pre-seerr')",
                [],
            )
            .is_err());

        // Catalog items including restricted kinds for exclusion checks.
        for (id, kind, title) in [
            ("cat-movie-1", "movie", "Allowed Movie"),
            ("cat-adult-1", "adult", "Restricted Adult"),
            ("cat-xxx-1", "xxx", "Restricted XXX"),
        ] {
            conn.execute(
                "INSERT INTO catalog_items (
                    id, kind, title, year, external_id, monitored, quality_profile,
                    root_path, status, metadata_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, 2026, NULL, 1, 'default', '/media', 'available', '{}', ?4, ?4)",
                params![id, kind, title, now],
            )
            .unwrap();
        }

        // Seed populated media_requests with out-of-order timestamps, tie-breakers,
        // non-movie/tv kinds, and restricted catalog references.
        for (id, kind, title, catalog_item_id, created_at) in [
            ("req-tv-b", "tv", "Show B", None, "2026-12-01T00:00:02Z"),
            (
                "req-movie-a",
                "movie",
                "Movie A",
                Some("cat-movie-1"),
                "2026-12-01T00:00:01Z",
            ),
            ("req-tv-a", "tv", "Show A", None, "2026-12-01T00:00:01Z"),
            (
                "req-music-ignored",
                "music",
                "Album Ignored",
                None,
                "2026-12-01T00:00:00Z",
            ),
            (
                "req-adult-kind",
                "adult",
                "Adult Ignored",
                None,
                "2026-12-01T00:00:00Z",
            ),
            (
                "req-restricted-cat",
                "movie",
                "Restricted Movie",
                Some("cat-adult-1"),
                "2026-12-01T00:00:00Z",
            ),
            (
                "req-xxx-cat",
                "tv",
                "Restricted TV",
                Some("cat-xxx-1"),
                "2026-12-01T00:00:00Z",
            ),
        ] {
            conn.execute(
                "INSERT INTO media_requests (
                    id, kind, title, external_id, requested_by, status,
                    catalog_item_id, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, NULL, 'alice', 'pending', ?4, ?5, ?5)",
                params![id, kind, title, catalog_item_id, created_at],
            )
            .unwrap();
        }
    }

    let db = Database::open(&db_path).unwrap();
    db.with_conn(|conn| {
        assert!(migration_applied(conn, 61)?);

        // Verify deterministic backfill order (created_at ASC, id ASC) and exclusions.
        let mut stmt = conn
            .prepare(
                "SELECT internal_id, compat_id
                 FROM compat_id_map
                 WHERE domain = 'seerr' AND entity_kind = 'request'
                 ORDER BY compat_id ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let backfilled: Vec<(String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(
            backfilled,
            vec![
                ("req-movie-a".to_string(), 1),
                ("req-tv-a".to_string(), 2),
                ("req-tv-b".to_string(), 3),
            ]
        );

        // Sibling domain mappings remain intact.
        for (domain, kind, iid, expected) in [
            ("sonarr", "item", "show-1", 101i64),
            ("radarr", "item", "movie-1", 101),
            ("lidarr", "artist", "artist-1", 1),
        ] {
            let cid: i64 = conn
                .query_row(
                    "SELECT compat_id FROM compat_id_map
                     WHERE domain = ?1 AND entity_kind = ?2 AND internal_id = ?3",
                    params![domain, kind, iid],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(cid, expected);
        }

        // New movie and tv inserts allocate MAX(compat_id) + 1 atomically via trigger.
        conn.execute(
            "INSERT INTO media_requests (
                id, kind, title, external_id, requested_by, status,
                catalog_item_id, created_at, updated_at
             ) VALUES ('req-movie-new', 'movie', 'Movie New', NULL, 'bob', 'pending', NULL, '2026-12-13T00:01:00Z', '2026-12-13T00:01:00Z')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO media_requests (
                id, kind, title, external_id, requested_by, status,
                catalog_item_id, created_at, updated_at
             ) VALUES ('req-tv-new', 'tv', 'TV New', NULL, 'bob', 'pending', NULL, '2026-12-13T00:02:00Z', '2026-12-13T00:02:00Z')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        // Non-movie/tv and restricted inserts do not allocate Seerr compat IDs.
        conn.execute(
            "INSERT INTO media_requests (
                id, kind, title, external_id, requested_by, status,
                catalog_item_id, created_at, updated_at
             ) VALUES ('req-music-new', 'music', 'Music New', NULL, 'bob', 'pending', NULL, '2026-12-13T00:03:00Z', '2026-12-13T00:03:00Z')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO media_requests (
                id, kind, title, external_id, requested_by, status,
                catalog_item_id, created_at, updated_at
             ) VALUES ('req-xxx-new', 'movie', 'XXX New', NULL, 'bob', 'pending', 'cat-xxx-1', '2026-12-13T00:03:00Z', '2026-12-13T00:03:00Z')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        // Existing UPSERT updates media_requests without allocating a new compat_id.
        conn.execute(
            "INSERT INTO media_requests (
                id, kind, title, external_id, requested_by, status,
                catalog_item_id, created_at, updated_at
             ) VALUES ('req-movie-a', 'movie', 'Movie A Updated', NULL, 'alice', 'approved', 'cat-movie-1', '2026-12-01T00:00:01Z', '2026-12-13T00:04:00Z')
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                status = excluded.status,
                updated_at = excluded.updated_at",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        let req_movie_a_cid: i64 = conn
            .query_row(
                "SELECT compat_id FROM compat_id_map
                 WHERE domain = 'seerr' AND entity_kind = 'request' AND internal_id = 'req-movie-a'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(req_movie_a_cid, 1);

        // Deleting a request preserves its mapping and never reuses the deleted number.
        conn.execute("DELETE FROM media_requests WHERE id = 'req-tv-new'", [])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let deleted_cid: i64 = conn
            .query_row(
                "SELECT compat_id FROM compat_id_map
                 WHERE domain = 'seerr' AND entity_kind = 'request' AND internal_id = 'req-tv-new'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(deleted_cid, 5);

        conn.execute(
            "INSERT INTO media_requests (
                id, kind, title, external_id, requested_by, status,
                catalog_item_id, created_at, updated_at
             ) VALUES ('req-movie-after-del', 'movie', 'After Delete', NULL, 'carol', 'pending', NULL, '2026-12-13T00:05:00Z', '2026-12-13T00:05:00Z')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        let after_del_cid: i64 = conn
            .query_row(
                "SELECT compat_id FROM compat_id_map
                 WHERE domain = 'seerr' AND entity_kind = 'request' AND internal_id = 'req-movie-after-del'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(after_del_cid, 6);

        // Immutability: updating a seerr mapping in compat_id_map is rejected.
        for stmt in [
            "UPDATE compat_id_map SET compat_id = 999 WHERE domain = 'seerr' AND internal_id = 'req-movie-a'",
            "UPDATE compat_id_map SET internal_id = 'req-other' WHERE domain = 'seerr' AND internal_id = 'req-movie-a'",
            "UPDATE compat_id_map SET domain = 'sonarr' WHERE domain = 'seerr' AND internal_id = 'req-movie-a'",
            "UPDATE compat_id_map SET entity_kind = 'item' WHERE domain = 'seerr' AND internal_id = 'req-movie-a'",
        ] {
            assert!(
                conn.execute(stmt, []).is_err(),
                "expected immutable mapping rejection for: {stmt}"
            );
        }

        // Validation constraints: non-positive, > 9007199254740991, invalid entity_kind, and blank internal_id are rejected.
        for (cid, entity_kind, iid) in [
            (0i64, "request", "bad-zero"),
            (-1i64, "request", "bad-neg"),
            (9007199254740992i64, "request", "bad-over-max"),
            (77i64, "item", "bad-kind"),
            (78i64, "request", "   "),
        ] {
            assert!(
                conn.execute(
                    "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                     VALUES (?1, 'seerr', ?2, ?3)",
                    params![cid, entity_kind, iid],
                )
                .is_err(),
                "expected CHECK rejection for ({cid}, seerr, {entity_kind}, {iid:?})"
            );
        }
        Ok(())
    })
    .await
    .unwrap();

    // Reopen database and verify durable retention of all seerr & sibling mappings.
    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    reopened
        .with_conn(|conn| {
            assert!(migration_applied(conn, 61)?);
            let mut stmt = conn
                .prepare(
                    "SELECT internal_id, compat_id
                     FROM compat_id_map
                     WHERE domain = 'seerr' AND entity_kind = 'request'
                     ORDER BY compat_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows: Vec<(String, i64)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(
                rows,
                vec![
                    ("req-movie-a".to_string(), 1),
                    ("req-tv-a".to_string(), 2),
                    ("req-tv-b".to_string(), 3),
                    ("req-movie-new".to_string(), 4),
                    ("req-tv-new".to_string(), 5),
                    ("req-movie-after-del".to_string(), 6),
                ]
            );

            let ic: String = conn
                .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(ic, "ok");

            let mut fk_stmt = conn
                .prepare("PRAGMA foreign_key_check;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let fk_violations: Vec<String> = fk_stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert!(
                fk_violations.is_empty(),
                "FK violations on reopen: {fk_violations:?}"
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn restricted_kind_alias_visibility_hides_padded_unicode_aliases_across_catalog_media_jobs_and_readonly(
) {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("restricted_alias_visibility.db");
    let db = Database::open(&db_path).unwrap();
    let now = Utc::now();
    let now_s = now.to_rfc3339();

    // Seed ordinary neighbors: 1 TV show, 1 primary movie, and >100 additional movies
    // so keyset pagination in list_catalog_items(None) spans multiple chunks.
    let mut ordinary_items = vec![
        CatalogItem {
            id: "pub-tv-1".into(),
            kind: MediaKind::Tv,
            title: "Ordinary Show".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/media/tv/Ordinary Show"),
            status: "partial".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        },
        CatalogItem {
            id: "pub-movie-1".into(),
            kind: MediaKind::Movie,
            title: "Ordinary Movie".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/media/movies/Ordinary Movie"),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        },
    ];
    for i in 0..104usize {
        ordinary_items.push(CatalogItem {
            id: format!("pub-movie-pad-{i:03}"),
            kind: MediaKind::Movie,
            title: format!("Pad Movie {i:03}"),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from(format!("/media/movies/Pad-{i:03}")),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        });
    }
    db.upsert_catalog_items_batch(&ordinary_items)
        .await
        .unwrap();

    db.upsert_catalog_nodes_batch(&[
        CatalogNode {
            id: "pub-tv-1:s01e01".into(),
            catalog_item_id: "pub-tv-1".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Pilot".into(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: "pub-movie-1:edition".into(),
            catalog_item_id: "pub-movie-1".into(),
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
        },
    ])
    .await
    .unwrap();

    db.insert_media_files_batch(&[
        MediaFileEntry {
            id: "mf-pub-tv-1".into(),
            catalog_item_id: "pub-tv-1".into(),
            path: PathBuf::from("/media/tv/Ordinary Show/S01E01.mkv"),
            size_bytes: 1_000_000,
            dev: 1,
            ino: 101,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        },
        MediaFileEntry {
            id: "mf-pub-movie-1".into(),
            catalog_item_id: "pub-movie-1".into(),
            path: PathBuf::from("/media/movies/Ordinary Movie/Ordinary.mkv"),
            size_bytes: 2_000_000,
            dev: 1,
            ino: 102,
            quality_label: "Bluray-1080p".into(),
            score: 200,
            source_info_hash: None,
            imported_at: now,
        },
    ])
    .await
    .unwrap();

    let make_job =
        |id: &str, cat_id: Option<&str>, mf_id: Option<&str>, status: &str, prio: i32| {
            PostprocessJobV2Row {
                id: id.into(),
                module_id: "subtitles".into(),
                catalog_item_id: cat_id.map(str::to_string),
                media_file_id: mf_id.map(str::to_string),
                job_kind: "subtitle_fetch".into(),
                status: status.into(),
                priority: prio,
                attempts: 0,
                max_attempts: 5,
                next_run_at: now,
                started_at: None,
                finished_at: None,
                lease_owner: None,
                lease_expires_at: None,
                last_error: None,
                inode_lock_checked: true,
                dry_run: false,
                detail_json: serde_json::json!({}),
                result_json: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            }
        };

    db.insert_postprocess_job_v2(&make_job(
        "job-pub-active",
        Some("pub-movie-1"),
        Some("mf-pub-movie-1"),
        "queued",
        60,
    ))
    .await
    .unwrap();
    db.insert_postprocess_job_v2(&make_job(
        "job-pub-inactive",
        Some("pub-tv-1"),
        Some("mf-pub-tv-1"),
        "succeeded",
        50,
    ))
    .await
    .unwrap();

    // Synthetic restricted rows with whitespace-padded mixed-case aliases including
    // Unicode U+2003 (EM SPACE), tab, and CR/LF, sorting before/between/after ordinary rows.
    let restricted_specs: [(&str, &str, &str, &str); 4] = [
        (
            "res-adult-em",
            "\u{2003}AdUlT\u{2003}",
            "Aaa Restricted EmSpace",
            "mf-res-adult-em",
        ),
        (
            "res-adult-tab-crlf",
            "\t\r\n aDuLt \r\n\t",
            "Mmm Restricted TabCrLf",
            "mf-res-adult-tab-crlf",
        ),
        (
            "res-xxx-em-tab",
            "\t\u{2003}XxX\r\n",
            "Zzz Restricted Xxx",
            "mf-res-xxx-em-tab",
        ),
        (
            "res-xxx-crlf",
            "\r\n xXx \u{2003}\t",
            "Bbb Restricted Xxx2",
            "mf-res-xxx-crlf",
        ),
    ];

    db.with_conn({
        let now_s = now_s.clone();
        move |conn| {
            for (idx, (cat_id, kind_alias, title, mf_id)) in restricted_specs.iter().enumerate() {
                conn.execute(
                    "INSERT INTO catalog_items (
                        id, kind, title, year, external_id, monitored, quality_profile,
                        root_path, status, metadata_json, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, 2025, NULL, 1, 'default', ?4, 'available', '{}', ?5, ?5)",
                    params![cat_id, kind_alias, title, format!("/restricted/{cat_id}"), now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                conn.execute(
                    "INSERT INTO catalog_nodes (
                        id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index,
                        title, monitored, air_or_release_at, status, cutoff_met, domain_meta_json,
                        created_at, updated_at
                     ) VALUES (?1, ?2, NULL, 'episode', 1, 1, 'Hidden Node', 1, ?3, 'available', 0, '{}', ?3, ?3)",
                    params![format!("node-{cat_id}"), cat_id, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                conn.execute(
                    "INSERT INTO media_files (
                        id, catalog_item_id, path, size_bytes, dev, ino, quality_label,
                        score, source_info_hash, imported_at, superseded
                     ) VALUES (?1, ?2, ?3, 4096, 1, ?4, 'HD', 10, NULL, ?5, 0),
                              (?6, ?2, ?7, 4096, 1, ?8, 'SD', 5, NULL, ?5, 1)",
                    params![
                        mf_id,
                        cat_id,
                        format!("/restricted/{cat_id}/active.mkv"),
                        (900 + idx * 2) as i64,
                        now_s,
                        format!("{mf_id}-sup"),
                        format!("/restricted/{cat_id}/sup.mkv"),
                        (901 + idx * 2) as i64,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                conn.execute(
                    "INSERT INTO postprocess_jobs (
                        id, module_id, catalog_item_id, media_file_id, job_kind, status,
                        priority, attempts, max_attempts, next_run_at,
                        inode_lock_checked, dry_run, detail_json, result_json, created_at, updated_at
                     ) VALUES (?1, 'subtitles', ?2, ?3, 'subtitle_fetch', 'succeeded', 99, 0, 3, ?4, 1, 0, '{}', '{}', ?4, ?4)",
                    params![format!("job-sql-inactive-{cat_id}"), cat_id, mf_id, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        }
    })
    .await
    .unwrap();

    let ordinary_ids: Vec<String> = ordinary_items.iter().map(|i| i.id.clone()).collect();
    let restricted_ids: Vec<String> = restricted_specs
        .iter()
        .map(|(id, _, _, _)| (*id).to_string())
        .collect();
    let ordinary_mf_ids = vec!["mf-pub-tv-1".to_string(), "mf-pub-movie-1".to_string()];
    let restricted_mf_ids: Vec<String> = restricted_specs
        .iter()
        .flat_map(|(_, _, _, mf)| [(*mf).to_string(), format!("{mf}-sup")])
        .collect();

    async fn assert_withheld(
        db: &Database,
        ordinary_ids: &[String],
        restricted_ids: &[String],
        ordinary_mf_ids: &[String],
        restricted_mf_ids: &[String],
    ) {
        assert_eq!(db.count_catalog_items().await.unwrap(), (1, 105));
        assert_eq!(db.count_all_catalog_items().await.unwrap(), 106);

        let all_listed = db.list_catalog_items(None).await.unwrap();
        assert_eq!(all_listed.len(), 106);
        let listed_ids: std::collections::HashSet<&str> =
            all_listed.iter().map(|i| i.id.as_str()).collect();
        for oid in ordinary_ids {
            assert!(listed_ids.contains(oid.as_str()), "missing ordinary {oid}");
        }
        for rid in restricted_ids {
            assert!(
                !listed_ids.contains(rid.as_str()),
                "leaked restricted {rid}"
            );
        }
        assert!(db
            .list_catalog_items(Some(MediaKind::Adult))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            db.list_catalog_items(Some(MediaKind::Tv))
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.list_catalog_items(Some(MediaKind::Movie))
                .await
                .unwrap()
                .len(),
            105
        );

        for rid in restricted_ids {
            assert!(db.get_catalog_item(rid).await.unwrap().is_none());
        }
        assert!(db.get_catalog_item("pub-tv-1").await.unwrap().is_some());
        assert!(db.get_catalog_item("pub-movie-1").await.unwrap().is_some());

        let mut mixed_ids = vec!["pub-tv-1".to_string(), "pub-movie-1".to_string()];
        mixed_ids.extend_from_slice(restricted_ids);
        let by_ids = db.get_catalog_items_by_ids(&mixed_ids).await.unwrap();
        let by_ids_set: std::collections::HashSet<&str> =
            by_ids.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(by_ids.len(), 2);
        assert!(by_ids_set.contains("pub-tv-1"));
        assert!(by_ids_set.contains("pub-movie-1"));

        for rid in restricted_ids {
            assert!(db.list_catalog_nodes(rid).await.unwrap().is_empty());
        }
        assert!(db
            .list_catalog_nodes_for_kind(MediaKind::Adult)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(db.list_catalog_nodes("pub-tv-1").await.unwrap().len(), 1);
        assert_eq!(db.list_catalog_nodes("pub-movie-1").await.unwrap().len(), 1);
        assert_eq!(
            db.list_catalog_nodes_for_kind(MediaKind::Tv)
                .await
                .unwrap()
                .len(),
            1
        );

        for rmf in restricted_mf_ids {
            assert!(db.get_media_file(rmf).await.unwrap().is_none());
        }
        for omf in ordinary_mf_ids {
            assert!(db.get_media_file(omf).await.unwrap().is_some());
        }
        let active_mfs = db.list_media_files(None).await.unwrap();
        assert_eq!(active_mfs.len(), ordinary_mf_ids.len());
        assert!(active_mfs
            .iter()
            .all(|m| !restricted_mf_ids.contains(&m.id)));
        let all_mfs = db
            .list_media_files_including_superseded(None)
            .await
            .unwrap();
        assert_eq!(all_mfs.len(), ordinary_mf_ids.len());
        assert!(all_mfs.iter().all(|m| !restricted_mf_ids.contains(&m.id)));
        for rid in restricted_ids {
            assert!(db
                .list_media_files(Some(rid.clone()))
                .await
                .unwrap()
                .is_empty());
            assert!(db
                .list_media_files_including_superseded(Some(rid.clone()))
                .await
                .unwrap()
                .is_empty());
        }
        let for_items_mfs = db.list_media_files_for_items(&mixed_ids).await.unwrap();
        assert_eq!(for_items_mfs.len(), ordinary_mf_ids.len());
        assert!(for_items_mfs
            .iter()
            .all(|m| !restricted_mf_ids.contains(&m.id)));
        assert!(db
            .list_media_files_for_kind(MediaKind::Adult)
            .await
            .unwrap()
            .is_empty());

        let jobs_v2: Vec<String> = db
            .list_postprocess_jobs_v2(None)
            .await
            .unwrap()
            .into_iter()
            .map(|j| j.id)
            .collect();
        assert_eq!(jobs_v2, vec!["job-pub-active", "job-pub-inactive"]);
        let jobs_v1: Vec<String> = db
            .list_postprocess_jobs(None)
            .await
            .unwrap()
            .into_iter()
            .map(|j| j.id)
            .collect();
        assert_eq!(jobs_v1, vec!["job-pub-active", "job-pub-inactive"]);
        for rid in restricted_ids {
            assert!(db
                .list_postprocess_jobs_v2(Some(rid.clone()))
                .await
                .unwrap()
                .is_empty());
            assert!(db
                .list_postprocess_jobs(Some(rid.clone()))
                .await
                .unwrap()
                .is_empty());
        }
    }

    assert_withheld(
        &db,
        &ordinary_ids,
        &restricted_ids,
        &ordinary_mf_ids,
        &restricted_mf_ids,
    )
    .await;

    // Inactive and active job writes cannot reference restricted aliases or their media files.
    for (idx, (cat_id, _, _, mf_id)) in restricted_specs.iter().enumerate() {
        let inactive_v2 = make_job(
            &format!("job-reject-inactive-v2-{idx}"),
            Some(cat_id),
            Some(mf_id),
            "succeeded",
            50,
        );
        assert!(matches!(
            db.insert_postprocess_job_v2(&inactive_v2).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            db.insert_postprocess_jobs_v2_batch(&[inactive_v2]).await,
            Err(MonarrError::Policy(_))
        ));

        let inactive_cat_only = make_job(
            &format!("job-reject-inactive-cat-{idx}"),
            Some(cat_id),
            None,
            "failed",
            50,
        );
        assert!(matches!(
            db.insert_postprocess_job_v2(&inactive_cat_only).await,
            Err(MonarrError::Policy(_))
        ));

        let inactive_v1 = PostprocessJobRow {
            id: format!("job-reject-inactive-v1-{idx}"),
            module_id: "integrity".into(),
            catalog_item_id: (*cat_id).to_string(),
            media_file_id: Some((*mf_id).to_string()),
            job_kind: "integrity_check".into(),
            status: "healthy".into(),
            inode_lock_checked: true,
            dry_run: true,
            detail_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        assert!(matches!(
            db.insert_postprocess_job(&inactive_v1).await,
            Err(MonarrError::Policy(_))
        ));
    }

    // Reopening read-only must still withhold all restricted aliases and jobs.
    drop(db);
    let ro = Database::open_with_options(
        &db_path,
        DatabaseOpenOptions {
            read_only: true,
            allow_corrupt_readonly: false,
        },
    )
    .unwrap();
    assert_withheld(
        &ro,
        &ordinary_ids,
        &restricted_ids,
        &ordinary_mf_ids,
        &restricted_mf_ids,
    )
    .await;
}

#[tokio::test]
async fn migration_0062_to_0063_requester_suggestions_consent_and_cascades() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("requester_suggestions.db");
    let now = "2026-12-13T04:00:00Z";

    fn insert_user(conn: &Connection, id: &str, username: &str, ts: &str) -> Result<()> {
        conn.execute(
            "INSERT INTO users (id, username, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![id, username, ts, ts],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    fn insert_request(
        conn: &Connection,
        id: &str,
        kind: &str,
        title: &str,
        requested_by: &str,
        ts: &str,
    ) -> Result<()> {
        conn.execute(
            "INSERT INTO media_requests (
                id, kind, title, external_id, requested_by, status,
                catalog_item_id, created_at, updated_at
             ) VALUES (?1, ?2, ?3, NULL, ?4, 'available', NULL, ?5, ?5)",
            params![id, kind, title, requested_by, ts],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    fn count_rows(conn: &Connection, table: &str, user_id: Option<&str>) -> Result<i64> {
        let count = match user_id {
            Some(uid) => conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE user_id = ?1"),
                    params![uid],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?,
            None => conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?,
        };
        Ok(count)
    }

    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        Database::run_migrations_up_to(&mut conn, 62).unwrap();
        assert!(migration_applied(&conn, 62).unwrap());
        assert!(!migration_applied(&conn, 63).unwrap());

        insert_user(&conn, "usr-1", "alice", now).unwrap();
        insert_user(&conn, "usr-2", "bob", now).unwrap();
        insert_request(&conn, "req-1", "movie", "Movie One", "alice", now).unwrap();
        insert_request(&conn, "req-2", "tv", "Show Two", "alice", now).unwrap();
    }

    let db = Database::open(&db_path).unwrap();
    db.with_conn(|conn| {
        assert!(migration_applied(conn, 63)?);

        // Exact schema columns with no extra columns.
        assert_eq!(
            existing_table_columns(conn, "requester_suggestion_prefs")?,
            std::collections::HashSet::from(["user_id".to_string()])
        );
        assert_eq!(
            existing_table_columns(conn, "requester_watched_requests")?,
            std::collections::HashSet::from(["user_id".to_string(), "request_id".to_string()])
        );
        assert_eq!(
            existing_table_columns(conn, "requester_dismissed_titles")?,
            std::collections::HashSet::from([
                "user_id".to_string(),
                "kind".to_string(),
                "provider_id".to_string(),
            ])
        );

        let idx_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index'
                   AND name = 'idx_requester_watched_requests_request_id'
                   AND tbl_name = 'requester_watched_requests'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(idx_exists, 1);

        // Consent starts off and no private rows exist.
        assert_eq!(count_rows(conn, "requester_suggestion_prefs", None)?, 0);
        assert_eq!(count_rows(conn, "requester_watched_requests", None)?, 0);
        assert_eq!(count_rows(conn, "requester_dismissed_titles", None)?, 0);

        // Child rows cannot exist without consent row in requester_suggestion_prefs.
        assert!(conn
            .execute(
                "INSERT INTO requester_watched_requests (user_id, request_id) VALUES ('usr-1', 'req-1')",
                [],
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO requester_dismissed_titles (user_id, kind, provider_id) VALUES ('usr-1', 'movie', 101)",
                [],
            )
            .is_err());

        // NOT NULL and CHECK constraints enforced.
        assert!(conn
            .execute(
                "INSERT INTO requester_suggestion_prefs (user_id) VALUES (NULL)",
                [],
            )
            .is_err());

        conn.execute(
            "INSERT INTO requester_suggestion_prefs (user_id) VALUES ('usr-1'), ('usr-2')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        assert!(conn
            .execute(
                "INSERT INTO requester_watched_requests (user_id, request_id) VALUES ('usr-1', NULL)",
                [],
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO requester_dismissed_titles (user_id, kind, provider_id) VALUES ('usr-1', 'music', 101)",
                [],
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO requester_dismissed_titles (user_id, kind, provider_id) VALUES ('usr-1', 'movie', 0)",
                [],
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO requester_dismissed_titles (user_id, kind, provider_id) VALUES ('usr-1', 'tv', -5)",
                [],
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO requester_dismissed_titles (user_id, kind, provider_id) VALUES ('usr-1', 'movie', 'abc')",
                [],
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO requester_dismissed_titles (user_id, kind, provider_id) VALUES ('usr-1', 'movie', 1.5)",
                [],
            )
            .is_err());

        // Valid opt-in watched requests and dismissed titles.
        conn.execute(
            "INSERT INTO requester_watched_requests (user_id, request_id)
             VALUES ('usr-1', 'req-1'), ('usr-1', 'req-2'), ('usr-2', 'req-1')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO requester_dismissed_titles (user_id, kind, provider_id)
             VALUES ('usr-1', 'movie', 101), ('usr-1', 'tv', 202), ('usr-2', 'movie', 101)",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        // Deleting a media_request cascades only matching requester_watched_requests rows.
        conn.execute("DELETE FROM media_requests WHERE id = 'req-1'", [])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(count_rows(conn, "requester_watched_requests", Some("usr-1"))?, 1);
        assert_eq!(count_rows(conn, "requester_watched_requests", Some("usr-2"))?, 0);
        assert_eq!(count_rows(conn, "requester_suggestion_prefs", None)?, 2);
        assert_eq!(count_rows(conn, "requester_dismissed_titles", None)?, 3);

        // Opting out (deleting consent row) cascades all private suggestion state for that user.
        conn.execute(
            "DELETE FROM requester_suggestion_prefs WHERE user_id = 'usr-1'",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(count_rows(conn, "requester_suggestion_prefs", Some("usr-1"))?, 0);
        assert_eq!(count_rows(conn, "requester_watched_requests", Some("usr-1"))?, 0);
        assert_eq!(count_rows(conn, "requester_dismissed_titles", Some("usr-1"))?, 0);
        assert_eq!(count_rows(conn, "requester_suggestion_prefs", Some("usr-2"))?, 1);
        assert_eq!(count_rows(conn, "requester_dismissed_titles", Some("usr-2"))?, 1);

        // Deleting user cascades consent and remaining suggestion state.
        conn.execute("DELETE FROM users WHERE id = 'usr-2'", [])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(count_rows(conn, "requester_suggestion_prefs", None)?, 0);
        assert_eq!(count_rows(conn, "requester_watched_requests", None)?, 0);
        assert_eq!(count_rows(conn, "requester_dismissed_titles", None)?, 0);

        Ok(())
    })
    .await
    .unwrap();

    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    reopened
        .with_conn(|conn| {
            assert!(migration_applied(conn, 63)?);
            let ic: String = conn
                .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(ic, "ok");

            let mut fk_stmt = conn
                .prepare("PRAGMA foreign_key_check;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let fk_violations: Vec<String> = fk_stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert!(fk_violations.is_empty(), "FK violations: {fk_violations:?}");
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn migration_0063_to_0064_local_playback_stops_no_backfill_cascade_and_reopen() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("local_playback_stops.db");
    let now = "2026-12-13T05:00:00Z";

    fn insert_catalog_item(conn: &Connection, id: &str, ts: &str) -> Result<()> {
        conn.execute(
            "INSERT INTO catalog_items (
                id, kind, title, year, external_id, monitored, quality_profile,
                root_path, status, metadata_json, created_at, updated_at
             ) VALUES (?1, 'movie', 'Test Movie', 2026, NULL, 1, 'default', '/movies/test', 'available', '{}', ?2, ?2)",
            params![id, ts],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    fn insert_watch_event(
        conn: &Connection,
        id: &str,
        catalog_item_id: &str,
        profile_name: &str,
        ts: &str,
    ) -> Result<()> {
        conn.execute(
            "INSERT INTO watch_events (
                id, catalog_item_id, media_file_id, profile_name,
                position_secs, duration_secs, completed, watched_at
             ) VALUES (?1, ?2, 'mf-1', ?3, 120.0, 120.0, 1, ?4)",
            params![id, catalog_item_id, profile_name, ts],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        Database::run_migrations_up_to(&mut conn, 63).unwrap();
        assert!(migration_applied(&conn, 63).unwrap());
        assert!(!migration_applied(&conn, 64).unwrap());

        insert_catalog_item(&conn, "cat-1", now).unwrap();
        insert_watch_event(&conn, "we-hist-1", "cat-1", "alice", now).unwrap();
        insert_watch_event(&conn, "we-hist-2", "cat-1", "default", now).unwrap();
    }

    let db = Database::open(&db_path).unwrap();
    db.with_conn(|conn| {
        assert!(migration_applied(conn, 64)?);

        // Exact schema columns: only event_id on local_playback_stops and no new columns on watch_events.
        assert_eq!(
            existing_table_columns(conn, "local_playback_stops")?,
            std::collections::HashSet::from(["event_id".to_string()])
        );
        assert_eq!(
            existing_table_columns(conn, "watch_events")?,
            std::collections::HashSet::from([
                "id".to_string(),
                "catalog_item_id".to_string(),
                "media_file_id".to_string(),
                "profile_name".to_string(),
                "position_secs".to_string(),
                "duration_secs".to_string(),
                "completed".to_string(),
                "watched_at".to_string(),
            ])
        );

        // Historical watch_events are retained and NOT backfilled/elevated into local_playback_stops.
        let we_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM watch_events", [], |r| r.get(0))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let stops_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM local_playback_stops", [], |r| {
                r.get(0)
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(we_count, 2);
        assert_eq!(stops_count, 0);

        // NOT NULL and foreign key constraints enforced.
        assert!(conn
            .execute(
                "INSERT INTO local_playback_stops (event_id) VALUES (NULL)",
                []
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO local_playback_stops (event_id) VALUES ('we-missing')",
                [],
            )
            .is_err());

        // Explicitly tagging a local stop records only that event_id.
        insert_watch_event(conn, "we-local-1", "cat-1", "alice", now)?;
        conn.execute(
            "INSERT INTO local_playback_stops (event_id) VALUES ('we-local-1')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        let tagged: Vec<String> = conn
            .prepare("SELECT event_id FROM local_playback_stops ORDER BY event_id ASC")
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .query_map([], |r| r.get(0))
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(tagged, vec!["we-local-1".to_string()]);

        // Deleting watch_events row cascades to local_playback_stops while retaining historical rows.
        conn.execute("DELETE FROM watch_events WHERE id = 'we-local-1'", [])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let stops_after_we_del: i64 = conn
            .query_row("SELECT COUNT(*) FROM local_playback_stops", [], |r| {
                r.get(0)
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let we_after_del: i64 = conn
            .query_row("SELECT COUNT(*) FROM watch_events", [], |r| r.get(0))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(stops_after_we_del, 0);
        assert_eq!(we_after_del, 2);

        // Deleting catalog_item cascades through watch_events to local_playback_stops.
        insert_watch_event(conn, "we-local-2", "cat-1", "alice", now)?;
        conn.execute(
            "INSERT INTO local_playback_stops (event_id) VALUES ('we-local-2')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute("DELETE FROM catalog_items WHERE id = 'cat-1'", [])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let stops_after_cat_del: i64 = conn
            .query_row("SELECT COUNT(*) FROM local_playback_stops", [], |r| {
                r.get(0)
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let we_after_cat_del: i64 = conn
            .query_row("SELECT COUNT(*) FROM watch_events", [], |r| r.get(0))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(stops_after_cat_del, 0);
        assert_eq!(we_after_cat_del, 0);

        // Seed a surviving tagged local stop to verify persistence across reopen.
        insert_catalog_item(conn, "cat-2", now)?;
        insert_watch_event(conn, "we-survive", "cat-2", "alice", now)?;
        conn.execute(
            "INSERT INTO local_playback_stops (event_id) VALUES ('we-survive')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        Ok(())
    })
    .await
    .unwrap();

    // Idempotent reopen preserves migration state, rows, integrity, and FK validity.
    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    reopened.run_migrations().await.unwrap();
    reopened
        .with_conn(|conn| {
            assert!(migration_applied(conn, 64)?);
            let surviving: Vec<String> = conn
                .prepare("SELECT event_id FROM local_playback_stops ORDER BY event_id ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .query_map([], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(surviving, vec!["we-survive".to_string()]);

            let ic: String = conn
                .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(ic, "ok");

            let mut fk_stmt = conn
                .prepare("PRAGMA foreign_key_check;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let fk_violations: Vec<String> = fk_stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert!(fk_violations.is_empty(), "FK violations: {fk_violations:?}");
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn migration_0064_to_0065_seerr_user_ids_and_lidarr_history() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("seerr_user_ids.db");

    fn insert_user(
        conn: &Connection,
        id: &str,
        username: &str,
        enabled: i64,
        ts: &str,
    ) -> Result<()> {
        conn.execute(
            "INSERT INTO users (id, username, enabled, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![id, username, enabled, ts],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    fn insert_request(
        conn: &Connection,
        id: &str,
        kind: &str,
        title: &str,
        ts: &str,
    ) -> Result<()> {
        conn.execute(
            "INSERT INTO media_requests (
                id, kind, title, external_id, requested_by, status,
                catalog_item_id, created_at, updated_at
             ) VALUES (?1, ?2, ?3, NULL, 'alice', 'pending', NULL, ?4, ?4)",
            params![id, kind, title, ts],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    }

    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        Database::run_migrations_up_to(&mut conn, 64).unwrap();
        assert!(migration_applied(&conn, 64).unwrap());
        assert!(!migration_applied(&conn, 65).unwrap());

        // Pre-0065 rejects ('seerr', 'user') and ('lidarr', 'history').
        assert!(conn
            .execute(
                "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (1, 'seerr', 'user', 'pre-user')",
                [],
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (1, 'lidarr', 'history', 'pre-history')",
                [],
            )
            .is_err());

        // Sibling compat_id_map entries must survive 0065 intact.
        for (cid, domain, kind, iid) in [
            (101i64, "sonarr", "item", "show-1"),
            (101, "radarr", "item", "movie-1"),
            (1, "lidarr", "artist", "artist-1"),
        ] {
            conn.execute(
                "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                 VALUES (?1, ?2, ?3, ?4)",
                params![cid, domain, kind, iid],
            )
            .unwrap();
        }

        // Preexisting Seerr requests populated before 0065.
        insert_request(
            &conn,
            "req-movie-1",
            "movie",
            "Movie 1",
            "2026-12-01T00:00:01Z",
        )
        .unwrap();
        insert_request(&conn, "req-tv-1", "tv", "TV 1", "2026-12-01T00:00:02Z").unwrap();

        // Seed users out of order with tie-breaker and one blank key.
        insert_user(&conn, "usr-b", "bob", 1, "2026-12-01T00:00:02Z").unwrap();
        insert_user(&conn, "usr-a", "alice", 1, "2026-12-01T00:00:01Z").unwrap();
        insert_user(&conn, "usr-c", "carol", 0, "2026-12-01T00:00:01Z").unwrap();
        insert_user(&conn, "   ", "blank", 1, "2026-12-01T00:00:00Z").unwrap();
    }

    let db = Database::open(&db_path).unwrap();
    db.with_conn(|conn| {
        assert!(migration_applied(conn, 65)?);

        // Preexisting numeric request mappings and sibling domain mappings remain intact.
        let req_rows: Vec<(String, i64)> = conn
            .prepare(
                "SELECT internal_id, compat_id
                 FROM compat_id_map
                 WHERE domain = 'seerr' AND entity_kind = 'request'
                 ORDER BY compat_id ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(
            req_rows,
            vec![("req-movie-1".to_string(), 1), ("req-tv-1".to_string(), 2)]
        );

        for (domain, kind, iid, expected) in [
            ("sonarr", "item", "show-1", 101i64),
            ("radarr", "item", "movie-1", 101),
            ("lidarr", "artist", "artist-1", 1),
        ] {
            let cid: i64 = conn
                .query_row(
                    "SELECT compat_id FROM compat_id_map
                     WHERE domain = ?1 AND entity_kind = ?2 AND internal_id = ?3",
                    params![domain, kind, iid],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(cid, expected);
        }

        // Deterministic user backfill order (created_at ASC, id ASC) excluding blank keys.
        let backfilled_users: Vec<(String, i64)> = conn
            .prepare(
                "SELECT internal_id, compat_id
                 FROM compat_id_map
                 WHERE domain = 'seerr' AND entity_kind = 'user'
                 ORDER BY compat_id ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(
            backfilled_users,
            vec![
                ("usr-a".to_string(), 1),
                ("usr-c".to_string(), 2),
                ("usr-b".to_string(), 3),
            ]
        );

        // Cross-table media_requests trigger still assigns new request IDs cleanly after table swap.
        insert_request(conn, "req-movie-after", "movie", "Movie After", "2026-12-13T00:01:00Z")?;
        let req_after_cid: i64 = conn
            .query_row(
                "SELECT compat_id FROM compat_id_map
                 WHERE domain = 'seerr' AND entity_kind = 'request' AND internal_id = 'req-movie-after'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(req_after_cid, 3);

        // New user insert allocates MAX(compat_id) + 1 independently from requests.
        insert_user(conn, "usr-d", "dave", 1, "2026-12-13T00:02:00Z")?;
        let usr_d_cid: i64 = conn
            .query_row(
                "SELECT compat_id FROM compat_id_map
                 WHERE domain = 'seerr' AND entity_kind = 'user' AND internal_id = 'usr-d'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(usr_d_cid, 4);

        // Deleting a user retains its retired alias; subsequent inserts never recycle it.
        conn.execute("DELETE FROM users WHERE id = 'usr-d'", [])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let retired_cid: i64 = conn
            .query_row(
                "SELECT compat_id FROM compat_id_map
                 WHERE domain = 'seerr' AND entity_kind = 'user' AND internal_id = 'usr-d'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(retired_cid, 4);

        insert_user(conn, "usr-e", "eve", 1, "2026-12-13T00:03:00Z")?;
        let usr_e_cid: i64 = conn
            .query_row(
                "SELECT compat_id FROM compat_id_map
                 WHERE domain = 'seerr' AND entity_kind = 'user' AND internal_id = 'usr-e'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(usr_e_cid, 5);

        // Reinserting the same user id succeeds and preserves its original alias.
        insert_user(conn, "usr-d", "dave", 1, "2026-12-13T00:04:00Z")?;
        let reinserted_cid: i64 = conn
            .query_row(
                "SELECT compat_id FROM compat_id_map
                 WHERE domain = 'seerr' AND entity_kind = 'user' AND internal_id = 'usr-d'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(reinserted_cid, 4);

        // Immutability: updating seerr user or request mappings is rejected.
        for stmt in [
            "UPDATE compat_id_map SET compat_id = 999 WHERE domain = 'seerr' AND entity_kind = 'user' AND internal_id = 'usr-a'",
            "UPDATE compat_id_map SET internal_id = 'usr-other' WHERE domain = 'seerr' AND entity_kind = 'user' AND internal_id = 'usr-a'",
            "UPDATE compat_id_map SET domain = 'sonarr' WHERE domain = 'seerr' AND entity_kind = 'user' AND internal_id = 'usr-a'",
            "UPDATE compat_id_map SET entity_kind = 'request' WHERE domain = 'seerr' AND entity_kind = 'user' AND internal_id = 'usr-a'",
            "UPDATE compat_id_map SET compat_id = 888 WHERE domain = 'seerr' AND entity_kind = 'request' AND internal_id = 'req-movie-1'",
        ] {
            assert!(
                conn.execute(stmt, []).is_err(),
                "expected immutable mapping rejection for: {stmt}"
            );
        }

        // Domain bounds for ('seerr', 'user') and ('lidarr', 'history').
        for (cid, domain, entity_kind, iid) in [
            (0i64, "seerr", "user", "bad-zero"),
            (-1i64, "seerr", "user", "bad-neg"),
            (9007199254740992i64, "seerr", "user", "bad-over-max"),
            (77i64, "seerr", "other", "bad-kind"),
            (78i64, "seerr", "user", "   "),
            (0i64, "lidarr", "history", "hist-zero"),
            (-1i64, "lidarr", "history", "hist-neg"),
            (2147483648i64, "lidarr", "history", "hist-over-max"),
            (1i64, "lidarr", "history", "   "),
        ] {
            assert!(
                conn.execute(
                    "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![cid, domain, entity_kind, iid],
                )
                .is_err(),
                "expected CHECK rejection for ({cid}, {domain}, {entity_kind}, {iid:?})"
            );
        }

        // Valid upper/lower bounds for ('seerr', 'user') and ('lidarr', 'history').
        conn.execute(
            "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
             VALUES (9007199254740991, 'seerr', 'user', 'usr-max-bound')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
             VALUES (1, 'lidarr', 'history', 'hist-min'), (2147483647, 'lidarr', 'history', 'hist-max')",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        Ok(())
    })
    .await
    .unwrap();

    // Reopen database and verify idempotent migration state, persistence, and integrity.
    drop(db);
    let reopened = Database::open(&db_path).unwrap();
    reopened.run_migrations().await.unwrap();
    reopened
        .with_conn(|conn| {
            assert!(migration_applied(conn, 65)?);

            let user_rows: Vec<(String, i64)> = conn
                .prepare(
                    "SELECT internal_id, compat_id
                     FROM compat_id_map
                     WHERE domain = 'seerr' AND entity_kind = 'user'
                     ORDER BY compat_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(
                user_rows,
                vec![
                    ("usr-a".to_string(), 1),
                    ("usr-c".to_string(), 2),
                    ("usr-b".to_string(), 3),
                    ("usr-d".to_string(), 4),
                    ("usr-e".to_string(), 5),
                    ("usr-max-bound".to_string(), 9007199254740991),
                ]
            );

            let hist_rows: Vec<(String, i64)> = conn
                .prepare(
                    "SELECT internal_id, compat_id
                     FROM compat_id_map
                     WHERE domain = 'lidarr' AND entity_kind = 'history'
                     ORDER BY compat_id ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(
                hist_rows,
                vec![
                    ("hist-min".to_string(), 1),
                    ("hist-max".to_string(), 2147483647),
                ]
            );

            let ic: String = conn
                .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(ic, "ok");

            let mut fk_stmt = conn
                .prepare("PRAGMA foreign_key_check;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let fk_violations: Vec<String> = fk_stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert!(fk_violations.is_empty(), "FK violations: {fk_violations:?}");
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn protected_inode_snapshot_skips_crossseed_receipts_without_hash_and_keeps_valid_rows() {
    let db = Database::open_in_memory().unwrap();
    db.set_kv(
        "bt.crossseed.v1.submitting-no-hash",
        &serde_json::json!({"stage": "submitting"}),
    )
    .await
    .unwrap();
    db.set_kv(
        "bt.crossseed.v1.submitting-null-hash",
        &serde_json::json!({"stage": "submitting", "hash": null, "root": null}),
    )
    .await
    .unwrap();
    db.set_kv(
        "bt.crossseed.v1.submitting-blank-hash",
        &serde_json::json!({"stage": "submitting", "hash": "   "}),
    )
    .await
    .unwrap();
    db.set_kv(
        "bt.crossseed.v1.valid-hash",
        &serde_json::json!({
            "stage": "rechecking",
            "hash": "valid-hash",
            "root": "/tmp/xseed/valid-hash",
        }),
    )
    .await
    .unwrap();

    let snapshot = db.load_protected_inode_snapshot().await.unwrap();
    let raw = db.load_protected_inode_raw().await.unwrap();
    let expected = vec![(
        String::new(),
        "valid-hash".to_string(),
        "/tmp/xseed/valid-hash".to_string(),
        None,
    )];
    assert_eq!(snapshot.crossseed_rows, expected);
    assert_eq!(raw.crossseed_rows, expected);

    // A receipt with a non-empty hash and missing root still fails closed.
    db.set_kv(
        "bt.crossseed.v1.broken",
        &serde_json::json!({"stage": "linking", "hash": "broken"}),
    )
    .await
    .unwrap();
    assert!(db.load_protected_inode_snapshot().await.is_err());
    assert!(db.load_protected_inode_raw().await.is_err());
}

#[tokio::test]
async fn quality_profile_numbers_stay_when_the_list_changes() {
    let db = Database::open_in_memory().unwrap();
    let row = |id: &str, name: &str, kind| QualityProfileRow {
        id: id.into(),
        name: name.into(),
        kind,
        source_app: None,
        profile_json: serde_json::json!({}),
        updated_at: Utc::now(),
        compat_id: 0,
    };
    let numbers = |kind| {
        let db = db.clone();
        async move {
            let rows = db.list_quality_profiles(Some(kind)).await.unwrap();
            rows.into_iter()
                .map(|r| (r.name, r.compat_id))
                .collect::<Vec<_>>()
        }
    };
    let named = |rows: &[(&str, u64)]| {
        rows.iter()
            .map(|(name, n)| (name.to_string(), *n))
            .collect::<Vec<_>>()
    };
    for (id, name) in [
        ("monarr:movie:hd", "HD"),
        ("radarr:7", "Old"),
        ("monarr:movie:uhd", "UHD"),
    ] {
        db.upsert_quality_profile(&row(id, name, MediaKind::Movie))
            .await
            .unwrap();
    }
    // The first numbers are the ones that clients already have.
    let first = named(&[("HD", 100), ("Old", 7), ("UHD", 102)]);
    assert_eq!(numbers(MediaKind::Movie).await, first);

    // A new profile at the top of the list, a renamed and a deleted one.
    db.upsert_quality_profile(&row("monarr:movie:4k", "4K", MediaKind::Movie))
        .await
        .unwrap();
    db.upsert_quality_profile(&row("monarr:movie:uhd", "Best", MediaKind::Movie))
        .await
        .unwrap();
    db.with_conn(|conn| {
        conn.execute("DELETE FROM quality_profiles WHERE name = 'HD'", [])
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    let after = named(&[("4K", 103), ("Best", 102), ("Old", 7)]);
    assert_eq!(numbers(MediaKind::Movie).await, after);

    db.upsert_quality_profile(&row("monarr:tv:hd", "HD", MediaKind::Tv))
        .await
        .unwrap();
    assert_eq!(numbers(MediaKind::Tv).await, named(&[("HD", 100)]));
    let all = db.list_quality_profiles(None).await.unwrap();
    assert!(all.iter().all(|r| r.compat_id > 0), "{all:?}");
}
