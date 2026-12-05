use chrono::{Duration as ChronoDuration, Utc};
use monarr_arr::domains::{
    chaptarr::ChaptarrDomain, feeds::FeedsDomain, kaizoku::KaizokuDomain, kapowarr::KapowarrDomain,
    lidarr::LidarrDomain, radarr::RadarrDomain, sonarr::SonarrDomain, whisparr::WhisparrDomain,
};
use monarr_arr::lifecycle::cleanuperr::{CleanupActionKind, CleanuperrEngine, HygieneVerdict};
use monarr_arr::ops::dispatcharr::{parse_m3u_playlist, LiveTvEngine};
use monarr_arr::ops::maintainerr::RetentionEngine;
use monarr_arr::ops::notifiarr::NotificationsEngine;
use monarr_arr::ops::seerr::{RequestCatalogProvisioner, RequestsEngine, SubmitRequestInput};
use monarr_arr::ops::tautulli::TelemetryEngine;
use monarr_arr::ops::wizarr::InvitesEngine;
use monarr_arr::policy::recyclarr::PolicySyncEngine;
use monarr_arr::postops::bazarr::BazarrEngine;
use monarr_arr::postops::checkrr::{stream_sha256_file, IntegrityEngine};
use monarr_arr::postops::kometa::CollectionsEngine;
use monarr_arr::postops::tdarr::{cow_output_path, TranscodeActionMode, TranscodeEngine};
use monarr_arr::signal::huntarr::HuntarrEngine;
use monarr_arr::{compute_safety_verdict, ArrEcosystemRegistry};
use monarr_core::config::{
    AdultDomainConfig, CollectionsModuleConfig, HunterModuleConfig, IntegrityModuleConfig,
    InvitesModuleConfig, LiveTvModuleConfig, NotificationsModuleConfig, PolicySyncModuleConfig,
    RequestsModuleConfig, RetentionModuleConfig, TelemetryModuleConfig, TranscodeModuleConfig,
};
use monarr_core::{
    ArrCatalogDomain, CatalogItem, CatalogNode, CatalogNodeKind, EventBus, ExternalIdRef,
    ExternalIdScheme, LiveChannelSpec, MediaKind, NodeStatus, PostImportProcessor,
    ReleaseGateStatus, TransferBackendKind, TransferBinding, TransferBindingState, TransferFile,
    TransferInfo, TransferState,
};
use monarr_db::{Database, MediaFileEntry};
use std::path::{Path, PathBuf};
use tempfile::tempdir;

fn sample_item(id: &str, kind: MediaKind, title: &str) -> CatalogItem {
    let now = Utc::now();
    CatalogItem {
        id: id.into(),
        kind,
        title: title.into(),
        year: Some(2024),
        external_id: Some("tt15239678".into()),
        monitored: true,
        quality_profile: "default".into(),
        root_path: PathBuf::from("/media"),
        status: "wanted".into(),
        metadata_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    }
}

#[test]
fn dissimilar_catalog_domains_execute_distinct_planning_and_gating() {
    // 1. Sonarr: season/episode queries + future air-date release gate
    let tv_item = sample_item("tv-1", MediaKind::Tv, "Severance");
    let nodes = SonarrDomain::build_season_nodes(
        &tv_item.id,
        2,
        &[(
            1,
            "Hello Ms. Cobel".into(),
            Some(Utc::now() + ChronoDuration::days(5)),
        )],
        true,
    );
    assert_eq!(nodes.len(), 2);
    let ep = &nodes[1];
    assert!(matches!(
        SonarrDomain.release_gate(&tv_item, Some(ep)),
        ReleaseGateStatus::Unreleased { .. }
    ));
    let tv_q = SonarrDomain.build_search_queries(
        &tv_item,
        Some(ep),
        &[ExternalIdRef {
            catalog_item_id: tv_item.id.clone(),
            scheme: ExternalIdScheme::Tvdb,
            value: "371980".into(),
        }],
    );
    assert_eq!(tv_q[0].tvdb_id, Some(371980));
    assert_eq!(tv_q[0].season, Some(2));
    assert_eq!(tv_q[0].episode, Some(1));

    // 2. Radarr: edition naming + digital release gate
    let mut mov = sample_item("mov-1", MediaKind::Movie, "Aliens");
    mov.year = Some(1986);
    let rad_path = RadarrDomain.plan_import_path(
        &mov,
        None,
        &PathBuf::from("Aliens.1986.Directors.Cut.2160p.REMUX.mkv"),
        "R2160p-Remux",
    );
    assert!(rad_path.to_string_lossy().contains("Director's Cut"));

    // 3. Lidarr: lossless FLAC evaluation + artist/album path
    let artist = sample_item("mus-1", MediaKind::Music, "Boards of Canada");
    let score = LidarrDomain.evaluate_candidate(
        "Boards.of.Canada.Geogaddi.2002.24bit.FLAC.Log.Cue-GRP",
        "default",
        &artist,
    );
    assert!(score.accepted);

    // 4. Chaptarr (superseding retired Readarr): audiobook M4B narrator layout
    let book = sample_item("bk-1", MediaKind::Audiobook, "Project Hail Mary");
    let book_eval = ChaptarrDomain.evaluate_candidate(
        "Andy.Weir.Project.Hail.Mary.Unabridged.M4B",
        "default",
        &book,
    );
    assert!(book_eval.accepted);

    // 5. Kapowarr: TPB issue-range coverage dedup + ComicInfo.xml
    let comic = sample_item("com-1", MediaKind::Comic, "Saga");
    let tpb_node = CatalogNode {
        id: "tpb-1".into(),
        catalog_item_id: comic.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Edition,
        index_number: Some(1),
        secondary_index: None,
        title: "Vol 1 TPB".into(),
        monitored: true,
        air_or_release_at: None,
        status: NodeStatus::Available,
        cutoff_met: true,
        domain_meta: serde_json::json!({"covers_start": 1, "covers_end": 6}),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    assert_eq!(
        KapowarrDomain::covered_issue_numbers(&[tpb_node]),
        vec![1, 2, 3, 4, 5, 6]
    );
    let xml = KapowarrDomain::render_comic_info_xml(&comic, 1, Some("First Arc"));
    assert!(xml.contains("<Series>Saga</Series>"));
    assert!(xml.contains("<StoryArc>First Arc</StoryArc>"));

    // 6. Kaizoku: Manga vNN query
    let manga = sample_item("mg-1", MediaKind::Manga, "Vagabond");
    let mq = KaizokuDomain.build_search_queries(&manga, None, &[]);
    assert_eq!(mq[0].kind, Some(MediaKind::Manga));

    // 7. Whisparr: privacy isolation validation
    let adult_cfg = AdultDomainConfig::default();
    assert!(WhisparrDomain::validate_isolated_root(
        &adult_cfg,
        &adult_cfg.root_path,
        &[PathBuf::from("./monarr-data/media/movies")]
    ));
    assert!(!WhisparrDomain::validate_isolated_root(
        &adult_cfg,
        &PathBuf::from("./monarr-data/media/movies"),
        &[PathBuf::from("./monarr-data/media/movies")]
    ));

    // 8. Feeds (Pinchflat/Podgrab): Atom/RSS enclosure parsing
    let rss = r#"<rss version="2.0"><channel><item>
        <title>Ep 42 - Rust Systems</title>
        <enclosure url="https://cdn.example/ep42.mp3" length="12345" type="audio/mpeg" />
    </item></channel></rss>"#;
    let parsed = FeedsDomain::parse_feed_xml(rss);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].title, "Ep 42 - Rust Systems");
}

