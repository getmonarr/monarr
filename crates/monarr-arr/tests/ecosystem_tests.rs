use chrono::{Duration as ChronoDuration, Utc};
use monarr_arr::domains::{
    chaptarr::ChaptarrDomain, feeds::FeedsDomain, kaizoku::KaizokuDomain, kapowarr::KapowarrDomain,
    lidarr::LidarrDomain, radarr::RadarrDomain, sonarr::SonarrDomain, whisparr::WhisparrDomain,
};
use monarr_arr::lifecycle::cleanuperr::{CleanuperrEngine, HygieneVerdict};
use monarr_arr::ops::dispatcharr::LiveTvEngine;
use monarr_arr::ops::maintainerr::RetentionEngine;
use monarr_arr::ops::notifiarr::NotificationsEngine;
use monarr_arr::ops::seerr::{RequestCatalogProvisioner, RequestsEngine, SubmitRequestInput};
use monarr_arr::ops::tautulli::TelemetryEngine;
use monarr_arr::ops::wizarr::InvitesEngine;
use monarr_arr::policy::recyclarr::PolicySyncEngine;
use monarr_arr::postops::bazarr::BazarrEngine;
use monarr_arr::postops::checkrr::IntegrityEngine;
use monarr_arr::postops::kometa::CollectionsEngine;
use monarr_arr::postops::tdarr::TranscodeEngine;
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
use std::path::PathBuf;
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
        }],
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
    assert!(matches!(over_quota, Err(monarr_core::MonarrError::Policy(_))));

    // Hot-reload quota increase unblocks alice cleanly
    eng.update_config(RequestsModuleConfig {
        auto_approve_default: false,
        default_weekly_quota: 5,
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
    assert_eq!(approved.catalog_item_id.as_deref(), Some(format!("prov:{}", r1.id).as_str()));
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
            let has_etag = req.to_ascii_lowercase().contains("if-none-match: \"v1-trash\"");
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
    let policy = PolicySyncEngine::new(
        PolicySyncModuleConfig::default(),
        db.clone(),
        events,
    )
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
    assert!(db.list_custom_formats(Some(MediaKind::Movie)).await.unwrap().is_empty());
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
    let state = db.get_policy_sync_state("trash-uhd-remux").await.unwrap().unwrap();
    assert!(state.last_applied_at.is_some());
    assert_eq!(state.etag.as_deref(), Some("\"v1-trash\""));
    assert!(!db.list_custom_formats(Some(MediaKind::Movie)).await.unwrap().is_empty());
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
    let cfs2 = db2.list_custom_formats(Some(MediaKind::Movie)).await.unwrap();
    assert!(cfs2.iter().any(|c| c.name == "DV Boost"));
    assert!(db2
        .get_quality_profile_by_name(MediaKind::Movie, "uhd-remux")
        .await
        .unwrap()
        .is_some());

    server.abort();
}
