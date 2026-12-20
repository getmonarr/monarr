use chrono::{Duration as ChronoDuration, Utc};
use monarr_arr::domains::{feeds::FeedsDomain, radarr::RadarrDomain, sonarr::SonarrDomain};
use monarr_arr::ops::dispatcharr::{parse_m3u_playlist, LiveTvEngine};
use monarr_arr::ops::maintainerr::RetentionEngine;
use monarr_arr::ops::notifiarr::NotificationsEngine;
use monarr_arr::ops::seerr::{RequestCatalogProvisioner, RequestsEngine, SubmitRequestInput};
use monarr_arr::policy::recyclarr::PolicySyncEngine;
use monarr_arr::postops::checkrr::{stream_sha256_file, IntegrityEngine};
use monarr_arr::postops::kometa::CollectionsEngine;
use monarr_arr::postops::tdarr::{cow_output_path, TranscodeActionMode, TranscodeEngine};
use monarr_arr::{compute_safety_verdict, ArrEcosystemRegistry};
use monarr_core::config::{
    CollectionsModuleConfig, IntegrityModuleConfig, LiveTvModuleConfig, NotificationsModuleConfig,
    PolicySyncModuleConfig, RequestsModuleConfig, RetentionModuleConfig, TranscodeModuleConfig,
};
use monarr_core::{
    ArrCatalogDomain, CatalogItem, EventBus, ExternalIdRef, ExternalIdScheme, LiveChannelSpec,
    MediaKind, PostImportProcessor, ReleaseGateStatus, TransferBinding, TransferBindingState,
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

    // 3. Feeds (Pinchflat/Podgrab): Atom/RSS enclosure parsing
    let rss = r#"<rss version="2.0"><channel><item>
        <title>Ep 42 - Rust Systems</title>
        <enclosure url="https://cdn.example/ep42.mp3" length="12345" type="audio/mpeg" />
    </item></channel></rss>"#;
    let parsed = FeedsDomain::parse_feed_xml(rss);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].title, "Ep 42 - Rust Systems");
}