#[tokio::test]
async fn tdarr_hardlink_cow_and_checkrr_and_bazarr_work() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();

    // Create a real MKV-headered file + sidecar .en.srt and a corrupt truncated MKV.
    let good_mkv = dir.path().join("Arrival (2016).mkv");
    std::fs::write(
        &good_mkv,
        [0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05],
    )
    .unwrap();
    let srt = dir.path().join("Arrival (2016).en.srt");
    std::fs::write(&srt, b"1\n00:00:01,000 --> 00:00:02,000\nHello\n").unwrap();

    // Hardlink good_mkv so nlink == 2!
    let seed_link = dir.path().join("seed-Arrival.mkv");
    std::fs::hard_link(&good_mkv, &seed_link).unwrap();

    let bad_mkv = dir.path().join("Corrupt.mkv");
    std::fs::write(&bad_mkv, b"not-an-ebml-header-at-all").unwrap();

    let item = sample_item("mov-arr", MediaKind::Movie, "Arrival");
    db.upsert_catalog_item(&item).await.unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-good".into(),
        catalog_item_id: item.id.clone(),
        path: good_mkv.clone(),
        size_bytes: 9,
        dev: 1,
        ino: 1,
        quality_label: "R2160p-Remux".into(),
        score: 2500,
        source_info_hash: Some("hash1".into()),
        imported_at: Utc::now(),
    })
    .await
    .unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-bad".into(),
        catalog_item_id: item.id.clone(),
        path: bad_mkv.clone(),
        size_bytes: 25,
        dev: 1,
        ino: 2,
        quality_label: "R1080p-WebDl".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    })
    .await
    .unwrap();

    // Bazarr finds existing `en` sidecar on `mf-good`, reports `es` missing.
    let bazarr = BazarrEngine::new(db.clone(), vec!["en".into(), "es".into()]);
    let sub_rep = bazarr.scan_library(true).await.unwrap();
    assert_eq!(sub_rep.scanned_files, 2);
    let good_sub = sub_rep
        .items
        .iter()
        .find(|i| i.media_file_id == "mf-good")
        .unwrap();
    assert_eq!(good_sub.missing_languages, vec!["es".to_string()]);

    // Tdarr enforces hardlink safety invariant: nlink=2 requires copy-on-write and refuses direct in-place check.
    let tdarr = TranscodeEngine::new(TranscodeModuleConfig::default(), db.clone(), events.clone());
    assert!(tdarr
        .check_inode_safety(&compute_safety_verdict(2, false))
        .is_err());
    let tc_rep = tdarr.plan_library_transcodes(Some(true)).await.unwrap();
    let good_job = tc_rep
        .jobs
        .iter()
        .find(|j| j.media_file_id == "mf-good")
        .unwrap();
    assert!(good_job.copy_on_write_required);
    assert_eq!(good_job.status, "planned_copy_on_write");
    let recent_after_tc = events.recent(10);
    assert_eq!(
        recent_after_tc
            .iter()
            .filter(|ev| matches!(
                ev,
                monarr_core::MonarrEvent::PostProcessCompleted {
                    module: monarr_core::ModuleId::Transcode,
                    catalog_item_id,
                    ..
                } if catalog_item_id == "library"
            ))
            .count(),
        1
    );

    // Checkrr detects magic header mismatch on Corrupt.mkv while passing Arrival.
    let checkrr =
        IntegrityEngine::new(IntegrityModuleConfig::default(), db.clone(), events.clone());
    let chk_rep = checkrr.scan_all().await.unwrap();
    assert_eq!(chk_rep.scanned, 2);
    assert_eq!(chk_rep.total_library_files, 2);
    assert_eq!(chk_rep.healthy, 1);
    assert_eq!(chk_rep.corrupt, 1);
    assert!(!chk_rep.truncated);
    let recent_after_chk = events.recent(10);
    assert!(recent_after_chk.iter().any(|ev| matches!(
        ev,
        monarr_core::MonarrEvent::PostProcessCompleted {
            module: monarr_core::ModuleId::Integrity,
            catalog_item_id,
            summary,
            ..
        } if catalog_item_id == "library" && summary.contains("1 healthy, 1 failed")
    )));

    let bounded_rep = checkrr.scan_bounded(Some(1), Some(5_000)).await.unwrap();
    assert_eq!(bounded_rep.scanned, 1);
    assert_eq!(bounded_rep.total_library_files, 2);
    assert!(bounded_rep.truncated);
}

