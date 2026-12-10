#![cfg(all(feature = "tv", feature = "movies"))]

use async_trait::async_trait;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{Duration, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{
    ArrAppKind, ArrSourceConfig, ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig,
};
use monarr_core::secret::SecretString;
use monarr_core::types::{ImportMode, TransferBackendKind};
use monarr_core::{
    AddTransferRequest, CatalogNode, CatalogNodeKind, DeletePolicy, EventBus, MediaKind,
    NodeStatus, ReleaseCandidate, Result, TransferAction, TransferBackend, TransferInfo,
    TransferSource, TransferState,
};
use monarr_db::Database;
use monarr_indexers::IndexerHub;
use monarr_media::sonarr_radarr::InteractiveSearchRequest;
use monarr_media::{AddCatalogRequest, DiscoverLibraryRequest, MediaManager};
use monarr_scoring::{evaluate_release, QualityProfile};
use monarr_storage::StorageEngine;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::Mutex;

struct MockTransferBackend {
    save_root: PathBuf,
    transfers: Mutex<Vec<TransferInfo>>,
}

#[async_trait]
impl TransferBackend for MockTransferBackend {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Qbittorrent
    }

    fn name(&self) -> &str {
        "mock-bt"
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        let (info_hash, name) = match req.source {
            TransferSource::Magnet(ref u) => {
                let h = u
                    .split("btih:")
                    .nth(1)
                    .map(|s| s.split('&').next().unwrap_or(s).to_string())
                    .unwrap_or_else(|| "aabbccddeeff".into());
                (h, "magnet-release".to_string())
            }
            _ => ("aabbccddeeff".into(), "release".into()),
        };
        let info = TransferInfo {
            id: format!("tr-{info_hash}"),
            info_hash,
            name,
            backend: TransferBackendKind::Qbittorrent,
            state: TransferState::Seeding,
            progress: 1.0,
            download_rate_bps: 0,
            upload_rate_bps: 1024,
            downloaded_bytes: 2_000,
            uploaded_bytes: 2_000,
            total_bytes: 2_000,
            ratio: 1.0,
            seed_time_secs: 3600,
            tracker_status: Some("working".into()),
            save_path: self.save_root.clone(),
            category: req.category,
            tags: req.tags,
            tracker_domain: req.tracker_hint.or_else(|| Some("tracker.test".into())),
            is_private: true,
            added_at: Utc::now(),
            completed_at: Some(Utc::now()),
            files: Vec::new(),
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
            ..TransferInfo::default()
        };
        self.transfers.lock().await.push(info.clone());
        Ok(info)
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(self.transfers.lock().await.clone())
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        Ok(self
            .transfers
            .lock()
            .await
            .iter()
            .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
            .cloned())
    }

    async fn control_transfer(
        &self,
        _info_hash: &str,
        _action: TransferAction,
        _delete_policy: DeletePolicy,
    ) -> Result<()> {
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn deep_sonarr_and_radarr_v3_sync_persists_full_graph_and_calendar() {
    let dir = tempdir().unwrap();
    let tv_root = dir.path().join("media/tv");
    let movie_root = dir.path().join("media/movies");
    let ep_file_path = tv_root.join(
        "Severance (2022)/Season 01/Severance - S01E01 - Good News About Hell WEBDL-1080p.mkv",
    );
    let movie_file_path =
        movie_root.join("Dune Part Two (2024)/Dune Part Two (2024) Bluray-2160p.mkv");
    std::fs::create_dir_all(ep_file_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(movie_file_path.parent().unwrap()).unwrap();
    std::fs::write(&ep_file_path, b"ep1").unwrap();
    std::fs::write(&movie_file_path, b"dune2").unwrap();

    let now = Utc::now();
    let ep1_air = (now - Duration::days(30)).to_rfc3339();
    let ep2_air = (now + Duration::days(3)).to_rfc3339();
    let ep3_air = (now - Duration::days(5)).to_rfc3339();
    let cinema_dt = (now + Duration::days(5)).to_rfc3339();
    let digital_dt = (now + Duration::days(12)).to_rfc3339();
    let physical_dt = (now + Duration::days(20)).to_rfc3339();

    let sonarr_app = Router::new()
        .route(
            "/api/v3/series",
            get({
                let tv_root = tv_root.clone();
                move || {
                    let s_path = tv_root.join("Severance (2022)");
                    async move {
                        Json(json!([{
                            "id": 10,
                            "title": "Severance",
                            "year": 2022,
                            "tvdbId": 371980,
                            "imdbId": "tt11280740",
                            "tmdbId": 95396,
                            "monitored": true,
                            "status": "continuing",
                            "seriesType": "standard",
                            "qualityProfileId": 1,
                            "path": s_path,
                            "network": "Apple TV+",
                            "runtime": 50,
                            "certification": "TV-MA",
                            "seasonFolder": true,
                            "useSceneNumbering": false,
                            "tags": [1],
                            "seasons": [
                                { "seasonNumber": 1, "monitored": true }
                            ]
                        }]))
                    }
                }
            }),
        )
        .route(
            "/api/v3/episode",
            get(move || {
                let ep1_air = ep1_air.clone();
                let ep2_air = ep2_air.clone();
                let ep3_air = ep3_air.clone();
                async move {
                    Json(json!([
                        {
                            "id": 101,
                            "seriesId": 10,
                            "tvdbId": 88001,
                            "episodeFileId": 501,
                            "seasonNumber": 1,
                            "episodeNumber": 1,
                            "title": "Good News About Hell",
                            "airDateUtc": ep1_air,
                            "monitored": true,
                            "hasFile": true
                        },
                        {
                            "id": 102,
                            "seriesId": 10,
                            "tvdbId": 88002,
                            "episodeFileId": 0,
                            "seasonNumber": 1,
                            "episodeNumber": 2,
                            "title": "Half Loop",
                            "airDateUtc": ep2_air,
                            "monitored": true,
                            "hasFile": false
                        },
                        {
                            "id": 103,
                            "seriesId": 10,
                            "tvdbId": 88003,
                            "episodeFileId": 0,
                            "seasonNumber": 1,
                            "episodeNumber": 3,
                            "title": "In Perpetuity",
                            "airDateUtc": ep3_air,
                            "monitored": true,
                            "hasFile": false
                        }
                    ]))
                }
            }),
        )
        .route(
            "/api/v3/episodefile",
            get({
                let ep_file_path = ep_file_path.clone();
                move || {
                    let p = ep_file_path.clone();
                    async move {
                        Json(json!([{
                            "id": 501,
                            "seriesId": 10,
                            "seasonNumber": 1,
                            "relativePath": "Season 01/Severance - S01E01.mkv",
                            "path": p,
                            "size": 1_500_000_000u64,
                            "dateAdded": Utc::now().to_rfc3339(),
                            "sceneName": "Severance.S01E01.1080p.ATVP.WEB-DL.DDP5.1.Atmos.H.264-NTb",
                            "releaseGroup": "NTb",
                            "quality": {
                                "quality": { "id": 3, "name": "WEBDL-1080p" },
                                "revision": { "version": 1, "real": 0, "isRepack": false }
                            },
                            "languages": [{ "id": 1, "name": "English" }]
                        }]))
                    }
                }
            }),
        )
        .route(
            "/api/v3/qualityprofile",
            get(|| async {
                Json(json!([{
                    "id": 1,
                    "name": "WEB-2160p",
                    "upgradeAllowed": true,
                    "cutoff": 19,
                    "minFormatScore": 0,
                    "cutoffFormatScore": 1000,
                    "items": [
                        { "allowed": true, "quality": { "id": 3, "name": "WEBDL-1080p" }, "items": [] },
                        { "allowed": true, "quality": { "id": 19, "name": "WEBDL-2160p" }, "items": [] }
                    ],
                    "formatItems": [
                        { "format": 1, "name": "DV", "score": 500 }
                    ]
                }]))
            }),
        )
        .route(
            "/api/v3/customformat",
            get(|| async {
                Json(json!([{
                    "id": 1,
                    "name": "DV",
                    "includeCustomFormatWhenRenaming": true,
                    "specifications": [{
                        "name": "DV",
                        "implementation": "ReleaseTitleSpecification",
                        "negate": false,
                        "required": true,
                        "fields": [{ "name": "value", "value": "(?i)\\bDV\\b" }]
                    }]
                }]))
            }),
        )
        .route(
            "/api/v3/delayprofile",
            get(|| async {
                Json(json!([{
                    "id": 1,
                    "name": "Default",
                    "order": 1,
                    "enableUsenet": true,
                    "enableTorrent": true,
                    "preferredProtocol": "torrent",
                    "usenetDelay": 60,
                    "torrentDelay": 120,
                    "bypassIfHighestQuality": true,
                    "bypassIfAboveCustomFormatScore": false,
                    "minimumCustomFormatScore": 0,
                    "tags": []
                }]))
            }),
        )
        .route(
            "/api/v3/releaseprofile",
            get(|| async {
                Json(json!([{
                    "id": 1,
                    "name": "Prefer NTb",
                    "enabled": true,
                    "required": [],
                    "ignored": ["CAM"],
                    "indexerId": 0,
                    "tags": [1]
                }]))
            }),
        )
        .route(
            "/api/v3/config/naming",
            get(|| async {
                Json(json!({
                    "renameEpisodes": true,
                    "replaceIllegalCharacters": true,
                    "standardEpisodeFormat": "{Series Title} - S{season:00}E{episode:00} - {Episode Title} {Quality Full}"
                }))
            }),
        )
        .route("/api/v3/tag", get(|| async { Json(json!([{ "id": 1, "label": "appletv" }])) }))
        .route(
            "/api/v3/blocklist",
            get(|| async {
                Json(json!({
                    "records": [{
                        "id": 77,
                        "sourceTitle": "Severance.S01E02.1080p.BROKEN-BAD",
                        "date": Utc::now().to_rfc3339(),
                        "protocol": "torrent",
                        "indexer": "MockIndexer",
                        "message": "corrupt archive",
                        "seriesId": 10,
                        "episodeIds": [102],
                        "quality": { "quality": { "id": 3, "name": "WEBDL-1080p" }, "revision": { "version": 1, "real": 0, "isRepack": false } }
                    }]
                }))
            }),
        )
        .route("/api/v3/downloadclient", get(|| async { Json(json!([])) }));

    let radarr_app = Router::new()
        .route(
            "/api/v3/movie",
            get({
                let movie_root = movie_root.clone();
                let movie_file_path = movie_file_path.clone();
                let cinema_dt = cinema_dt.clone();
                let digital_dt = digital_dt.clone();
                let physical_dt = physical_dt.clone();
                move || {
                    let m_path = movie_root.join("Dune Part Two (2024)");
                    let mf_path = movie_file_path.clone();
                    let c_dt = cinema_dt.clone();
                    let d_dt = digital_dt.clone();
                    let p_dt = physical_dt.clone();
                    async move {
                        Json(json!([{
                            "id": 20,
                            "title": "Dune: Part Two",
                            "year": 2024,
                            "tmdbId": 693134,
                            "imdbId": "tt15239678",
                            "monitored": true,
                            "hasFile": true,
                            "isAvailable": false,
                            "minimumAvailability": "released",
                            "status": "inCinemas",
                            "inCinemas": c_dt,
                            "digitalRelease": d_dt,
                            "physicalRelease": p_dt,
                            "qualityProfileId": 1,
                            "path": m_path,
                            "runtime": 166,
                            "studio": "Legendary",
                            "tags": [2],
                            "collection": { "tmdbId": 726871, "title": "Dune Collection" },
                            "movieFile": {
                                "id": 901,
                                "relativePath": "Dune Part Two (2024) Bluray-2160p.mkv",
                                "path": mf_path,
                                "size": 25_000_000_000u64,
                                "dateAdded": Utc::now().to_rfc3339(),
                                "sceneName": "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV-FraMeSToR",
                                "releaseGroup": "FraMeSToR",
                                "edition": "IMAX",
                                "quality": { "quality": { "id": 31, "name": "Remux-2160p" }, "revision": { "version": 1, "real": 0, "isRepack": false } },
                                "languages": [{ "id": 1, "name": "English" }]
                            }
                        }]))
                    }
                }
            }),
        )
        .route(
            "/api/v3/collection",
            get({
                let movie_root = movie_root.clone();
                move || {
                    let root = movie_root.clone();
                    async move {
                        Json(json!([{
                            "id": 3,
                            "tmdbId": 726871,
                            "title": "Dune Collection",
                            "monitored": true,
                            "qualityProfileId": 1,
                            "rootFolderPath": root,
                            "overview": "Arrakis"
                        }]))
                    }
                }
            }),
        )
        .route(
            "/api/v3/qualityprofile",
            get(|| async {
                Json(json!([{
                    "id": 1,
                    "name": "UHD-Remux",
                    "upgradeAllowed": true,
                    "cutoff": 31,
                    "minFormatScore": 0,
                    "cutoffFormatScore": 500,
                    "items": [
                        { "allowed": true, "quality": { "id": 31, "name": "Remux-2160p" }, "items": [] }
                    ],
                    "formatItems": []
                }]))
            }),
        )
        .route("/api/v3/customformat", get(|| async { Json(json!([])) }))
        .route("/api/v3/delayprofile", get(|| async { Json(json!([])) }))
        .route(
            "/api/v3/config/naming",
            get(|| async {
                Json(json!({
                    "renameMovies": true,
                    "standardMovieFormat": "{Movie Title} ({Release Year}) {Quality Full}"
                }))
            }),
        )
        .route("/api/v3/tag", get(|| async { Json(json!([{ "id": 2, "label": "imax" }])) }))
        .route("/api/v3/blocklist", get(|| async { Json(json!({ "records": [] })) }))
        .route("/api/v3/downloadclient", get(|| async { Json(json!([])) }));

    let app = Router::new()
        .nest("/sonarr", sonarr_app)
        .nest("/radarr", radarr_app);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let base = format!("http://{addr}");
    let db = Database::open_in_memory().unwrap();
    let storage = StorageEngine::new(db.clone());
    let events = EventBus::default();
    let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let mgr = MediaManager::with_discovery(
        MediaConfig {
            movie_root,
            tv_root,
            ..Default::default()
        },
        ImportMode::Hardlink,
        vec![],
        vec![
            ArrSourceConfig {
                id: "sonarr-test".into(),
                name: "Sonarr".into(),
                kind: ArrAppKind::Sonarr,
                url: format!("{base}/sonarr"),
                api_key: SecretString::new("s-key"),
                enabled: true,
                sync_indexers: false,
                sync_library: true,
            },
            ArrSourceConfig {
                id: "radarr-test".into(),
                name: "Radarr".into(),
                kind: ArrAppKind::Radarr,
                url: format!("{base}/radarr"),
                api_key: SecretString::new("r-key"),
                enabled: true,
                sync_indexers: false,
                sync_library: true,
            },
        ],
        db.clone(),
        storage,
        indexers,
        router,
        events,
    );

    let report = mgr
        .discover_and_catalog(DiscoverLibraryRequest {
            roots: Some(vec![]),
            sync_arr: Some(true),
            dry_run: Some(false),
        })
        .await
        .unwrap();
    assert_eq!(report.arr_sources.len(), 2);

    // Check v3 SQLite tables populated cleanly
    assert!(!db
        .list_quality_profiles(Some(MediaKind::Tv))
        .await
        .unwrap()
        .is_empty());
    assert!(!db
        .list_quality_profiles(Some(MediaKind::Movie))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        db.list_custom_formats(Some(MediaKind::Tv))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        db.list_delay_profiles(Some(MediaKind::Tv))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        db.list_release_profiles(Some(MediaKind::Tv))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(db.get_naming_config(MediaKind::Tv).await.unwrap().is_some());
    assert!(db
        .get_naming_config(MediaKind::Movie)
        .await
        .unwrap()
        .is_some());
    assert!(db.list_tags().await.unwrap().len() >= 2);
    assert_eq!(db.list_movie_collections().await.unwrap().len(), 1);
    assert_eq!(db.list_blocklist_entries(None).await.unwrap().len(), 1);

    let tv_items = db.list_catalog_items(Some(MediaKind::Tv)).await.unwrap();
    let mv_items = db.list_catalog_items(Some(MediaKind::Movie)).await.unwrap();
    assert_eq!(tv_items.len(), 1);
    assert_eq!(mv_items.len(), 1);
    let series_id = &tv_items[0].id;
    let movie_id = &mv_items[0].id;

    // MediaFileDetails + External IDs
    assert_eq!(
        db.list_media_file_details_for_item(series_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        db.list_media_file_details_for_item(movie_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(db.list_external_ids(series_id).await.unwrap().len() >= 2);

    // Series detail + Wanted Missing & Cutoff
    let sd = mgr.series_detail(series_id).await.unwrap();
    assert_eq!(sd["seasons"].as_array().unwrap().len(), 1);
    assert_eq!(sd["stats"]["episode_file_count"], 1);
    assert_eq!(sd["stats"]["episode_count"], 3);

    let wanted_missing = mgr.list_wanted_missing(Some(MediaKind::Tv)).await.unwrap();
    assert_eq!(wanted_missing["count"], 1);
    let wanted_cutoff = mgr.list_wanted_cutoff(Some(MediaKind::Tv)).await.unwrap();
    assert_eq!(wanted_cutoff["count"], 1); // WEBDL-1080p below WEB-2160p cutoff!

    // Pilot monitoring unmonitors S01E02 & S01E03
    let mon = mgr
        .apply_series_monitoring(series_id, "pilot")
        .await
        .unwrap();
    assert_eq!(mon["nodes_updated"], 4);
    assert_eq!(mon["monitored_episodes"], 1);
    let wanted_after = mgr.list_wanted_missing(Some(MediaKind::Tv)).await.unwrap();
    assert_eq!(wanted_after["count"], 0);

    // Movie detail & availability
    let md = mgr.movie_detail(movie_id).await.unwrap();
    assert_eq!(md["available_now"], false);
    assert!(md["effective_release_date"].is_string());

    // Real calendar returns episode + movie cinema/digital/physical events sorted chronologically
    let cal = mgr
        .get_calendar_events(
            Some(now - Duration::days(1)),
            Some(now + Duration::days(30)),
            true,
        )
        .await
        .unwrap();
    let cal_items = cal["items"].as_array().unwrap();
    assert_eq!(cal_items.len(), 4);
    assert_eq!(cal_items[0]["event_type"], "episode_air");
    assert_eq!(cal_items[1]["event_type"], "in_cinemas");
    assert_eq!(cal_items[2]["event_type"], "digital_release");
    assert_eq!(cal_items[3]["event_type"], "physical_release");
}

#[tokio::test]
async fn season_pack_import_and_inode_hnr_safety_on_upgrade_and_rename() {
    let dir = tempdir().unwrap();
    let tv_root = dir.path().join("media/tv");
    let dl_root = dir.path().join("downloads");
    let seed_dir = dl_root.join("SeedPack");
    let upg_dir = dl_root.join("UpgradePack");
    let standalone_src_dir = dl_root.join("Standalone");
    std::fs::create_dir_all(&tv_root).unwrap();
    std::fs::create_dir_all(&seed_dir).unwrap();
    std::fs::create_dir_all(&upg_dir).unwrap();
    std::fs::create_dir_all(&standalone_src_dir).unwrap();

    let db = Database::open_in_memory().unwrap();
    let storage = StorageEngine::new(db.clone());
    let events = EventBus::default();
    let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
    let router = TransferRouter::new(ExternalClientsConfig::default());
    router
        .register_backend(Arc::new(MockTransferBackend {
            save_root: upg_dir.clone(),
            transfers: Mutex::new(Vec::new()),
        }))
        .await;

    let mgr = MediaManager::new(
        MediaConfig {
            tv_root: tv_root.clone(),
            movie_root: dir.path().join("media/movies"),
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        storage,
        indexers,
        router,
        events,
    );

    let series = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Andor".into(),
            year: Some(2022),
            external_id: Some("396311".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();

    let now = Utc::now();
    let ep1 = CatalogNode {
        id: format!("{}:s01e01", series.id),
        catalog_item_id: series.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(1),
        secondary_index: Some(1),
        title: "Kassa".into(),
        monitored: true,
        air_or_release_at: Some(now - Duration::days(10)),
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    };
    let ep2 = CatalogNode {
        id: format!("{}:s01e02", series.id),
        catalog_item_id: series.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(1),
        secondary_index: Some(2),
        title: "That Would Be Me".into(),
        monitored: true,
        air_or_release_at: Some(now - Duration::days(9)),
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_node(&ep1).await.unwrap();
    db.upsert_catalog_node(&ep2).await.unwrap();

    // Seed file hardlinked into library for S01E01 (nlink == 2) + HnR-protected transfer binding!
    let seed_ep1 = seed_dir.join("Andor.S01E01.720p.WEB-DL-GRP.mkv");
    std::fs::write(&seed_ep1, b"720p-payload").unwrap();
    let old_cand = ReleaseCandidate {
        id: "c-old".into(),
        indexer_id: "btn".into(),
        indexer_name: "BTN".into(),
        title: "Andor.S01E01.720p.WEB-DL-GRP".into(),
        download_url: "magnet:?xt=urn:btih:1111222233334444".into(),
        info_hash: Some("1111222233334444".into()),
        size_bytes: 1_000,
        seeders: Some(10),
        leechers: Some(0),
        is_freeleech: false,
        download_volume_factor: 1.0,
        upload_volume_factor: 1.0,
        published_at: None,
        categories: vec![5040],
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: Some(396311),
        protocol: "torrent".into(),
        extra: BTreeMap::new(),
    };
    let old_eval = evaluate_release(&old_cand.title, &QualityProfile::preset("uhd-remux"));
    mgr.grab_candidate_for_item(
        &series.id,
        vec![ep1.id.clone()],
        &old_cand,
        &old_eval,
        Some("tv".into()),
    )
    .await
    .unwrap();
    let old_imported = mgr
        .process_completed_transfer("1111222233334444", &seed_dir)
        .await
        .unwrap();
    assert_eq!(old_imported.len(), 1);
    let old_lib_path = old_imported[0].dest_path.clone();
    assert!(old_lib_path.exists());
    assert!(StorageEngine::inspect_file(&old_lib_path).unwrap().nlink >= 2);

    // Upgrade S01E01 + import S01E02 via season pack!
    let upg_ep1 = upg_dir.join("Andor.S01E01.2160p.DSNP.WEB-DL.DDP5.1.Atmos.DV-NTb.mkv");
    let upg_ep2 = upg_dir.join("Andor.S01E02.2160p.DSNP.WEB-DL.DDP5.1.Atmos.DV-NTb.mkv");
    std::fs::write(&upg_ep1, b"2160p-e01").unwrap();
    std::fs::write(&upg_ep2, b"2160p-e02").unwrap();

    let upg_cand = ReleaseCandidate {
        id: "c-upg".into(),
        indexer_id: "btn".into(),
        indexer_name: "BTN".into(),
        title: "Andor.S01.2160p.DSNP.WEB-DL.DDP5.1.Atmos.DV-NTb".into(),
        download_url: "magnet:?xt=urn:btih:5555666677778888".into(),
        info_hash: Some("5555666677778888".into()),
        size_bytes: 5_000,
        seeders: Some(25),
        leechers: Some(0),
        is_freeleech: false,
        download_volume_factor: 1.0,
        upload_volume_factor: 1.0,
        published_at: None,
        categories: vec![5045],
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: Some(396311),
        protocol: "torrent".into(),
        extra: BTreeMap::new(),
    };
    let upg_eval = evaluate_release(&upg_cand.title, &QualityProfile::preset("uhd-remux"));
    mgr.grab_candidate_for_item(
        &series.id,
        vec![ep1.id.clone(), ep2.id.clone()],
        &upg_cand,
        &upg_eval,
        Some("tv".into()),
    )
    .await
    .unwrap();
    let season_imported = mgr
        .process_completed_transfer("5555666677778888", &upg_dir)
        .await
        .unwrap();
    assert_eq!(season_imported.len(), 2);

    // Tier-0B Invariant: hardlinked & HnR-locked old file MUST STILL EXIST after upgrade!
    assert!(
        old_lib_path.exists(),
        "hardlinked/HnR-locked old file must NEVER be unlinked on upgrade"
    );

    // Both episode nodes must now be Available!
    let ep1_after = db.list_catalog_nodes(&series.id).await.unwrap();
    assert_eq!(
        ep1_after
            .iter()
            .filter(|n| n.status == NodeStatus::Available)
            .count(),
        2
    );

    // Separate item with standalone legacy-named file (nlink == 1, no HnR lock) -> verify dry_run + rename apply!
    let standalone_series = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Dark".into(),
            year: Some(2017),
            external_id: Some("334824".into()),
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    let dark_ep_id = format!("{}:s01e01", standalone_series.id);
    db.upsert_catalog_node(&CatalogNode {
        id: dark_ep_id.clone(),
        catalog_item_id: standalone_series.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(1),
        secondary_index: Some(1),
        title: "Secrets".into(),
        monitored: true,
        air_or_release_at: None,
        status: NodeStatus::Available,
        cutoff_met: true,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();
    let legacy_path = tv_root.join("Dark (2017)/Season 01/dark.s01e01.legacy.mkv");
    std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    std::fs::write(&legacy_path, b"standalone-ep1").unwrap();
    let legacy_id = StorageEngine::inspect_file(&legacy_path).unwrap();
    assert_eq!(legacy_id.nlink, 1);
    db.insert_media_file(&monarr_db::MediaFileEntry {
        id: "mf-dark-1".into(),
        catalog_item_id: standalone_series.id.clone(),
        path: legacy_path.clone(),
        size_bytes: legacy_id.size_bytes,
        dev: legacy_id.dev,
        ino: legacy_id.ino,
        quality_label: "WEBDL-1080p".into(),
        score: 100,
        source_info_hash: None,
        imported_at: now,
    })
    .await
    .unwrap();
    db.upsert_media_file_details(&monarr_db::MediaFileDetailsRow {
        media_file_id: "mf-dark-1".into(),
        node_ids: vec![dark_ep_id],
        quality_json: json!({ "quality": "webdl_1080p" }),
        custom_formats_json: json!([]),
        release_group: Some("GRP".into()),
        scene_name: Some("Dark.S01E01.1080p.WEB-DL-GRP".into()),
        edition: None,
        languages_json: json!(["English"]),
        original_file_path: None,
        updated_at: now,
    })
    .await
    .unwrap();

    // Preview on Andor blocks hardlinked/HnR files
    let andor_prev = mgr.preview_rename(&series.id).await.unwrap();
    assert!(andor_prev["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|x| x["safe_to_rename"] == false));
    let andor_apply = mgr.apply_rename(&series.id, false).await.unwrap();
    assert!(andor_apply["renamed"].as_array().unwrap().is_empty());

    // Dry-run on standalone leaves original untouched; apply renames cleanly
    let dry_res = mgr.apply_rename(&standalone_series.id, true).await.unwrap();
    let renamed_len = dry_res["renamed"].as_array().unwrap().len();
    assert_eq!(renamed_len, 1);
    assert!(legacy_path.exists());

    let real_res = mgr
        .apply_rename(&standalone_series.id, false)
        .await
        .unwrap();
    assert_eq!(real_res["renamed"].as_array().unwrap().len(), 1);
    let new_path = PathBuf::from(real_res["renamed"][0]["to"].as_str().unwrap());
    assert!(new_path.exists());
    assert!(!legacy_path.exists());
}

#[tokio::test]
async fn interactive_search_ranks_candidates_and_explains_rejections() {
    let dir = tempdir().unwrap();
    let torznab_app = Router::new().route(
        "/api",
        get(|| async {
            let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Severance.S02E01.2160p.ATVP.WEB-DL.DDP5.1.Atmos.DV.H.265-NTb</title>
      <link>https://idx.test/dl/1</link>
      <enclosure url="https://idx.test/dl/1" length="6442450944" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="35" />
      <torznab:attr name="infohash" value="aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111" />
    </item>
    <item>
      <title>Severance.S02E01.1080p.WEB-DL-BLOCKED</title>
      <link>https://idx.test/dl/2</link>
      <enclosure url="https://idx.test/dl/2" length="2147483648" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="50" />
      <torznab:attr name="infohash" value="bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222" />
    </item>
    <item>
      <title>Completely.Different.Show.S02E01.1080p.WEB-DL-GRP</title>
      <link>https://idx.test/dl/3</link>
      <enclosure url="https://idx.test/dl/3" length="2147483648" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="99" />
      <torznab:attr name="infohash" value="cccc3333cccc3333cccc3333cccc3333cccc3333" />
    </item>
  </channel>
</rss>"#;
            ([(axum::http::header::CONTENT_TYPE, "application/xml")], xml)
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, torznab_app).await;
    });

    let db = Database::open_in_memory().unwrap();
    db.insert_blocklist_entry(&monarr_db::BlocklistEntryRow {
        id: "bl-1".into(),
        catalog_item_id: None,
        node_ids: vec![],
        source_title: "Severance.S02E01.1080p.WEB-DL-BLOCKED".into(),
        info_hash: Some("bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222".into()),
        protocol: "torrent".into(),
        indexer: Some("MockTorznab".into()),
        quality_json: json!({}),
        languages_json: json!([]),
        message: Some("blocklisted in test".into()),
        created_at: Utc::now(),
    })
    .await
    .unwrap();

    let events = EventBus::default();
    let idx_cfg = IndexerConfig {
        id: "mock-torznab".into(),
        name: "MockTorznab".into(),
        kind: IndexerKind::Torznab,
        url: format!("http://{addr}/api"),
        api_key: Some(SecretString::new("key")),
        cookie: None,
        enabled: true,
        requests_per_minute: 60,
        burst: 10,
        priority: 10,
        categories: vec![5000],
        rss_interval_secs: None,
        max_queries_per_hour: None,
        interactive_reserve: None,
        hunt_enabled: true,
        proxy_url: None,
        ignore_env_proxy: None,
        egress_group: None,
        ..Default::default()
    };
    let indexers = IndexerHub::from_configs(&[idx_cfg], db.clone(), events.clone()).unwrap();
    let storage = StorageEngine::new(db.clone());
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let mgr = MediaManager::new(
        MediaConfig {
            tv_root: dir.path().join("media/tv"),
            movie_root: dir.path().join("media/movies"),
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        storage,
        indexers,
        router,
        events,
    );

    let series = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("371980".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    let ep_id = format!("{}:s02e01", series.id);
    let now = Utc::now();
    db.upsert_catalog_node(&CatalogNode {
        id: ep_id.clone(),
        catalog_item_id: series.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(2),
        secondary_index: Some(1),
        title: "Hello, Ms. Cobel".into(),
        monitored: true,
        air_or_release_at: Some(now - Duration::days(1)),
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();

    let report = mgr
        .interactive_search(
            &series.id,
            InteractiveSearchRequest {
                node_id: Some(ep_id),
                season: None,
                profile: None,
                user_invoked: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(report.total_results, 3);
    assert_eq!(report.approved_count, 1);
    assert_eq!(report.active_indexer_count, 1);
    assert_eq!(report.queried_indexers, vec!["mock-torznab".to_string()]);
    assert!(report.results[0].approved);
    assert!(report.results[0]
        .candidate
        .title
        .contains("Severance.S02E01.2160p"));
    assert!(!report.results[1].approved);
    assert!(!report.results[1].rejections.is_empty());
    assert!(!report.results[2].approved);
    assert!(!report.results[2].rejections.is_empty());
}

#[tokio::test]
async fn sonarr_wanted_cutoff_matches_quality_cutoff_not_cf_cutoff() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();
    let storage = StorageEngine::new(db.clone());
    let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
    let router = TransferRouter::new(ExternalClientsConfig::default());

    // Serve mock Sonarr v3 API with 720p-first profile (cutoff 1001 = WEB 720p ranked above
    // WEB 1080p, upgradeAllowed: true, cutoffFormatScore: 5000) and 2 episodes:
    // - S01E01: WEBDL-720p (at quality cutoff!) with CF score = 0
    // - S01E02: WEBDL-1080p (below quality cutoff!) with CF score = 6775 > 5000
    let app = Router::new()
        .route("/api/v3/tag", get(|| async { Json(json!([])) }))
        .route("/api/v3/customformat", get(|| async { Json(json!([])) }))
        .route("/api/v3/delayprofile", get(|| async { Json(json!([])) }))
        .route("/api/v3/releaseprofile", get(|| async { Json(json!([])) }))
        .route("/api/v3/importlist", get(|| async { Json(json!([])) }))
        .route("/api/v3/exclusions", get(|| async { Json(json!([])) }))
        .route("/api/v3/rootfolder", get(|| async { Json(json!([])) }))
        .route("/api/v3/downloadclient", get(|| async { Json(json!([])) }))
        .route(
            "/api/v3/blocklist",
            get(|| async { Json(json!({ "records": [] })) }),
        )
        .route("/api/v3/config/naming", get(|| async { Json(json!({})) }))
        .route(
            "/api/v3/qualityprofile",
            get(|| async {
                Json(json!([{
                    "id": 7,
                    "name": "HD-720p First TV",
                    "upgradeAllowed": true,
                    "cutoff": 1001,
                    "minFormatScore": 0,
                    "cutoffFormatScore": 5000,
                    "minUpgradeFormatScore": 2000,
                    "items": [
                        { "id": 1002, "name": "WEB 1080p", "allowed": true, "items": [
                            { "quality": { "id": 3, "name": "WEBDL-1080p" }, "allowed": true }
                        ]},
                        { "id": 1001, "name": "WEB 720p", "allowed": true, "items": [
                            { "quality": { "id": 5, "name": "WEBDL-720p" }, "allowed": true }
                        ]}
                    ],
                    "formatItems": []
                }]))
            }),
        )
        .route(
            "/api/v3/series",
            get(|| async {
                Json(json!([{
                    "id": 10,
                    "title": "720p First Test",
                    "year": 2024,
                    "tvdbId": 999001,
                    "monitored": true,
                    "qualityProfileId": 7,
                    "path": "/tmp/720p-first",
                    "seasons": [{ "seasonNumber": 1, "monitored": true }]
                }]))
            }),
        )
        .route(
            "/api/v3/episode",
            get(|| async {
                Json(json!([
                    {
                        "id": 101,
                        "seriesId": 10,
                        "seasonNumber": 1,
                        "episodeNumber": 1,
                        "title": "At Quality Cutoff With Low CF",
                        "monitored": true,
                        "hasFile": true,
                        "episodeFileId": 501,
                        "airDateUtc": "2024-02-01T00:00:00Z"
                    },
                    {
                        "id": 102,
                        "seriesId": 10,
                        "seasonNumber": 1,
                        "episodeNumber": 2,
                        "title": "Below Quality Cutoff With High CF",
                        "monitored": true,
                        "hasFile": true,
                        "episodeFileId": 502,
                        "airDateUtc": "2024-02-08T00:00:00Z"
                    }
                ]))
            }),
        )
        .route(
            "/api/v3/episodefile",
            get(|| async {
                Json(json!([
                    {
                        "id": 501,
                        "path": "/tmp/720p-first/S01E01.720p.WEB-DL.mkv",
                        "size": 500000,
                        "customFormatScore": 0,
                        "quality": { "quality": { "id": 5, "name": "WEBDL-720p" }, "revision": { "version": 1, "real": 0, "isRepack": false } }
                    },
                    {
                        "id": 502,
                        "path": "/tmp/720p-first/S01E02.1080p.WEB-DL.mkv",
                        "size": 900000,
                        "customFormatScore": 6775,
                        "quality": { "quality": { "id": 3, "name": "WEBDL-1080p" }, "revision": { "version": 1, "real": 0, "isRepack": false } }
                    }
                ]))
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let src = ArrSourceConfig {
        id: "sonarr".into(),
        name: "Sonarr".into(),
        kind: ArrAppKind::Sonarr,
        url: format!("http://{addr}"),
        api_key: SecretString::new("test-key"),
        enabled: true,
        sync_indexers: false,
        sync_library: true,
    };
    let mgr = MediaManager::with_discovery(
        MediaConfig {
            tv_root: dir.path().join("media/tv"),
            movie_root: dir.path().join("media/movies"),
            ..Default::default()
        },
        ImportMode::Hardlink,
        vec![],
        vec![src],
        db,
        storage,
        indexers,
        router,
        events,
    );

    mgr.discover_and_catalog(DiscoverLibraryRequest {
        roots: None,
        sync_arr: Some(true),
        dry_run: Some(false),
    })
    .await
    .unwrap();

    let cutoff = mgr.list_wanted_cutoff(Some(MediaKind::Tv)).await.unwrap();
    let items = cutoff["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["title"], "Below Quality Cutoff With High CF");
    assert_eq!(items[0]["current_quality"], "WEBDL-1080p");
    assert_eq!(items[0]["current_score"], 6775);
    assert!(items[0]["air_date"].is_string());
}

#[tokio::test]
async fn sonarr_wanted_missing_excludes_tba_null_air_date_and_sorts_desc() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();
    let storage = StorageEngine::new(db.clone());
    let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let mgr = MediaManager::new(
        MediaConfig {
            tv_root: dir.path().join("media/tv"),
            movie_root: dir.path().join("media/movies"),
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        storage,
        indexers,
        router,
        events,
    );

    let series = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Test Show".into(),
            year: Some(2020),
            external_id: Some("123456".into()),
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();

    let now = Utc::now();
    let eps = vec![
        CatalogNode {
            id: format!("{}:s08e01", series.id),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(8),
            secondary_index: Some(1),
            title: "Unscheduled TBA Episode".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: format!("{}:s01e01", series.id),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Older Aired Episode".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(30)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: format!("{}:s02e01", series.id),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "Newer Aired Episode".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(2)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: format!("{}:s09e01", series.id),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(9),
            secondary_index: Some(1),
            title: "Future Unaired Episode".into(),
            monitored: true,
            air_or_release_at: Some(now + Duration::days(14)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        },
    ];
    db.upsert_catalog_nodes_batch(&eps).await.unwrap();

    let missing = mgr.list_wanted_missing(Some(MediaKind::Tv)).await.unwrap();
    let items = missing["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["title"], "Newer Aired Episode");
    assert_eq!(items[1]["title"], "Older Aired Episode");
}

#[tokio::test]
async fn wanted_unreleased_separates_in_cinemas_upcoming_and_tba_sorted_soonest_first() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();
    let storage = StorageEngine::new(db.clone());
    let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let mgr = MediaManager::new(
        MediaConfig {
            tv_root: dir.path().join("media/tv"),
            movie_root: dir.path().join("media/movies"),
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        storage,
        indexers,
        router,
        events,
    );

    let now = Utc::now();
    // 1. Released & missing movie (digital release in the past -> actionable Missing).
    let mut mv_rel = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Released Film".into(),
            year: Some(2025),
            external_id: Some("tt1000001".into()),
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    mv_rel.metadata_json = json!({
        "status": "released",
        "minimum_availability": "released",
        "in_cinemas": (now - Duration::days(120)).to_rfc3339(),
        "digital_release": (now - Duration::days(30)).to_rfc3339(),
    });
    db.upsert_catalog_item(&mv_rel).await.unwrap();

    // 2. In-cinemas movie awaiting digital release.
    let mut mv_cin = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Theater Waiting Film".into(),
            year: Some(2026),
            external_id: Some("tt1000002".into()),
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    mv_cin.metadata_json = json!({
        "status": "inCinemas",
        "minimum_availability": "released",
        "in_cinemas": (now - Duration::days(7)).to_rfc3339(),
        "digital_release": (now + Duration::days(21)).to_rfc3339(),
    });
    db.upsert_catalog_item(&mv_cin).await.unwrap();

    // 3. Announced future movie.
    let mut mv_ann = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Future Blockbuster".into(),
            year: Some(2027),
            external_id: Some("tt1000003".into()),
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    mv_ann.metadata_json = json!({
        "status": "announced",
        "minimum_availability": "released",
        "in_cinemas": (now + Duration::days(90)).to_rfc3339(),
    });
    db.upsert_catalog_item(&mv_ann).await.unwrap();

    // Legacy empty filesystem folder (must NOT be misclassified as TBA unreleased!).
    let mut fs_dir = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Kung Fu Panda".into(),
            year: Some(2008),
            external_id: None,
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    fs_dir.metadata_json = json!({
        "source_app": "filesystem",
        "file_count": 0,
        "size_bytes": 0,
    });
    db.upsert_catalog_item(&fs_dir).await.unwrap();

    // 4. TV series with 1 aired missing, 2 upcoming future episodes, and 1 TBA episode.
    let series = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Show With Upcoming".into(),
            year: Some(2025),
            external_id: Some("555555".into()),
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    db.upsert_catalog_nodes_batch(&[
        CatalogNode {
            id: format!("{}:s01e01", series.id),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Already Aired".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(5)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: format!("{}:s01e02", series.id),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "Soonest Future Ep".into(),
            monitored: true,
            air_or_release_at: Some(now + Duration::days(5)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: format!("{}:s01e03", series.id),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(3),
            title: "Later Future Ep".into(),
            monitored: true,
            air_or_release_at: Some(now + Duration::days(40)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: format!("{}:s01e04", series.id),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(4),
            title: "TBA Unscheduled Ep".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        },
    ])
    .await
    .unwrap();

    let missing = mgr.list_wanted_missing(None).await.unwrap();
    let miss_items = missing["items"].as_array().unwrap();
    assert_eq!(miss_items.len(), 2);
    assert!(miss_items
        .iter()
        .all(|x| x["availability_state"] == "missing_released"));

    let unreleased = mgr.list_wanted_unreleased(None, None).await.unwrap();
    assert_eq!(unreleased["stage_counts"]["in_cinemas"], 1);
    assert_eq!(unreleased["stage_counts"]["upcoming"], 3);
    assert_eq!(unreleased["stage_counts"]["tba"], 1);
    let unrel_items = unreleased["items"].as_array().unwrap();
    assert_eq!(unrel_items.len(), 5);
    // Ascending order: Soonest Future Ep (+5d), Theater Waiting (+21d), Later Future (+40d), Future Blockbuster (+180d), TBA (last)
    assert_eq!(unrel_items[0]["title"], "Soonest Future Ep");
    assert_eq!(unrel_items[1]["title"], "Theater Waiting Film");
    assert_eq!(unrel_items[1]["availability_state"], "in_cinemas");
    assert_eq!(unrel_items[4]["title"], "TBA Unscheduled Ep");
    assert_eq!(unrel_items[4]["availability_state"], "tba");

    // Stage filter keeps full stage_counts while filtering returned items.
    let cin_only = mgr
        .list_wanted_unreleased(None, Some("in_cinemas"))
        .await
        .unwrap();
    assert_eq!(cin_only["count"], 1);
    assert_eq!(cin_only["stage_counts"]["in_cinemas"], 1);
    assert_eq!(cin_only["stage_counts"]["upcoming"], 3);
    assert_eq!(cin_only["items"][0]["title"], "Theater Waiting Film");
}

#[tokio::test]
async fn b005_to_b012_arr_compat_fast_queries_preserve_parity_across_series_episodes_wanted_history_movies(
) {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();
    let storage = StorageEngine::new(db.clone());
    let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let mgr = MediaManager::new(
        MediaConfig {
            tv_root: dir.path().join("media/tv"),
            movie_root: dir.path().join("media/movies"),
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        storage,
        indexers,
        router,
        events,
    );

    let now = Utc::now();
    let mut series = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Fast Query Series".into(),
            year: Some(2023),
            external_id: Some("81189".into()),
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    series.metadata_json = json!({
        "tvdb_id": 81189,
        "sonarr_series_id": 42,
        "tags": ["fast-tag"],
        "seasons": [{ "seasonNumber": 1, "monitored": true }]
    });
    db.upsert_catalog_item(&series).await.unwrap();
    db.upsert_tag("sonarr:7", "fast-tag").await.unwrap();
    db.set_item_tags(&series.id, &["fast-tag".to_string()])
        .await
        .unwrap();

    let mut movie = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Fast Query Movie".into(),
            year: Some(2024),
            external_id: Some("603".into()),
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    movie.metadata_json = json!({
        "tmdb_id": 603,
        "radarr_movie_id": 99
    });
    db.upsert_catalog_item(&movie).await.unwrap();

    let ep1_id = format!("{}:s01e01", series.id);
    let ep2_id = format!("{}:s01e02", series.id);
    let ep3_id = format!("{}:s01e03", series.id);
    let ep4_id = format!("{}:s01e04", series.id);
    db.upsert_catalog_nodes_batch(&[
        CatalogNode {
            id: ep1_id.clone(),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Pilot".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(10)),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({ "sonarr_episode_id": 1001 }),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: ep2_id.clone(),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "Upgrade Needed".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(5)),
            status: NodeStatus::Available,
            cutoff_met: false,
            domain_meta: json!({ "sonarr_episode_id": 1002 }),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: ep3_id.clone(),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(3),
            title: "Missing Aired".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(2)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({ "sonarr_episode_id": 1003 }),
            created_at: now,
            updated_at: now,
        },
        CatalogNode {
            id: ep4_id.clone(),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(4),
            title: "Unaired Future".into(),
            monitored: true,
            air_or_release_at: Some(now + Duration::days(7)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({ "sonarr_episode_id": 1004 }),
            created_at: now,
            updated_at: now,
        },
    ])
    .await
    .unwrap();

    let ep1_file_id = "tv-file-1".to_string();
    let ep2_file_id = "tv-file-2".to_string();
    let mov_file_id = "mov-file-1".to_string();
    db.insert_media_files_batch(&[
        monarr_db::MediaFileEntry {
            id: ep1_file_id.clone(),
            catalog_item_id: series.id.clone(),
            path: dir.path().join("media/tv/Fast/S01E01.mkv"),
            size_bytes: 2_000_000,
            dev: 1,
            ino: 101,
            quality_label: "Bluray-1080p".into(),
            score: 120,
            source_info_hash: None,
            imported_at: now - Duration::days(9),
        },
        monarr_db::MediaFileEntry {
            id: ep2_file_id.clone(),
            catalog_item_id: series.id.clone(),
            path: dir.path().join("media/tv/Fast/S01E02.mkv"),
            size_bytes: 1_000_000,
            dev: 1,
            ino: 102,
            quality_label: "WEBDL-720p".into(),
            score: 40,
            source_info_hash: None,
            imported_at: now - Duration::days(4),
        },
        monarr_db::MediaFileEntry {
            id: mov_file_id.clone(),
            catalog_item_id: movie.id.clone(),
            path: dir.path().join("media/movies/Fast (2024)/Fast.mkv"),
            size_bytes: 5_000_000,
            dev: 1,
            ino: 201,
            quality_label: "Bluray-2160p".into(),
            score: 500,
            source_info_hash: None,
            imported_at: now - Duration::days(1),
        },
    ])
    .await
    .unwrap();

    db.upsert_media_file_details_batch(&[
        monarr_db::MediaFileDetailsRow {
            media_file_id: ep1_file_id.clone(),
            node_ids: vec![ep1_id.clone()],
            quality_json: json!({ "quality": { "id": 7, "name": "Bluray-1080p" } }),
            custom_formats_json: json!([]),
            release_group: Some("FASTGRP".into()),
            scene_name: Some("Fast.Query.Series.S01E01.1080p.BluRay".into()),
            edition: None,
            languages_json: json!([{ "id": 1, "name": "English" }]),
            original_file_path: None,
            updated_at: now,
        },
        monarr_db::MediaFileDetailsRow {
            media_file_id: ep2_file_id.clone(),
            node_ids: vec![ep2_id.clone()],
            quality_json: json!({ "quality": { "id": 5, "name": "WEBDL-720p" } }),
            custom_formats_json: json!([]),
            release_group: Some("WEBGRP".into()),
            scene_name: Some("Fast.Query.Series.S01E02.720p.WEB-DL".into()),
            edition: None,
            languages_json: json!([{ "id": 1, "name": "English" }]),
            original_file_path: None,
            updated_at: now,
        },
        monarr_db::MediaFileDetailsRow {
            media_file_id: mov_file_id.clone(),
            node_ids: vec![],
            quality_json: json!({ "quality": { "id": 19, "name": "Bluray-2160p" } }),
            custom_formats_json: json!([]),
            release_group: Some("UHDGRP".into()),
            scene_name: Some("Fast.Query.Movie.2024.2160p.BluRay".into()),
            edition: None,
            languages_json: json!([{ "id": 1, "name": "English" }]),
            original_file_path: None,
            updated_at: now,
        },
    ])
    .await
    .unwrap();

    db.insert_grab_history(&monarr_core::GrabHistoryRecord {
        id: "hist-tv-1".into(),
        indexer_id: "idx1".into(),
        catalog_item_id: series.id.clone(),
        node_id: Some(ep1_id.clone()),
        info_hash: Some("hash-tv-1".into()),
        release_title: "Fast.Query.Series.S01E01.1080p".into(),
        score: 120,
        outcome: "grabbed".into(),
        reason: None,
        created_at: now - Duration::days(9),
    })
    .await
    .unwrap();
    db.insert_grab_history(&monarr_core::GrabHistoryRecord {
        id: "hist-mov-1".into(),
        indexer_id: "idx1".into(),
        catalog_item_id: movie.id.clone(),
        node_id: None,
        info_hash: Some("hash-mov-1".into()),
        release_title: "Fast.Query.Movie.2024.2160p".into(),
        score: 500,
        outcome: "grabbed".into(),
        reason: None,
        created_at: now - Duration::days(1),
    })
    .await
    .unwrap();

    // 1. Series list uses DB season aggregates & TV-scoped media files.
    let series_val = mgr.sonarr_compat_series_list(None).await.unwrap();
    let series_arr = series_val.as_array().unwrap();
    assert_eq!(series_arr.len(), 1);
    let series_cid = series_arr[0]["id"].as_u64().unwrap();
    assert!(series_cid > 0);
    assert_eq!(series_arr[0]["statistics"]["episodeCount"], 4);
    assert_eq!(series_arr[0]["statistics"]["episodeFileCount"], 2);
    assert_eq!(series_arr[0]["statistics"]["totalEpisodeCount"], 4);
    assert_eq!(series_arr[0]["statistics"]["sizeOnDisk"], 3_000_000);
    assert_eq!(series_arr[0]["tags"], json!([7]));

    // 2. Episodes (with and without includeEpisodeFile).
    let eps_plain = mgr
        .sonarr_compat_episodes(None, None, None, false)
        .await
        .unwrap();
    assert_eq!(eps_plain.len(), 4);
    let ep1_plain = eps_plain.iter().find(|e| e["id"] == 1001).unwrap();
    assert_eq!(ep1_plain["seriesId"], series_cid);
    assert_eq!(ep1_plain["hasFile"], true);
    assert!(ep1_plain.get("episodeFile").is_none());

    let eps_with_files = mgr
        .sonarr_compat_episodes(None, None, None, true)
        .await
        .unwrap();
    let ep1_with_file = eps_with_files.iter().find(|e| e["id"] == 1001).unwrap();
    assert_eq!(ep1_with_file["episodeFile"]["releaseGroup"], "FASTGRP");
    assert_eq!(ep1_with_file["episodeFile"]["seriesId"], series_cid);

    // 3. Episode files never include movie files.
    let ep_files = mgr.sonarr_compat_episode_files(None, None).await.unwrap();
    assert_eq!(ep_files.len(), 2);
    assert!(ep_files.iter().all(|f| f["seriesId"] == series_cid));

    // 4. Wanted missing & cutoff paged queries match SQL filter & IDs.
    let missing_page = mgr.sonarr_compat_wanted_paged(false, 1, 10).await.unwrap();
    assert_eq!(missing_page["totalRecords"], 1);
    assert_eq!(missing_page["records"][0]["id"], 1003);
    assert_eq!(missing_page["records"][0]["seriesId"], series_cid);

    let cutoff_page = mgr.sonarr_compat_wanted_paged(true, 1, 10).await.unwrap();
    assert_eq!(cutoff_page["totalRecords"], 1);
    assert_eq!(cutoff_page["records"][0]["id"], 1002);
    assert_eq!(cutoff_page["records"][0]["seriesId"], series_cid);

    // 5. History queries return per-kind records only and handle out-of-range empty pages.
    let tv_hist = mgr
        .arr_compat_history_paged(MediaKind::Tv, 1, 20)
        .await
        .unwrap();
    assert_eq!(tv_hist["totalRecords"], 1);
    assert_eq!(tv_hist["records"][0]["seriesId"], series_cid);
    assert!(tv_hist["records"][0]["episodeId"].as_u64().unwrap() >= 100_000_000);
    let tv_hist_empty = mgr
        .arr_compat_history_paged(MediaKind::Tv, 5, 20)
        .await
        .unwrap();
    assert_eq!(tv_hist_empty["records"].as_array().unwrap().len(), 0);

    // 6. Radarr movie list ignores TV files & returns movieFile metadata.
    let movies_val = mgr.radarr_compat_movie_list(None).await.unwrap();
    let movies_arr = movies_val.as_array().unwrap();
    assert_eq!(movies_arr.len(), 1);
    let movie_cid = movies_arr[0]["id"].as_u64().unwrap();
    assert!(movie_cid > 0);
    assert_eq!(movies_arr[0]["hasFile"], true);
    assert_eq!(movies_arr[0]["sizeOnDisk"], 5_000_000);
    assert_eq!(movies_arr[0]["movieFile"]["releaseGroup"], "UHDGRP");
    let mov_hist = mgr
        .arr_compat_history_paged(MediaKind::Movie, 1, 20)
        .await
        .unwrap();
    assert_eq!(mov_hist["totalRecords"], 1);
    assert_eq!(mov_hist["records"][0]["movieId"], movie_cid);

    // 7. Empty transfer queue fast path works cleanly.
    let sq = mgr.sonarr_compat_queue().await.unwrap();
    assert_eq!(sq["totalRecords"], 0);
    let rq = mgr.radarr_compat_queue().await.unwrap();
    assert_eq!(rq["totalRecords"], 0);
}