#[tokio::test]
async fn tdarr_hardlink_cow_and_checkrr_work() {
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

    let mut item = sample_item("mov-arr", MediaKind::Movie, "Arrival");
    item.root_path = dir.path().to_path_buf();
    let good_identity = monarr_storage::StorageEngine::inspect_file(&good_mkv).unwrap();
    let bad_identity = monarr_storage::StorageEngine::inspect_file(&bad_mkv).unwrap();
    db.upsert_catalog_item(&item).await.unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-good".into(),
        catalog_item_id: item.id.clone(),
        path: good_mkv.clone(),
        size_bytes: good_identity.size_bytes,
        dev: good_identity.dev,
        ino: good_identity.ino,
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
        size_bytes: bad_identity.size_bytes,
        dev: bad_identity.dev,
        ino: bad_identity.ino,
        quality_label: "R1080p-WebDl".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    })
    .await
    .unwrap();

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
    assert_eq!(good_job.status, "planned");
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
        0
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
async fn recyclarr_seerr_maintainerr_dispatcharr_kometa_notifiarr_work() {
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
    assert_eq!(seerr.mark_fulfilled_for_item(&cat_id).await.unwrap(), 0);
    let path = dir.path().join("movie.mkv");
    std::fs::write(&path, b"fixture").unwrap();
    let identity = monarr_storage::StorageEngine::inspect_file(&path).unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-1".into(),
        catalog_item_id: cat_id.clone(),
        path,
        dev: identity.dev,
        ino: identity.ino,
        size_bytes: identity.size_bytes,
        quality_label: "WEBDL-1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    })
    .await
    .unwrap();
    assert_eq!(seerr.mark_fulfilled_for_item(&cat_id).await.unwrap(), 1);

    // 3. Core DB watch telemetry + Maintainerr HnR-safe retention.
    db.insert_watch_event(&monarr_core::WatchTelemetryEvent {
        id: "we-1".into(),
        catalog_item_id: cat_id.clone(),
        media_file_id: "mf-1".into(),
        profile_name: "alice".into(),
        position_secs: 1200.0,
        duration_secs: 1200.0,
        completed: true,
        watched_at: Utc::now(),
    })
    .await
    .unwrap();
    let t_sum = db.watch_telemetry_summary(50).await.unwrap();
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
    let locked_file = dir.path().join("Protected.Classic.1999.1080p.mkv");
    std::fs::write(&locked_file, b"classic-video").unwrap();
    let locked_meta = std::fs::metadata(&locked_file).unwrap();
    #[cfg(unix)]
    let (locked_dev, locked_ino) = {
        use std::os::unix::fs::MetadataExt;
        (locked_meta.dev(), locked_meta.ino())
    };
    #[cfg(not(unix))]
    let (locked_dev, locked_ino) = (0u64, 0u64);
    db.insert_media_file(&MediaFileEntry {
        id: "mf-old-locked".into(),
        catalog_item_id: locked_item.id.clone(),
        path: locked_file,
        size_bytes: locked_meta.len(),
        dev: locked_dev,
        ino: locked_ino,
        quality_label: "1080p".into(),
        score: 1500,
        source_info_hash: Some("hnrhash".into()),
        imported_at: old_ts,
    })
    .await
    .unwrap();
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

    // 4. Dispatcharr Live TV M3U + XMLTV.
    let livetv = LiveTvEngine::new(LiveTvModuleConfig::default(), db.clone());
    livetv
        .upsert_channel(LiveChannelSpec {
            id: "ch-101".into(),
            number: 101,
            name: "Monarr Cinema".into(),
            source_url: "http://stream.example.com/media/stream/1".into(),
            epg_id: Some("monarr.cinema".into()),
        })
        .await
        .unwrap();
    let m3u = livetv.generate_m3u().await.unwrap();
    assert!(m3u.contains("#EXTM3U") && m3u.contains("Monarr Cinema"));
    let xmltv = livetv.generate_xmltv().await.unwrap();
    assert!(xmltv.contains("<tv") && xmltv.contains("monarr.cinema"));

    // 5. Kometa + Notifiarr.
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
    use monarr_core::{MonarrError, Result as CoreResult, ScheduledWriteGate};
    use monarr_db::{DelayProfileRow, PolicySyncStateRow};
    use monarr_scoring::{
        list_canonical_custom_formats, list_canonical_quality_profiles, load_item_tags_conn,
        upsert_canonical_custom_format, upsert_canonical_quality_profile, CanonicalCustomFormatRow,
        DelayProfile,
    };
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct DenyWriteGate;
    impl ScheduledWriteGate for DenyWriteGate {
        fn check_write_authority<'a>(
            &'a self,
            action: &'a str,
            _kind: Option<MediaKind>,
        ) -> Pin<Box<dyn Future<Output = CoreResult<()>> + Send + 'a>> {
            Box::pin(async move {
                Err(MonarrError::Policy(format!(
                    "read-only mode active; '{action}' denied"
                )))
            })
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let fail_unconditional = Arc::new(AtomicBool::new(false));
    let fail_flag = Arc::clone(&fail_unconditional);
    let server_v2_mode = Arc::new(AtomicBool::new(false));
    let server_v2_flag = Arc::clone(&server_v2_mode);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let fail_refetch = fail_flag.load(Ordering::SeqCst);
            let serve_v2 = server_v2_flag.load(Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let has_etag = req
                    .to_ascii_lowercase()
                    .contains("if-none-match: \"v1-trash\"");
                let resp = if fail_refetch && !has_etag {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else if serve_v2 {
                    let body = serde_json::json!({
                        "revision": "2026.12.99-v2",
                        "sha": "def456",
                        "custom_formats": [{
                            "name": "DV Boost",
                            "score": 999,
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
                } else if has_etag {
                    "HTTP/1.1 304 Not Modified\r\nETag: \"v1-trash\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else if fail_refetch {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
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
            });
        }
    });

    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("recyclarr_test.db")).unwrap();
    let events = EventBus::default();
    let no_proxy_client = reqwest::Client::builder().no_proxy().build().unwrap();
    let policy = PolicySyncEngine::new(PolicySyncModuleConfig::default(), db.clone(), events)
        .with_upstream_base_url(format!("http://{addr}"))
        .with_http_client(no_proxy_client.clone());

    // 1. Dry-run fetches 200 OK, stores materialized pin ONLY, leaves active tables empty.
    let dry = policy
        .sync_bundle("trash-uhd-remux", Some(true))
        .await
        .unwrap();
    assert!(!dry.applied);
    assert_eq!(dry.target_revision, "2026.12.99");
    let diff = dry.diff.as_ref().unwrap();
    assert!(diff.added_custom_formats.iter().any(|n| n == "DV Boost"));
    assert_eq!(diff.upstream_etag.as_deref(), Some("\"v1-trash\""));
    assert!(diff.local_preview_revision.is_some());
    assert!(dry
        .review_id
        .as_deref()
        .is_some_and(monarr_scoring::is_hex64));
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
    let pin = db
        .get_policy_sync_pin("bundle:trash-uhd-remux")
        .await
        .unwrap()
        .expect("preview must pin upstream snapshot");
    assert_eq!(pin["upstream_revision"], "2026.12.99");
    assert!(pin["applied_revision"].is_null());
    assert_eq!(
        pin["snapshot_json"]["review_id"],
        serde_json::json!(dry.review_id)
    );

    // 2. Follow-up apply sends If-None-Match -> 304 Not Modified, hydrates "DV Boost" + "2026.12.99"
    //    from the materialized pin (NO silent preset fallback), commits atomically in one TX.
    let live = policy
        .sync_bundle_reviewed(
            "trash-uhd-remux",
            Some(false),
            monarr_arr::policy::recyclarr::PolicyReviewExpectation {
                expected_review_id: dry.review_id.clone(),
                expected_preview_revision: dry.local_preview_revision.clone(),
                expected_content_digest: dry.content_digest.clone(),
                require_explicit_token: true,
            },
        )
        .await
        .unwrap();
    assert!(live.applied);
    assert_eq!(live.target_revision, "2026.12.99");
    assert!(live.diff.as_ref().unwrap().not_modified);
    let state = db
        .get_policy_sync_state("trash-uhd-remux")
        .await
        .unwrap()
        .unwrap();
    assert!(state.last_applied_at.is_some());
    assert_eq!(state.etag.as_deref(), Some("\"v1-trash\""));
    let cfs = db
        .list_custom_formats(Some(MediaKind::Movie))
        .await
        .unwrap();
    assert!(cfs.iter().any(|c| c.name == "DV Boost"));
    let qps = list_canonical_quality_profiles(&db, Some(MediaKind::Movie))
        .await
        .unwrap();
    let qp = qps.iter().find(|p| p.name == "uhd-remux").unwrap();
    assert_eq!(
        qp.profile.format_scores.get("trash:movie:dv-boost"),
        Some(&500)
    );
    let applied_pin = db
        .get_policy_sync_pin("bundle:trash-uhd-remux")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(applied_pin["applied_revision"], "2026.12.99");
    assert!(!db
        .list_policy_revision_history("bundle:trash-uhd-remux", 10)
        .await
        .unwrap()
        .is_empty());

    // 3. Manual 304 without valid unapplied pin rejects without refetching; scheduled sync recovers via 1 refetch.
    let db_refetch = Database::open(&dir.path().join("recyclarr_refetch.db")).unwrap();
    db_refetch
        .upsert_policy_sync_state(&PolicySyncStateRow {
            bundle_id: "trash-uhd-remux".into(),
            etag: Some("\"v1-trash\"".into()),
            upstream_sha: None,
            last_checked_at: Utc::now(),
            last_applied_at: None,
            last_diff_json: serde_json::json!({}),
        })
        .await
        .unwrap();
    let pol_refetch = PolicySyncEngine::new(
        PolicySyncModuleConfig::default(),
        db_refetch.clone(),
        EventBus::default(),
    )
    .with_upstream_base_url(format!("http://{addr}"))
    .with_http_client(no_proxy_client.clone());
    let manual_no_pin = pol_refetch
        .sync_bundle("trash-uhd-remux", Some(false))
        .await
        .unwrap_err();
    assert!(
        manual_no_pin.to_string().contains("preview"),
        "{manual_no_pin}"
    );
    assert!(db_refetch
        .list_custom_formats(Some(MediaKind::Movie))
        .await
        .unwrap()
        .is_empty());
    let recovered = pol_refetch
        .sync_bundle_scheduled("trash-uhd-remux", Some(false))
        .await
        .unwrap();
    assert_eq!(recovered.target_revision, "2026.12.99");
    assert!(!recovered.diff.as_ref().unwrap().not_modified);
    assert!(db_refetch
        .list_custom_formats(Some(MediaKind::Movie))
        .await
        .unwrap()
        .iter()
        .any(|c| c.name == "DV Boost"));

    // Scheduled mode with failed unconditional refetch holds fail-closed without preset substitution.
    let db_hold = Database::open(&dir.path().join("recyclarr_hold.db")).unwrap();
    db_hold
        .upsert_policy_sync_state(&PolicySyncStateRow {
            bundle_id: "trash-uhd-remux".into(),
            etag: Some("\"v1-trash\"".into()),
            upstream_sha: None,
            last_checked_at: Utc::now(),
            last_applied_at: None,
            last_diff_json: serde_json::json!({}),
        })
        .await
        .unwrap();
    fail_unconditional.store(true, Ordering::SeqCst);
    let pol_hold = PolicySyncEngine::new(
        PolicySyncModuleConfig::default(),
        db_hold.clone(),
        EventBus::default(),
    )
    .with_upstream_base_url(format!("http://{addr}"))
    .with_http_client(no_proxy_client.clone());
    assert!(pol_hold
        .sync_bundle_scheduled("trash-uhd-remux", Some(false))
        .await
        .is_err());
    assert!(db_hold
        .list_custom_formats(Some(MediaKind::Movie))
        .await
        .unwrap()
        .is_empty());
    fail_unconditional.store(false, Ordering::SeqCst);

    // 4. Mid-write transaction failure rolls back all partial table writes and retains prior policy across restart.
    let mid_path = dir.path().join("recyclarr_mid_tx.db");
    {
        let db_mid = Database::open(&mid_path).unwrap();
        let builtin_pol = PolicySyncEngine::new(
            PolicySyncModuleConfig {
                source_repo: "builtin".into(),
                ..Default::default()
            },
            db_mid.clone(),
            EventBus::default(),
        );
        let init_prev = builtin_pol
            .sync_bundle("trash-uhd-remux", Some(true))
            .await
            .unwrap();
        assert!(db_mid
            .get_policy_sync_pin("bundle:trash-uhd-remux")
            .await
            .unwrap()
            .is_some());
        let init_applied = builtin_pol
            .sync_bundle_reviewed(
                "trash-uhd-remux",
                Some(false),
                monarr_arr::policy::recyclarr::PolicyReviewExpectation {
                    expected_review_id: init_prev.review_id.clone(),
                    expected_preview_revision: init_prev.local_preview_revision.clone(),
                    expected_content_digest: init_prev.content_digest.clone(),
                    require_explicit_token: true,
                },
            )
            .await
            .unwrap();
        assert_eq!(init_applied.target_revision, "2026.12.01");

        let net_pol = PolicySyncEngine::new(
            PolicySyncModuleConfig::default(),
            db_mid.clone(),
            EventBus::default(),
        )
        .with_upstream_base_url(format!("http://{addr}"))
        .with_http_client(no_proxy_client.clone());
        let net_prev = net_pol
            .sync_bundle("trash-uhd-remux", Some(true))
            .await
            .unwrap();

        db_mid
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER w08_fail_mid_tx BEFORE INSERT ON kv_settings
                     WHEN NEW.key != 'claim_revision_clock:v1'
                     BEGIN
                         SELECT RAISE(ABORT, 'injected mid-tx failure');
                     END;",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

        let err = net_pol
            .sync_bundle_reviewed(
                "trash-uhd-remux",
                Some(false),
                monarr_arr::policy::recyclarr::PolicyReviewExpectation {
                    expected_review_id: net_prev.review_id,
                    expected_preview_revision: net_prev.local_preview_revision,
                    expected_content_digest: net_prev.content_digest,
                    require_explicit_token: true,
                },
            )
            .await
            .expect_err("mid-tx trigger failure must abort policy sync cleanly");
        assert!(err.to_string().contains("injected mid-tx failure"), "{err}");
    }
    let reopened = Database::open(&mid_path).unwrap();
    assert!(!reopened
        .list_custom_formats(Some(MediaKind::Movie))
        .await
        .unwrap()
        .iter()
        .any(|c| c.name == "DV Boost"));
    let bundles_after = reopened.list_policy_bundles().await.unwrap();
    let uhd_bundle = bundles_after
        .iter()
        .find(|b| b.id == "trash-uhd-remux")
        .unwrap();
    assert_eq!(uhd_bundle.revision, "2026.12.01");

    // 5. Concurrent local edit after 200 preview rejects stale 304 apply, and user-owned CF collision refuses overwrite.
    let db_conc = Database::open(&dir.path().join("recyclarr_concurrent.db")).unwrap();
    let pol_conc = PolicySyncEngine::new(
        PolicySyncModuleConfig::default(),
        db_conc.clone(),
        EventBus::default(),
    )
    .with_upstream_base_url(format!("http://{addr}"))
    .with_http_client(no_proxy_client.clone());
    pol_conc
        .sync_bundle("trash-uhd-remux", Some(true))
        .await
        .unwrap();
    let mut user_qp = monarr_scoring::ArrQualityProfile::preset("uhd-remux", MediaKind::Movie);
    user_qp.id = "user:movie:uhd-remux".into();
    upsert_canonical_quality_profile(
        &db_conc,
        &monarr_scoring::CanonicalQualityProfileRow {
            id: user_qp.id.clone(),
            name: "Local Edited Profile".into(),
            kind: MediaKind::Movie,
            source_app: None,
            profile: user_qp,
            trash_id: None,
            score_set: None,
            managed_by: "user".into(),
            updated_at: Utc::now(),
        },
    )
    .await
    .unwrap();
    let conc_err = pol_conc
        .sync_bundle("trash-uhd-remux", Some(false))
        .await
        .expect_err("concurrent local edit after 200 preview must block 304 apply");
    assert!(
        conc_err.to_string().contains("changed locally"),
        "{conc_err}"
    );

    let db_user_cf = Database::open(&dir.path().join("recyclarr_user_cf.db")).unwrap();
    upsert_canonical_custom_format(
        &db_user_cf,
        &CanonicalCustomFormatRow {
            id: "cf:user:dv-boost".into(),
            name: "DV Boost".into(),
            kind: MediaKind::Movie,
            include_when_renaming: false,
            specifications: Vec::new(),
            trash_id: None,
            default_score: Some(999),
            managed_by: "user".into(),
            trash_scores: BTreeMap::new(),
            updated_at: Utc::now(),
        },
    )
    .await
    .unwrap();
    let pol_user_cf = PolicySyncEngine::new(
        PolicySyncModuleConfig::default(),
        db_user_cf.clone(),
        EventBus::default(),
    )
    .with_upstream_base_url(format!("http://{addr}"))
    .with_http_client(no_proxy_client.clone());
    let user_err = pol_user_cf
        .sync_bundle("trash-uhd-remux", Some(true))
        .await
        .expect_err("must refuse overwriting user-owned custom format");
    assert!(user_err.to_string().contains("user-owned"), "{user_err}");
    let kept_cfs = list_canonical_custom_formats(&db_user_cf, Some(MediaKind::Movie))
        .await
        .unwrap();
    assert_eq!(kept_cfs.len(), 1);
    assert_eq!(kept_cfs[0].managed_by, "user");
    assert_eq!(kept_cfs[0].default_score, Some(999));

    // 5b. Codex review guards on sync_bundle: changed 200 after v1 preview (even w/ same ETag),
    //     displaced concurrent previews (T1 -> T2) + kv_settings policy_profile:* invalidation + reopen parity.
    let db_codex = Database::open(&dir.path().join("recyclarr_codex.db")).unwrap();
    let pol_codex = PolicySyncEngine::new(
        PolicySyncModuleConfig::default(),
        db_codex.clone(),
        EventBus::default(),
    )
    .with_upstream_base_url(format!("http://{addr}"))
    .with_http_client(no_proxy_client.clone());
    let t1 = pol_codex
        .sync_bundle("trash-uhd-remux", Some(true))
        .await
        .unwrap();
    let t2 = pol_codex
        .sync_bundle("trash-uhd-remux", Some(true))
        .await
        .unwrap();
    assert_ne!(t1.review_id, t2.review_id);

    // T1 (displaced) and omitted token (require_explicit_token=true) fail before mutation.
    let disp_err = pol_codex
        .sync_bundle_reviewed(
            "trash-uhd-remux",
            Some(false),
            monarr_arr::policy::recyclarr::PolicyReviewExpectation {
                expected_review_id: t1.review_id.clone(),
                expected_preview_revision: t1.local_preview_revision.clone(),
                expected_content_digest: t1.content_digest.clone(),
                require_explicit_token: true,
            },
        )
        .await
        .unwrap_err();
    assert!(
        disp_err.to_string().contains("replaced or stale"),
        "{disp_err}"
    );
    let missing_tok_err = pol_codex
        .sync_bundle_reviewed(
            "trash-uhd-remux",
            Some(false),
            monarr_arr::policy::recyclarr::PolicyReviewExpectation {
                require_explicit_token: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        missing_tok_err.to_string().contains("re-preview"),
        "{missing_tok_err}"
    );
    assert!(db_codex
        .list_custom_formats(Some(MediaKind::Movie))
        .await
        .unwrap()
        .is_empty());

    // Changed 200 payload (even with identical ETag "v1-trash") must reject without overwriting pin or DB!
    server_v2_mode.store(true, Ordering::SeqCst);
    let changed_200 = pol_codex
        .sync_bundle_reviewed(
            "trash-uhd-remux",
            Some(false),
            monarr_arr::policy::recyclarr::PolicyReviewExpectation {
                expected_review_id: t2.review_id.clone(),
                expected_preview_revision: t2.local_preview_revision.clone(),
                expected_content_digest: t2.content_digest.clone(),
                require_explicit_token: true,
            },
        )
        .await
        .unwrap_err();
    assert!(
        changed_200
            .to_string()
            .contains("upstream policy content changed"),
        "{changed_200}"
    );
    let pin_unchanged = db_codex
        .get_policy_sync_pin("bundle:trash-uhd-remux")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pin_unchanged["upstream_revision"], "2026.12.99");
    assert_eq!(
        pin_unchanged["snapshot_json"]["review_id"],
        serde_json::json!(t2.review_id)
    );
    assert!(pin_unchanged["applied_revision"].is_null());

    // Re-preview v2, edit kv_settings policy_profile:* locally, verify local-edit rejection, then re-preview + apply.
    let v2_prev = pol_codex
        .sync_bundle("trash-uhd-remux", Some(true))
        .await
        .unwrap();
    assert_eq!(v2_prev.target_revision, "2026.12.99-v2");
    db_codex
        .set_kv(
            "policy_profile:movie:custom",
            &serde_json::json!({"override": true}),
        )
        .await
        .unwrap();
    let kv_edit_err = pol_codex
        .sync_bundle_reviewed(
            "trash-uhd-remux",
            Some(false),
            monarr_arr::policy::recyclarr::PolicyReviewExpectation {
                expected_review_id: v2_prev.review_id.clone(),
                expected_preview_revision: v2_prev.local_preview_revision.clone(),
                expected_content_digest: v2_prev.content_digest.clone(),
                require_explicit_token: true,
            },
        )
        .await
        .unwrap_err();
    assert!(
        kv_edit_err.to_string().contains("changed locally"),
        "{kv_edit_err}"
    );

    let v2_final = pol_codex
        .sync_bundle("trash-uhd-remux", Some(true))
        .await
        .unwrap();
    let v2_applied = pol_codex
        .sync_bundle_reviewed(
            "trash-uhd-remux",
            Some(false),
            monarr_arr::policy::recyclarr::PolicyReviewExpectation {
                expected_review_id: v2_final.review_id.clone(),
                expected_preview_revision: v2_final.local_preview_revision.clone(),
                expected_content_digest: v2_final.content_digest.clone(),
                require_explicit_token: true,
            },
        )
        .await
        .unwrap();
    assert!(v2_applied.applied);
    drop(pol_codex);
    drop(db_codex);
    let reopened_codex = Database::open(&dir.path().join("recyclarr_codex.db")).unwrap();
    let reopened_pin = reopened_codex
        .get_policy_sync_pin("bundle:trash-uhd-remux")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reopened_pin["applied_revision"], "2026.12.99-v2");
    assert_eq!(
        reopened_pin["snapshot_json"]["review_id"],
        serde_json::json!(v2_final.review_id)
    );
    let reopened_qps = list_canonical_quality_profiles(&reopened_codex, Some(MediaKind::Movie))
        .await
        .unwrap();
    assert_eq!(
        reopened_qps[0]
            .profile
            .format_scores
            .get("trash:movie:dv-boost"),
        Some(&999)
    );
    server_v2_mode.store(false, Ordering::SeqCst);

    // 6. Read-only write gate + omitted dry_run resolution + unified tag source across TV/movie/music/book.
    assert!(!PolicySyncEngine::resolve_effective_preview(None, false));
    assert!(PolicySyncEngine::resolve_effective_preview(None, true));
    let db_ro = Database::open(&dir.path().join("recyclarr_ro.db")).unwrap();
    let pol_ro = PolicySyncEngine::new(
        PolicySyncModuleConfig {
            dry_run: false,
            ..Default::default()
        },
        db_ro.clone(),
        EventBus::default(),
    )
    .with_upstream_base_url(format!("http://{addr}"))
    .with_http_client(no_proxy_client.clone())
    .with_write_gate(Arc::new(DenyWriteGate));
    assert!(pol_ro
        .sync_bundle("trash-uhd-remux", Some(true))
        .await
        .is_ok());
    let ro_err = pol_ro
        .sync_bundle("trash-uhd-remux", None)
        .await
        .expect_err("omitted dry_run with default dry_run=false must be denied by read-only gate");
    assert!(ro_err.to_string().contains("read-only"), "{ro_err}");
    let ro_sched = pol_ro
        .sync_bundle_scheduled("trash-uhd-remux", Some(false))
        .await
        .expect_err("scheduled auto-apply must be denied when ScheduledWriteGate refuses");
    assert!(ro_sched.to_string().contains("read-only"), "{ro_sched}");

    let pol_sched_ok = PolicySyncEngine::new(
        PolicySyncModuleConfig::default(),
        db_ro.clone(),
        EventBus::default(),
    )
    .with_upstream_base_url(format!("http://{addr}"))
    .with_http_client(no_proxy_client);
    let sched_ok = pol_sched_ok
        .sync_bundle_scheduled("trash-uhd-remux", Some(false))
        .await
        .unwrap();
    assert!(sched_ok.applied);

    for kind in [
        MediaKind::Tv,
        MediaKind::Movie,
        MediaKind::Music,
        MediaKind::Book,
    ] {
        let tagged = DelayProfile {
            id: format!("dp:{}:tagged", kind.as_str()),
            name: "Tagged Delay".into(),
            kind,
            enable_usenet: true,
            enable_torrent: true,
            preferred_protocol: "usenet".into(),
            usenet_delay_mins: 0,
            torrent_delay_mins: 180,
            order: 0,
            bypass_if_highest_quality: false,
            bypass_if_above_custom_format_score: false,
            minimum_custom_format_score: 0,
            tags: vec!["slow-seed".into()],
        };
        let default = DelayProfile {
            id: format!("dp:{}:default", kind.as_str()),
            name: "Default Delay".into(),
            kind,
            enable_usenet: true,
            enable_torrent: true,
            preferred_protocol: "usenet".into(),
            usenet_delay_mins: 0,
            torrent_delay_mins: 15,
            order: 1,
            bypass_if_highest_quality: false,
            bypass_if_above_custom_format_score: false,
            minimum_custom_format_score: 0,
            tags: Vec::new(),
        };
        db_ro
            .upsert_delay_profile(&DelayProfileRow {
                id: tagged.id.clone(),
                name: tagged.name.clone(),
                kind,
                order_index: 0,
                profile_json: serde_json::to_value(&tagged).unwrap(),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();
        db_ro
            .upsert_delay_profile(&DelayProfileRow {
                id: default.id.clone(),
                name: default.name.clone(),
                kind,
                order_index: 1,
                profile_json: serde_json::to_value(&default).unwrap(),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();
        let all_dps = db_ro.list_delay_profiles(Some(kind)).await.unwrap();
        let parsed: Vec<DelayProfile> = all_dps
            .into_iter()
            .filter_map(|r| serde_json::from_value(r.profile_json).ok())
            .collect();
        assert_eq!(
            DelayProfile::best_for_tags(&parsed, &["SLOW-SEED".into()]).torrent_delay_mins,
            180
        );
        assert_eq!(
            DelayProfile::best_for_tags(&parsed, &[]).torrent_delay_mins,
            15
        );
    }
    let mut tagged_book = sample_item("w08-book-tagged", MediaKind::Book, "Slow Book");
    tagged_book.metadata_json = serde_json::json!({"tags": ["wrong-tag"]});
    db_ro.upsert_catalog_item(&tagged_book).await.unwrap();
    db_ro
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO tags (id, label) VALUES ('tag-slow', 'slow-seed')",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO catalog_tags (catalog_item_id, tag_id) VALUES ('w08-book-tagged', 'tag-slow')",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let tags = load_item_tags_conn(conn, "w08-book-tagged")?;
            assert_eq!(tags, vec!["slow-seed".to_string()]);
            Ok(())
        })
        .await
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn watch_telemetry_sql_summary_and_retain_days_prune() {
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("telemetry_test.db")).unwrap();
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

    let sum = db.watch_telemetry_summary(50).await.unwrap();
    assert_eq!(sum.total_events, 2);
    assert_eq!(sum.completed_plays, 1);
    assert_eq!(sum.unique_items_watched, 1);
    assert_eq!(sum.top_users[0].0, "alice");
    assert_eq!(sum.top_users[0].1, 2);
    assert_eq!(sum.top_items[0].1, "Dune");

    let pruned = db
        .prune_watch_events_older_than(now - ChronoDuration::days(30))
        .await
        .unwrap();
    assert_eq!(pruned, 1);
    let after = db.watch_telemetry_summary(50).await.unwrap();
    assert_eq!(after.total_events, 1);
}

async fn retention_fixture(
    rule_preview: bool,
) -> (
    tempfile::TempDir,
    Database,
    RetentionEngine,
    RetentionModuleConfig,
    monarr_db::RetentionRuleRow,
) {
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
    safe_item.root_path = dir.path().to_path_buf();
    let identity = monarr_storage::StorageEngine::inspect_file(&safe_path).unwrap();
    db.upsert_catalog_item(&safe_item).await.unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-safe".into(),
        catalog_item_id: "mv-safe".into(),
        path: safe_path.clone(),
        size_bytes: 5,
        dev: identity.dev,
        ino: identity.ino,
        quality_label: "1080p".into(),
        score: 100,
        source_info_hash: None,
        imported_at: old,
    })
    .await
    .unwrap();

    let cfg = RetentionModuleConfig {
        auto_execute_due: true,
        dry_run: false,
        recycle_dir: Some(dir.path().join("recycle")),
        default_unwatched_days: 30,
        respect_hnr_lock: true,
        respect_hardlinks: true,
        ..Default::default()
    };
    let retain = RetentionEngine::new(cfg.clone(), db.clone(), events);
    let rule = retain
        .upsert_rule(monarr_db::RetentionRuleRow {
            id: "rule-movies".into(),
            name: "Prune old movies".into(),
            media_kind: MediaKind::Movie,
            min_unwatched_days: 30,
            grace_days: 0,
            respect_hnr_lock: true,
            respect_hardlinks: true,
            dry_run: rule_preview,
            enabled: true,
            updated_at: Utc::now(),
        })
        .await
        .unwrap();

    (dir, db, retain, cfg, rule)
}