#[tokio::test]
async fn recyclarr_seerr_tautulli_maintainerr_wizarr_dispatcharr_cleanuperr_huntarr_work() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();

    // 1. Recyclarr: dry-run reports drift, apply persists live policy profile.
    let policy = PolicySyncEngine::new(
        PolicySyncModuleConfig::default(),
        db.clone(),
        events.clone(),
    );
    let dry_sync = policy
        .sync_bundle("trash-uhd-remux", Some(true))
        .await
        .unwrap();
    assert!(dry_sync.dry_run);
    assert!(!dry_sync.applied);
    assert!(db
        .get_kv("policy_profile:uhd-remux")
        .await
        .unwrap()
        .is_none());

    let applied = policy
        .sync_bundle("trash-uhd-remux", Some(false))
        .await
        .unwrap();
    assert!(applied.applied);
    assert!(db
        .get_kv("policy_profile:uhd-remux")
        .await
        .unwrap()
        .is_some());

    // 2. Seerr: submit -> approve -> mark fulfilled.
    let seerr = RequestsEngine::new(RequestsModuleConfig::default(), db.clone(), events.clone());
    let req = seerr
        .submit_request(SubmitRequestInput {
            kind: MediaKind::Movie,
            title: "Dune: Part Two".into(),
            external_id: Some("tt15239678".into()),
            requested_by: "alice".into(),
        })
        .await
        .unwrap();
    assert_eq!(req.status, "pending");
    let approved = seerr.approve_request(&req.id).await.unwrap();
    assert_eq!(approved.status, "approved");
    let cat_id = approved.catalog_item_id.clone().unwrap();
    assert_eq!(seerr.mark_fulfilled_for_item(&cat_id).await.unwrap(), 1);

    // 3. Tautulli telemetry + Maintainerr HnR-safe retention.
    let tautulli =
        TelemetryEngine::new(TelemetryModuleConfig::default(), db.clone(), events.clone());
    tautulli
        .record_watch_event(&cat_id, "mf-1", "alice", 1200.0, 1200.0, true)
        .await
        .unwrap();
    let t_sum = tautulli.summary().await.unwrap();
    assert_eq!(t_sum.total_events, 1);
    assert_eq!(t_sum.completed_plays, 1);

    // Old item with HnR lock -> Maintainerr MUST block deletion.
    let old_ts = Utc::now() - ChronoDuration::days(500);
    let locked_item = CatalogItem {
        id: "old-locked".into(),
        kind: MediaKind::Movie,
        title: "Protected Classic".into(),
        year: Some(1999),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: dir.path().to_path_buf(),
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: old_ts,
        updated_at: old_ts,
    };
    db.upsert_catalog_item(&locked_item).await.unwrap();
    db.upsert_transfer_binding(&TransferBinding {
        id: "tb-hnr".into(),
        info_hash: "hnrhash".into(),
        catalog_item_id: locked_item.id.clone(),
        node_ids: vec![],
        indexer_id: Some("ptp".into()),
        release_title: "Protected.Classic.1999.1080p.BluRay".into(),
        grab_score: Some(1500),
        grab_cf_score: 0,
        grab_explanation: serde_json::json!({}),
        state: TransferBindingState::Seeding,
        hnr_protected: true,
        blocklisted: false,
        blocklist_reason: None,
        created_at: old_ts,
        updated_at: old_ts,
    })
    .await
    .unwrap();
    let maintainerr =
        RetentionEngine::new(RetentionModuleConfig::default(), db.clone(), events.clone());
    let ret_rep = maintainerr
        .evaluate_retention(Some(365), Some(true))
        .await
        .unwrap();
    assert_eq!(ret_rep.blocked_by_safety_count, 1);
    assert!(!ret_rep.candidates[0].eligible);

    // 4. Wizarr invites: create -> redeem -> exhaust.
    let wizarr = InvitesEngine::new(InvitesModuleConfig::default(), db.clone());
    let inv = wizarr
        .create_invite("admin", Some(1), Some(24))
        .await
        .unwrap();
    let redeemed = wizarr.redeem_invite(&inv.code).await.unwrap();
    assert_eq!(redeemed.uses, 1);
    assert!(wizarr.redeem_invite(&inv.code).await.is_err());

    // 5. Dispatcharr Live TV M3U + XMLTV.
    let livetv = LiveTvEngine::new(LiveTvModuleConfig::default(), db.clone());
    livetv
        .upsert_channel(LiveChannelSpec {
            id: "ch-101".into(),
            number: 101,
            name: "Monarr Cinema".into(),
            source_url: "http://127.0.0.1:8787/media/stream/1".into(),
            epg_id: Some("monarr.cinema".into()),
        })
        .await
        .unwrap();
    let m3u = livetv.generate_m3u().await.unwrap();
    assert!(m3u.contains("#EXTM3U") && m3u.contains("Monarr Cinema"));
    let xmltv = livetv.generate_xmltv().await.unwrap();
    assert!(xmltv.contains("<tv") && xmltv.contains("monarr.cinema"));

    // 6. Cleanuperr: detects malware file & respects HnR on stalled private transfer.
    let cleanuperr = CleanuperrEngine::default();
    let bad_tr = TransferInfo {
        id: "t-bad".into(),
        info_hash: "badhash".into(),
        name: "Sketchy.Release".into(),
        backend: TransferBackendKind::Qbittorrent,
        state: TransferState::Downloading,
        is_private: false,
        tracker_domain: None,
        tracker_status: None,
        category: None,
        tags: vec![],
        save_path: PathBuf::from("/dl"),
        total_bytes: 100,
        downloaded_bytes: 10,
        uploaded_bytes: 0,
        download_rate_bps: 0,
        upload_rate_bps: 0,
        progress: 0.1,
        ratio: 0.0,
        seed_time_secs: 0,
        added_at: Utc::now() - ChronoDuration::hours(2),
        completed_at: None,
        files: vec![TransferFile {
            path: PathBuf::from("payload.exe"),
            size_bytes: 100,
            progress: 1.0,
            ..Default::default()
        }],
        last_activity_at: None,
        ratio_limit: None,
        seeding_time_limit_mins: None,
        inactive_seeding_time_limit_mins: None,
        client_state: None,
    };
    let hygiene = cleanuperr.evaluate(&[bad_tr], &[], true);
    assert_eq!(hygiene.flagged, 1);
    assert_eq!(
        hygiene.entries[0].verdict,
        HygieneVerdict::MalwareFileDetected
    );

    // 7. Huntarr + Kometa + Notifiarr.
    let huntarr = HuntarrEngine::new(HunterModuleConfig::default(), db.clone(), events.clone());
    let hunt_rep = huntarr.plan_hunt_cycle(true).await.unwrap();
    assert!(!hunt_rep.targets.is_empty());
    let hunt_rep_2 = huntarr.plan_hunt_cycle(true).await.unwrap();
    assert!(hunt_rep_2.cooldown_skipped >= 1);

    let kometa = CollectionsEngine::new(CollectionsModuleConfig::default(), db.clone());
    let cols = kometa.evaluate_collections(None).await.unwrap();
    assert!(!cols.is_empty());

    let notifiarr =
        NotificationsEngine::new(NotificationsModuleConfig::default(), db.clone(), events);
    let dispatched = notifiarr
        .dispatch("discord", "test", "Monarr Test", "Hello", Some(true))
        .await
        .unwrap();
    assert!(dispatched.is_some());
    // Dedup blocks immediate duplicate within dedup_window_secs.
    let dup = notifiarr
        .dispatch("discord", "test", "Monarr Test", "Hello", Some(true))
        .await
        .unwrap();
    assert!(dup.is_none());

    // Registry JSON sanity.
    let json = ArrEcosystemRegistry::ecosystem_json(&[]);
    assert_eq!(json["total_modules"], monarr_core::ModuleId::ALL.len());
}

struct StubProvisioner {
    db: Database,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl RequestCatalogProvisioner for StubProvisioner {
    async fn provision_request(
        &self,
        req: &monarr_core::MediaRequestRecord,
    ) -> monarr_core::Result<String> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let item = CatalogItem {
            id: format!("prov:{}", req.id),
            kind: req.kind,
            title: req.title.clone(),
            year: Some(2016),
            external_id: req.external_id.clone(),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/movies"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        self.db.upsert_catalog_item(&item).await?;
        Ok(item.id)
    }
}

#[tokio::test]
async fn seerr_requests_quota_duplicate_delete_hot_reload_and_provisioner() {
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("seerr_test.db")).unwrap();
    let events = EventBus::default();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let eng = RequestsEngine::new(
        RequestsModuleConfig {
            auto_approve_default: false,
            default_weekly_quota: 1,
            ..Default::default()
        },
        db.clone(),
        events,
    )
    .with_provisioner(std::sync::Arc::new(StubProvisioner {
        db: db.clone(),
        calls: calls.clone(),
    }));

    let r1 = eng
        .submit_request(SubmitRequestInput {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            external_id: Some("tmdb:329865".into()),
            requested_by: "alice".into(),
        })
        .await
        .unwrap();
    assert_eq!(r1.status, "pending");

    // Duplicate rejection against active pending request
    let dup = eng
        .submit_request(SubmitRequestInput {
            kind: MediaKind::Movie,
            title: "arrival".into(),
            external_id: Some("tmdb:329865".into()),
            requested_by: "bob".into(),
        })
        .await;
    assert!(matches!(dup, Err(monarr_core::MonarrError::Policy(_))));

