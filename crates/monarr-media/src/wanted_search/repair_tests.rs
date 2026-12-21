use super::*;
use monarr_core::{TransferBinding, TransferBindingState};
use monarr_db::UsenetQueueLookup;
use tokio_util::sync::CancellationToken;

struct ExhaustedSeed<'a> {
    item_id: &'a str,
    node_ids: Vec<String>,
    category: &'a str,
    binding_id: &'a str,
    info_hash: &'a str,
    release_title: &'a str,
    state: TransferState,
    client_state: Option<&'a str>,
}

async fn seed_native_usenet_job(db: &Database, seed: ExhaustedSeed<'_>) {
    let now = Utc::now();
    let binding = TransferBinding {
        id: seed.binding_id.to_string(),
        info_hash: seed.info_hash.to_string(),
        catalog_item_id: seed.item_id.to_string(),
        node_ids: seed.node_ids,
        indexer_id: Some("mock-torznab".into()),
        release_title: seed.release_title.to_string(),
        grab_score: Some(100),
        grab_cf_score: 0,
        grab_explanation: json!({}),
        state: TransferBindingState::Snatched,
        hnr_protected: false,
        blocklisted: false,
        blocklist_reason: None,
        created_at: now,
        updated_at: now,
    };
    db.bind_usenet_intent("usenet", &binding).await.unwrap();

    let mut info = TransferInfo {
        id: seed.info_hash.to_string(),
        info_hash: seed.info_hash.to_string(),
        name: seed.release_title.to_string(),
        backend: TransferBackendKind::Usenet,
        instance_id: "usenet".into(),
        state: TransferState::Queued,
        client_state: None,
        category: Some(seed.category.to_string()),
        added_at: now,
        ..Default::default()
    };
    let initial_cp = json!({
        "info": info,
        "generation": 1,
        "queue_generation": 1,
        "doc": { "files": [] },
        "file_states": [],
        "completed_segments": [],
    });
    assert!(db
        .reserve_usenet_submission(&info, &initial_cp, Some(binding.id.clone()))
        .await
        .unwrap());

    let identities = db
        .native_queue_identities(UsenetQueueLookup::Hashes(vec![seed.info_hash.to_string()]))
        .await
        .unwrap();
    assert_eq!(identities.len(), 1);
    assert!(identities[0].id > 0);
    assert!(!identities[0].marker.is_empty());

    info.state = seed.state;
    info.client_state = seed.client_state.map(str::to_owned);
    let final_cp = json!({
        "info": info,
        "generation": 1,
        "queue_generation": 1,
        "doc": { "files": [] },
        "file_states": [],
        "completed_segments": [],
    });
    db.save_usenet_job(&info, &final_cp).await.unwrap();
}