/// Queue rows, active media rows, the catalog item and the recycle receipt.
async fn retention_state(engine: &RetentionEngine, db: &Database, key: &str) -> serde_json::Value {
    serde_json::json!([
        engine.list_queue(None).await.unwrap(),
        db.list_media_files(None).await.unwrap(),
        db.get_catalog_item("mv-safe").await.unwrap(),
        db.get_kv(key).await.unwrap(),
    ])
}

#[tokio::test]
async fn maintainerr_rules_grace_queue_and_safety_fail_closed() {
    let (dir, db, retain, _, rule) = retention_fixture(false).await;
    let old = Utc::now() - ChronoDuration::days(90);
    let safe_path = dir.path().join("SafeMovie.mkv");
    // 2. Hardlinked item (nlink=2, must fail closed)
    let hl_path = dir.path().join("SeededMovie.mkv");
    let hl_link = dir.path().join("SeededMovie_seed.mkv");
    std::fs::write(&hl_path, b"seeded").unwrap();
    std::fs::hard_link(&hl_path, &hl_link).unwrap();
    let mut hl_item = sample_item("mv-hl", MediaKind::Movie, "Seeded Movie");
    hl_item.status = "available".into();
    hl_item.updated_at = old;
    hl_item.root_path = dir.path().to_path_buf();
    let identity = monarr_storage::StorageEngine::inspect_file(&hl_path).unwrap();
    db.upsert_catalog_item(&hl_item).await.unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-hl".into(),
        catalog_item_id: "mv-hl".into(),
        path: hl_path.clone(),
        size_bytes: 6,
        dev: identity.dev,
        ino: identity.ino,
        quality_label: "1080p".into(),
        score: 100,
        source_info_hash: None,
        imported_at: old,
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

    assert!(retain.execute_due_queue(Some(false)).await.is_err());
    let prev = retain.execute_due_queue(None).await.unwrap();
    let exec = retain
        .execute_due_queue_reviewed(
            Some(false),
            prev["review_digest"].as_str(),
            prev["policy_digest"].as_str(),
        )
        .await
        .unwrap();
    assert_eq!(exec["pruned"], 1, "{exec}");
    assert_eq!(exec["blocked"], 1);
    assert!(!safe_path.exists());
    assert!(hl_path.exists());
    assert!(hl_link.exists());
}

#[tokio::test]
async fn maintainerr_rules_automation_respects_each_preview_and_revocation() {
    for case in [
        "rule-preview",
        "global-preview",
        "disabled",
        "revised",
        "no-auto",
        "blocked-directory",
    ] {
        let (dir, db, engine, mut cfg, mut rule) = retention_fixture(case == "rule-preview").await;
        let source = dir.path().join("SafeMovie.mkv");
        let recycle = dir.path().join("recycle");
        let queued = engine.queue_candidates(&rule.id).await.unwrap();
        assert_eq!(queued.len(), 1);
        match case {
            "disabled" => {
                rule.enabled = false;
                engine.upsert_rule(rule).await.unwrap();
            }
            "revised" => {
                rule.min_unwatched_days += 1;
                engine.upsert_rule(rule).await.unwrap();
            }
            "global-preview" => cfg.dry_run = true,
            "no-auto" => cfg.auto_execute_due = false,
            "blocked-directory" => std::fs::write(&recycle, b"occupied").unwrap(),
            _ => {}
        }
        engine.update_config(cfg);
        engine.run_retention_tick().await;
        if case != "no-auto" {
            let preview = engine.execute_due_queue(None).await.unwrap();
            let explicit = engine
                .execute_due_queue_automated("retention_scheduler")
                .await
                .unwrap();
            assert_eq!(preview["evaluated"], explicit["evaluated"], "{case}");
            assert_eq!(preview["blocked"], explicit["blocked"], "{case}");
            assert_eq!(preview["entries"], explicit["entries"], "{case}");
            assert_eq!(explicit["pruned"], 0, "{case}");
        }
        assert_eq!(std::fs::read(&source).unwrap(), b"video", "{case}");
        assert_eq!(db.list_media_files(None).await.unwrap().len(), 1, "{case}");
        assert_eq!(
            serde_json::json!(engine.list_queue(None).await.unwrap()),
            serde_json::json!(queued),
            "{case}"
        );
        if case == "blocked-directory" {
            assert_eq!(std::fs::read(recycle).unwrap(), b"occupied");
        } else {
            assert!(!recycle.exists(), "{case}");
        }
    }
}