    // Quota exhaustion for alice (limit = 1)
    let over_quota = eng
        .submit_request(SubmitRequestInput {
            kind: MediaKind::Movie,
            title: "Interstellar".into(),
            external_id: Some("tmdb:157336".into()),
            requested_by: "alice".into(),
        })
        .await;
    assert!(matches!(
        over_quota,
        Err(monarr_core::MonarrError::Policy(_))
    ));

    // Hot-reload quota increase unblocks alice cleanly
    eng.update_config(RequestsModuleConfig {
        auto_approve_default: false,
        default_weekly_quota: 5,
        ..Default::default()
    });
    let r2 = eng
        .submit_request(SubmitRequestInput {
            kind: MediaKind::Movie,
            title: "Interstellar".into(),
            external_id: Some("tmdb:157336".into()),
            requested_by: "alice".into(),
        })
        .await
        .unwrap();

    // Approve r1 -> invokes RequestCatalogProvisioner
    let approved = eng.approve_request(&r1.id).await.unwrap();
    assert_eq!(approved.status, "approved");
    assert_eq!(
        approved.catalog_item_id.as_deref(),
        Some(format!("prov:{}", r1.id).as_str())
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Delete r2
    assert!(eng.delete_request(&r2.id).await.unwrap());
    assert!(db.get_media_request(&r2.id).await.unwrap().is_none());
}

#[tokio::test]
async fn recyclarr_upstream_etag_304_diff_and_db_sync() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let has_etag = req
                .to_ascii_lowercase()
                .contains("if-none-match: \"v1-trash\"");
            let resp = if has_etag {
                "HTTP/1.1 304 Not Modified\r\nETag: \"v1-trash\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                let body = serde_json::json!({
                    "revision": "2026.12.99",
                    "sha": "abc123",
                    "custom_formats": [{
                        "name": "DV Boost",
                        "score": 500,
                        "includeCustomFormatWhenRenaming": true,
                        "specifications": [{
                            "name": "DV",
                            "implementation": "ReleaseTitleSpecification",
                            "fields": { "value": "DV" }
                        }]
                    }]
                })
                .to_string();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1-trash\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("recyclarr_test.db")).unwrap();
    let events = EventBus::default();
    let no_proxy_client = reqwest::Client::builder().no_proxy().build().unwrap();
    let policy = PolicySyncEngine::new(PolicySyncModuleConfig::default(), db.clone(), events)
        .with_upstream_base_url(format!("http://{addr}"))
        .with_http_client(no_proxy_client.clone());

    // 1. Dry-run fetches 200 OK, stores ETag, computes diff, leaves custom_formats/quality_profiles empty.
    let dry = policy
        .sync_bundle("trash-uhd-remux", Some(true))
        .await
        .unwrap();
    assert!(!dry.applied);
    assert_eq!(dry.target_revision, "2026.12.99");
    let diff = dry.diff.as_ref().unwrap();
    assert!(diff.added_custom_formats.iter().any(|n| n == "DV Boost"));
    assert_eq!(diff.upstream_etag.as_deref(), Some("\"v1-trash\""));
    assert!(db
        .list_custom_formats(Some(MediaKind::Movie))
        .await
        .unwrap()
        .is_empty());
    assert!(db
        .get_quality_profile_by_name(MediaKind::Movie, "uhd-remux")
        .await
        .unwrap()
        .is_none());

    // 2. Second check sends If-None-Match -> 304 Not Modified, and dry_run=false writes CFs + QualityProfile.
    let live = policy
        .sync_bundle("trash-uhd-remux", Some(false))
        .await
        .unwrap();
    assert!(live.applied);
    assert!(live.diff.as_ref().unwrap().not_modified);
    let state = db
        .get_policy_sync_state("trash-uhd-remux")
        .await
        .unwrap()
        .unwrap();
    assert!(state.last_applied_at.is_some());
    assert_eq!(state.etag.as_deref(), Some("\"v1-trash\""));
    assert!(!db
        .list_custom_formats(Some(MediaKind::Movie))
        .await
        .unwrap()
        .is_empty());
    assert!(db
        .get_quality_profile_by_name(MediaKind::Movie, "uhd-remux")
        .await
        .unwrap()
        .is_some());

    // 3. Fresh DB hitting 200 OK directly writes upstream "DV Boost" CF + "uhd-remux" profile.
    let db2 = Database::open(&dir.path().join("recyclarr_fresh.db")).unwrap();
    let policy2 = PolicySyncEngine::new(
        PolicySyncModuleConfig::default(),
        db2.clone(),
        EventBus::default(),
    )
    .with_upstream_base_url(format!("http://{addr}"))
    .with_http_client(no_proxy_client);
    let applied2 = policy2
        .sync_bundle("trash-uhd-remux", Some(false))
        .await
        .unwrap();
    assert!(applied2.applied);
    assert!(!applied2.diff.as_ref().unwrap().not_modified);
    let cfs2 = db2
        .list_custom_formats(Some(MediaKind::Movie))
        .await
        .unwrap();
    assert!(cfs2.iter().any(|c| c.name == "DV Boost"));
    assert!(db2
        .get_quality_profile_by_name(MediaKind::Movie, "uhd-remux")
        .await
        .unwrap()
        .is_some());

    server.abort();
}

#[tokio::test]
async fn tautulli_sql_summary_and_retain_days_prune() {
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("tautulli_test.db")).unwrap();
    let events = EventBus::default();
    let now = Utc::now();

    let mut item = sample_item("mv-tautulli", MediaKind::Movie, "Dune");
    item.created_at = now;
    item.updated_at = now;
    db.upsert_catalog_item(&item).await.unwrap();

    db.insert_watch_event(&monarr_core::WatchTelemetryEvent {
        id: "we-old".into(),
        catalog_item_id: "mv-tautulli".into(),
        media_file_id: "mf-1".into(),
        profile_name: "alice".into(),
        position_secs: 100.0,
        duration_secs: 100.0,
        completed: true,
        watched_at: now - ChronoDuration::days(60),
    })
    .await
    .unwrap();
    db.insert_watch_event(&monarr_core::WatchTelemetryEvent {
        id: "we-new".into(),
        catalog_item_id: "mv-tautulli".into(),
        media_file_id: "mf-1".into(),
        profile_name: "alice".into(),
        position_secs: 50.0,
        duration_secs: 100.0,
        completed: false,
        watched_at: now - ChronoDuration::hours(2),
    })
    .await
    .unwrap();

    let eng = TelemetryEngine::new(
        TelemetryModuleConfig { retain_days: 30 },
        db.clone(),
        events,
    );
    let sum = eng.summary().await.unwrap();
    assert_eq!(sum.total_events, 2);
    assert_eq!(sum.completed_plays, 1);
    assert_eq!(sum.unique_items_watched, 1);
    assert_eq!(sum.top_users[0].profile_name, "alice");
    assert_eq!(sum.top_users[0].plays, 2);
    assert_eq!(sum.top_items[0].title, "Dune");

    let pruned = eng.prune_expired_events().await.unwrap();
    assert_eq!(pruned, 1);
    let after = eng.summary().await.unwrap();
    assert_eq!(after.total_events, 1);
}

