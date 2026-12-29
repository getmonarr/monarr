#![cfg(all(feature = "tv", feature = "movies"))]

use async_trait::async_trait;
use axum::routing::get;
use axum::Router;
use chrono::{Duration, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig};
use monarr_core::secret::SecretString;
use monarr_core::types::{ImportMode, TransferBackendKind};
use monarr_core::{
    AddTransferRequest, CatalogNode, CatalogNodeKind, DeletePolicy, EventBus, MediaKind,
    NodeStatus, ReleaseCandidate, Result, TransferAction, TransferBackend, TransferInfo,
    TransferSource, TransferState,
};
use monarr_db::Database;
use monarr_indexers::IndexerHub;
use monarr_media::import_arr::{video_review::VideoSnapshotReview, ArrSourceKind};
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
        let content_path = self.save_root.join(if info_hash.starts_with("1111") {
            "SeedPack"
        } else {
            "UpgradePack"
        });
        let mut paths = Vec::new();
        if content_path.is_dir() {
            for entry in std::fs::read_dir(&content_path)? {
                let path = entry?.path();
                if path.is_file() {
                    paths.push(path);
                }
            }
        }
        paths.sort();
        let files = paths
            .into_iter()
            .enumerate()
            .map(|(index, path)| {
                let size = path.metadata()?.len();
                Ok(monarr_core::TransferFile {
                    index,
                    path,
                    size_bytes: size,
                    verified_bytes: size,
                    progress: 1.0,
                    ..Default::default()
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let info = TransferInfo {
            id: format!("tr-{info_hash}"),
            content_path: Some(content_path),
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
            files,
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
    let root = dir.path().canonicalize().unwrap();
    let tv_root = root.join("media/tv");
    let movie_root = root.join("media/movies");
    let ep_file_path = tv_root.join(
        "Severance (2022)/Season 01/Severance - S01E01 - Good News About Hell WEBDL-1080p.mkv",
    );
    let movie_file_path =
        movie_root.join("Dune Part Two (2024)/Dune Part Two (2024) Bluray-2160p.mkv");
    std::fs::create_dir_all(ep_file_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(movie_file_path.parent().unwrap()).unwrap();
    let ep_bytes = b"ep1";
    let movie_bytes = b"dune2";
    std::fs::write(&ep_file_path, ep_bytes).unwrap();
    std::fs::write(&movie_file_path, movie_bytes).unwrap();

    let now = Utc::now();
    let ep1_air = (now - Duration::days(30)).to_rfc3339();
    let ep2_air = (now + Duration::days(3)).to_rfc3339();
    let ep3_air = (now - Duration::days(5)).to_rfc3339();
    let cinema_dt = (now + Duration::days(5)).to_rfc3339();
    let digital_dt = (now + Duration::days(12)).to_rfc3339();
    let physical_dt = (now + Duration::days(20)).to_rfc3339();

    let sonarr_series = json!([{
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
        "path": tv_root.join("Severance (2022)"),
        "network": "Apple TV+",
        "runtime": 50,
        "certification": "TV-MA",
        "seasonFolder": true,
        "useSceneNumbering": false,
        "tags": [1],
        "seasons": [
            { "seasonNumber": 1, "monitored": true }
        ]
    }]);
    let sonarr_episodes = json!([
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
    ]);
    let sonarr_episodefiles = json!([{
        "id": 501,
        "seriesId": 10,
        "seasonNumber": 1,
        "relativePath": "Season 01/Severance - S01E01 - Good News About Hell WEBDL-1080p.mkv",
        "path": ep_file_path,
        "size": ep_bytes.len() as u64,
        "dateAdded": now.to_rfc3339(),
        "sceneName": "Severance.S01E01.1080p.ATVP.WEB-DL.DDP5.1.Atmos.H.264-NTb",
        "releaseGroup": "NTb",
        "quality": {
            "quality": { "id": 3, "name": "WEBDL-1080p" },
            "revision": { "version": 1, "real": 0, "isRepack": false }
        },
        "languages": [{ "id": 1, "name": "English" }]
    }]);
    let sonarr_quality_profiles = json!([{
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
    }]);
    let sonarr_custom_formats = json!([{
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
    }]);
    let sonarr_delay_profiles = json!([{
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
    }]);
    let sonarr_release_profiles = json!([{
        "id": 1,
        "name": "Prefer NTb",
        "enabled": true,
        "required": [],
        "ignored": ["CAM"],
        "indexerId": 0,
        "tags": [1]
    }]);
    let sonarr_naming = json!({
        "renameEpisodes": true,
        "replaceIllegalCharacters": true,
        "standardEpisodeFormat": "{Series Title} - S{season:00}E{episode:00} - {Episode Title} {Quality Full}"
    });
    let sonarr_tags = json!([{ "id": 1, "label": "appletv" }]);
    let sonarr_blocklist = json!({
        "records": [{
            "id": 77,
            "sourceTitle": "Severance.S01E02.1080p.BROKEN-BAD",
            "date": now.to_rfc3339(),
            "protocol": "torrent",
            "indexer": "MockIndexer",
            "message": "corrupt archive",
            "seriesId": 10,
            "episodeIds": [102],
            "quality": { "quality": { "id": 3, "name": "WEBDL-1080p" }, "revision": { "version": 1, "real": 0, "isRepack": false } }
        }]
    });
    let sonarr_snapshot = json!({
        "series": sonarr_series,
        "episode": sonarr_episodes,
        "episodefile": sonarr_episodefiles,
        "qualityprofile": sonarr_quality_profiles,
        "qualitydefinition": [],
        "customformat": sonarr_custom_formats,
        "delayprofile": sonarr_delay_profiles,
        "releaseprofile": sonarr_release_profiles,
        "naming": sonarr_naming,
        "tag": sonarr_tags,
        "blocklist": sonarr_blocklist,
        "exclusions": []
    });

    let radarr_movies = json!([{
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
        "inCinemas": cinema_dt,
        "digitalRelease": digital_dt,
        "physicalRelease": physical_dt,
        "qualityProfileId": 1,
        "path": movie_root.join("Dune Part Two (2024)"),
        "runtime": 166,
        "studio": "Legendary",
        "tags": [2],
        "collection": { "tmdbId": 726871, "title": "Dune Collection" },
        "movieFile": {
            "id": 901,
            "relativePath": "Dune Part Two (2024) Bluray-2160p.mkv",
            "path": movie_file_path,
            "size": movie_bytes.len() as u64,
            "dateAdded": now.to_rfc3339(),
            "sceneName": "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV-FraMeSToR",
            "releaseGroup": "FraMeSToR",
            "edition": "IMAX",
            "quality": { "quality": { "id": 31, "name": "Remux-2160p" }, "revision": { "version": 1, "real": 0, "isRepack": false } },
            "languages": [{ "id": 1, "name": "English" }]
        }
    }]);
    let radarr_collections = json!([{
        "id": 3,
        "tmdbId": 726871,
        "title": "Dune Collection",
        "monitored": true,
        "qualityProfileId": 1,
        "rootFolderPath": movie_root,
        "overview": "Arrakis"
    }]);
    let radarr_quality_profiles = json!([{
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
    }]);
    let radarr_naming = json!({
        "renameMovies": true,
        "standardMovieFormat": "{Movie Title} ({Release Year}) {Quality Full}"
    });
    let radarr_tags = json!([{ "id": 2, "label": "imax" }]);
    let radarr_snapshot = json!({
        "movie": radarr_movies,
        "collection": radarr_collections,
        "qualityprofile": radarr_quality_profiles,
        "qualitydefinition": [],
        "customformat": [],
        "delayprofile": [],
        "naming": radarr_naming,
        "tag": radarr_tags,
        "blocklist": { "records": [] },
        "exclusions": []
    });

    let sonarr_snapshot_path = root.join("sonarr_v3_snapshot.json");
    let radarr_snapshot_path = root.join("radarr_v3_snapshot.json");
    std::fs::write(
        &sonarr_snapshot_path,
        serde_json::to_vec(&sonarr_snapshot).unwrap(),
    )
    .unwrap();
    std::fs::write(
        &radarr_snapshot_path,
        serde_json::to_vec(&radarr_snapshot).unwrap(),
    )
    .unwrap();

    let review = VideoSnapshotReview::open(Some(&tv_root), Some(&movie_root)).unwrap();
    let tv_parents = review
        .ingest(ArrSourceKind::Sonarr, &sonarr_snapshot_path)
        .await
        .unwrap();
    let movie_parents = review
        .ingest(ArrSourceKind::Radarr, &radarr_snapshot_path)
        .await
        .unwrap();
    assert_eq!(tv_parents, 1);
    assert_eq!(movie_parents, 1);

    let db = review.db();
    let mgr = review.media();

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

    async fn assert_unique_file_identity(
        db: &Database,
        item_id: &str,
        expected_path: &std::path::Path,
    ) -> String {
        let meta = std::fs::metadata(expected_path).unwrap();
        let active = db
            .list_media_files(Some(item_id.to_string()))
            .await
            .unwrap();
        let all = db
            .list_media_files_including_superseded(Some(item_id.to_string()))
            .await
            .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(all.len(), 1);
        let entry = &active[0];
        assert_eq!(entry.id, all[0].id);
        assert_eq!(entry.path, expected_path);
        assert_eq!(entry.size_bytes, meta.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(entry.dev, meta.dev());
            assert_eq!(entry.ino, meta.ino());
        }
        entry.id.clone()
    }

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
    let tv_file_id = assert_unique_file_identity(db, series_id, &ep_file_path).await;
    let mv_file_id = assert_unique_file_identity(db, movie_id, &movie_file_path).await;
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

    // Replay ingest on same review preserves unique rows, matched disk identity, and monitoring state
    let replay_tv_parents = review
        .ingest(ArrSourceKind::Sonarr, &sonarr_snapshot_path)
        .await
        .unwrap();
    let replay_movie_parents = review
        .ingest(ArrSourceKind::Radarr, &radarr_snapshot_path)
        .await
        .unwrap();
    assert_eq!(replay_tv_parents, 1);
    assert_eq!(replay_movie_parents, 1);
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
        1
    );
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
    assert_eq!(
        assert_unique_file_identity(db, series_id, &ep_file_path).await,
        tv_file_id
    );
    assert_eq!(
        assert_unique_file_identity(db, movie_id, &movie_file_path).await,
        mv_file_id
    );
    let wanted_after_replay = mgr.list_wanted_missing(Some(MediaKind::Tv)).await.unwrap();
    assert_eq!(wanted_after_replay["count"], 0);
    let replayed_episodes = db.list_catalog_nodes(series_id).await.unwrap();
    assert_eq!(
        replayed_episodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode && n.monitored)
            .count(),
        1
    );
    assert_eq!(
        mgr.list_wanted_cutoff(Some(MediaKind::Tv)).await.unwrap()["count"],
        1
    );
}

#[tokio::test]
async fn public_tv_import_retains_shared_episode_file_when_only_one_episode_upgrades() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let tv_root = dir.path().join("tv");
    let open = || {
        let db = Database::open(&db_path).unwrap();
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        (db, mgr)
    };
    let (db, mgr) = open();
    let item = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Fixture".into(),
            year: Some(2024),
            external_id: None,
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    let now = Utc::now();
    for ep in [1, 2] {
        mgr.add_node(CatalogNode {
            id: format!("ep{ep}"),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(ep),
            title: format!("Part {ep}"),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    }
    let mut imported = Vec::new();
    let mut sources = Vec::new();
    for release in [
        "Fixture.S01E01-E02.1080p.WEB-DL",
        "Fixture.S01E01.2160p.WEB-DL",
    ] {
        let source = dir.path().join(format!("{release}.mkv"));
        std::fs::write(&source, release).unwrap();
        let source_id = StorageEngine::inspect_file(&source).unwrap();
        let file = mgr
            .import_file_for_item(&item.id, &source, release, None)
            .await
            .unwrap();
        let dest_id = StorageEngine::inspect_file(&file.dest_path).unwrap();
        sources.push((
            file.media_file_id.clone(),
            release,
            source,
            source_id,
            dest_id,
        ));
        imported.push(file);
    }
    let active = db.list_media_files(Some(item.id.clone())).await.unwrap();
    assert_eq!(active.len(), 2);
    for (file, episodes) in imported.iter().zip([vec!["ep1", "ep2"], vec!["ep1"]]) {
        assert!(active
            .iter()
            .any(|f| f.id == file.media_file_id && f.path == file.dest_path));
        let details = db
            .get_media_file_details(&file.media_file_id)
            .await
            .unwrap()
            .unwrap();
        let mut ids = details.node_ids;
        ids.sort();
        assert_eq!(ids, episodes);
        assert_eq!(
            std::fs::read_to_string(&file.dest_path).unwrap(),
            details.scene_name.unwrap()
        );
    }
    let episodes = db.list_catalog_nodes(&item.id).await.unwrap();
    assert_eq!(
        episodes
            .iter()
            .filter(|n| n.status == NodeStatus::Available)
            .count(),
        2
    );
    let late = dir.path().join("Fixture.S01E01.720p.WEB-DL.mkv");
    std::fs::write(&late, b"late").unwrap();
    assert!(
        matches!(mgr.import_file_for_item(&item.id, &late, "Fixture.S01E01.720p.WEB-DL", None).await,
        Err(monarr_core::MonarrError::Policy(message)) if message.contains("late downgrade"))
    );
    assert_eq!(
        db.list_media_files(Some(item.id.clone()))
            .await
            .unwrap()
            .len(),
        2
    );

    // After reopen every Sonarr episode reader must pick the active 2160p upgrade for E01
    // and the retained pack for E02, independent of detail row order.
    drop((db, mgr));
    let (db, mgr) = open();
    let rescan = mgr
        .discover_and_catalog(DiscoverLibraryRequest {
            roots: Some(vec![tv_root.clone()]),
            sync_arr: Some(false),
            dry_run: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rescan.fs_added, 0);
    assert!(!db.catalog_item_has_identity_hold(&item.id).await.unwrap());
    let active = db.list_media_files(Some(item.id.clone())).await.unwrap();
    assert_eq!(active.len(), 2);
    for (media_file_id, release, source, source_id, dest_id) in &sources {
        let current_source = StorageEngine::inspect_file(source).unwrap();
        assert_eq!(
            (
                current_source.dev,
                current_source.ino,
                current_source.nlink,
                current_source.size_bytes
            ),
            (
                source_id.dev,
                source_id.ino,
                source_id.nlink,
                source_id.size_bytes
            ),
            "source/seed identity changed for {release}"
        );
        assert_eq!(std::fs::read_to_string(source).unwrap(), *release);
        let active_entry = active.iter().find(|f| f.id == *media_file_id).unwrap();
        assert_eq!(
            (active_entry.dev, active_entry.ino, active_entry.size_bytes),
            (dest_id.dev, dest_id.ino, dest_id.size_bytes),
            "destination identity changed for {release}"
        );
    }
    let expected: Vec<(u64, &str, u64, String, &str)> = [
        (1, &imported[1], "Fixture.S01E01.2160p.WEB-DL"),
        (2, &imported[0], "Fixture.S01E01-E02.1080p.WEB-DL"),
    ]
    .into_iter()
    .map(|(ep, file, release)| {
        let entry = active.iter().find(|f| f.id == file.media_file_id).unwrap();
        (
            ep,
            file.media_file_id.as_str(),
            monarr_media::tv_automation::sonarr_compat_episode_file_id(entry),
            entry.path.to_string_lossy().into_owned(),
            release,
        )
    })
    .collect();
    assert_ne!(expected[0].2, expected[1].2);
    for (ep, media_file_id, _, path, release) in &expected {
        let (verified, mut handle) = db
            .open_verified_media_file(media_file_id)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("verified playback open missing for episode {ep}"));
        assert_eq!(verified.id, *media_file_id);
        assert_eq!(verified.path, std::path::Path::new(path));
        let mut played = String::new();
        std::io::Read::read_to_string(&mut handle, &mut played).unwrap();
        assert_eq!(
            played, *release,
            "verified playback content for episode {ep}"
        );
        let disk_id = StorageEngine::inspect_file(&verified.path).unwrap();
        assert_eq!(
            (verified.dev, verified.ino, verified.size_bytes),
            (disk_id.dev, disk_id.ino, disk_id.size_bytes),
            "verified playback identity for episode {ep}"
        );
    }
    let check = |episodes: &[serde_json::Value], with_file: bool| {
        for (ep, _, file_id, path, release) in &expected {
            let rows: Vec<_> = episodes
                .iter()
                .filter(|e| e["seasonNumber"] == 1 && e["episodeNumber"] == *ep)
                .collect();
            assert_eq!(rows.len(), 1, "episode {ep}");
            let row = rows[0];
            assert_eq!(row["hasFile"], true);
            assert_eq!(row["episodeFileId"], *file_id, "episode {ep}");
            if with_file {
                let file = &row["episodeFile"];
                assert_eq!(file["id"], *file_id);
                assert_eq!(file["path"], path.as_str());
                assert_eq!(file["sceneName"], *release);
                assert_eq!(file["size"], std::fs::metadata(path).unwrap().len());
                assert_eq!(std::fs::read_to_string(path).unwrap(), *release);
            } else {
                assert!(row.get("episodeFile").is_none());
            }
        }
    };
    let batch = mgr
        .sonarr_compat_episodes(None, None, None, true)
        .await
        .unwrap();
    check(&batch, true);
    let batch_links = mgr
        .sonarr_compat_episodes(None, None, None, false)
        .await
        .unwrap();
    check(&batch_links, false);
    let series_id = batch[0]["seriesId"].as_u64().unwrap();
    let single = mgr
        .sonarr_compat_episodes(Some(series_id), None, None, true)
        .await
        .unwrap();
    check(&single, true);
    let mut rx = mgr
        .sonarr_compat_episodes_stream(Some(series_id), None, None, true)
        .await
        .unwrap();
    let mut raw = Vec::new();
    while let Some(chunk) = rx.recv().await {
        raw.extend(chunk.unwrap());
    }
    let streamed: Vec<serde_json::Value> = serde_json::from_slice(&raw).unwrap();
    check(&streamed, true);
    for (ep, _, file_id, _, _) in &expected {
        let rows = mgr
            .sonarr_compat_episodes(Some(series_id), None, Some(*file_id), false)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "episode file {file_id}");
        assert_eq!(rows[0]["episodeNumber"], *ep);
    }
}

struct MovieDualVersion<'a> {
    media_file_id: &'a str,
    release: &'a str,
    source: &'a std::path::Path,
    source_id: &'a monarr_storage::FileIdentity,
    dest_id: &'a monarr_storage::FileIdentity,
}

fn open_movie_dual_fixture(
    db_path: &std::path::Path,
    movie_root: &std::path::Path,
) -> (Database, MediaManager) {
    let db = Database::open(db_path).unwrap();
    let events = EventBus::default();
    let mgr = MediaManager::new(
        MediaConfig {
            movie_root: movie_root.to_path_buf(),
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
        TransferRouter::new(ExternalClientsConfig::default()),
        events,
    );
    (db, mgr)
}

async fn enable_dual_movie_version(db: &Database, movie_id: &str) {
    let mut persisted = db.get_catalog_item(movie_id).await.unwrap().unwrap();
    persisted.metadata_json = json!({ "allow_dual_version": true });
    db.upsert_catalog_item(&persisted).await.unwrap();
}

async fn assert_movie_dual_versions_durable(
    dir: &std::path::Path,
    db_path: &std::path::Path,
    movie_root: &std::path::Path,
    movie_id: &str,
    db: Database,
    mgr: MediaManager,
    versions: [MovieDualVersion<'_>; 2],
) {
    // Later lower quality than active HD must still be rejected as a late downgrade.
    let late = dir.join("Fixture.2024.720p.WEB-DL.mkv");
    std::fs::write(&late, b"Fixture.2024.720p.WEB-DL").unwrap();
    assert!(matches!(
        mgr.import_file_for_item(movie_id, &late, "Fixture.2024.720p.WEB-DL", None)
            .await,
        Err(monarr_core::MonarrError::Policy(message)) if message.contains("late downgrade")
    ));
    assert_eq!(
        db.list_media_files(Some(movie_id.to_string()))
            .await
            .unwrap()
            .len(),
        2
    );

    // Reopen again, rescan library root, and verify durable distinct playback bytes & seed preservation.
    drop((db, mgr));
    let (db, mgr) = open_movie_dual_fixture(db_path, movie_root);
    let rescan = mgr
        .discover_and_catalog(DiscoverLibraryRequest {
            roots: Some(vec![movie_root.to_path_buf()]),
            sync_arr: Some(false),
            dry_run: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rescan.fs_added, 0);
    assert!(!db.catalog_item_has_identity_hold(movie_id).await.unwrap());

    let active = db
        .list_media_files(Some(movie_id.to_string()))
        .await
        .unwrap();
    assert_eq!(active.len(), 2);

    let mut playback_payloads = Vec::new();
    for version in versions {
        let current_source = StorageEngine::inspect_file(version.source).unwrap();
        assert_eq!(
            (
                current_source.dev,
                current_source.ino,
                current_source.size_bytes
            ),
            (
                version.source_id.dev,
                version.source_id.ino,
                version.source_id.size_bytes
            ),
            "seed identity changed for {}",
            version.release
        );
        assert!(
            current_source.nlink >= 2,
            "seed hardlink lost for {}",
            version.release
        );
        assert_eq!(
            std::fs::read_to_string(version.source).unwrap(),
            version.release
        );

        let entry = active
            .iter()
            .find(|f| f.id == version.media_file_id)
            .unwrap();
        assert_eq!(
            (entry.dev, entry.ino, entry.size_bytes),
            (
                version.dest_id.dev,
                version.dest_id.ino,
                version.dest_id.size_bytes
            ),
            "destination identity changed for {}",
            version.release
        );

        let details = db
            .get_media_file_details(version.media_file_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(details.scene_name.as_deref(), Some(version.release));

        let (verified, mut handle) = db
            .open_verified_media_file(version.media_file_id)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("verified playback open missing for {}", version.release));
        assert_eq!(verified.id, version.media_file_id);
        assert_eq!(verified.path, entry.path);
        let mut played = String::new();
        std::io::Read::read_to_string(&mut handle, &mut played).unwrap();
        assert_eq!(played, version.release);
        let disk_id = StorageEngine::inspect_file(&verified.path).unwrap();
        assert_eq!(
            (verified.dev, verified.ino, verified.size_bytes),
            (disk_id.dev, disk_id.ino, disk_id.size_bytes)
        );
        playback_payloads.push(played);
    }
    assert_ne!(playback_payloads[0], playback_payloads[1]);

    let detail = mgr.movie_detail(movie_id).await.unwrap();
    assert_eq!(detail["files"].as_array().unwrap().len(), 2);
    assert_eq!(detail["file_details"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn public_movie_import_retains_uhd_and_hd_versions_when_uhd_arrives_first() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let movie_root = dir.path().join("movies");

    let (db, mgr) = open_movie_dual_fixture(&db_path, &movie_root);
    let movie = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Fixture".into(),
            year: Some(2024),
            external_id: None,
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();

    let uhd_release = "Fixture.2024.2160p.WEB-DL";
    let uhd_source = dir.path().join(format!("{uhd_release}.mkv"));
    std::fs::write(&uhd_source, uhd_release).unwrap();
    let uhd_source_id = StorageEngine::inspect_file(&uhd_source).unwrap();
    let uhd_imported = mgr
        .import_file_for_item(&movie.id, &uhd_source, uhd_release, None)
        .await
        .unwrap();
    assert!(uhd_imported.hardlinked);
    let uhd_dest_id = StorageEngine::inspect_file(&uhd_imported.dest_path).unwrap();
    assert!(uhd_dest_id.nlink >= 2);

    let hd_release = "Fixture.2024.1080p.WEB-DL";
    let hd_source = dir.path().join(format!("{hd_release}.mkv"));
    std::fs::write(&hd_source, hd_release).unwrap();
    let hd_source_id = StorageEngine::inspect_file(&hd_source).unwrap();

    // Without allow_dual_version, HD arriving after UHD is rejected as a late downgrade.
    assert!(matches!(
        mgr.import_file_for_item(&movie.id, &hd_source, hd_release, None)
            .await,
        Err(monarr_core::MonarrError::Policy(message)) if message.contains("late downgrade")
    ));
    assert_eq!(
        db.list_media_files(Some(movie.id.clone()))
            .await
            .unwrap()
            .len(),
        1
    );

    // Reopen file-backed DB, enable explicit allow_dual_version, then import HD alongside UHD.
    drop((db, mgr));
    let (db, mgr) = open_movie_dual_fixture(&db_path, &movie_root);
    enable_dual_movie_version(&db, &movie.id).await;

    let hd_imported = mgr
        .import_file_for_item(&movie.id, &hd_source, hd_release, None)
        .await
        .unwrap();
    assert!(hd_imported.hardlinked);
    assert_ne!(hd_imported.media_file_id, uhd_imported.media_file_id);
    assert_ne!(hd_imported.dest_path, uhd_imported.dest_path);
    let hd_dest_id = StorageEngine::inspect_file(&hd_imported.dest_path).unwrap();
    assert!(hd_dest_id.nlink >= 2);

    let active = db.list_media_files(Some(movie.id.clone())).await.unwrap();
    assert_eq!(active.len(), 2);

    assert_movie_dual_versions_durable(
        dir.path(),
        &db_path,
        &movie_root,
        &movie.id,
        db,
        mgr,
        [
            MovieDualVersion {
                media_file_id: &uhd_imported.media_file_id,
                release: uhd_release,
                source: &uhd_source,
                source_id: &uhd_source_id,
                dest_id: &uhd_dest_id,
            },
            MovieDualVersion {
                media_file_id: &hd_imported.media_file_id,
                release: hd_release,
                source: &hd_source,
                source_id: &hd_source_id,
                dest_id: &hd_dest_id,
            },
        ],
    )
    .await;
}

#[tokio::test]
async fn public_movie_import_retains_dual_versions_when_hd_arrives_first() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let movie_root = dir.path().join("movies");

    let (db, mgr) = open_movie_dual_fixture(&db_path, &movie_root);
    let movie = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Fixture".into(),
            year: Some(2024),
            external_id: None,
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    enable_dual_movie_version(&db, &movie.id).await;

    let hd_release = "Fixture.2024.1080p.WEB-DL";
    let hd_source = dir.path().join(format!("{hd_release}.mkv"));
    std::fs::write(&hd_source, hd_release).unwrap();
    let hd_source_id = StorageEngine::inspect_file(&hd_source).unwrap();
    let hd_imported = mgr
        .import_file_for_item(&movie.id, &hd_source, hd_release, None)
        .await
        .unwrap();
    assert!(hd_imported.hardlinked);
    let hd_dest_id = StorageEngine::inspect_file(&hd_imported.dest_path).unwrap();
    assert!(hd_dest_id.nlink >= 2);

    let uhd_release = "Fixture.2024.2160p.WEB-DL";
    let uhd_source = dir.path().join(format!("{uhd_release}.mkv"));
    std::fs::write(&uhd_source, uhd_release).unwrap();
    let uhd_source_id = StorageEngine::inspect_file(&uhd_source).unwrap();
    let uhd_imported = mgr
        .import_file_for_item(&movie.id, &uhd_source, uhd_release, None)
        .await
        .unwrap();
    assert!(uhd_imported.hardlinked);
    assert_ne!(uhd_imported.media_file_id, hd_imported.media_file_id);
    assert_ne!(uhd_imported.dest_path, hd_imported.dest_path);
    let uhd_dest_id = StorageEngine::inspect_file(&uhd_imported.dest_path).unwrap();
    assert!(uhd_dest_id.nlink >= 2);

    let active = db.list_media_files(Some(movie.id.clone())).await.unwrap();
    assert_eq!(active.len(), 2);

    assert_movie_dual_versions_durable(
        dir.path(),
        &db_path,
        &movie_root,
        &movie.id,
        db,
        mgr,
        [
            MovieDualVersion {
                media_file_id: &hd_imported.media_file_id,
                release: hd_release,
                source: &hd_source,
                source_id: &hd_source_id,
                dest_id: &hd_dest_id,
            },
            MovieDualVersion {
                media_file_id: &uhd_imported.media_file_id,
                release: uhd_release,
                source: &uhd_source,
                source_id: &uhd_source_id,
                dest_id: &uhd_dest_id,
            },
        ],
    )
    .await;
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

    let db_path = dir.path().join("monarr.db");
    let movie_root = dir.path().join("media/movies");
    let open = |router: TransferRouter| {
        let db = Database::open(&db_path).unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                movie_root: movie_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );
        (db, mgr)
    };
    let router = TransferRouter::new(ExternalClientsConfig::default());
    router
        .register_backend(Arc::new(MockTransferBackend {
            save_root: dl_root.clone(),
            transfers: Mutex::new(Vec::new()),
        }))
        .await;
    let (db, mgr) = open(router);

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
        download_url: "magnet:?xt=urn:btih:1111222233334444111122223333444411112222".into(),
        info_hash: Some("1111222233334444111122223333444411112222".into()),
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
        .process_completed_transfer("1111222233334444111122223333444411112222", &seed_dir)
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
        download_url: "magnet:?xt=urn:btih:5555666677778888555566667777888855556666".into(),
        info_hash: Some("5555666677778888555566667777888855556666".into()),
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
        .process_completed_transfer("5555666677778888555566667777888855556666", &upg_dir)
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
        node_ids: vec![dark_ep_id.clone()],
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

    let renamed_disk_id = StorageEngine::inspect_file(&new_path).unwrap();
    assert_eq!(
        (
            renamed_disk_id.dev,
            renamed_disk_id.ino,
            renamed_disk_id.size_bytes
        ),
        (legacy_id.dev, legacy_id.ino, legacy_id.size_bytes)
    );
    let andor_files_before = db.list_media_files(Some(series.id.clone())).await.unwrap();

    // Reopen file-backed DB after rename and verify persisted path + on-disk identity.
    drop((db, mgr));
    let (db, mgr) = open(TransferRouter::new(ExternalClientsConfig::default()));

    let dark_files = db
        .list_media_files(Some(standalone_series.id.clone()))
        .await
        .unwrap();
    assert_eq!(dark_files.len(), 1);
    assert_eq!(dark_files[0].id, "mf-dark-1");
    assert_eq!(dark_files[0].path, new_path);
    assert_eq!(
        (
            dark_files[0].dev,
            dark_files[0].ino,
            dark_files[0].size_bytes
        ),
        (
            renamed_disk_id.dev,
            renamed_disk_id.ino,
            renamed_disk_id.size_bytes
        )
    );
    let (verified, mut handle) = db
        .open_verified_media_file("mf-dark-1")
        .await
        .unwrap()
        .expect("verified playback open missing after restart");
    assert_eq!(verified.path, new_path);
    assert_eq!(
        (verified.dev, verified.ino, verified.size_bytes),
        (
            renamed_disk_id.dev,
            renamed_disk_id.ino,
            renamed_disk_id.size_bytes
        )
    );
    let mut played = String::new();
    std::io::Read::read_to_string(&mut handle, &mut played).unwrap();
    assert_eq!(played, "standalone-ep1");
    assert_eq!(
        db.get_media_file_details("mf-dark-1")
            .await
            .unwrap()
            .unwrap()
            .node_ids,
        vec![dark_ep_id.clone()]
    );
    assert!(old_lib_path.exists());
    assert!(seed_ep1.exists());
    assert_eq!(
        db.list_media_files(Some(series.id.clone()))
            .await
            .unwrap()
            .len(),
        andor_files_before.len()
    );

    // Scanning an unavailable root must never drop existing mappings.
    drop(handle);
    let detached = dir.path().join("detached-tv");
    assert!(new_path.starts_with(&tv_root));
    std::fs::rename(&tv_root, &detached).unwrap();
    assert!(!new_path.exists());
    let unavail_scan = mgr
        .discover_and_catalog(DiscoverLibraryRequest {
            roots: Some(vec![tv_root.clone()]),
            sync_arr: Some(false),
            dry_run: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(unavail_scan.fs_added, 0);

    let dark_files_after_unavail = db
        .list_media_files(Some(standalone_series.id.clone()))
        .await
        .unwrap();
    assert_eq!(dark_files_after_unavail.len(), 1);
    assert_eq!(dark_files_after_unavail[0].id, "mf-dark-1");
    assert_eq!(dark_files_after_unavail[0].path, new_path);
    assert_eq!(
        (
            dark_files_after_unavail[0].dev,
            dark_files_after_unavail[0].ino,
            dark_files_after_unavail[0].size_bytes,
        ),
        (
            renamed_disk_id.dev,
            renamed_disk_id.ino,
            renamed_disk_id.size_bytes,
        )
    );
    assert_eq!(
        db.get_media_file_details("mf-dark-1")
            .await
            .unwrap()
            .unwrap()
            .node_ids,
        vec![dark_ep_id]
    );
    assert_eq!(
        db.list_catalog_nodes(&standalone_series.id)
            .await
            .unwrap()
            .iter()
            .filter(|n| n.status == NodeStatus::Available)
            .count(),
        1
    );
    assert_eq!(
        db.list_media_files(Some(series.id.clone()))
            .await
            .unwrap()
            .len(),
        andor_files_before.len()
    );
    assert_eq!(
        db.list_catalog_nodes(&series.id)
            .await
            .unwrap()
            .iter()
            .filter(|n| n.status == NodeStatus::Available)
            .count(),
        2
    );
    assert!(!tv_root.exists(), "scan created a shadow mount");
    std::fs::rename(&detached, &tv_root).unwrap();
    let (restored, mut handle) = db
        .open_verified_media_file("mf-dark-1")
        .await
        .unwrap()
        .expect("renamed episode missing after mount return");
    assert_eq!(restored.path, new_path);
    assert_eq!(restored.ino, renamed_disk_id.ino);
    let mut restored_bytes = String::new();
    std::io::Read::read_to_string(&mut handle, &mut restored_bytes).unwrap();
    assert_eq!(restored_bytes, played);
    assert!(seed_ep1.exists());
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
    let root = dir.path().canonicalize().unwrap();
    let tv_root = root.join("media/tv");
    let series_dir = tv_root.join("720p First Test (2024)");
    let ep1_path = series_dir.join("Season 01/S01E01.720p.WEB-DL.mkv");
    let ep2_path = series_dir.join("Season 01/S01E02.1080p.WEB-DL.mkv");
    std::fs::create_dir_all(ep1_path.parent().unwrap()).unwrap();
    let ep1_bytes = b"s01e01-720p-webdl";
    let ep2_bytes = b"s01e02-1080p-webdl-high-cf";
    std::fs::write(&ep1_path, ep1_bytes).unwrap();
    std::fs::write(&ep2_path, ep2_bytes).unwrap();

    // Offline Sonarr v3 snapshot with 720p-first profile (cutoff 1001 = WEB 720p ranked above
    // WEB 1080p, upgradeAllowed: true, cutoffFormatScore: 5000) and 2 episodes:
    // - S01E01: WEBDL-720p (at quality cutoff!) with CF score = 0
    // - S01E02: WEBDL-1080p (below quality cutoff!) with CF score = 6775 > 5000
    let quality_profiles = json!([{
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
    }]);
    let series = json!([{
        "id": 10,
        "title": "720p First Test",
        "year": 2024,
        "tvdbId": 999001,
        "monitored": true,
        "qualityProfileId": 7,
        "path": series_dir,
        "seasons": [{ "seasonNumber": 1, "monitored": true }]
    }]);
    let episodes = json!([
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
    ]);
    let episode_files = json!([
        {
            "id": 501,
            "seriesId": 10,
            "path": ep1_path,
            "size": ep1_bytes.len() as u64,
            "customFormatScore": 0,
            "quality": { "quality": { "id": 5, "name": "WEBDL-720p" }, "revision": { "version": 1, "real": 0, "isRepack": false } }
        },
        {
            "id": 502,
            "seriesId": 10,
            "path": ep2_path,
            "size": ep2_bytes.len() as u64,
            "customFormatScore": 6775,
            "quality": { "quality": { "id": 3, "name": "WEBDL-1080p" }, "revision": { "version": 1, "real": 0, "isRepack": false } }
        }
    ]);
    let snapshot = json!({
        "series": series,
        "episode": episodes,
        "episodefile": episode_files,
        "qualityprofile": quality_profiles,
        "qualitydefinition": [],
        "customformat": [],
        "delayprofile": [],
        "releaseprofile": [],
        "naming": {},
        "tag": [],
        "blocklist": { "records": [] },
        "exclusions": []
    });
    let snapshot_path = root.join("sonarr_cutoff_snapshot.json");
    std::fs::write(&snapshot_path, serde_json::to_vec(&snapshot).unwrap()).unwrap();

    let review = VideoSnapshotReview::open(Some(&tv_root), None).unwrap();
    let ingested = review
        .ingest(ArrSourceKind::Sonarr, &snapshot_path)
        .await
        .unwrap();
    assert_eq!(ingested, 1);

    let cutoff = review
        .media()
        .list_wanted_cutoff(Some(MediaKind::Tv))
        .await
        .unwrap();
    let items = cutoff["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["title"], "Below Quality Cutoff With High CF");
    assert_eq!(items[0]["current_quality"], "WEBDL-1080p");
    assert_eq!(items[0]["current_score"], 6775);
    assert!(items[0]["air_date"].is_string());

    // Replay ingest preserves cutoff state without duplicating rows.
    let replayed = review
        .ingest(ArrSourceKind::Sonarr, &snapshot_path)
        .await
        .unwrap();
    assert_eq!(replayed, 1);
    assert_eq!(
        review
            .db()
            .list_catalog_items(Some(MediaKind::Tv))
            .await
            .unwrap()
            .len(),
        1
    );
    let cutoff_after_replay = review
        .media()
        .list_wanted_cutoff(Some(MediaKind::Tv))
        .await
        .unwrap();
    let items_after_replay = cutoff_after_replay["items"].as_array().unwrap();
    assert_eq!(items_after_replay.len(), 1);
    assert_eq!(
        items_after_replay[0]["title"],
        "Below Quality Cutoff With High CF"
    );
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
    assert_eq!(tv_hist["records"][0]["episodeId"], 1001);
    assert_eq!(tv_hist["records"][0]["episodeId"], ep1_plain["id"]);
    assert_eq!(tv_hist["records"][0]["episodeId"], ep1_with_file["id"]);
    let ep1_detail = mgr
        .sonarr_compat_episodes(Some(series_cid), Some(vec![1001]), None, true)
        .await
        .unwrap();
    assert_eq!(ep1_detail.len(), 1);
    assert_eq!(ep1_detail[0]["id"], 1001);
    assert_eq!(ep1_detail[0]["id"], ep1_plain["id"]);
    assert_eq!(ep1_detail[0]["episodeFile"]["releaseGroup"], "FASTGRP");
    let tv_hist_detail = mgr
        .video_history(
            MediaKind::Tv,
            monarr_core::VideoHistoryQuery {
                item_id: Some(series_cid),
                include_episode: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let tv_hist_detail_rows = tv_hist_detail.as_array().unwrap();
    assert_eq!(tv_hist_detail_rows.len(), 1);
    assert_eq!(tv_hist_detail_rows[0]["episodeId"], 1001);
    assert_eq!(tv_hist_detail_rows[0]["episode"]["id"], ep1_plain["id"]);
    assert_eq!(tv_hist_detail_rows[0]["episode"]["id"], ep1_with_file["id"]);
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

#[tokio::test]
async fn arr_compat_history_episode_id_preserves_canonical_id_and_deterministic_fallback() {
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
    let series = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Episode Identity Regression".into(),
            year: Some(2024),
            external_id: Some("81190".into()),
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();

    let ep_explicit = CatalogNode {
        id: format!("{}:s01e01", series.id),
        catalog_item_id: series.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(1),
        secondary_index: Some(1),
        title: "Explicit Upstream Id".into(),
        monitored: true,
        air_or_release_at: Some(now - Duration::days(3)),
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({ "sonarr_episode_id": 1001 }),
        created_at: now,
        updated_at: now,
    };
    let ep_fallback = CatalogNode {
        id: format!("{}:s01e02", series.id),
        catalog_item_id: series.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(1),
        secondary_index: Some(2),
        title: "Deterministic Fallback Id".into(),
        monitored: true,
        air_or_release_at: Some(now - Duration::days(2)),
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_nodes_batch(&[ep_explicit.clone(), ep_fallback.clone()])
        .await
        .unwrap();

    db.insert_grab_history(&monarr_core::GrabHistoryRecord {
        id: "hist-ep-explicit".into(),
        indexer_id: "idx1".into(),
        catalog_item_id: series.id.clone(),
        node_id: Some(ep_explicit.id.clone()),
        info_hash: Some("hash-ep-explicit".into()),
        release_title: "Episode.Identity.Regression.S01E01.1080p".into(),
        score: 100,
        outcome: "grabbed".into(),
        reason: None,
        created_at: now - Duration::hours(2),
    })
    .await
    .unwrap();
    db.insert_grab_history(&monarr_core::GrabHistoryRecord {
        id: "hist-ep-fallback".into(),
        indexer_id: "idx1".into(),
        catalog_item_id: series.id.clone(),
        node_id: Some(ep_fallback.id.clone()),
        info_hash: Some("hash-ep-fallback".into()),
        release_title: "Episode.Identity.Regression.S01E02.1080p".into(),
        score: 100,
        outcome: "grabbed".into(),
        reason: None,
        created_at: now - Duration::hours(1),
    })
    .await
    .unwrap();

    let series_arr = mgr.sonarr_compat_series_list(None).await.unwrap();
    let series_cid = series_arr[0]["id"].as_u64().unwrap();
    let eps = mgr
        .sonarr_compat_episodes(Some(series_cid), None, None, false)
        .await
        .unwrap();
    assert_eq!(eps.len(), 2);

    let ep_explicit_listed = eps.iter().find(|e| e["episodeNumber"] == 1).unwrap();
    let ep_fallback_listed = eps.iter().find(|e| e["episodeNumber"] == 2).unwrap();
    let expected_fallback_id = monarr_media::tv_automation::sonarr_compat_episode_id(&ep_fallback);
    assert_eq!(ep_explicit_listed["id"], 1001);
    assert_eq!(ep_fallback_listed["id"], expected_fallback_id);
    assert!(expected_fallback_id >= 100_000_000);

    let tv_hist = mgr
        .arr_compat_history_paged(MediaKind::Tv, 1, 20)
        .await
        .unwrap();
    assert_eq!(tv_hist["totalRecords"], 2);
    let records = tv_hist["records"].as_array().unwrap();
    assert_eq!(records.len(), 2);

    // Newer record: episode without supplied ID uses deterministic fallback >= 100_000_000.
    assert_eq!(records[0]["seriesId"], series_cid);
    assert_eq!(records[0]["episodeId"], ep_fallback_listed["id"]);
    assert_eq!(records[0]["episodeId"], expected_fallback_id);
    assert!(records[0]["episodeId"].as_u64().unwrap() >= 100_000_000);

    // Older record: episode with explicit sonarr_episode_id uses exact canonical ID 1001.
    assert_eq!(records[1]["seriesId"], series_cid);
    assert_eq!(records[1]["episodeId"], 1001);
    assert_eq!(records[1]["episodeId"], ep_explicit_listed["id"]);

    let tv_hist_detail = mgr
        .video_history(
            MediaKind::Tv,
            monarr_core::VideoHistoryQuery {
                item_id: Some(series_cid),
                include_episode: true,
                ascending: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let detail_rows = tv_hist_detail.as_array().unwrap();
    assert_eq!(detail_rows.len(), 2);
    assert_eq!(detail_rows[0]["episodeId"], 1001);
    assert_eq!(detail_rows[0]["episode"]["id"], ep_explicit_listed["id"]);
    assert_eq!(detail_rows[1]["episodeId"], ep_fallback_listed["id"]);
    assert_eq!(detail_rows[1]["episode"]["id"], expected_fallback_id);
    assert!(detail_rows[1]["episodeId"].as_u64().unwrap() >= 100_000_000);
}

#[tokio::test]
async fn public_movie_rename_moves_distinct_variant_sidecars_preserves_seed_link_and_refuses_stem_ambiguity(
) {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let movie_root = dir.path().join("movies");
    let dl_root = dir.path().join("downloads");
    std::fs::create_dir_all(&movie_root).unwrap();
    std::fs::create_dir_all(&dl_root).unwrap();

    let open = || {
        let db = Database::open(&db_path).unwrap();
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        (db, mgr)
    };

    let (db, mgr) = open();
    let mut movie = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Fixture".into(),
            year: Some(2024),
            external_id: None,
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    movie.metadata_json = json!({ "allow_dual_version": true });
    db.upsert_catalog_item(&movie).await.unwrap();

    // Import a seed-linked UHD variant (nlink >= 2) so rename must preserve its seed link.
    let uhd_seed_source = dl_root.join("Fixture.2024.2160p.WEB-DL.mkv");
    std::fs::write(&uhd_seed_source, b"uhd-seed-bytes").unwrap();
    let uhd_seed_id = StorageEngine::inspect_file(&uhd_seed_source).unwrap();
    let uhd_imported = mgr
        .import_file_for_item(
            &movie.id,
            &uhd_seed_source,
            "Fixture.2024.2160p.WEB-DL",
            None,
        )
        .await
        .unwrap();
    assert!(uhd_imported.hardlinked);
    assert!(
        StorageEngine::inspect_file(&uhd_imported.dest_path)
            .unwrap()
            .nlink
            >= 2
    );
    let uhd_sidecar = uhd_imported.dest_path.with_file_name(format!(
        "{}.en.srt",
        uhd_imported
            .dest_path
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
    ));
    std::fs::write(&uhd_sidecar, b"uhd-seed-sub").unwrap();

    // Coexisting nlink == 1 variants where one stem is a prefix of the other, plus unrelated files.
    let movie_dir = uhd_imported.dest_path.parent().unwrap();
    let base_video = movie_dir.join("Fixture.2024.1080p.WEB-DL.mkv");
    let base_sidecar = movie_dir.join("Fixture.2024.1080p.WEB-DL.en.srt");
    let ext_video = movie_dir.join("Fixture.2024.1080p.WEB-DL.Extended.mkv");
    let ext_sidecar = movie_dir.join("Fixture.2024.1080p.WEB-DL.Extended.en.srt");
    let unrelated_sidecar = movie_dir.join("Unrelated.en.srt");
    let notes_file = movie_dir.join("Notes.txt");
    std::fs::write(&base_video, b"hd-base-video").unwrap();
    std::fs::write(&base_sidecar, b"hd-base-sub").unwrap();
    std::fs::write(&ext_video, b"hd-ext-video").unwrap();
    std::fs::write(&ext_sidecar, b"hd-ext-sub").unwrap();
    std::fs::write(&unrelated_sidecar, b"unrelated-sub").unwrap();
    std::fs::write(&notes_file, b"notes-keep").unwrap();

    let now = Utc::now();
    let base_id = StorageEngine::inspect_file(&base_video).unwrap();
    let ext_id = StorageEngine::inspect_file(&ext_video).unwrap();
    assert_eq!(base_id.nlink, 1);
    assert_eq!(ext_id.nlink, 1);

    let mf_base_id = "mf-fixture-base".to_string();
    let mf_ext_id = "mf-fixture-ext".to_string();
    db.insert_media_files_batch(&[
        monarr_db::MediaFileEntry {
            id: mf_base_id.clone(),
            catalog_item_id: movie.id.clone(),
            path: base_video.clone(),
            size_bytes: base_id.size_bytes,
            dev: base_id.dev,
            ino: base_id.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        },
        monarr_db::MediaFileEntry {
            id: mf_ext_id.clone(),
            catalog_item_id: movie.id.clone(),
            path: ext_video.clone(),
            size_bytes: ext_id.size_bytes,
            dev: ext_id.dev,
            ino: ext_id.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        },
    ])
    .await
    .unwrap();
    let parsed_hd = monarr_scoring::parse_movie_title("Fixture.2024.1080p.WEB-DL");
    db.upsert_media_file_details_batch(&[
        monarr_db::MediaFileDetailsRow {
            media_file_id: mf_base_id.clone(),
            node_ids: Vec::new(),
            quality_json: serde_json::to_value(&parsed_hd.quality).unwrap(),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: Some("Fixture.2024.1080p.WEB-DL".into()),
            edition: None,
            languages_json: json!(["English"]),
            original_file_path: None,
            updated_at: now,
        },
        monarr_db::MediaFileDetailsRow {
            media_file_id: mf_ext_id.clone(),
            node_ids: Vec::new(),
            quality_json: serde_json::to_value(&parsed_hd.quality).unwrap(),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: Some("Fixture.2024.1080p.WEB-DL.Extended".into()),
            edition: Some("Extended".into()),
            languages_json: json!(["English"]),
            original_file_path: None,
            updated_at: now,
        },
    ])
    .await
    .unwrap();

    let preview = mgr.preview_rename(&movie.id).await.unwrap();
    let preview_items = preview["items"].as_array().unwrap();
    assert_eq!(preview_items.len(), 3);
    assert!(preview_items
        .iter()
        .any(|r| r["media_file_id"] == mf_base_id && r["safe_to_rename"] == true));
    assert!(preview_items
        .iter()
        .any(|r| r["media_file_id"] == mf_ext_id && r["safe_to_rename"] == true));
    assert!(preview_items
        .iter()
        .any(|r| r["media_file_id"] == uhd_imported.media_file_id && r["safe_to_rename"] == false));

    let applied = mgr.apply_rename(&movie.id, false).await.unwrap();
    let renamed = applied["renamed"].as_array().unwrap();
    let skipped = applied["skipped"].as_array().unwrap();
    assert_eq!(renamed.len(), 2);
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0]["media_file_id"], uhd_imported.media_file_id);

    let renamed_base = renamed
        .iter()
        .find(|r| r["media_file_id"] == mf_base_id)
        .unwrap();
    let renamed_ext = renamed
        .iter()
        .find(|r| r["media_file_id"] == mf_ext_id)
        .unwrap();
    assert_eq!(renamed_base["sidecars_renamed"], 1);
    assert_eq!(renamed_ext["sidecars_renamed"], 1);

    let new_base_video = PathBuf::from(renamed_base["to"].as_str().unwrap());
    let new_ext_video = PathBuf::from(renamed_ext["to"].as_str().unwrap());
    assert_ne!(new_base_video, base_video);
    assert_ne!(new_ext_video, ext_video);
    assert_ne!(new_base_video, new_ext_video);

    let new_base_sidecar = new_base_video.with_file_name(format!(
        "{}.en.srt",
        new_base_video.file_stem().unwrap().to_str().unwrap()
    ));
    let new_ext_sidecar = new_ext_video.with_file_name(format!(
        "{}.en.srt",
        new_ext_video.file_stem().unwrap().to_str().unwrap()
    ));
    assert!(!base_video.exists());
    assert!(!base_sidecar.exists());
    assert!(!ext_video.exists());
    assert!(!ext_sidecar.exists());
    assert_eq!(std::fs::read(&new_base_video).unwrap(), b"hd-base-video");
    assert_eq!(std::fs::read(&new_base_sidecar).unwrap(), b"hd-base-sub");
    assert_eq!(std::fs::read(&new_ext_video).unwrap(), b"hd-ext-video");
    assert_eq!(std::fs::read(&new_ext_sidecar).unwrap(), b"hd-ext-sub");

    // Seed-linked variant, its sidecar, and unrelated files remain untouched.
    assert_eq!(
        std::fs::read(&uhd_imported.dest_path).unwrap(),
        b"uhd-seed-bytes"
    );
    assert_eq!(std::fs::read(&uhd_sidecar).unwrap(), b"uhd-seed-sub");
    assert_eq!(std::fs::read(&unrelated_sidecar).unwrap(), b"unrelated-sub");
    assert_eq!(std::fs::read(&notes_file).unwrap(), b"notes-keep");

    // Reopen file-backed DB and verify durable bytes, paths, and seed link preservation.
    drop((db, mgr));
    let (db, mgr) = open();

    for (mf_id, expected_path, expected_bytes) in [
        (&mf_base_id, &new_base_video, b"hd-base-video".as_slice()),
        (&mf_ext_id, &new_ext_video, b"hd-ext-video".as_slice()),
        (
            &uhd_imported.media_file_id,
            &uhd_imported.dest_path,
            b"uhd-seed-bytes".as_slice(),
        ),
    ] {
        let (verified, mut handle) = db
            .open_verified_media_file(mf_id)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("verified playback missing after reopen for {mf_id}"));
        assert_eq!(verified.path, *expected_path);
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut handle, &mut buf).unwrap();
        assert_eq!(buf, expected_bytes);
    }

    let seed_after = StorageEngine::inspect_file(&uhd_seed_source).unwrap();
    assert_eq!(
        (seed_after.dev, seed_after.ino, seed_after.size_bytes),
        (uhd_seed_id.dev, uhd_seed_id.ino, uhd_seed_id.size_bytes)
    );
    assert!(seed_after.nlink >= 2);
    assert_eq!(std::fs::read(&uhd_seed_source).unwrap(), b"uhd-seed-bytes");
    assert_eq!(std::fs::read(&unrelated_sidecar).unwrap(), b"unrelated-sub");
    assert_eq!(std::fs::read(&notes_file).unwrap(), b"notes-keep");
    assert_eq!(
        mgr.movie_detail(&movie.id).await.unwrap()["files"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    // Identical stem ambiguity across coexisting video containers must fail closed on rename.
    let ambig = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Ambiguous".into(),
            year: Some(2024),
            external_id: None,
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    let ambig_dir = movie_root.join("Ambiguous (2024)");
    std::fs::create_dir_all(&ambig_dir).unwrap();
    let ambig_mkv = ambig_dir.join("Ambiguous.2024.1080p.WEB-DL.mkv");
    let ambig_mp4 = ambig_dir.join("Ambiguous.2024.1080p.WEB-DL.mp4");
    let ambig_sub = ambig_dir.join("Ambiguous.2024.1080p.WEB-DL.en.srt");
    std::fs::write(&ambig_mkv, b"ambig-mkv").unwrap();
    std::fs::write(&ambig_mp4, b"ambig-mp4").unwrap();
    std::fs::write(&ambig_sub, b"ambig-sub").unwrap();
    let ambig_mkv_id = StorageEngine::inspect_file(&ambig_mkv).unwrap();

    db.insert_media_file(&monarr_db::MediaFileEntry {
        id: "mf-ambig-1".into(),
        catalog_item_id: ambig.id.clone(),
        path: ambig_mkv.clone(),
        size_bytes: ambig_mkv_id.size_bytes,
        dev: ambig_mkv_id.dev,
        ino: ambig_mkv_id.ino,
        quality_label: "WEBDL-1080p".into(),
        score: 100,
        source_info_hash: None,
        imported_at: now,
    })
    .await
    .unwrap();
    db.upsert_media_file_details(&monarr_db::MediaFileDetailsRow {
        media_file_id: "mf-ambig-1".into(),
        node_ids: Vec::new(),
        quality_json: serde_json::to_value(&parsed_hd.quality).unwrap(),
        custom_formats_json: json!([]),
        release_group: None,
        scene_name: Some("Ambiguous.2024.1080p.WEB-DL".into()),
        edition: None,
        languages_json: json!(["English"]),
        original_file_path: None,
        updated_at: now,
    })
    .await
    .unwrap();

    let err = mgr.apply_rename(&ambig.id, false).await.unwrap_err();
    assert!(matches!(err, monarr_core::MonarrError::Policy(_)));
    assert_eq!(std::fs::read(&ambig_mkv).unwrap(), b"ambig-mkv");
    assert_eq!(std::fs::read(&ambig_mp4).unwrap(), b"ambig-mp4");
    assert_eq!(std::fs::read(&ambig_sub).unwrap(), b"ambig-sub");
    let (verified_ambig, mut ambig_handle) = db
        .open_verified_media_file("mf-ambig-1")
        .await
        .unwrap()
        .expect("original ambiguous file must remain readable");
    assert_eq!(verified_ambig.path, ambig_mkv);
    let mut ambig_bytes = Vec::new();
    std::io::Read::read_to_end(&mut ambig_handle, &mut ambig_bytes).unwrap();
    assert_eq!(ambig_bytes, b"ambig-mkv");
}

#[tokio::test]
async fn same_quality_format_upgrade_reopens_without_counting_base_rank() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("monarr.db");
    let tv_root = dir.path().join("media/tv");
    let dl_root = dir.path().join("downloads");
    std::fs::create_dir_all(&tv_root).unwrap();
    std::fs::create_dir_all(&dl_root).unwrap();

    let torznab_app = Router::new().route(
        "/api",
        get(|| async {
            let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Fixture.S01E01.1080p.WEB-DL.DV-NTb</title>
      <link>https://idx.test/dl/upgrade</link>
      <enclosure url="https://idx.test/dl/upgrade" length="2147483648" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="infohash" value="aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111" />
    </item>
    <item>
      <title>Fixture.S01E01.1080p.WEB-DL-OTHER</title>
      <link>https://idx.test/dl/same</link>
      <enclosure url="https://idx.test/dl/same" length="2147483648" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="30" />
      <torznab:attr name="infohash" value="bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222" />
    </item>
    <item>
      <title>Fixture.S01E01.720p.WEB-DL-GRP</title>
      <link>https://idx.test/dl/downgrade</link>
      <enclosure url="https://idx.test/dl/downgrade" length="1073741824" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="40" />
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

    let idx_cfg = IndexerConfig {
        id: "mock-torznab-cf".into(),
        name: "MockTorznabCf".into(),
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

    let open = || {
        let db = Database::open(&db_path).unwrap();
        let events = EventBus::default();
        let indexers =
            IndexerHub::from_configs(std::slice::from_ref(&idx_cfg), db.clone(), events.clone())
                .unwrap();
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                movie_root: dir.path().join("media/movies"),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        (db, mgr)
    };

    let (db, mgr) = open();
    let now = Utc::now();

    monarr_scoring::upsert_canonical_custom_format(
        &db,
        &monarr_scoring::CanonicalCustomFormatRow {
            id: "cf-dv".into(),
            name: "DV".into(),
            kind: MediaKind::Tv,
            include_when_renaming: true,
            specifications: vec![monarr_scoring::CustomFormatSpecification {
                name: "DV".into(),
                negate: false,
                required: true,
                spec: monarr_scoring::CustomFormatSpecKind::ReleaseTitle {
                    pattern: r"(?i)\bDV\b".into(),
                },
            }],
            trash_id: None,
            default_score: Some(100),
            managed_by: "manual".into(),
            trash_scores: BTreeMap::new(),
            updated_at: now,
        },
    )
    .await
    .unwrap();

    let profile = monarr_scoring::ArrQualityProfile {
        id: "cf-upgrade-profile".into(),
        name: "cf-upgrade-profile".into(),
        kind: MediaKind::Tv,
        upgrade_allowed: true,
        cutoff_id: monarr_scoring::ArrQuality::Webdl1080p.sonarr_id(),
        items: vec![
            monarr_scoring::QualityProfileItem {
                id: monarr_scoring::ArrQuality::Webdl720p.sonarr_id(),
                name: Some("WEBDL-720p".into()),
                quality: Some(monarr_scoring::ArrQuality::Webdl720p),
                items: Vec::new(),
                allowed: true,
                min_size: None,
                max_size: None,
                preferred_size: None,
            },
            monarr_scoring::QualityProfileItem {
                id: monarr_scoring::ArrQuality::Webdl1080p.sonarr_id(),
                name: Some("WEBDL-1080p".into()),
                quality: Some(monarr_scoring::ArrQuality::Webdl1080p),
                items: Vec::new(),
                allowed: true,
                min_size: None,
                max_size: None,
                preferred_size: None,
            },
        ],
        min_format_score: 0,
        cutoff_format_score: 200,
        min_upgrade_format_score: 50,
        format_scores: BTreeMap::from([("DV".into(), 100)]),
        language: None,
        source_app: None,
        quality_definitions: Vec::new(),
    };
    monarr_scoring::upsert_canonical_quality_profile(
        &db,
        &monarr_scoring::CanonicalQualityProfileRow {
            id: profile.id.clone(),
            name: profile.name.clone(),
            kind: MediaKind::Tv,
            source_app: None,
            profile,
            trash_id: None,
            score_set: None,
            managed_by: "manual".into(),
            updated_at: now,
        },
    )
    .await
    .unwrap();

    let series = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Fixture".into(),
            year: Some(2024),
            external_id: Some("999002".into()),
            quality_profile: Some("cf-upgrade-profile".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();

    let ep1_id = format!("{}:s01e01", series.id);
    let ep2_id = format!("{}:s01e02", series.id);
    db.upsert_catalog_nodes_batch(&[
        CatalogNode {
            id: ep1_id.clone(),
            catalog_item_id: series.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "At Quality Cutoff Zero CF".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(2)),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({}),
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
            title: "Below Quality Cutoff".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(1)),
            status: NodeStatus::Available,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        },
    ])
    .await
    .unwrap();

    // Legacy local file: combined score 300 (base rank 300 + CF 0) at WEBDL-1080p quality cutoff.
    let ep1_lib_path = tv_root.join("Fixture (2024)/Season 01/Fixture - S01E01 WEBDL-1080p.mkv");
    std::fs::create_dir_all(ep1_lib_path.parent().unwrap()).unwrap();
    std::fs::write(&ep1_lib_path, b"legacy-1080p-zero-cf").unwrap();
    let ep1_disk = StorageEngine::inspect_file(&ep1_lib_path).unwrap();
    db.insert_media_file(&monarr_db::MediaFileEntry {
        id: "mf-legacy-ep1".into(),
        catalog_item_id: series.id.clone(),
        path: ep1_lib_path.clone(),
        size_bytes: ep1_disk.size_bytes,
        dev: ep1_disk.dev,
        ino: ep1_disk.ino,
        quality_label: "WEBDL-1080p".into(),
        score: 300,
        source_info_hash: None,
        imported_at: now,
    })
    .await
    .unwrap();
    db.upsert_media_file_details(&monarr_db::MediaFileDetailsRow {
        media_file_id: "mf-legacy-ep1".into(),
        node_ids: vec![ep1_id.clone()],
        quality_json: serde_json::to_value(&monarr_scoring::QualityModel {
            quality: monarr_scoring::ArrQuality::Webdl1080p,
            revision: monarr_scoring::Revision::default(),
        })
        .unwrap(),
        custom_formats_json: json!([]),
        release_group: Some("OLDGRP".into()),
        scene_name: Some("Fixture.S01E01.1080p.WEB-DL-OLDGRP".into()),
        edition: None,
        languages_json: json!([monarr_scoring::Language::English]),
        original_file_path: Some(
            dl_root
                .join("Fixture.S01E01.1080p.WEB-DL-OLDGRP.mkv")
                .to_string_lossy()
                .to_string(),
        ),
        updated_at: now,
    })
    .await
    .unwrap();

    // Quality-only wanted cutoff view excludes ep1 (at WEBDL-1080p cutoff) and includes ep2.
    let wanted_cutoff = mgr.list_wanted_cutoff(Some(MediaKind::Tv)).await.unwrap();
    let cutoff_items = wanted_cutoff["items"].as_array().unwrap();
    assert_eq!(cutoff_items.len(), 1);
    assert_eq!(cutoff_items[0]["node_id"], ep2_id);

    let assert_upgrade_eligible =
        |report: &monarr_media::sonarr_radarr::InteractiveSearchReport| {
            assert_eq!(report.total_results, 3);
            assert_eq!(report.approved_count, 1);
            let upgrade = report
                .results
                .iter()
                .find(|r| r.candidate.title == "Fixture.S01E01.1080p.WEB-DL.DV-NTb")
                .unwrap();
            assert!(upgrade.approved);
            assert_eq!(upgrade.custom_format_score, 100);
            assert_eq!(upgrade.quality_label, "WEBDL-1080p");
            let same = report
                .results
                .iter()
                .find(|r| r.candidate.title == "Fixture.S01E01.1080p.WEB-DL-OTHER")
                .unwrap();
            assert!(!same.approved);
            assert!(same.rejections.iter().any(|r| {
                r.reason == monarr_scoring::DownloadRejectionReason::CustomFormatScoreNotImproved
            }));
            let downgrade = report
                .results
                .iter()
                .find(|r| r.candidate.title == "Fixture.S01E01.720p.WEB-DL-GRP")
                .unwrap();
            assert!(!downgrade.approved);
            assert!(downgrade
                .rejections
                .iter()
                .any(|r| r.reason == monarr_scoring::DownloadRejectionReason::BetterQualityExists));
        };

    let req = InteractiveSearchRequest {
        node_id: Some(ep1_id.clone()),
        user_invoked: Some(true),
        ..Default::default()
    };
    let before = mgr
        .interactive_search(&series.id, req.clone())
        .await
        .unwrap();
    assert_upgrade_eligible(&before);

    // Reopen file-backed SQLite DB and verify same-quality CF +100 upgrade remains eligible.
    drop((db, mgr));
    let (db, mgr) = open();
    let after = mgr
        .interactive_search(&series.id, req.clone())
        .await
        .unwrap();
    assert_upgrade_eligible(&after);

    // Once the winning CF +100 file is imported, repeated identical gain and downgrades are rejected.
    let winning_src = dl_root.join("Fixture.S01E01.1080p.WEB-DL.DV-NTb.mkv");
    let winning_bytes = b"winning-1080p-dv";
    std::fs::write(&winning_src, winning_bytes).unwrap();
    let imported = mgr
        .import_file_for_item(
            &series.id,
            &winning_src,
            "Fixture.S01E01.1080p.WEB-DL.DV-NTb",
            None,
        )
        .await
        .unwrap();

    let post_import = mgr.interactive_search(&series.id, req).await.unwrap();
    assert_eq!(post_import.total_results, 3);
    assert_eq!(post_import.approved_count, 0);
    let repeated = post_import
        .results
        .iter()
        .find(|r| r.candidate.title == "Fixture.S01E01.1080p.WEB-DL.DV-NTb")
        .unwrap();
    assert!(!repeated.approved);
    assert!(repeated.rejections.iter().any(|r| {
        r.reason == monarr_scoring::DownloadRejectionReason::CustomFormatScoreNotImproved
    }));
    let post_downgrade = post_import
        .results
        .iter()
        .find(|r| r.candidate.title == "Fixture.S01E01.720p.WEB-DL-GRP")
        .unwrap();
    assert!(!post_downgrade.approved);
    assert!(post_downgrade
        .rejections
        .iter()
        .any(|r| r.reason == monarr_scoring::DownloadRejectionReason::BetterQualityExists));
    let active_files = db.list_media_files(Some(series.id.clone())).await.unwrap();
    assert_eq!(active_files.len(), 1);
    assert_eq!(active_files[0].id, imported.media_file_id);
    assert_eq!(active_files[0].size_bytes, winning_bytes.len() as u64);
    let all_files = db
        .list_media_files_including_superseded(Some(series.id))
        .await
        .unwrap();
    assert_eq!(all_files.len(), 2);
    assert!(all_files.iter().any(|f| f.id == "mf-legacy-ep1"));
    assert!(all_files.iter().any(|f| f.id == imported.media_file_id));
    assert!(ep1_lib_path.exists());
}

#[tokio::test]
async fn import_file_for_item_allows_720p_over_1080p_when_profile_ranks_720p_higher() {
    let dir = tempdir().unwrap();
    let tv_root = dir.path().join("tv");
    let dl_root = dir.path().join("downloads");
    std::fs::create_dir_all(&tv_root).unwrap();
    std::fs::create_dir_all(&dl_root).unwrap();

    let db = Database::open(&dir.path().join("720p_first_import.db")).unwrap();
    let events = EventBus::default();
    let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let mgr = MediaManager::new(
        MediaConfig {
            tv_root: tv_root.clone(),
            ..Default::default()
        },
        ImportMode::Copy,
        db.clone(),
        StorageEngine::new(db.clone()),
        indexers,
        router,
        events,
    );
    mgr.set_storage_media_roots(vec![tv_root.clone()]);

    let now = Utc::now();
    let profile = monarr_scoring::ArrQualityProfile {
        id: "tv:720p-first".into(),
        name: "720p-first-import".into(),
        kind: MediaKind::Tv,
        upgrade_allowed: true,
        cutoff_id: monarr_scoring::ArrQuality::Webdl720p.sonarr_id(),
        items: vec![
            monarr_scoring::QualityProfileItem {
                id: monarr_scoring::ArrQuality::Webdl1080p.sonarr_id(),
                name: Some("WEBDL-1080p".into()),
                quality: Some(monarr_scoring::ArrQuality::Webdl1080p),
                items: Vec::new(),
                allowed: true,
                min_size: None,
                max_size: None,
                preferred_size: None,
            },
            monarr_scoring::QualityProfileItem {
                id: monarr_scoring::ArrQuality::Webdl720p.sonarr_id(),
                name: Some("WEBDL-720p".into()),
                quality: Some(monarr_scoring::ArrQuality::Webdl720p),
                items: Vec::new(),
                allowed: true,
                min_size: None,
                max_size: None,
                preferred_size: None,
            },
        ],
        min_format_score: 0,
        cutoff_format_score: 0,
        min_upgrade_format_score: 1,
        format_scores: BTreeMap::new(),
        language: None,
        source_app: None,
        quality_definitions: Vec::new(),
    };
    monarr_scoring::upsert_canonical_quality_profile(
        &db,
        &monarr_scoring::CanonicalQualityProfileRow {
            id: profile.id.clone(),
            name: profile.name.clone(),
            kind: MediaKind::Tv,
            source_app: None,
            profile,
            trash_id: None,
            score_set: None,
            managed_by: "manual".into(),
            updated_at: now,
        },
    )
    .await
    .unwrap();

    let series = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "DownRank".into(),
            year: Some(2024),
            external_id: Some("999003".into()),
            quality_profile: Some("720p-first-import".into()),
            monitored: true,
            root_path: None,
        })
        .await
        .unwrap();
    let ep1_id = format!("{}:s01e01", series.id);
    db.upsert_catalog_node(&CatalogNode {
        id: ep1_id.clone(),
        catalog_item_id: series.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(1),
        secondary_index: Some(1),
        title: "Pilot".into(),
        monitored: true,
        air_or_release_at: Some(now - chrono::Duration::days(3)),
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({ "sonarr_episode_id": 2 }),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();

    // Seed 1080p WEB-DL (below cutoff under 720p-first profile).
    let src_1080 = dl_root.join("DownRank.S01E01.1080p.WEB-DL-GRP.mkv");
    std::fs::write(&src_1080, b"1080p-bytes").unwrap();
    let imp_1080 = mgr
        .import_file_for_item(
            &series.id,
            &src_1080,
            "DownRank.S01E01.1080p.WEB-DL-GRP",
            None,
        )
        .await
        .unwrap();
    assert!(!db.list_catalog_nodes(&series.id).await.unwrap()[0].cutoff_met);

    // Importing higher-ranked 720p WEB-DL succeeds and replaces the 1080p file rather than failing with late downgrade held.
    let src_720 = dl_root.join("DownRank.S01E01.720p.WEB-DL-GRP.mkv");
    std::fs::write(&src_720, b"720p-bytes").unwrap();
    let imp_720 = mgr
        .import_file_for_item(
            &series.id,
            &src_720,
            "DownRank.S01E01.720p.WEB-DL-GRP",
            None,
        )
        .await
        .unwrap();
    assert!(imp_720.dest_path.exists());
    assert!(db.list_catalog_nodes(&series.id).await.unwrap()[0].cutoff_met);
    let active = db.list_media_files(Some(series.id.clone())).await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, imp_720.media_file_id);
    assert_ne!(active[0].id, imp_1080.media_file_id);

    // Lower-ranked 1080p imported while higher-ranked 720p is active must still be held.
    let src_1080_other = dl_root.join("DownRank.S01E01.1080p.WEB-DL-OTHER.mkv");
    std::fs::write(&src_1080_other, b"1080p-other").unwrap();
    let err = mgr
        .import_file_for_item(
            &series.id,
            &src_1080_other,
            "DownRank.S01E01.1080p.WEB-DL-OTHER",
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("late downgrade held"),
        "expected late downgrade held error, got: {err}"
    );
}