pub(super) async fn start_mock_indexer(
    xml_body: String,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let indexer_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = indexer_calls.clone();
    let app = Router::new().route(
        "/api",
        get(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            let body = xml_body.clone();
            async move { body }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/api"), indexer_calls, handle)
}

async fn blocklist_protocols_for(db: &Database, info_hash: &str, title: &str) -> Vec<String> {
    let hash_q = info_hash.to_ascii_lowercase();
    let title_q = title.to_string();
    db.with_conn(move |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT protocol FROM blocklist_entries
                 WHERE LOWER(COALESCE(info_hash, '')) = ?1 OR source_title = ?2",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([&hash_q, &title_q], |row| row.get::<_, String>(0))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
    .unwrap()
}

pub(super) async fn seed_tv_show_and_episodes(
    db: &Database,
    tv_root: &std::path::Path,
    create_roots: bool,
    show_id: &str,
    ep_ids: &[(&str, i32)],
) {
    let now = Utc::now();
    let show_root = tv_root.join("Show Alpha");
    if create_roots {
        std::fs::create_dir_all(&show_root).unwrap();
    }
    db.upsert_catalog_item(&CatalogItem {
        id: show_id.into(),
        kind: MediaKind::Tv,
        title: "Show Alpha".into(),
        year: Some(2024),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: show_root,
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();

    for &(ep_id, ep_num) in ep_ids {
        db.upsert_catalog_node(&CatalogNode {
            id: ep_id.into(),
            catalog_item_id: show_id.into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(ep_num),
            title: format!("Episode {ep_num}"),
            monitored: true,
            air_or_release_at: Some(now - ChronoDuration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn repair_replacement_tv_grabs_distinct_alternative_and_blocklists_failed_usenet() {
    let dir = tempdir().unwrap();
    let failed_title = "Show.Alpha.S01E01.1080p.WEB-DL-BADGRP";
    let alt_title = "Show.Alpha.S01E01.1080p.WEB-DL-GOODGRP";
    let alt_hash = "2222222222222222222222222222222222222222";
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{failed_title}</title>
      <guid>guid-failed</guid>
      <link>magnet:?xt=urn:btih:1111111111111111111111111111111111111111</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="30" />
    </item>
    <item>
      <title>{alt_title}</title>
      <guid>guid-alt</guid>
      <link>magnet:?xt=urn:btih:{alt_hash}</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
    <item>
      <title>Show.Alpha.S01E02.1080p.WEB-DL-SIBLING</title>
      <guid>guid-sibling</guid>
      <link>magnet:?xt=urn:btih:3333333333333333333333333333333333333333</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="50" />
    </item>
  </channel>
</rss>"#
    );
    let (url, indexer_calls, _server) = start_mock_indexer(xml).await;

    let tv_root = dir.path().join("tv");
    let (mgr, db, backend) = setup_manager(
        MediaConfig {
            tv_root: tv_root.clone(),
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            ..Default::default()
        },
        Some(url),
    )
    .await;

    seed_tv_show_and_episodes(
        &db,
        &tv_root,
        true,
        "show-alpha",
        &[("ep-1", 1), ("ep-2", 2)],
    )
    .await;

    let failed_hash = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";
    seed_native_usenet_job(
        &db,
        ExhaustedSeed {
            item_id: "show-alpha",
            node_ids: vec!["ep-1".into()],
            category: "tv",
            binding_id: "nzb-tv-failed-1",
            info_hash: failed_hash,
            release_title: failed_title,
            state: TransferState::Error,
            client_state: Some("repair_exhausted"),
        },
    )
    .await;

    let cancel = CancellationToken::new();
    let grabbed = mgr
        .recover_exhausted_video_repairs(None, &cancel)
        .await
        .unwrap();
    assert_eq!(grabbed, 1);
    assert!(indexer_calls.load(Ordering::SeqCst) >= 1);
    assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);

    assert!(db
        .is_release_blocklisted(Some(failed_hash), failed_title)
        .await
        .unwrap());
    assert_eq!(
        blocklist_protocols_for(&db, failed_hash, failed_title).await,
        vec!["usenet".to_string()]
    );

    let bindings = db
        .list_transfer_bindings_for_item("show-alpha")
        .await
        .unwrap();
    let failed_binding = bindings.iter().find(|b| b.id == "nzb-tv-failed-1").unwrap();
    assert!(failed_binding.blocklisted);
    let alt_bindings: Vec<_> = bindings.iter().filter(|b| !b.blocklisted).collect();
    assert_eq!(alt_bindings.len(), 1);
    assert_eq!(alt_bindings[0].release_title, alt_title);
    assert_eq!(alt_bindings[0].info_hash, alt_hash);
    assert_eq!(alt_bindings[0].node_ids, vec!["ep-1".to_string()]);
    assert!(!bindings
        .iter()
        .any(|b| b.node_ids.contains(&"ep-2".to_string())));

    let history = db.list_grab_history_for_item("show-alpha").await.unwrap();
    assert!(history.iter().any(|h| h.release_title == failed_title));
    assert_eq!(
        history
            .iter()
            .filter(|h| h.release_title == alt_title)
            .count(),
        1
    );

    let calls_after_first = indexer_calls.load(Ordering::SeqCst);
    let replay = mgr
        .recover_exhausted_video_repairs(None, &cancel)
        .await
        .unwrap();
    assert_eq!(replay, 0);
    assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);
    assert_eq!(indexer_calls.load(Ordering::SeqCst), calls_after_first);
}

#[tokio::test]
async fn repair_replacement_movie_grabs_distinct_alternative_and_blocklists_failed_usenet() {
    let dir = tempdir().unwrap();
    let failed_title = "Arrival.2016.1080p.WEB-DL-BADGRP";
    let alt_title = "Arrival.2016.1080p.WEB-DL-GOODGRP";
    let alt_hash = "4444444444444444444444444444444444444444";
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{failed_title}</title>
      <guid>guid-mov-failed</guid>
      <link>magnet:?xt=urn:btih:1111111111111111111111111111111111111111</link>
      <size>4048576000</size>
      <torznab:attr name="seeders" value="30" />
    </item>
    <item>
      <title>{alt_title}</title>
      <guid>guid-mov-alt</guid>
      <link>magnet:?xt=urn:btih:{alt_hash}</link>
      <size>4048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
    <item>
      <title>Dune.2021.1080p.WEB-DL-SIBLING</title>
      <guid>guid-mov-sibling</guid>
      <link>magnet:?xt=urn:btih:5555555555555555555555555555555555555555</link>
      <size>4048576000</size>
      <torznab:attr name="seeders" value="50" />
    </item>
  </channel>
</rss>"#
    );
    let (url, indexer_calls, _server) = start_mock_indexer(xml).await;

    let movie_root = dir.path().join("movies");
    let (mgr, db, backend) = setup_manager(
        MediaConfig {
            movie_root: movie_root.clone(),
            movie_automation_enabled: true,
            movie_automation_dry_run: false,
            ..Default::default()
        },
        Some(url),
    )
    .await;

    let now = Utc::now();
    let arrival_dir = movie_root.join("Arrival (2016)");
    let dune_dir = movie_root.join("Dune (2021)");
    std::fs::create_dir_all(&arrival_dir).unwrap();
    std::fs::create_dir_all(&dune_dir).unwrap();

    db.upsert_catalog_item(&CatalogItem {
        id: "mov-arrival".into(),
        kind: MediaKind::Movie,
        title: "Arrival".into(),
        year: Some(2016),
        external_id: Some("tt2543164".into()),
        monitored: true,
        quality_profile: "default".into(),
        root_path: arrival_dir,
        status: "wanted".into(),
        metadata_json: json!({
            "imdb_id": "tt2543164",
            "digital_release": (now - ChronoDuration::days(30)).to_rfc3339(),
        }),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();
    db.upsert_catalog_item(&CatalogItem {
        id: "mov-dune".into(),
        kind: MediaKind::Movie,
        title: "Dune".into(),
        year: Some(2021),
        external_id: Some("tt1160419".into()),
        monitored: true,
        quality_profile: "default".into(),
        root_path: dune_dir,
        status: "wanted".into(),
        metadata_json: json!({
            "imdb_id": "tt1160419",
            "digital_release": (now - ChronoDuration::days(30)).to_rfc3339(),
        }),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();

    let failed_hash = "bbbb1111cccc2222dddd3333eeee4444ffff5555";
    seed_native_usenet_job(
        &db,
        ExhaustedSeed {
            item_id: "mov-arrival",
            node_ids: Vec::new(),
            category: "movies",
            binding_id: "nzb-mov-failed-1",
            info_hash: failed_hash,
            release_title: failed_title,
            state: TransferState::Error,
            client_state: Some("repair_exhausted"),
        },
    )
    .await;

    let cancel = CancellationToken::new();
    let grabbed = mgr
        .recover_exhausted_video_repairs(None, &cancel)
        .await
        .unwrap();
    assert_eq!(grabbed, 1);
    assert!(indexer_calls.load(Ordering::SeqCst) >= 1);
    assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);

    assert!(db
        .is_release_blocklisted(Some(failed_hash), failed_title)
        .await
        .unwrap());
    assert_eq!(
        blocklist_protocols_for(&db, failed_hash, failed_title).await,
        vec!["usenet".to_string()]
    );

    let bindings = db
        .list_transfer_bindings_for_item("mov-arrival")
        .await
        .unwrap();
    assert!(bindings
        .iter()
        .any(|b| b.id == "nzb-mov-failed-1" && b.blocklisted));
    let alt_bindings: Vec<_> = bindings.iter().filter(|b| !b.blocklisted).collect();
    assert_eq!(alt_bindings.len(), 1);
    assert_eq!(alt_bindings[0].release_title, alt_title);
    assert_eq!(alt_bindings[0].info_hash, alt_hash);
    assert!(alt_bindings[0].node_ids.is_empty());
    assert!(db
        .list_transfer_bindings_for_item("mov-dune")
        .await
        .unwrap()
        .is_empty());

    let history = db.list_grab_history_for_item("mov-arrival").await.unwrap();
    assert!(history.iter().any(|h| h.release_title == failed_title));
    assert_eq!(
        history
            .iter()
            .filter(|h| h.release_title == alt_title)
            .count(),
        1
    );

    let replay = mgr
        .recover_exhausted_video_repairs(None, &cancel)
        .await
        .unwrap();
    assert_eq!(replay, 0);
    assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn repair_replacement_concurrent_scan_does_not_replay_or_double_grab() {
    let dir = tempdir().unwrap();
    let failed_title = "Show.Alpha.S01E01.1080p.WEB-DL-BADGRP";
    let alt_title = "Show.Alpha.S01E01.1080p.WEB-DL-GOODGRP";
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{failed_title}</title>
      <guid>guid-conc-fail</guid>
      <link>magnet:?xt=urn:btih:1111111111111111111111111111111111111111</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
    <item>
      <title>{alt_title}</title>
      <guid>guid-conc-alt</guid>
      <link>magnet:?xt=urn:btih:6666666666666666666666666666666666666666</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
    );
    let (url, _calls, _server) = start_mock_indexer(xml).await;

    let tv_root = dir.path().join("tv");
    let (mgr, db, backend) = setup_manager(
        MediaConfig {
            tv_root: tv_root.clone(),
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            ..Default::default()
        },
        Some(url),
    )
    .await;

    seed_tv_show_and_episodes(&db, &tv_root, true, "show-conc", &[("conc-ep-1", 1)]).await;
    seed_native_usenet_job(
        &db,
        ExhaustedSeed {
            item_id: "show-conc",
            node_ids: vec!["conc-ep-1".into()],
            category: "tv",
            binding_id: "nzb-conc-1",
            info_hash: "cccc1111dddd2222eeee3333ffff4444aaaa5555",
            release_title: failed_title,
            state: TransferState::Error,
            client_state: Some("repair_exhausted"),
        },
    )
    .await;

    let cancel = CancellationToken::new();
    let (r1, r2) = tokio::join!(
        mgr.recover_exhausted_video_repairs(None, &cancel),
        mgr.recover_exhausted_video_repairs(None, &cancel)
    );
    assert_eq!(r1.unwrap() + r2.unwrap(), 1);
    assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);

    let bindings = db
        .list_transfer_bindings_for_item("show-conc")
        .await
        .unwrap();
    let active: Vec<_> = bindings.iter().filter(|b| !b.blocklisted).collect();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].release_title, alt_title);
}

#[tokio::test]
async fn repair_replacement_negative_disabled_dry_run_and_canary_consume_no_attempt_or_blocklist() {
    let dir = tempdir().unwrap();
    let (url, indexer_calls, _server) = start_mock_indexer(
        r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel></channel></rss>"#
            .into(),
    )
    .await;

    let tv_root = dir.path().join("tv");
    let (mgr, db, backend) = setup_manager(
        MediaConfig {
            tv_root: tv_root.clone(),
            tv_automation_enabled: false,
            tv_automation_dry_run: false,
            ..Default::default()
        },
        Some(url),
    )
    .await;

    let failed_title = "Show.Alpha.S01E01.1080p.WEB-DL-BADGRP";
    let failed_hash = "dddd1111eeee2222ffff3333aaaa4444bbbb5555";
    seed_tv_show_and_episodes(&db, &tv_root, true, "show-neg", &[("neg-ep-1", 1)]).await;
    seed_native_usenet_job(
        &db,
        ExhaustedSeed {
            item_id: "show-neg",
            node_ids: vec!["neg-ep-1".into()],
            category: "tv",
            binding_id: "nzb-neg-1",
            info_hash: failed_hash,
            release_title: failed_title,
            state: TransferState::Error,
            client_state: Some("repair_exhausted"),
        },
    )
    .await;

    let seeded_bindings = db
        .list_transfer_bindings_for_item("show-neg")
        .await
        .unwrap();
    assert_eq!(seeded_bindings.len(), 1);
    assert!(!seeded_bindings[0].blocklisted);
    assert_eq!(seeded_bindings[0].state, TransferBindingState::Failed);

    let cancel = CancellationToken::new();
    for cfg in [
        MediaConfig {
            tv_root: tv_root.clone(),
            tv_automation_enabled: false,
            tv_automation_dry_run: false,
            ..Default::default()
        },
        MediaConfig {
            tv_root: tv_root.clone(),
            tv_automation_enabled: true,
            tv_automation_dry_run: true,
            ..Default::default()
        },
        MediaConfig {
            tv_root: tv_root.clone(),
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            tv_canary_item_ids: vec!["other-show".into()],
            ..Default::default()
        },
    ] {
        mgr.update_media_config(cfg);
        let res = mgr.recover_exhausted_video_repairs(None, &cancel).await;
        assert!(matches!(res, Ok(0) | Err(MonarrError::Policy(_))));
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
        assert!(!db
            .is_release_blocklisted(Some(failed_hash), failed_title)
            .await
            .unwrap());
        let bindings = db
            .list_transfer_bindings_for_item("show-neg")
            .await
            .unwrap();
        assert_eq!(bindings.len(), 1);
        assert!(!bindings[0].blocklisted);
        assert_eq!(bindings[0].state, TransferBindingState::Failed);
    }
}

#[tokio::test]
async fn repair_replacement_negative_root_missing_consumes_no_attempt_or_blocklist() {
    let dir = tempdir().unwrap();
    let (url, indexer_calls, _server) = start_mock_indexer(
        r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel></channel></rss>"#
            .into(),
    )
    .await;

    let missing_tv_root = dir.path().join("missing-tv-root");
    let (mgr, db, backend) = setup_manager(
        MediaConfig {
            tv_root: missing_tv_root.clone(),
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            ..Default::default()
        },
        Some(url),
    )
    .await;

    let failed_title = "Show.Alpha.S01E01.1080p.WEB-DL-BADGRP";
    let failed_hash = "eeee1111ffff2222aaaa3333bbbb4444cccc5555";
    seed_tv_show_and_episodes(
        &db,
        &missing_tv_root,
        false,
        "show-noroot",
        &[("noroot-ep-1", 1)],
    )
    .await;
    seed_native_usenet_job(
        &db,
        ExhaustedSeed {
            item_id: "show-noroot",
            node_ids: vec!["noroot-ep-1".into()],
            category: "tv",
            binding_id: "nzb-noroot-1",
            info_hash: failed_hash,
            release_title: failed_title,
            state: TransferState::Error,
            client_state: Some("repair_exhausted"),
        },
    )
    .await;

    let cancel = CancellationToken::new();
    let res = mgr.recover_exhausted_video_repairs(None, &cancel).await;
    assert!(matches!(res, Ok(0) | Err(_)));
    assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
    assert!(!db
        .is_release_blocklisted(Some(failed_hash), failed_title)
        .await
        .unwrap());
    let bindings = db
        .list_transfer_bindings_for_item("show-noroot")
        .await
        .unwrap();
    assert_eq!(bindings.len(), 1);
    assert!(!bindings[0].blocklisted);
}

#[tokio::test]
async fn repair_replacement_negative_cancellation_consumes_no_attempt_or_blocklist() {
    let dir = tempdir().unwrap();
    let (url, indexer_calls, _server) = start_mock_indexer(
        r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel></channel></rss>"#
            .into(),
    )
    .await;

    let tv_root = dir.path().join("tv");
    let (mgr, db, backend) = setup_manager(
        MediaConfig {
            tv_root: tv_root.clone(),
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            ..Default::default()
        },
        Some(url),
    )
    .await;

    let failed_title = "Show.Alpha.S01E01.1080p.WEB-DL-BADGRP";
    let failed_hash = "ffff1111aaaa2222bbbb3333cccc4444dddd5555";
    seed_tv_show_and_episodes(&db, &tv_root, true, "show-cancel", &[("cancel-ep-1", 1)]).await;
    seed_native_usenet_job(
        &db,
        ExhaustedSeed {
            item_id: "show-cancel",
            node_ids: vec!["cancel-ep-1".into()],
            category: "tv",
            binding_id: "nzb-cancel-1",
            info_hash: failed_hash,
            release_title: failed_title,
            state: TransferState::Error,
            client_state: Some("repair_exhausted"),
        },
    )
    .await;

    let cancel = CancellationToken::new();
    cancel.cancel();
    let res = mgr.recover_exhausted_video_repairs(None, &cancel).await;
    assert!(matches!(res, Ok(0) | Err(_)));
    assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
    assert!(!db
        .is_release_blocklisted(Some(failed_hash), failed_title)
        .await
        .unwrap());
    let bindings = db
        .list_transfer_bindings_for_item("show-cancel")
        .await
        .unwrap();
    assert_eq!(bindings.len(), 1);
    assert!(!bindings[0].blocklisted);
}

#[tokio::test]
async fn repair_replacement_negative_stale_and_recoverable_states_consume_no_attempt_or_blocklist()
{
    let dir = tempdir().unwrap();
    let (url, indexer_calls, _server) = start_mock_indexer(
        r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel></channel></rss>"#
            .into(),
    )
    .await;

    let tv_root = dir.path().join("tv");
    let (mgr, db, backend) = setup_manager(
        MediaConfig {
            tv_root: tv_root.clone(),
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            ..Default::default()
        },
        Some(url),
    )
    .await;

    seed_tv_show_and_episodes(
        &db,
        &tv_root,
        true,
        "show-states",
        &[
            ("st-ep-1", 1),
            ("st-ep-2", 2),
            ("st-ep-3", 3),
            ("st-ep-4", 4),
            ("st-ep-5", 5),
        ],
    )
    .await;

    let cases = [
        (
            "st-ep-1",
            "nzb-st-1",
            "1010101010101010101010101010101010101010",
            "Show.Alpha.S01E01.Downloading",
            TransferState::Downloading,
            None,
        ),
        (
            "st-ep-2",
            "nzb-st-2",
            "2020202020202020202020202020202020202020",
            "Show.Alpha.S01E02.Repairing",
            TransferState::Checking,
            Some("par2_repair"),
        ),
        (
            "st-ep-3",
            "nzb-st-3",
            "3030303030303030303030303030303030303030",
            "Show.Alpha.S01E03.Retrying",
            TransferState::Queued,
            Some("retrying"),
        ),
        (
            "st-ep-4",
            "nzb-st-4",
            "4040404040404040404040404040404040404040",
            "Show.Alpha.S01E04.PlainFailed",
            TransferState::Error,
            Some("failed"),
        ),
        (
            "st-ep-5",
            "nzb-st-5",
            "5050505050505050505050505050505050505050",
            "Show.Alpha.S01E05.StaleRemoved",
            TransferState::Error,
            Some("repair_exhausted"),
        ),
    ];

    for (ep_id, bind_id, hash, title, state, client_state) in cases {
        seed_native_usenet_job(
            &db,
            ExhaustedSeed {
                item_id: "show-states",
                node_ids: vec![ep_id.into()],
                category: "tv",
                binding_id: bind_id,
                info_hash: hash,
                release_title: title,
                state,
                client_state,
            },
        )
        .await;
    }
    db.remove_usenet_job("5050505050505050505050505050505050505050")
        .await
        .unwrap();

    let cancel = CancellationToken::new();
    let grabbed = mgr
        .recover_exhausted_video_repairs(None, &cancel)
        .await
        .unwrap();
    assert_eq!(grabbed, 0);
    assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);

    for (_, _, hash, title, _, _) in cases {
        assert!(!db.is_release_blocklisted(Some(hash), title).await.unwrap());
    }
}