#[tokio::test]
async fn maintainerr_rules_grace_queue_and_safety_fail_closed() {
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("maintainerr_test.db")).unwrap();
    let events = EventBus::default();
    let old = Utc::now() - ChronoDuration::days(90);

    // 1. Safe item (nlink=1, no HnR lock)
    let safe_path = dir.path().join("SafeMovie.mkv");
    std::fs::write(&safe_path, b"video").unwrap();
    let mut safe_item = sample_item("mv-safe", MediaKind::Movie, "Safe Movie");
    safe_item.status = "available".into();
    safe_item.updated_at = old;
    db.upsert_catalog_item(&safe_item).await.unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-safe".into(),
        catalog_item_id: "mv-safe".into(),
        path: safe_path.clone(),
        size_bytes: 5,
        dev: 1,
        ino: 11,
        quality_label: "1080p".into(),
        score: 100,
        source_info_hash: None,
        imported_at: old,
    })
    .await
    .unwrap();

    // 2. Hardlinked item (nlink=2, must fail closed)
    let hl_path = dir.path().join("SeededMovie.mkv");
    let hl_link = dir.path().join("SeededMovie_seed.mkv");
    std::fs::write(&hl_path, b"seeded").unwrap();
    std::fs::hard_link(&hl_path, &hl_link).unwrap();
    let mut hl_item = sample_item("mv-hl", MediaKind::Movie, "Seeded Movie");
    hl_item.status = "available".into();
    hl_item.updated_at = old;
    db.upsert_catalog_item(&hl_item).await.unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-hl".into(),
        catalog_item_id: "mv-hl".into(),
        path: hl_path.clone(),
        size_bytes: 6,
        dev: 1,
        ino: 12,
        quality_label: "1080p".into(),
        score: 100,
        source_info_hash: None,
        imported_at: old,
    })
    .await
    .unwrap();

    let retain = RetentionEngine::new(
        RetentionModuleConfig {
            dry_run: false,
            default_unwatched_days: 30,
            respect_hnr_lock: true,
            respect_hardlinks: true,
            ..Default::default()
        },
        db.clone(),
        events,
    );
    let rule = retain
        .upsert_rule(monarr_db::RetentionRuleRow {
            id: "rule-movies".into(),
            name: "Prune old movies".into(),
            media_kind: MediaKind::Movie,
            min_unwatched_days: 30,
            grace_days: 0,
            respect_hnr_lock: true,
            respect_hardlinks: true,
            dry_run: false,
            enabled: true,
            updated_at: Utc::now(),
        })
        .await
        .unwrap();

    let queued = retain.queue_candidates(&rule.id).await.unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].catalog_item_id, "mv-safe");

    // Force-queue the hardlinked item to verify execution phase also fails closed.
    let now = Utc::now();
    db.upsert_retention_queue_entry(&monarr_db::RetentionQueueRow {
        id: "rq-hl-forced".into(),
        rule_id: rule.id.clone(),
        catalog_item_id: "mv-hl".into(),
        title: "Seeded Movie".into(),
        status: "queued".into(),
        queued_at: old,
        eligible_at: now - ChronoDuration::minutes(1),
        verdict_json: serde_json::json!({}),
        updated_at: now,
    })
    .await
    .unwrap();

    let exec = retain.execute_due_queue(Some(false)).await.unwrap();
    assert_eq!(exec["pruned"], 1);
    assert_eq!(exec["blocked"], 1);
    assert!(!safe_path.exists());
    assert!(hl_path.exists());
    assert!(hl_link.exists());
}