#[tokio::test]
async fn maintainerr_rules_recheck_before_live_and_keep_preview_read_only() {
    let (dir, db, engine, _, rule) = retention_fixture(false).await;
    let source = dir.path().join("SafeMovie.mkv");
    let queued = engine.queue_candidates(&rule.id).await.unwrap();
    for mode in [None, Some(true)] {
        let report = engine.execute_due_queue(mode).await.unwrap();
        assert_eq!(report["would_prune"], 1, "{report}");
        assert_eq!(report["pruned"], 0);
        assert!(!dir.path().join("recycle").exists());
    }
    let link = dir.path().join("new-seed");
    std::fs::hard_link(&source, &link).unwrap();
    assert_eq!(
        engine.execute_due_queue(Some(true)).await.unwrap()["blocked"],
        1
    );
    assert_eq!(
        engine
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap()["blocked"],
        1
    );
    std::fs::remove_file(&link).unwrap();
    engine.set_stream_deferral_check(std::sync::Arc::new(|| true));
    assert_eq!(
        engine
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap()["blocked"],
        1
    );
    engine.set_stream_deferral_check(std::sync::Arc::new(|| false));
    engine.set_mutation_lock_check(std::sync::Arc::new(|| true));
    assert_eq!(
        engine
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap()["blocked"],
        1
    );
    engine.set_mutation_lock_check(std::sync::Arc::new(|| false));
    let mut item = db.get_catalog_item("mv-safe").await.unwrap().unwrap();
    item.metadata_json["retention_opt_out"] = serde_json::json!(true);
    db.upsert_catalog_item(&item).await.unwrap();
    assert_eq!(
        engine
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap()["blocked"],
        1
    );
    item.metadata_json["retention_opt_out"] = serde_json::json!(false);
    db.upsert_catalog_item(&item).await.unwrap();
    db.upsert_watch_progress(&monarr_db::WatchProgressRow {
        media_file_id: "mf-safe".into(),
        profile_name: "local".into(),
        position_secs: 2.0,
        duration_secs: 10.0,
        completed: false,
        updated_at: Utc::now(),
    })
    .await
    .unwrap();
    assert_eq!(
        engine.execute_due_queue(Some(true)).await.unwrap()["deferred_watched"],
        1
    );
    assert_eq!(
        engine
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap()["deferred_watched"],
        1
    );
    std::fs::rename(&source, &link).unwrap();
    std::fs::write(&source, b"other").unwrap();
    assert_eq!(
        engine
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap()["blocked"],
        1
    );
    assert_eq!(std::fs::read(source).unwrap(), b"other");
    assert_eq!(
        serde_json::json!(engine.list_queue(None).await.unwrap()),
        serde_json::json!(queued)
    );
}

#[tokio::test]
async fn maintainerr_rules_reject_same_inode_edit_in_preview_and_live() {
    let (dir, db, engine, _, rule) = retention_fixture(false).await;
    let source = dir.path().join("SafeMovie.mkv");
    let queued = engine.queue_candidates(&rule.id).await.unwrap();
    let modified = std::fs::metadata(&source).unwrap().modified().unwrap();
    std::fs::write(&source, b"other").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&source)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    for report in [
        engine.execute_due_queue(Some(true)).await.unwrap(),
        engine
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap(),
    ] {
        assert_eq!(report["blocked"], 1, "{report}");
        assert_eq!(report["pruned"], 0);
        assert!(!dir.path().join("recycle").exists());
    }
    assert_eq!(std::fs::read(source).unwrap(), b"other");
    assert_eq!(db.list_media_files(None).await.unwrap().len(), 1);
    assert_eq!(
        serde_json::json!(engine.list_queue(None).await.unwrap()),
        serde_json::json!(queued)
    );
}

#[tokio::test]
async fn maintainerr_rules_recheck_revocation_during_guardian_lookup() {
    struct RevokeOnLookup(RetentionEngine, monarr_db::RetentionRuleRow);
    #[async_trait::async_trait]
    impl monarr_arr::ops::maintainerr::RetentionSafetyChecker for RevokeOnLookup {
        async fn is_hnr_protected(&self, _: &str) -> monarr_core::Result<bool> {
            let mut rule = self.1.clone();
            rule.enabled = false;
            self.0.upsert_rule(rule).await?;
            Ok(false)
        }
    }
    let (dir, db, engine, _, rule) = retention_fixture(false).await;
    engine.queue_candidates(&rule.id).await.unwrap();
    let guard = RevokeOnLookup(engine.clone(), rule);
    let engine = engine.with_safety_checker(std::sync::Arc::new(guard));
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        engine.execute_due_queue_automated("retention_scheduler"),
    )
    .await
    .expect("revocation must not wait on the queue writer")
    .unwrap();
    assert_eq!(result["blocked"], 1);
    assert_eq!(db.list_media_files(None).await.unwrap().len(), 1);
    assert_eq!(
        std::fs::read(dir.path().join("SafeMovie.mkv")).unwrap(),
        b"video"
    );
    assert!(!dir.path().join("recycle").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn maintainerr_rules_recheck_revocation_when_move_worker_starts() {
    use std::sync::{Arc, Mutex};
    use tokio::sync::oneshot;

    for case in [
        "revocation",
        "rewritten-inode",
        "swapped-inode",
        "missing-root",
        "playback",
    ] {
        let (dir, db, engine, cfg, mut rule) = retention_fixture(false).await;
        let root = dir.path().join("library");
        std::fs::create_dir(&root).unwrap();
        let source = root.join("SafeMovie.mkv");
        std::fs::rename(dir.path().join("SafeMovie.mkv"), &source).unwrap();
        let identity = monarr_storage::StorageEngine::inspect_file(&source).unwrap();
        let path = source.to_string_lossy().into_owned();
        let root_path = root.to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            conn.execute("UPDATE media_files SET path=?1 WHERE id='mf-safe'", [path])
                .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
            conn.execute(
                "UPDATE catalog_items SET root_path=?1 WHERE id='mv-safe'",
                [root_path],
            )
            .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let queued = engine.queue_candidates(&rule.id).await.unwrap().remove(0);
        let offline = dir.path().join("library-offline");
        let saved = root.join("SafeMovie.saved.mkv");
        let recycle = dir.path().join("recycle");

        // On this current-thread runtime only the dispatched move runs the
        // mutation check on a different thread. Pause it before any file change.
        let caller = std::thread::current().id();
        let (entered, waiting) = oneshot::channel();
        let (resume, permission) = oneshot::channel();
        let gate = Mutex::new(Some((entered, permission)));
        engine.set_mutation_lock_check(Arc::new(move || {
            if std::thread::current().id() != caller {
                if let Some((entered, permission)) = gate.lock().unwrap().take() {
                    return entered.send(()).is_err() || permission.blocking_recv().is_err();
                }
            }
            false
        }));
        let admin = engine.clone();
        let barrier_db = db.clone();
        let barrier_source = source.clone();
        let barrier_saved = saved.clone();
        let barrier_root = root.clone();
        let barrier_offline = offline.clone();
        let intervene = async move {
            waiting.await.unwrap();
            match case {
                "revocation" => {
                    rule.enabled = false;
                    admin.upsert_rule(rule).await.unwrap();
                }
                "rewritten-inode" => {
                    std::fs::write(&barrier_source, b"other").unwrap();
                }
                "swapped-inode" => {
                    std::fs::rename(&barrier_source, &barrier_saved).unwrap();
                    std::fs::write(&barrier_source, b"other").unwrap();
                }
                "missing-root" => {
                    std::fs::rename(&barrier_root, &barrier_offline).unwrap();
                }
                "playback" => {
                    barrier_db
                        .upsert_watch_progress(&monarr_db::WatchProgressRow {
                            media_file_id: "mf-safe".into(),
                            profile_name: "local".into(),
                            position_secs: 1.0,
                            duration_secs: 10.0,
                            completed: false,
                            updated_at: Utc::now(),
                        })
                        .await
                        .unwrap();
                }
                _ => unreachable!(),
            }
            resume.send(()).unwrap();
        };
        let (report, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                engine.execute_due_queue_automated("retention_scheduler"),
                intervene
            )
        })
        .await
        .expect("barrier intervention must not wait on staging or the database actor");
        let report = report.unwrap();
        assert_eq!(report["blocked"], 1, "{case}: {report}");
        assert_eq!(report["pruned"], 0, "{case}: {report}");
        if case == "playback" {
            assert_eq!(report["deferred_watched"], 0, "{case}: {report}");
        }
        assert!(!recycle.exists(), "{case}");
        drop(engine);
        drop(db);

        let db = Database::open(&dir.path().join("maintainerr_test.db")).unwrap();
        let restarted = RetentionEngine::new(cfg, db.clone(), EventBus::default());
        let held = restarted.list_queue(Some("staging")).await.unwrap();
        assert_eq!(held.len(), 1, "{case}");
        assert_eq!(held[0].id, queued.id, "{case}");
        let retry = restarted
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap();
        assert_eq!(retry["blocked"], 1, "{case}: {retry}");
        assert_eq!(retry["pruned"], 0, "{case}: {retry}");
        if case == "playback" {
            assert_eq!(retry["deferred_watched"], 0, "{case}: {retry}");
        }
        assert_eq!(
            db.list_media_files(None).await.unwrap()[0].path,
            source,
            "{case}"
        );
        match case {
            "rewritten-inode" => {
                assert_eq!(std::fs::read(&source).unwrap(), b"other", "{case}");
                assert_eq!(
                    monarr_storage::StorageEngine::inspect_file(&source)
                        .unwrap()
                        .ino,
                    identity.ino,
                    "{case}"
                );
            }
            "swapped-inode" => {
                assert_eq!(std::fs::read(&saved).unwrap(), b"video", "{case}");
                assert_eq!(
                    monarr_storage::StorageEngine::inspect_file(&saved).unwrap(),
                    identity,
                    "{case}"
                );
                assert_eq!(std::fs::read(&source).unwrap(), b"other", "{case}");
                assert_ne!(
                    monarr_storage::StorageEngine::inspect_file(&source)
                        .unwrap()
                        .ino,
                    identity.ino,
                    "{case}"
                );
            }
            "missing-root" => {
                assert!(!source.exists(), "{case}");
                let retained = offline.join("SafeMovie.mkv");
                assert_eq!(std::fs::read(&retained).unwrap(), b"video", "{case}");
                assert_eq!(
                    monarr_storage::StorageEngine::inspect_file(&retained).unwrap(),
                    identity,
                    "{case}"
                );
            }
            _ => {
                assert_eq!(std::fs::read(&source).unwrap(), b"video", "{case}");
                assert_eq!(
                    monarr_storage::StorageEngine::inspect_file(&source).unwrap(),
                    identity,
                    "{case}"
                );
            }
        }
        assert!(!recycle.exists(), "{case}");
    }
}

#[tokio::test]
async fn maintainerr_rules_recheck_staged_identity_after_final_guardian_lookup() {
    struct MoveStagedFile(PathBuf, PathBuf);
    #[async_trait::async_trait]
    impl monarr_arr::ops::maintainerr::RetentionSafetyChecker for MoveStagedFile {
        async fn is_hnr_protected(&self, _: &str) -> monarr_core::Result<bool> {
            if self.0.exists() {
                std::fs::rename(&self.0, &self.1)?;
            }
            Ok(false)
        }
    }

    let (dir, db, engine, cfg, rule) = retention_fixture(false).await;
    let queued = engine.queue_candidates(&rule.id).await.unwrap();
    let plan = &queued[0].verdict_json["proposal"];
    let staged = PathBuf::from(plan["files"][0]["destination"].as_str().unwrap());
    let moved = dir.path().join("interrupted");
    let source = dir.path().join("SafeMovie.mkv");
    let original = monarr_storage::StorageEngine::inspect_file(&source).unwrap();
    let engine = engine.with_safety_checker(std::sync::Arc::new(MoveStagedFile(
        staged.clone(),
        moved.clone(),
    )));
    let result = engine
        .execute_due_queue_automated("retention_scheduler")
        .await
        .unwrap();
    assert_eq!(result["blocked"], 1, "{result}");
    assert_eq!(result["pruned"], 0);
    assert_eq!(engine.list_queue(Some("staging")).await.unwrap().len(), 1);
    assert_eq!(db.list_media_files(None).await.unwrap()[0].path, source);
    drop(engine);
    drop(db);

    let db = Database::open(&dir.path().join("maintainerr_test.db")).unwrap();
    let restarted = RetentionEngine::new(cfg, db.clone(), EventBus::default());
    let preview = restarted.execute_due_queue(None).await.unwrap();
    assert_eq!(preview["blocked"], 1);
    let after = restarted
        .execute_due_queue_automated("retention_scheduler")
        .await
        .unwrap();
    assert_eq!(preview["blocked"], after["blocked"]);
    assert_eq!(preview["pruned"], after["pruned"]);
    assert_eq!(preview["entries"], after["entries"]);
    assert_eq!(std::fs::read(&moved).unwrap(), b"video");
    assert_eq!(
        monarr_storage::StorageEngine::inspect_file(&moved).unwrap(),
        original
    );
    assert!(!source.exists() && !staged.exists());
    assert_eq!(db.list_media_files(None).await.unwrap().len(), 1);
}