#[tokio::test]
async fn bazarr_sidecar_ext_strip_embedded_mkv_mp4_probe_and_opensubtitles_mock() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("bazarr_test.db")).unwrap();
    let bazarr_plain = BazarrEngine::new(db.clone(), vec!["en".into()]);

    // 1. Extension-strip fix: "Movie.srt" must NOT parse "srt" as language; forced.en -> "en" + forced.
    let mv_dir = dir.path().join("sidecar");
    std::fs::create_dir_all(&mv_dir).unwrap();
    let mv_path = mv_dir.join("Movie.mkv");
    std::fs::write(&mv_path, b"not-mkv").unwrap();
    std::fs::write(
        mv_dir.join("Movie.srt"),
        b"1\n00:00:01,000 --> 00:00:02,000\nhi",
    )
    .unwrap();
    std::fs::write(
        mv_dir.join("Movie.forced.en.srt"),
        b"1\n00:00:01,000 --> 00:00:02,000\nhi",
    )
    .unwrap();
    let sidecars = bazarr_plain.detect_sidecars("mf-side", &mv_path);
    assert!(sidecars.iter().any(|t| t.language == "und"));
    assert!(sidecars.iter().any(|t| t.language == "en" && t.forced));
    assert!(!sidecars.iter().any(|t| t.language == "srt"));

    // 2. Pure-Rust MKV embedded subtitle probe: EBML header + TrackEntry (TrackType=0x11, Language="eng").
    let mkv_path = dir.path().join("sample.mkv");
    let mut track_payload = Vec::new();
    track_payload.extend_from_slice(&[0x83, 0x81, 0x11]); // TrackType = subtitle (0x11)
    track_payload.extend_from_slice(&[0x22, 0xB5, 0x9C, 0x83]); // Language, len 3
    track_payload.extend_from_slice(b"eng");
    let mut mkv_bytes = vec![0x1A, 0x45, 0xDF, 0xA3, 0x80]; // EBML magic
    mkv_bytes.push(0xAE); // TrackEntry
    mkv_bytes.push(0x80 | (track_payload.len() as u8));
    mkv_bytes.extend_from_slice(&track_payload);
    std::fs::write(&mkv_path, &mkv_bytes).unwrap();
    let mkv_tracks = BazarrEngine::probe_embedded_subtitle_languages("mf-mkv", &mkv_path);
    assert_eq!(mkv_tracks.len(), 1);
    assert_eq!(mkv_tracks[0].language, "en");
    assert_eq!(mkv_tracks[0].provider.as_deref(), Some("embedded"));

    // 3. Pure-Rust MP4 embedded subtitle probe: ftyp + moov -> trak -> mdia -> mdhd ("spa") + hdlr ("sbtl").
    fn mp4_box(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        out
    }
    let mut mdhd_payload = vec![0u8; 24];
    // Encode "spa": 's'-0x60=19, 'p'-0x60=16, 'a'-0x60=1
    let packed: u16 = (19 << 10) | (16 << 5) | 1;
    mdhd_payload[20..22].copy_from_slice(&packed.to_be_bytes());
    let mut hdlr_payload = vec![0u8; 16];
    hdlr_payload[8..12].copy_from_slice(b"sbtl");
    let mut mdia_payload = mp4_box(b"mdhd", &mdhd_payload);
    mdia_payload.extend_from_slice(&mp4_box(b"hdlr", &hdlr_payload));
    let trak = mp4_box(b"trak", &mp4_box(b"mdia", &mdia_payload));
    let moov = mp4_box(b"moov", &trak);
    let mut mp4_bytes = mp4_box(b"ftyp", b"isom\0\0\0\0");
    mp4_bytes.extend_from_slice(&moov);
    let mp4_path = dir.path().join("sample.mp4");
    std::fs::write(&mp4_path, &mp4_bytes).unwrap();
    let mp4_tracks = BazarrEngine::probe_embedded_subtitle_languages("mf-mp4", &mp4_path);
    assert_eq!(mp4_tracks.len(), 1);
    assert_eq!(mp4_tracks[0].language, "es");

    // 4. OpenSubtitles v1 mock fetch writes sidecar without touching video bytes.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let first_line = req.lines().next().unwrap_or("");
            let (ctype, body) = if first_line.starts_with("GET /subtitles") {
                (
                    "application/json",
                    serde_json::json!({
                        "data": [{ "attributes": { "files": [{ "file_id": 42 }] } }]
                    })
                    .to_string(),
                )
            } else if first_line.starts_with("POST /download") {
                (
                    "application/json",
                    serde_json::json!({ "link": "/dl/42.srt" }).to_string(),
                )
            } else {
                (
                    "text/plain",
                    "1\n00:00:01,000 --> 00:00:02,000\nBonjour\n".to_string(),
                )
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let os_engine = BazarrEngine::new(db, vec!["fr".into()])
        .with_api_key(Some("os-test-key".into()))
        .with_api_base_url(format!("http://{addr}"))
        .with_http_client(reqwest::Client::builder().no_proxy().build().unwrap());
    let video_dir = dir.path().join("os_video");
    std::fs::create_dir_all(&video_dir).unwrap();
    let video_file = video_dir.join("Amelie.mkv");
    std::fs::write(&video_file, b"untouched-video-bytes").unwrap();

    let fetched = os_engine
        .fetch_missing_for_file("mf-os", &video_file, "Amelie", false)
        .await
        .unwrap();
    assert_eq!(fetched, vec!["fr".to_string()]);
    assert_eq!(
        std::fs::read_to_string(video_dir.join("Amelie.fr.srt")).unwrap(),
        "1\n00:00:01,000 --> 00:00:02,000\nBonjour\n"
    );
    assert_eq!(
        std::fs::read(&video_file).unwrap(),
        b"untouched-video-bytes"
    );

    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn tdarr_execute_transcode_cow_hardlink_safe_inplace_and_block() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("tdarr_exec.db")).unwrap();
    let events = EventBus::default();

    // Executable stub ffmpeg that writes dummy bytes to its last CLI argument.
    let stub_ffmpeg = dir.path().join("stub_ffmpeg.sh");
    std::fs::write(
        &stub_ffmpeg,
        "#!/bin/sh\neval out=\\${$#}\nprintf 'TRANSCODED-HEVC-PAYLOAD' > \"$out\"\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&stub_ffmpeg).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&stub_ffmpeg, perms).unwrap();

    // 1. Hardlinked file (nlink == 2) -> CopyOnWrite preserves original inode & seed bytes.
    let lib_mkv = dir.path().join("BladeRunner.mkv");
    let seed_mkv = dir.path().join("seed-BladeRunner.mkv");
    std::fs::write(&lib_mkv, b"ORIGINAL-SEED-BYTES").unwrap();
    std::fs::hard_link(&lib_mkv, &seed_mkv).unwrap();
    let orig_ino = std::fs::metadata(&lib_mkv).unwrap().ino();
    assert_eq!(std::fs::metadata(&lib_mkv).unwrap().nlink(), 2);

    // 2. Unlinked standalone file (nlink == 1) -> SafeInPlace atomic replace.
    let standalone_mkv = dir.path().join("Standalone.mkv");
    std::fs::write(&standalone_mkv, b"OLD-STANDALONE-BYTES").unwrap();

    let item = sample_item("mv-tdarr", MediaKind::Movie, "Blade Runner");
    db.upsert_catalog_item(&item).await.unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-hl".into(),
        catalog_item_id: item.id.clone(),
        path: lib_mkv.clone(),
        size_bytes: 19,
        dev: 1,
        ino: orig_ino,
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    })
    .await
    .unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-single".into(),
        catalog_item_id: item.id.clone(),
        path: standalone_mkv.clone(),
        size_bytes: 20,
        dev: 1,
        ino: 99,
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    })
    .await
    .unwrap();

    let tdarr = TranscodeEngine::new(
        TranscodeModuleConfig {
            dry_run: true,
            target_codec: "hevc".into(),
            copy_on_write_on_hardlink: true,
            respect_hnr_lock: true,
        },
        db.clone(),
        events.clone(),
    );
    let plan = tdarr.plan_library_transcodes(Some(true)).await.unwrap();
    let hl_job = plan
        .jobs
        .iter()
        .find(|j| j.media_file_id == "mf-hl")
        .unwrap()
        .clone();
    let single_job = plan
        .jobs
        .iter()
        .find(|j| j.media_file_id == "mf-single")
        .unwrap()
        .clone();

    // Dry-run does not spawn or write output, and updates postprocess_jobs status.
    let expected_cow = cow_output_path(&lib_mkv);
    let dry_out = tdarr
        .execute_transcode_job(&hl_job, Some(&stub_ffmpeg), None)
        .await
        .unwrap();
    assert!(dry_out.dry_run);
    assert!(!dry_out.executed);
    assert_eq!(dry_out.mode, TranscodeActionMode::CopyOnWrite);
    assert_eq!(dry_out.output_path, expected_cow);
    assert!(!expected_cow.exists());
    let db_jobs = db
        .list_postprocess_jobs(Some(item.id.clone()))
        .await
        .unwrap();
    assert_eq!(
        db_jobs.iter().find(|r| r.id == hl_job.id).unwrap().status,
        "dry_run_copy_on_write"
    );

    // Live CoW transcode creates `<stem>.transcoded.<ext>` on a new inode and keeps original seed intact.
    let cow_out = tdarr
        .execute_transcode_job(&hl_job, Some(&stub_ffmpeg), Some(false))
        .await
        .unwrap();
    assert!(!cow_out.dry_run);
    assert!(cow_out.executed);
    assert_eq!(cow_out.mode, TranscodeActionMode::CopyOnWrite);
    assert_eq!(cow_out.output_path, expected_cow);
    assert!(expected_cow.exists());
    assert_eq!(
        std::fs::read(&expected_cow).unwrap(),
        b"TRANSCODED-HEVC-PAYLOAD"
    );
    assert_eq!(std::fs::metadata(&lib_mkv).unwrap().ino(), orig_ino);
    assert_eq!(std::fs::metadata(&seed_mkv).unwrap().ino(), orig_ino);
    assert_ne!(std::fs::metadata(&expected_cow).unwrap().ino(), orig_ino);
    assert_eq!(std::fs::read(&seed_mkv).unwrap(), b"ORIGINAL-SEED-BYTES");

    // Live SafeInPlace atomically replaces standalone file.
    let single_out = tdarr
        .execute_transcode_job(&single_job, Some(&stub_ffmpeg), Some(false))
        .await
        .unwrap();
    assert_eq!(single_out.mode, TranscodeActionMode::SafeInPlace);
    assert_eq!(
        std::fs::read(&standalone_mkv).unwrap(),
        b"TRANSCODED-HEVC-PAYLOAD"
    );
    assert!(!dir.path().join("Standalone.tmp.mkv").exists());

    // Block mode when copy_on_write_on_hardlink == false refuses execution.
    let strict_tdarr = TranscodeEngine::new(
        TranscodeModuleConfig {
            dry_run: false,
            target_codec: "hevc".into(),
            copy_on_write_on_hardlink: false,
            respect_hnr_lock: true,
        },
        db,
        events,
    );
    let err = strict_tdarr
        .execute_transcode_job(&hl_job, Some(&stub_ffmpeg), Some(false))
        .await
        .unwrap_err();
    assert!(matches!(err, monarr_core::MonarrError::Policy(_)));
    assert_eq!(std::fs::read(&seed_mkv).unwrap(), b"ORIGINAL-SEED-BYTES");
}

#[tokio::test]
async fn checkrr_streaming_sha256_and_ffprobe_graceful_fallback() {
    use sha2::Digest;

    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("checkrr_exec.db")).unwrap();
    let events = EventBus::default();

    // > 256 KiB MKV file (300 KiB) so streaming reads across multiple 64 KiB chunks.
    let large_mkv = dir.path().join("LargeStream.mkv");
    let mut bytes = vec![0x1A, 0x45, 0xDF, 0xA3];
    for i in 4..(300 * 1024) {
        bytes.push((i % 251) as u8);
    }
    std::fs::write(&large_mkv, &bytes).unwrap();

    let expected_hex = {
        let mut h = sha2::Sha256::new();
        h.update(&bytes);
        let d = h.finalize();
        let mut s = String::with_capacity(64);
        for b in d {
            use std::fmt::Write as _;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    };

    let streamed_hex = stream_sha256_file(&large_mkv).unwrap();
    assert_eq!(streamed_hex, expected_hex);

    let item = sample_item("mv-chk", MediaKind::Movie, "Large Stream");
    db.upsert_catalog_item(&item).await.unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-large".into(),
        catalog_item_id: item.id,
        path: large_mkv.clone(),
        size_bytes: bytes.len() as u64,
        dev: 1,
        ino: 101,
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    })
    .await
    .unwrap();

    let checkrr = IntegrityEngine::new(IntegrityModuleConfig::default(), db, events);
    let detailed = checkrr
        .scan_detailed(
            None,
            None,
            Some(Path::new("/nonexistent/monarr-missing-ffprobe")),
            true,
        )
        .await
        .unwrap();
    assert_eq!(detailed.report.scanned, 1);
    assert_eq!(detailed.report.healthy, 1);
    assert_eq!(
        detailed.entries[0].probe.probe_method,
        "magic_tail_fallback"
    );
    assert!(!detailed.entries[0].probe.ffprobe_available);
    assert_eq!(
        detailed.entries[0].probe.sha256.as_deref(),
        Some(expected_hex.as_str())
    );
}

#[tokio::test]
async fn kometa_mock_plex_collection_sync_honors_dry_run_and_token_header() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let req_count = Arc::new(AtomicUsize::new(0));
    let recorded_reqs = Arc::new(Mutex::new(Vec::<String>::new()));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn({
        let req_count = Arc::clone(&req_count);
        let recorded_reqs = Arc::clone(&recorded_reqs);
        async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                req_count.fetch_add(1, Ordering::SeqCst);
                recorded_reqs.lock().unwrap().push(req.clone());

                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.starts_with("GET /library/sections/1/all") {
                    (
                        "200 OK",
                        serde_json::json!({
                            "MediaContainer": {
                                "Metadata": [
                                    { "ratingKey": "777", "title": "Dune: Part Two" }
                                ]
                            }
                        })
                        .to_string(),
                    )
                } else if first_line.starts_with("PUT /library/sections/1/all") {
                    ("200 OK", "{}".to_string())
                } else {
                    ("404 Not Found", "{}".to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        }
    });

    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("kometa_sync.db")).unwrap();
    let mut item = sample_item("mv-kometa", MediaKind::Movie, "Dune: Part Two");
    item.quality_profile = "uhd-remux".into();
    db.upsert_catalog_item(&item).await.unwrap();

    let kometa = CollectionsEngine::new(CollectionsModuleConfig::default(), db)
        .with_http_client(reqwest::Client::builder().no_proxy().build().unwrap());
    let plex_url = format!("http://{addr}");

    // 1. Dry-run skips all HTTP requests to Plex.
    let dry = kometa
        .sync_collections_to_plex(&plex_url, "secret-plex-tok", 1, Some(true))
        .await
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.collections_synced, 0);
    assert_eq!(req_count.load(Ordering::SeqCst), 0);

    // 2. Live sync sends GET + PUT with X-Plex-Token header (never in URL query).
    let live = kometa
        .sync_collections_to_plex(&plex_url, "secret-plex-tok", 1, Some(false))
        .await
        .unwrap();
    assert!(!live.dry_run);
    assert_eq!(live.collections_synced, 2); // 4K / UHD Movies + Missing / Wanted Movies
    assert_eq!(live.items_tagged, 2);
    assert_eq!(req_count.load(Ordering::SeqCst), 3);

    let reqs = recorded_reqs.lock().unwrap();
    assert!(reqs
        .iter()
        .any(|r| r.starts_with("PUT /library/sections/1/all")));
    for r in reqs.iter() {
        assert!(r
            .to_ascii_lowercase()
            .contains("x-plex-token: secret-plex-tok"));
        let first_line = r.lines().next().unwrap_or("");
        assert!(!first_line.contains("secret-plex-tok"));
    }

    server.abort();
}

#[tokio::test]
async fn wizarr_invite_redemption_quota_and_expiry_enforcement() {
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("wizarr_test.db")).unwrap();
    let wizarr = InvitesEngine::new(InvitesModuleConfig::default(), db.clone());

    // 1. Valid multi-use invite redemption + quota exhaustion.
    let inv = wizarr
        .create_invite("admin", Some(2), Some(24))
        .await
        .unwrap();
    let r1 = wizarr
        .redeem_invite_for_user(&inv.code, "alice", "alice@example.org")
        .await
        .unwrap();
    assert_eq!(r1.invite.uses, 1);
    assert_eq!(r1.remaining_uses, 1);
    assert_eq!(r1.username, "alice");

    let r2 = wizarr
        .redeem_invite_for_user(&inv.code, "bob", "bob@example.org")
        .await
        .unwrap();
    assert_eq!(r2.invite.uses, 2);
    assert_eq!(r2.remaining_uses, 0);

    let exhausted = wizarr
        .redeem_invite_for_user(&inv.code, "charlie", "charlie@example.org")
        .await
        .unwrap_err();
    assert!(matches!(exhausted, monarr_core::MonarrError::Policy(_)));
    assert_eq!(wizarr.list_redemptions().await.unwrap().len(), 2);

    // 2. Expired invite rejection.
    let expired_rec = monarr_core::InviteRecord {
        id: "inv-expired".into(),
        code: "EXPIRED1".into(),
        created_by: "admin".into(),
        expires_at: Some(Utc::now() - ChronoDuration::minutes(5)),
        max_uses: 5,
        uses: 0,
    };
    let mut all = wizarr.list_invites().await.unwrap();
    all.push(expired_rec);
    db.set_kv("wizarr_invites", &serde_json::to_value(&all).unwrap())
        .await
        .unwrap();

    let exp_err = wizarr
        .redeem_invite_for_user("EXPIRED1", "dave", "dave@example.org")
        .await
        .unwrap_err();
    assert!(matches!(exp_err, monarr_core::MonarrError::Policy(_)));
}