#[tokio::test]
async fn maintainerr_rules_interrupted_multi_file_staging_survives_reopen() {
    use monarr_storage::StorageEngine;
    use std::sync::Arc;

    struct InterruptAfterFirstMove(PathBuf, tokio::sync::Notify);
    #[async_trait::async_trait]
    impl monarr_arr::ops::maintainerr::RetentionSafetyChecker for InterruptAfterFirstMove {
        async fn is_hnr_protected(&self, _: &str) -> monarr_core::Result<bool> {
            if self.0.exists() {
                self.1.notify_one();
                return std::future::pending().await;
            }
            Ok(false)
        }
    }

    let (dir, db, engine, cfg, rule) = retention_fixture(false).await;
    let second = dir.path().join("SafeMovie.uhd.mkv");
    std::fs::write(&second, b"second version").unwrap();
    let identity = StorageEngine::inspect_file(&second).unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-uhd".into(),
        catalog_item_id: "mv-safe".into(),
        path: second,
        size_bytes: identity.size_bytes,
        dev: identity.dev,
        ino: identity.ino,
        quality_label: "2160p".into(),
        score: 200,
        source_info_hash: None,
        imported_at: Utc::now() - ChronoDuration::days(90),
    })
    .await
    .unwrap();
    let queued = engine.queue_candidates(&rule.id).await.unwrap();
    let plan = &queued[0].verdict_json["proposal"];
    let key = format!("retention.recycle.{}", plan["operation"].as_str().unwrap());
    let files = plan["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    let members: Vec<_> = files
        .iter()
        .map(|file| {
            let source = PathBuf::from(file["media"]["path"].as_str().unwrap());
            let staged = PathBuf::from(file["destination"].as_str().unwrap());
            let bytes = std::fs::read(&source).unwrap();
            let id = StorageEngine::inspect_file(&source).unwrap();
            (source, staged, bytes, id)
        })
        .collect();
    let checker = Arc::new(InterruptAfterFirstMove(
        members[0].1.clone(),
        tokio::sync::Notify::new(),
    ));
    let engine = engine.with_safety_checker(checker.clone());
    tokio::select! {
        result = engine.execute_due_queue_automated("retention_scheduler") => panic!("expected interruption, got {result:?}"),
        _ = checker.1.notified() => {},
        _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("first file was never staged"),
    }
    drop(engine);
    drop(db);
    let db = Database::open(&dir.path().join("maintainerr_test.db")).unwrap();
    let restarted = RetentionEngine::new(cfg.clone(), db.clone(), EventBus::default());
    let verify = |count: usize| {
        for (i, (source, destination, bytes, id)) in members.iter().enumerate() {
            let (present, absent) = if i < count {
                (destination, source)
            } else {
                (source, destination)
            };
            assert_eq!(std::fs::read(present).unwrap(), *bytes);
            assert_eq!(StorageEngine::inspect_file(present).unwrap(), *id);
            assert!(!absent.try_exists().unwrap());
        }
    };
    verify(1);
    assert_eq!(db.get_kv(&key).await.unwrap().unwrap()["status"], "staging");
    assert_eq!(db.list_media_files(None).await.unwrap().len(), 2);
    assert_eq!(
        restarted.execute_due_queue(None).await.unwrap()["would_prune"],
        1
    );
    verify(1);
    // A competing destination after restart is never overwritten or adopted.
    let destination = &members[1].1;
    std::fs::write(destination, b"unrelated").unwrap();
    let blocked = restarted
        .execute_due_queue_automated("retention_scheduler")
        .await
        .unwrap();
    assert_eq!(blocked["blocked"], 1, "{blocked}");
    assert_eq!(blocked["pruned"], 0);
    let unrelated = dir.path().join("unrelated");
    std::fs::rename(destination, &unrelated).unwrap();
    verify(1);
    let resumed = restarted
        .execute_due_queue_automated("retention_scheduler")
        .await
        .unwrap();
    assert_eq!(resumed["pruned"], 1, "{resumed}");
    assert_eq!(resumed["entries"][0]["files_removed"], 2);
    assert_eq!(
        restarted
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap()["evaluated"],
        0
    );
    verify(2);
    assert_eq!(std::fs::read(unrelated).unwrap(), b"unrelated");
    assert!(db.list_media_files(None).await.unwrap().is_empty());
    for (file, (_, path, _, _)) in files.iter().zip(&members) {
        let id = file["media"]["id"].as_str().unwrap();
        assert_eq!(db.get_media_file(id).await.unwrap().unwrap().path, *path);
    }
    let receipt = db.get_kv(&key).await.unwrap().unwrap();
    assert_eq!(receipt["status"], "pruned");
    assert_eq!(receipt["proposal"], *plan);

    // Reverse both moves, interrupt between files and fail the first final
    // commit. Until the retry succeeds, neither historical row may be active.
    let operation = plan["operation"].as_str().unwrap();
    let preview = restarted.restore_recycled(operation, None).await.unwrap();
    assert_eq!(preview["would_restore"], 2);
    assert_eq!(preview["restored"], 0);
    assert_eq!(db.get_kv(&key).await.unwrap().unwrap(), receipt);
    verify(2);
    let first_restored = members[0].0.clone();
    let restarted = restarted.with_safety_checker(Arc::new(InterruptAfterFirstMove(
        members[0].0.clone(),
        tokio::sync::Notify::new(),
    )));
    // AS-57 exempts restore from HnR safety checks; interrupt between file 0 and file 1
    // via stream-deferral gate once file 0 has returned to its original path.
    restarted.set_stream_deferral_check(Arc::new(move || first_restored.exists()));
    let interrupted = restarted.restore_recycled(operation, Some(false)).await;
    assert!(
        interrupted.is_err(),
        "expected interruption after first restored file, got {interrupted:?}"
    );
    restarted.set_stream_deferral_check(Arc::new(|| false));
    drop(restarted);
    drop(db);
    let db = Database::open(&dir.path().join("maintainerr_test.db")).unwrap();
    let restarted = RetentionEngine::new(cfg, db.clone(), EventBus::default());
    assert_eq!(
        db.get_kv(&key).await.unwrap().unwrap()["status"],
        "restoring"
    );
    assert_eq!(
        restarted
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap()["evaluated"],
        0
    );
    assert!(restarted.delete_rule(&rule.id).await.is_err());
    assert!(db.list_media_files(None).await.unwrap().is_empty());
    assert!(members[0].0.exists() && !members[0].1.exists());
    assert!(members[1].1.exists() && !members[1].0.exists());
    db.with_conn(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER fail_restore BEFORE UPDATE OF monitored ON catalog_items
         BEGIN SELECT RAISE(ABORT, 'restore commit failure'); END;",
        )
        .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    assert!(restarted
        .restore_recycled(operation, Some(false))
        .await
        .is_err());
    verify(0);
    assert!(db.list_media_files(None).await.unwrap().is_empty());
    assert_eq!(
        db.get_catalog_item("mv-safe")
            .await
            .unwrap()
            .unwrap()
            .status,
        "recycled"
    );
    db.with_conn(|conn| {
        conn.execute_batch("DROP TRIGGER fail_restore")
            .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    let result = restarted
        .restore_recycled(&queued[0].id, Some(false))
        .await
        .unwrap();
    assert_eq!(result["restored"], 2);
    assert_eq!(result["status"], "restored");
    assert_eq!(result["needs_review"], false);
    assert_eq!(
        restarted
            .restore_recycled(operation, Some(false))
            .await
            .unwrap()["restored"],
        0
    );
    verify(0);
    assert_eq!(db.list_media_files(None).await.unwrap().len(), 2);
    for (file, (path, _, _, _)) in files.iter().zip(&members) {
        let id = file["media"]["id"].as_str().unwrap();
        assert_eq!(
            db.verified_media_file(id).await.unwrap().unwrap().path,
            *path
        );
    }
    let item = db.get_catalog_item("mv-safe").await.unwrap().unwrap();
    assert_eq!(item.status, "available");
    assert!(item.monitored);
    assert_eq!(item.metadata_json["retention_opt_out"], true);
    assert_eq!(
        db.get_kv(&key).await.unwrap().unwrap()["status"],
        "restored"
    );
    assert_eq!(
        std::fs::read(dir.path().join("unrelated")).unwrap(),
        b"unrelated"
    );
}

#[tokio::test]
async fn maintainerr_rules_preview_holds_missing_mount_without_changes() {
    use monarr_storage::StorageEngine;

    let (dir, db, engine, _, rule) = retention_fixture(false).await;
    let mount = dir.path().join("library");
    std::fs::create_dir(&mount).unwrap();
    let source = mount.join("SafeMovie.mkv");
    std::fs::rename(dir.path().join("SafeMovie.mkv"), &source).unwrap();
    let identity = StorageEngine::inspect_file(&source).unwrap();
    let path = source.to_string_lossy().into_owned();
    db.with_conn(move |conn| {
        conn.execute("UPDATE media_files SET path=?1 WHERE id='mf-safe'", [path])
            .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();
    let queued = engine.queue_candidates(&rule.id).await.unwrap();
    assert_eq!(queued.len(), 1);
    let operation = queued[0].verdict_json["proposal"]["operation"]
        .as_str()
        .unwrap();
    let key = format!("retention.recycle.{operation}");
    let recycle = dir.path().join("recycle");
    let before = retention_state(&engine, &db, &key).await;
    assert_eq!(before[0], serde_json::json!(queued));
    assert!(before[3].is_null());

    // An absent mount and an empty mount point both hold every mode alike.
    let offline = dir.path().join("library-offline");
    std::fs::rename(&mount, &offline).unwrap();
    for empty_mount_point in [false, true] {
        if empty_mount_point {
            std::fs::create_dir(&mount).unwrap();
        }
        let preview = engine.execute_due_queue(None).await.unwrap();
        assert_eq!(preview["blocked"], 1, "{preview}");
        assert_eq!(preview["would_prune"], 0, "{preview}");
        assert_eq!(preview["pruned"], 0, "{preview}");
        for check in [
            engine.execute_due_queue(Some(true)).await.unwrap(),
            engine
                .execute_due_queue_automated("retention_scheduler")
                .await
                .unwrap(),
        ] {
            assert_eq!(check["blocked"], preview["blocked"]);
            assert_eq!(check["would_prune"], preview["would_prune"]);
            assert_eq!(check["pruned"], preview["pruned"]);
            assert_eq!(check["entries"], preview["entries"]);
        }
        assert_eq!(retention_state(&engine, &db, &key).await, before);
        assert!(!recycle.exists());
        assert!(!source.exists());
    }
    std::fs::remove_dir(&mount).unwrap();
    std::fs::rename(&offline, &mount).unwrap();
    let preview = engine.execute_due_queue(None).await.unwrap();
    assert_eq!(preview["would_prune"], 1, "{preview}");
    assert_eq!(retention_state(&engine, &db, &key).await, before);
    assert!(!recycle.exists());
    assert_eq!(std::fs::read(&source).unwrap(), b"video");
    assert_eq!(StorageEngine::inspect_file(&source).unwrap(), identity);
}

#[tokio::test]
async fn maintainerr_rules_playback_between_moves_holds_partial_stage_for_restore() {
    use monarr_storage::StorageEngine;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    // Playback of the remaining original starts once the first member is staged.
    struct PlaybackAfterFirstMove {
        staged: PathBuf,
        remaining: String,
        db: Database,
        started: AtomicBool,
    }
    #[async_trait::async_trait]
    impl monarr_arr::ops::maintainerr::RetentionSafetyChecker for PlaybackAfterFirstMove {
        async fn is_hnr_protected(&self, _: &str) -> monarr_core::Result<bool> {
            if self.staged.exists() && !self.started.swap(true, Ordering::SeqCst) {
                self.db
                    .upsert_watch_progress(&monarr_db::WatchProgressRow {
                        media_file_id: self.remaining.clone(),
                        profile_name: "local".into(),
                        position_secs: 1.0,
                        duration_secs: 10.0,
                        completed: false,
                        updated_at: Utc::now(),
                    })
                    .await?;
            }
            Ok(false)
        }
    }

    let (dir, db, engine, cfg, rule) = retention_fixture(false).await;
    let second = dir.path().join("SafeMovie.uhd.mkv");
    std::fs::write(&second, b"second version").unwrap();
    let identity = StorageEngine::inspect_file(&second).unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-uhd".into(),
        catalog_item_id: "mv-safe".into(),
        path: second,
        size_bytes: identity.size_bytes,
        dev: identity.dev,
        ino: identity.ino,
        quality_label: "2160p".into(),
        score: 200,
        source_info_hash: None,
        imported_at: Utc::now() - ChronoDuration::days(90),
    })
    .await
    .unwrap();
    let queued = engine.queue_candidates(&rule.id).await.unwrap();
    let plan = &queued[0].verdict_json["proposal"];
    let operation = plan["operation"].as_str().unwrap();
    let key = format!("retention.recycle.{operation}");
    let files = plan["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    let members: Vec<_> = files
        .iter()
        .map(|file| {
            let source = PathBuf::from(file["media"]["path"].as_str().unwrap());
            let staged = PathBuf::from(file["destination"].as_str().unwrap());
            let bytes = std::fs::read(&source).unwrap();
            let id = StorageEngine::inspect_file(&source).unwrap();
            (source, staged, bytes, id)
        })
        .collect();
    let verify = |count: usize| {
        for (i, (source, destination, bytes, id)) in members.iter().enumerate() {
            let (present, absent) = if i < count {
                (destination, source)
            } else {
                (source, destination)
            };
            assert_eq!(std::fs::read(present).unwrap(), *bytes);
            assert_eq!(StorageEngine::inspect_file(present).unwrap(), *id);
            assert!(!absent.try_exists().unwrap());
        }
    };
    let partial = |report: &serde_json::Value| {
        assert_eq!(report["evaluated"], 1, "{report}");
        assert_eq!(report["blocked"], 1, "{report}");
        assert_eq!(report["deferred_watched"], 0, "{report}");
        assert_eq!(report["would_prune"], 0, "{report}");
        assert_eq!(report["pruned"], 0, "{report}");
        assert!(
            report["entries"][0]["reasons"][0]
                .as_str()
                .is_some_and(|r| r.contains("partially staged")),
            "{report}"
        );
    };

    let checker = Arc::new(PlaybackAfterFirstMove {
        staged: members[0].1.clone(),
        remaining: files[1]["media"]["id"].as_str().unwrap().to_owned(),
        db: db.clone(),
        started: AtomicBool::new(false),
    });
    let engine = engine.with_safety_checker(checker.clone());
    let report = engine
        .execute_due_queue_automated("retention_scheduler")
        .await
        .unwrap();
    assert!(checker.started.load(Ordering::SeqCst), "{report}");
    partial(&report);
    verify(1);
    drop(engine);
    drop(checker);
    drop(db);

    let db = Database::open(&dir.path().join("maintainerr_test.db")).unwrap();
    let restarted = RetentionEngine::new(cfg, db.clone(), EventBus::default());
    let receipt = db.get_kv(&key).await.unwrap().unwrap();
    assert_eq!(receipt["status"], "staging");
    assert_eq!(receipt["proposal"], *plan);
    let held = retention_state(&restarted, &db, &key).await;
    assert_eq!(held[0][0]["status"], "staging");
    assert_eq!(held[1].as_array().unwrap().len(), 2);
    for row in held[1].as_array().unwrap() {
        let source = members
            .iter()
            .find(|m| m.0.to_str() == row["path"].as_str());
        assert!(source.is_some(), "{row}");
    }
    // Neither preview nor a live retry treats the partial set as deferred.
    for report in [
        restarted.execute_due_queue(None).await.unwrap(),
        restarted.execute_due_queue(Some(true)).await.unwrap(),
        restarted
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap(),
    ] {
        partial(&report);
        verify(1);
        assert_eq!(retention_state(&restarted, &db, &key).await, held);
    }

    let preview = restarted.restore_recycled(operation, None).await.unwrap();
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["would_restore"], 2);
    assert_eq!(preview["restored"], 0);
    verify(1);
    assert_eq!(retention_state(&restarted, &db, &key).await, held);
    let result = restarted
        .restore_recycled(operation, Some(false))
        .await
        .unwrap();
    assert_eq!(result["restored"], 2, "{result}");
    assert_eq!(result["status"], "restored");
    assert_eq!(result["needs_review"], false);
    verify(0);
    for (file, (path, _, _, _)) in files.iter().zip(&members) {
        let id = file["media"]["id"].as_str().unwrap();
        assert_eq!(
            db.verified_media_file(id).await.unwrap().unwrap().path,
            *path
        );
    }
    let item = db.get_catalog_item("mv-safe").await.unwrap().unwrap();
    assert_eq!(item.status, "available");
    assert!(item.monitored);
    assert_eq!(item.metadata_json["retention_opt_out"], true);
    assert_eq!(
        db.get_kv(&key).await.unwrap().unwrap()["status"],
        "restored"
    );
    assert_eq!(
        restarted
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap()["evaluated"],
        0
    );
}

#[tokio::test]
async fn maintainerr_rules_restore_requires_exact_live_ownership() {
    let (dir, db, engine, mut cfg, rule) = retention_fixture(false).await;
    let parent = dir.path().join("library");
    std::fs::create_dir(&parent).unwrap();
    let source = parent.join("SafeMovie.mkv");
    std::fs::rename(dir.path().join("SafeMovie.mkv"), &source).unwrap();
    let original = monarr_storage::StorageEngine::inspect_file(&source).unwrap();
    let path = source.to_string_lossy().into_owned();
    db.with_conn(move |conn| {
        conn.execute("UPDATE media_files SET path=?1 WHERE id='mf-safe'", [path])
            .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();
    let queued = engine.queue_candidates(&rule.id).await.unwrap();
    let plan = &queued[0].verdict_json["proposal"];
    let operation = plan["operation"].as_str().unwrap();
    let staged = PathBuf::from(plan["files"][0]["destination"].as_str().unwrap());
    let restore = || engine.restore_recycled(operation, Some(false));
    assert!(restore().await.is_err());
    let exec_prev = engine.execute_due_queue(None).await.unwrap();
    assert_eq!(
        engine
            .execute_due_queue_reviewed(
                Some(false),
                exec_prev["review_digest"].as_str(),
                exec_prev["policy_digest"].as_str(),
            )
            .await
            .unwrap()["pruned"],
        1
    );
    assert!(engine
        .restore_recycled("not-an-operation", Some(false))
        .await
        .is_err());
    cfg.dry_run = true;
    engine.update_config(cfg.clone());
    // Default (None) still honors dry-run; AS-57 exempts explicit Some(false) from cfg.dry_run lockout.
    assert_eq!(
        engine.restore_recycled(operation, None).await.unwrap()["dry_run"],
        true
    );
    cfg.dry_run = false;
    engine.update_config(cfg);
    engine.set_mutation_lock_check(std::sync::Arc::new(|| true));
    assert!(restore().await.is_err());
    engine.set_mutation_lock_check(std::sync::Arc::new(|| false));
    engine.set_stream_deferral_check(std::sync::Arc::new(|| true));
    assert!(restore().await.is_err());
    engine.set_stream_deferral_check(std::sync::Arc::new(|| false));
    let displaced = dir.path().join("original-library");
    std::fs::rename(&parent, &displaced).unwrap();
    assert!(restore().await.is_err());
    assert!(!parent.exists());
    std::fs::create_dir(&parent).unwrap();
    assert!(restore().await.is_err());
    assert!(!source.exists() && staged.exists());
    std::fs::remove_dir(&parent).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        symlink(dir.path(), &parent).unwrap();
        assert!(restore().await.is_err());
        assert!(!dir.path().join("SafeMovie.mkv").exists());
        std::fs::remove_file(&parent).unwrap();
        std::fs::rename(&displaced, &parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let recycle = staged.parent().unwrap();
        std::fs::set_permissions(recycle, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(restore().await.is_err());
        std::fs::set_permissions(recycle, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(&source, b"other").unwrap();
    assert!(restore().await.is_err());
    assert_eq!(std::fs::read(&source).unwrap(), b"other");
    std::fs::rename(&source, dir.path().join("unrelated")).unwrap();
    let time = std::fs::metadata(&staged).unwrap().modified().unwrap();
    let replace = |bytes| {
        std::fs::write(&staged, bytes).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&staged)
            .unwrap()
            .set_modified(time)
            .unwrap();
        assert_eq!(
            monarr_storage::StorageEngine::inspect_file(&staged).unwrap(),
            original
        );
    };
    replace(b"other");
    assert!(restore().await.is_err());
    assert_eq!(std::fs::read(&staged).unwrap(), b"other");
    replace(b"video");
    let mut item = db.get_catalog_item("mv-safe").await.unwrap().unwrap();
    let title = std::mem::replace(&mut item.title, "Different movie".into());
    db.upsert_catalog_item(&item).await.unwrap();
    assert!(restore().await.is_err());
    assert!(!source.exists() && staged.exists());
    assert_eq!(engine.list_queue(Some("pruned")).await.unwrap().len(), 1);
    item.title = title;
    db.upsert_catalog_item(&item).await.unwrap();
    db.with_conn(|conn| {
        conn.execute_batch(
            "INSERT INTO media_file_details(media_file_id,node_ids_json,updated_at)
         VALUES('mf-safe','[\"different-node\"]','2025-01-01T00:00:00Z');",
        )
        .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    assert!(restore().await.is_err());
    assert!(!source.exists() && staged.exists());
    db.with_conn(|conn| {
        conn.execute_batch("DELETE FROM media_file_details WHERE media_file_id='mf-safe'")
            .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    assert_eq!(restore().await.unwrap()["restored"], 1);
    assert_eq!(std::fs::read(&source).unwrap(), b"video");
    assert_eq!(
        std::fs::read(dir.path().join("unrelated")).unwrap(),
        b"other"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
}

#[tokio::test]
async fn maintainerr_rules_restore_interrupted_stage_and_legacy_receipt() {
    for legacy in [false, true] {
        let (dir, db, engine, _, rule) = retention_fixture(false).await;
        let mut queued = engine.queue_candidates(&rule.id).await.unwrap().remove(0);
        if legacy {
            queued.verdict_json["proposal"]
                .as_object_mut()
                .unwrap()
                .remove("prior");
            queued.verdict_json["proposal"]["files"][0]
                .as_object_mut()
                .unwrap()
                .remove("parent");
            db.upsert_retention_queue_entry(&queued).await.unwrap();
        } else {
            db.with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_stage BEFORE UPDATE OF superseded ON media_files
                 BEGIN SELECT RAISE(ABORT, 'stage failure'); END;",
                )
                .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        }
        let result = engine
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap();
        if legacy {
            assert_eq!(result["pruned"], 1);
            assert!(engine.delete_rule(&rule.id).await.unwrap());
        } else {
            assert_eq!(result["blocked"], 1);
            db.with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER fail_stage")
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        }
        let source = dir.path().join("SafeMovie.mkv");
        assert!(!source.exists());
        let result = engine
            .restore_recycled(&queued.id, Some(false))
            .await
            .unwrap();
        assert_eq!(result["restored"], 1);
        assert_eq!(result["needs_review"], legacy);
        assert_eq!(std::fs::read(&source).unwrap(), b"video");
        assert_eq!(
            db.verified_media_file("mf-safe")
                .await
                .unwrap()
                .unwrap()
                .path,
            source
        );
        let item = db.get_catalog_item("mv-safe").await.unwrap().unwrap();
        assert_eq!(item.monitored, !legacy);
        assert_eq!(
            item.status,
            if legacy { "restored_hold" } else { "available" }
        );
        assert_eq!(item.metadata_json["retention_opt_out"], true);
        assert_eq!(
            engine
                .execute_due_queue_automated("retention_scheduler")
                .await
                .unwrap()["evaluated"],
            0
        );
    }
}

#[tokio::test]
async fn maintainerr_rules_commit_failure_replays_only_verified_staging() {
    let (dir, db, engine, cfg, rule) = retention_fixture(false).await;
    let queued = engine.queue_candidates(&rule.id).await.unwrap();
    let plan = &queued[0].verdict_json["proposal"];
    let key = format!("retention.recycle.{}", plan["operation"].as_str().unwrap());
    let staged = PathBuf::from(plan["files"][0]["destination"].as_str().unwrap());
    let source = dir.path().join("SafeMovie.mkv");
    db.with_conn(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER fail_retention BEFORE UPDATE OF superseded ON media_files
            BEGIN SELECT RAISE(ABORT, 'test commit failure'); END;",
        )
        .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    let report = engine
        .execute_due_queue_automated("retention_scheduler")
        .await
        .unwrap();
    assert_eq!(report["blocked"], 1, "{report}");
    assert!(!source.exists());
    assert_eq!(std::fs::read(&staged).unwrap(), b"video");
    assert_eq!(db.list_media_files(None).await.unwrap().len(), 1);
    assert_eq!(engine.list_queue(Some("staging")).await.unwrap().len(), 1);
    assert_eq!(db.get_kv(&key).await.unwrap().unwrap()["status"], "staging");
    assert!(engine.delete_rule(&rule.id).await.is_err());
    drop(engine);
    db.with_conn(|conn| {
        conn.execute_batch("DROP TRIGGER fail_retention")
            .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    drop(db);
    let db = Database::open(&dir.path().join("maintainerr_test.db")).unwrap();
    let restarted = RetentionEngine::new(cfg, db.clone(), EventBus::default());
    std::fs::write(&source, b"other").unwrap();
    assert_eq!(
        restarted
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap()["blocked"],
        1
    );
    assert_eq!(std::fs::read(&source).unwrap(), b"other");
    std::fs::remove_file(&source).unwrap();
    assert_eq!(
        restarted.execute_due_queue(None).await.unwrap()["would_prune"],
        1
    );
    assert_eq!(db.list_media_files(None).await.unwrap().len(), 1);
    restarted.run_retention_tick().await;
    assert!(db.list_media_files(None).await.unwrap().is_empty());
    assert_eq!(
        db.get_media_file("mf-safe").await.unwrap().unwrap().path,
        staged
    );
    assert_eq!(std::fs::read(staged).unwrap(), b"video");
    assert_eq!(
        restarted
            .execute_due_queue_automated("retention_scheduler")
            .await
            .unwrap()["evaluated"],
        0
    );
    assert!(restarted.delete_rule(&rule.id).await.unwrap());
    let receipt = db.get_kv(&key).await.unwrap().unwrap();
    assert_eq!(receipt["status"], "pruned");
    assert_eq!(receipt["proposal"], *plan);
}

#[cfg(unix)]
#[tokio::test]
async fn tdarr_execute_transcode_cow_hardlink_safe_inplace_and_block() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("tdarr_exec.db")).unwrap();
    let events = EventBus::default();

    // Executable stub ffmpeg that writes dummy bytes to its last CLI argument,
    // and models decode progress when invoked with `-f null -`.
    let stub_ffmpeg = dir.path().join("stub_ffmpeg.sh");
    std::fs::write(
        &stub_ffmpeg,
        "#!/bin/sh\ncase \"$*\" in *\"-f null -\"*) printf 'out_time_us=30000000\\nprogress=end\\n'; exit 0;; esac\neval out=\\${$#}\nprintf 'TRANSCODED-HEVC-PAYLOAD' > \"$out\"\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&stub_ffmpeg).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&stub_ffmpeg, perms).unwrap();

    let probe = dir.path().join("ffprobe");
    std::fs::write(
        &probe,
        r#"#!/bin/sh
printf '%s\n' '{"streams":[{"codec_type":"video","codec_name":"hevc","width":320,"height":180}],"format":{"duration":"30.0"}}'
"#,
    ).unwrap();
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();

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
        size_bytes: std::fs::metadata(&lib_mkv).unwrap().len(),
        dev: std::fs::metadata(&lib_mkv).unwrap().dev(),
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
        size_bytes: std::fs::metadata(&standalone_mkv).unwrap().len(),
        dev: std::fs::metadata(&standalone_mkv).unwrap().dev(),
        ino: std::fs::metadata(&standalone_mkv).unwrap().ino(),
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
        "dry_run"
    );

    // cfg.dry_run = true acts as a master safety lock even if caller passes Some(false).
    let locked_out = tdarr
        .execute_transcode_job(&hl_job, Some(&stub_ffmpeg), Some(false))
        .await
        .unwrap();
    assert!(locked_out.dry_run);
    assert!(!locked_out.executed);
    tdarr.update_cfg(TranscodeModuleConfig {
        dry_run: false,
        target_codec: "hevc".into(),
        copy_on_write_on_hardlink: true,
        respect_hnr_lock: true,
    });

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

    let copy = db
        .list_media_files(None)
        .await
        .unwrap()
        .into_iter()
        .find(|file| file.path == expected_cow)
        .unwrap();
    assert!(db.verified_media_file(&copy.id).await.unwrap().is_some());

    std::fs::write(&expected_cow, b"existing sibling").unwrap();
    assert!(tdarr
        .execute_transcode_job(&hl_job, Some(&stub_ffmpeg), Some(false))
        .await
        .is_err());
    assert_eq!(std::fs::read(&expected_cow).unwrap(), b"existing sibling");
    let mut mismatched = single_job.clone();
    mismatched.source_path = seed_mkv.clone();
    assert!(tdarr
        .execute_transcode_job(&mismatched, Some(&stub_ffmpeg), Some(false))
        .await
        .is_err());

    // A zero exit and non-empty output with a truncated duration must fail closed.
    let bad_probe = dir.path().join("badprobe");
    std::fs::write(&bad_probe, r#"#!/bin/sh
duration=30
case "$*" in *.monarr-transcode-*) duration=1;; esac
printf '{"streams":[{"codec_type":"video","codec_name":"hevc"}],"format":{"duration":"%s"}}' "$duration"
"#).unwrap();
    std::fs::set_permissions(&bad_probe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = tdarr
        .execute_transcode_job_with_tools(
            &single_job,
            &stub_ffmpeg,
            &bad_probe,
            false,
            Some(&[dir.path().to_owned()]),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("validation failed"));
    assert_eq!(
        std::fs::read(&standalone_mkv).unwrap(),
        b"OLD-STANDALONE-BYTES"
    );
    assert!(!std::fs::read_dir(dir.path()).unwrap().flatten().any(|e| e
        .file_name()
        .to_string_lossy()
        .starts_with(".monarr-transcode-")));

    // Valid metadata (30s) with a truncated decoded timeline (5s) must fail closed.
    let truncated_decode = dir.path().join("truncated_decode.sh");
    std::fs::write(
        &truncated_decode,
        "#!/bin/sh\ncase \"$*\" in *\"-f null -\"*) printf 'out_time_us=5000000\\nprogress=end\\n'; exit 0;; esac\neval out=\\${$#}\nprintf 'TRANSCODED-HEVC-PAYLOAD' > \"$out\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&truncated_decode, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = tdarr
        .execute_transcode_job_with_tools(
            &single_job,
            &truncated_decode,
            &probe,
            false,
            Some(&[dir.path().to_owned()]),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("decoded timeline"));
    assert_eq!(
        std::fs::read(&standalone_mkv).unwrap(),
        b"OLD-STANDALONE-BYTES"
    );
    assert!(!std::fs::read_dir(dir.path()).unwrap().flatten().any(|e| e
        .file_name()
        .to_string_lossy()
        .starts_with(".monarr-transcode-")));

    assert!(tdarr
        .execute_transcode_job_with_tools(&single_job, &stub_ffmpeg, &probe, false, Some(&[]))
        .await
        .is_err());

    // Both a failing writer and a cancelled child must relinquish scratch.
    for (name, action) in [
        ("full", "echo 'No space left on device' >&2; exit 1"),
        ("abort", "exec sleep 60"),
    ] {
        let tool = dir.path().join(name);
        std::fs::write(
            &tool,
            format!("#!/bin/sh\nfor out; do :; done\nprintf partial > \"$out\"\n{action}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let task = tokio::spawn({
            let engine = tdarr.clone();
            let job = single_job.clone();
            async move {
                engine
                    .execute_transcode_job(&job, Some(&tool), Some(false))
                    .await
            }
        });
        let scratch = || {
            std::fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .any(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".monarr-transcode-")
                })
        };
        if name == "abort" {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !scratch() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        } else {
            assert!(task.await.unwrap().is_err());
        }
        assert!(!scratch());
        assert_eq!(
            std::fs::read(&standalone_mkv).unwrap(),
            b"OLD-STANDALONE-BYTES"
        );
    }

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

    let refreshed = db.verified_media_file("mf-single").await.unwrap().unwrap();
    let stat = std::fs::metadata(&standalone_mkv).unwrap();
    assert_eq!(
        (refreshed.size_bytes, refreshed.dev, refreshed.ino),
        (stat.len(), stat.dev(), stat.ino())
    );

    // A same-length in-place edit during encoding invalidates the source
    // even if the writer restores mtime and the output passes probing.
    let edit = dir.path().join("edit-while-encoding");
    std::fs::write(
        &edit,
        r#"#!/bin/sh
case "$*" in *"-f null -"*) printf 'out_time_us=30000000\nprogress=end\n'; exit 0;; esac
for out; do :; done
file="$(dirname "$(dirname "$out")")/Standalone.mkv"
touch -r "$file" "$out.time"
printf 'UNRELATED-CONTENT-BYTES' > "$file"
touch -r "$out.time" "$file"
rm "$out.time"
printf 'UNUSED' > "$out"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&edit, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(tdarr
        .execute_transcode_job(&single_job, Some(&edit), Some(false))
        .await
        .is_err());
    let changed = std::fs::metadata(&standalone_mkv).unwrap();
    assert_eq!((changed.len(), changed.ino()), (stat.len(), stat.ino()));
    assert_eq!(
        std::fs::read(&standalone_mkv).unwrap(),
        b"UNRELATED-CONTENT-BYTES"
    );
    assert!(db.verified_media_file("mf-single").await.unwrap().is_none());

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

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs FFmpeg with libx264 and ffprobe on PATH"]
async fn real_ffmpeg_tdarr_converts_library_files_and_preserves_seeds() {
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let input = dir.path().join("standalone.mkv");
    assert!(Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "30",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le"
        ])
        .arg(&input)
        .status()
        .unwrap()
        .success());
    let linked = dir.path().join("linked.mkv");
    let seed = dir.path().join("seed.mkv");
    std::fs::copy(&input, &linked).unwrap();
    std::fs::hard_link(&linked, &seed).unwrap();
    let original_hash = stream_sha256_file(&seed).unwrap();
    let original_ino = seed.metadata().unwrap().ino();
    eprintln!("MPEG4/PCM input SHA256 {original_hash}");
    let item = sample_item("transcode", MediaKind::Movie, "Fixture");
    db.upsert_catalog_item(&item).await.unwrap();
    for (id, file) in [("single", &input), ("linked", &linked)] {
        let stat = file.metadata().unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: id.into(),
            catalog_item_id: item.id.clone(),
            path: file.clone(),
            size_bytes: stat.len(),
            dev: stat.dev(),
            ino: stat.ino(),
            quality_label: "fixture".into(),
            score: 0,
            source_info_hash: None,
            imported_at: Utc::now(),
        })
        .await
        .unwrap();
    }
    let engine = TranscodeEngine::new(
        TranscodeModuleConfig {
            target_codec: "h264".into(),
            ..Default::default()
        },
        db.clone(),
        EventBus::default(),
    );
    let plan = engine.plan_library_transcodes(Some(true)).await.unwrap();
    assert_eq!(plan.jobs.len(), 2);
    for job in &plan.jobs {
        let result = engine
            .execute_transcode_job(job, None, Some(false))
            .await
            .unwrap();
        assert!(result.executed && !result.dry_run);
        let path = result.output_path;
        let stat = path.metadata().unwrap();
        let file = db
            .list_media_files(None)
            .await
            .unwrap()
            .into_iter()
            .find(|f| f.path == path)
            .unwrap();
        assert_eq!(
            (file.dev, file.ino, file.size_bytes),
            (stat.dev(), stat.ino(), stat.len())
        );
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name,width,height:format=duration",
                "-of",
                "json",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(probe.status.success());
        let report: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        eprintln!("{:?} {report}", result.mode);
        assert_eq!(report["streams"][0]["codec_name"], "h264");
        assert_eq!(report["streams"][1]["codec_name"], "pcm_s16le");
        let seconds: f64 = report["format"]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((seconds - 30.).abs() < 0.5);
        assert!(Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i"])
            .arg(path)
            .args(["-f", "null", "-"])
            .status()
            .unwrap()
            .success());
    }
    assert_eq!(seed.metadata().unwrap().ino(), original_ino);
    assert_eq!(linked.metadata().unwrap().ino(), original_ino);
    assert_eq!(stream_sha256_file(&seed).unwrap(), original_hash);
    assert_eq!(db.list_media_files(None).await.unwrap().len(), 3);
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs FFmpeg with libx264 and ffprobe on PATH"]
async fn real_ffmpeg_tdarr_refuses_truncated_output_with_valid_metadata() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::process::Command;

    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let input = dir.path().join("linked.mkv");
    assert!(Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-t",
            "10",
            "-c:v",
            "mpeg4",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&input)
        .status()
        .unwrap()
        .success());
    let seed = dir.path().join("seed.mkv");
    std::fs::hard_link(&input, &seed).unwrap();
    let original_hash = stream_sha256_file(&seed).unwrap();
    let original_ino = seed.metadata().unwrap().ino();

    let item = sample_item("transcode-trunc", MediaKind::Movie, "Truncated Fixture");
    db.upsert_catalog_item(&item).await.unwrap();
    let stat = input.metadata().unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "linked".into(),
        catalog_item_id: item.id.clone(),
        path: input.clone(),
        size_bytes: stat.len(),
        dev: stat.dev(),
        ino: stat.ino(),
        quality_label: "fixture".into(),
        score: 0,
        source_info_hash: None,
        imported_at: Utc::now(),
    })
    .await
    .unwrap();

    // Wrapper runs real ffmpeg to transcode, then truncates the staged MKV to 50%
    // while keeping the Matroska header/duration metadata valid; decode uses real ffmpeg.
    let truncating_ffmpeg = dir.path().join("truncating_ffmpeg.sh");
    std::fs::write(
        &truncating_ffmpeg,
        r#"#!/bin/sh
set -eu
case "$*" in
    *"-f null -"*) exec ffmpeg "$@" ;;
esac
ffmpeg "$@"
eval out=\${$#}
size=$(wc -c < "$out")
half=$((size / 2))
head -c "$half" "$out" > "$out.part"
mv "$out.part" "$out"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&truncating_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

    let engine = TranscodeEngine::new(
        TranscodeModuleConfig {
            target_codec: "h264".into(),
            ..Default::default()
        },
        db.clone(),
        EventBus::default(),
    );
    let plan = engine.plan_library_transcodes(Some(true)).await.unwrap();
    let job = &plan.jobs[0];
    let err = engine
        .execute_transcode_job_with_tools(
            job,
            &truncating_ffmpeg,
            Path::new("ffprobe"),
            false,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("decode validation"),
        "unexpected error: {err}"
    );
    assert!(!cow_output_path(&input).exists());
    assert_eq!(seed.metadata().unwrap().ino(), original_ino);
    assert_eq!(input.metadata().unwrap().ino(), original_ino);
    assert_eq!(stream_sha256_file(&seed).unwrap(), original_hash);
    assert_eq!(db.list_media_files(None).await.unwrap().len(), 1);
    assert!(!std::fs::read_dir(dir.path()).unwrap().flatten().any(|e| e
        .file_name()
        .to_string_lossy()
        .starts_with(".monarr-transcode-")));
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

    let mut item = sample_item("mv-chk", MediaKind::Movie, "Large Stream");
    item.root_path = dir.path().to_path_buf();
    let large_identity = monarr_storage::StorageEngine::inspect_file(&large_mkv).unwrap();
    db.upsert_catalog_item(&item).await.unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-large".into(),
        catalog_item_id: item.id,
        path: large_mkv.clone(),
        size_bytes: large_identity.size_bytes,
        dev: large_identity.dev,
        ino: large_identity.ino,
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
async fn checkrr_missing_root_reports_unavailable_mount_without_marking_corrupt() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();

    let good_mkv = dir.path().join("Valid.mkv");
    std::fs::write(
        &good_mkv,
        [0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x02, 0x03, 0x04, 0x05],
    )
    .unwrap();
    let identity = monarr_storage::StorageEngine::inspect_file(&good_mkv).unwrap();

    let mut item = sample_item("mv-missing-root", MediaKind::Movie, "Missing Root");
    item.root_path = dir.path().join("missing-mount-root");
    db.upsert_catalog_item(&item).await.unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-missing-root".into(),
        catalog_item_id: item.id.clone(),
        path: good_mkv,
        size_bytes: identity.size_bytes,
        dev: identity.dev,
        ino: identity.ino,
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    })
    .await
    .unwrap();

    let checkrr = IntegrityEngine::new(IntegrityModuleConfig::default(), db.clone(), events);
    let offline_rep = checkrr.scan_all().await.unwrap();
    assert_eq!(offline_rep.scanned, 1);
    assert_eq!(offline_rep.healthy, 0);
    assert_eq!(offline_rep.corrupt, 0);
    assert!(!offline_rep.results[0].healthy);
    assert!(!offline_rep.results[0].reacquire_recommended);
    assert!(offline_rep.results[0].detail.contains("unavailable mount"));

    item.root_path = dir.path().to_path_buf();
    db.upsert_catalog_item(&item).await.unwrap();
    let online_rep = checkrr.scan_all().await.unwrap();
    assert_eq!(online_rep.scanned, 1);
    assert_eq!(online_rep.healthy, 1);
    assert_eq!(online_rep.corrupt, 0);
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

#[cfg(unix)]
#[tokio::test]
async fn p09d_claimed_recipe_transcode_rejects_truncated_output_and_preserves_seed() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tokio_util::sync::CancellationToken;

    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("tdarr_recipe_exec.db")).unwrap();
    let events = EventBus::default();

    let source = dir.path().join("Episode.S01E01.mkv");
    let seed = dir.path().join("seed-Episode.S01E01.mkv");
    std::fs::write(&source, b"ORIGINAL-H264-BYTES").unwrap();
    std::fs::hard_link(&source, &seed).unwrap();
    let orig_ino = std::fs::metadata(&source).unwrap().ino();
    let orig_hash = stream_sha256_file(&seed).unwrap();

    let mut item = sample_item("mv-recipe-exec", MediaKind::Movie, "Recipe Fixture");
    item.root_path = dir.path().to_path_buf();
    let stat = std::fs::metadata(&source).unwrap();
    db.upsert_catalog_item(&item).await.unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: "mf-recipe-exec".into(),
        catalog_item_id: item.id.clone(),
        path: source.clone(),
        size_bytes: stat.len(),
        dev: stat.dev(),
        ino: orig_ino,
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    })
    .await
    .unwrap();

    let ffprobe_bin = dir.path().join("ffprobe");
    std::fs::write(
        &ffprobe_bin,
        r#"#!/bin/sh
case "$*" in
  *.monarr-transcode-*)
    printf '%s\n' '{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc","width":1920,"height":1080},{"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"eng"}}],"format":{"format_name":"matroska,webm","duration":"20.0"}}'
    ;;
  *)
    printf '%s\n' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},{"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"eng"}},{"index":2,"codec_type":"audio","codec_name":"aac","tags":{"language":"spa"}}],"format":{"format_name":"matroska,webm","duration":"20.0"}}'
    ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&ffprobe_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let truncated_ffmpeg = dir.path().join("truncated_ffmpeg");
    std::fs::write(
        &truncated_ffmpeg,
        "#!/bin/sh\ncase \"$*\" in *\"-f null -\"*) printf 'out_time_us=4000000\\nprogress=end\\n'; exit 0;; esac\neval out=\\${$#}\nprintf 'TRUNCATED-HEVC' > \"$out\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&truncated_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

    let good_ffmpeg = dir.path().join("good_ffmpeg");
    std::fs::write(
        &good_ffmpeg,
        "#!/bin/sh\ncase \"$*\" in *\"-f null -\"*) printf 'out_time_us=20000000\\nprogress=end\\n'; exit 0;; esac\neval out=\\${$#}\nprintf 'VALID-HEVC-OUTPUT' > \"$out\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&good_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

    let now = Utc::now();
    let job = monarr_db::PostprocessJobV2Row {
        id: "pp-tdarr-recipe-1".into(),
        module_id: "transcode".into(),
        catalog_item_id: Some(item.id.clone()),
        media_file_id: Some("mf-recipe-exec".into()),
        job_kind: "transcode".into(),
        status: "running".into(),
        priority: 50,
        attempts: 1,
        max_attempts: 5,
        next_run_at: now,
        started_at: Some(now),
        finished_at: None,
        lease_owner: Some("boot#claim-1".into()),
        lease_expires_at: Some(now + ChronoDuration::seconds(60)),
        last_error: None,
        inode_lock_checked: true,
        dry_run: false,
        detail_json: serde_json::json!({
            "preset": {
                "source": "tdarr",
                "flowPlugins": [
                    { "pluginName": "checkVideoCodec", "inputsDB": { "codecs": ["h264"] } },
                    { "pluginName": "ffmpegCommandRemuxContainer", "inputsDB": { "container": "mkv" } },
                    { "pluginName": "ffmpegCommandKeepAudioLanguages", "inputsDB": { "keep_audio_languages": ["eng"] } },
                    { "pluginName": "ffmpegCommandSetVideoEncoder", "inputsDB": { "codec": "hevc", "hardware": "cpu", "threads": 4 } }
                ]
            }
        }),
        result_json: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    };
    db.insert_postprocess_job_v2(&job).await.unwrap();

    let engine = TranscodeEngine::new(
        TranscodeModuleConfig {
            dry_run: false,
            target_codec: "hevc".into(),
            copy_on_write_on_hardlink: true,
            respect_hnr_lock: true,
        },
        db.clone(),
        events,
    );

    // 1. Truncated output with valid header is rejected before publication; seed unchanged.
    let err = engine
        .execute_claimed_postprocess_job_with_tools(
            &job,
            &truncated_ffmpeg,
            &ffprobe_bin,
            Some(std::slice::from_ref(&dir.path().to_path_buf())),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("decoded timeline"));
    assert!(!cow_output_path(&source).exists());
    assert_eq!(stream_sha256_file(&seed).unwrap(), orig_hash);
    assert_eq!(std::fs::metadata(&seed).unwrap().ino(), orig_ino);
    assert_eq!(
        db.list_postprocess_jobs_v2(Some(item.id.clone()))
            .await
            .unwrap()[0]
            .status,
        "running"
    );

    // 2. Valid decode publishes CoW output on a new inode, preserves seed, and keeps
    //    claimed job status owned by PostProcessWorker.
    let out = engine
        .execute_claimed_postprocess_job_with_tools(
            &job,
            &good_ffmpeg,
            &ffprobe_bin,
            Some(std::slice::from_ref(&dir.path().to_path_buf())),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out["outcome"], "completed");
    assert_eq!(out["status"], "succeeded");
    assert_eq!(out["execution_mode"], "copy_on_write");
    assert_eq!(out["executed"], true);
    let cow_path = cow_output_path(&source);
    assert_eq!(std::fs::read(&cow_path).unwrap(), b"VALID-HEVC-OUTPUT");
    assert_ne!(std::fs::metadata(&cow_path).unwrap().ino(), orig_ino);
    assert_eq!(stream_sha256_file(&seed).unwrap(), orig_hash);
    assert_eq!(
        db.list_postprocess_jobs_v2(Some(item.id)).await.unwrap()[0].status,
        "running"
    );
}