#[test]
fn dispatcharr_m3u_playlist_parsing_and_unsafe_scheme_filtering() {
    let playlist = "\
#EXTM3U
#EXTINF:-1 tvg-id=\"bbc1.uk\" tvg-name=\"BBC One, HD\" tvg-logo=\"https://cdn.example/bbc1.png\" tvg-chno=\"101\" group-title=\"UK\",BBC One HD
#EXTVLCOPT:http-user-agent=Monarr/1.0
https://stream.example.com/bbc1/live.m3u8
#EXTINF:-1 tvg-id=\"local.bad\" tvg-logo=\"javascript:alert(1)\" group-title=\"Evil\",Local File Exploit
file:///etc/passwd
#EXTINF:-1 tvg-id=\"xss.bad\" group-title=\"Evil\",JS Scheme
javascript:alert(1)
#EXTINF:-1 tvg-id=\"good.http\" group-title=\"News\",World News
http://10.0.0.5:8080/live/news.ts
";

    let parsed = parse_m3u_playlist(playlist);
    assert_eq!(parsed.len(), 2);

    assert_eq!(parsed[0].tvg_id.as_deref(), Some("bbc1.uk"));
    assert_eq!(parsed[0].tvg_name.as_deref(), Some("BBC One, HD"));
    assert_eq!(
        parsed[0].tvg_logo.as_deref(),
        Some("https://cdn.example/bbc1.png")
    );
    assert_eq!(parsed[0].tvg_chno, Some(101));
    assert_eq!(parsed[0].group_title.as_deref(), Some("UK"));
    assert_eq!(parsed[0].display_name, "BBC One HD");
    assert_eq!(
        parsed[0].stream_url,
        "https://stream.example.com/bbc1/live.m3u8"
    );

    assert_eq!(parsed[1].tvg_id.as_deref(), Some("good.http"));
    assert_eq!(parsed[1].stream_url, "http://10.0.0.5:8080/live/news.ts");
}

#[test]
fn cleanuperr_hnr_and_category_allowlist_fail_closed_execution_plan() {
    let engine = CleanuperrEngine::default();
    let old = Utc::now() - ChronoDuration::hours(3);

    let make_tr = |hash: &str, name: &str, cat: Option<&str>, is_priv: bool| TransferInfo {
        id: hash.into(),
        info_hash: hash.into(),
        name: name.into(),
        backend: TransferBackendKind::Qbittorrent,
        state: TransferState::Downloading,
        is_private: is_priv,
        tracker_domain: None,
        tracker_status: None,
        category: cat.map(ToOwned::to_owned),
        tags: vec![],
        save_path: PathBuf::from("/dl"),
        total_bytes: 1000,
        downloaded_bytes: 200,
        uploaded_bytes: 0,
        download_rate_bps: 0,
        upload_rate_bps: 0,
        progress: 0.2,
        ratio: 0.0,
        seed_time_secs: 0,
        added_at: old,
        completed_at: None,
        files: vec![],
        last_activity_at: None,
        ratio_limit: None,
        seeding_time_limit_mins: None,
        inactive_seeding_time_limit_mins: None,
        client_state: None,
    };

    // 1. HnR-protected malware transfer (even in allowed category) -> MUST refuse removal.
    let mut hnr_malware = make_tr("h-hnr-mal", "Private.Malware", Some("movies"), true);
    hnr_malware.files.push(TransferFile {
        path: PathBuf::from("setup.exe"),
        size_bytes: 10,
        progress: 1.0,
        ..Default::default()
    });

    // 2. Non-HnR malware in allowed category -> BlocklistAndRemove (destructive=true).
    let mut pub_malware = make_tr("h-pub-mal", "Public.Malware", Some("movies"), false);
    pub_malware.files.push(TransferFile {
        path: PathBuf::from("crack.bat"),
        size_bytes: 10,
        progress: 1.0,
        ..Default::default()
    });

    // 3. Non-HnR unregistered in allowed category -> ReannounceOrPrune (destructive=true).
    let mut pub_unreg = make_tr("h-pub-unreg", "Public.Unreg", Some("tv"), false);
    pub_unreg.tracker_status = Some("torrent unregistered".into());

    // 4. Non-HnR malware in disallowed category ("music-permaseed") -> MUST refuse removal.
    let mut disallowed_cat = make_tr(
        "h-disallowed",
        "OtherCat.Malware",
        Some("music-permaseed"),
        false,
    );
    disallowed_cat.files.push(TransferFile {
        path: PathBuf::from("bad.ps1"),
        size_bytes: 10,
        progress: 1.0,
        ..Default::default()
    });

    let transfers = [hnr_malware, pub_malware, pub_unreg, disallowed_cat];
    let allowed = vec!["movies".to_string(), "tv".to_string()];

    // Dry-run report refuses ALL destructive actions.
    let dry_report = engine.evaluate(&transfers, &[], true);
    let dry_plan = engine.build_execution_plan(&dry_report, &allowed);
    assert_eq!(dry_plan.destructive_count, 0);
    assert_eq!(dry_plan.refused_count, 4);
    assert!(dry_plan.actions.iter().all(|a| !a.destructive));

    // Live report executes only allowed non-HnR entries, refusing HnR and disallowed categories.
    let live_report = engine.evaluate(&transfers, &[], false);
    let live_plan = engine.build_execution_plan(&live_report, &allowed);
    assert_eq!(live_plan.destructive_count, 2);
    assert_eq!(live_plan.refused_count, 2);

    let act_hnr = live_plan
        .actions
        .iter()
        .find(|a| a.info_hash == "h-hnr-mal")
        .unwrap();
    assert!(!act_hnr.destructive);
    assert_eq!(act_hnr.action, CleanupActionKind::KeepForHnr);

    let act_disallowed = live_plan
        .actions
        .iter()
        .find(|a| a.info_hash == "h-disallowed")
        .unwrap();
    assert!(!act_disallowed.destructive);
    assert_eq!(
        act_disallowed.action,
        CleanupActionKind::SkipDisallowedCategory
    );

    let act_pub_mal = live_plan
        .actions
        .iter()
        .find(|a| a.info_hash == "h-pub-mal")
        .unwrap();
    assert!(act_pub_mal.destructive);
    assert_eq!(act_pub_mal.action, CleanupActionKind::BlocklistAndRemove);

    let act_pub_unreg = live_plan
        .actions
        .iter()
        .find(|a| a.info_hash == "h-pub-unreg")
        .unwrap();
    assert!(act_pub_unreg.destructive);
    assert_eq!(act_pub_unreg.action, CleanupActionKind::ReannounceOrPrune);
}
