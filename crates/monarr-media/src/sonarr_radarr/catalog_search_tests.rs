use super::{resolve_catalog_coverage_target_node_ids, InteractiveSearchRequest};
use crate::MediaManager;
use axum::{routing::get, Router};
use chrono::Utc;
use monarr_clients::TransferRouter;
use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig};
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, EventBus, ImportMode, MediaKind, NodeStatus,
    ReleaseCandidate,
};
use monarr_db::Database;
use monarr_indexers::IndexerHub;
use monarr_storage::StorageEngine;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tempfile::tempdir;
use tokio::net::TcpListener;

fn make_item(id: &str, kind: MediaKind, title: &str, root_path: PathBuf) -> CatalogItem {
    let now = Utc::now();
    CatalogItem {
        id: id.to_string(),
        kind,
        title: title.to_string(),
        year: Some(2024),
        external_id: None,
        monitored: true,
        quality_profile: "default".to_string(),
        root_path,
        status: "wanted".to_string(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    }
}

fn make_titled_node(
    id: &str,
    item_id: &str,
    parent_node_id: Option<&str>,
    node_kind: CatalogNodeKind,
    title: &str,
    monitored: bool,
    index_number: i32,
) -> CatalogNode {
    let mut node = make_node(
        id,
        item_id,
        parent_node_id,
        node_kind,
        monitored,
        index_number,
    );
    node.title = title.to_string();
    node
}

fn make_candidate(id: &str, title: &str) -> ReleaseCandidate {
    ReleaseCandidate {
        id: id.to_string(),
        indexer_id: "loopback".to_string(),
        indexer_name: "loopback".to_string(),
        title: title.to_string(),
        download_url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_string(),
        info_hash: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
        size_bytes: 10_485_760,
        seeders: Some(10),
        leechers: Some(2),
        is_freeleech: false,
        download_volume_factor: 1.0,
        upload_volume_factor: 1.0,
        published_at: Some(Utc::now()),
        categories: Vec::new(),
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: None,
        protocol: "torrent".to_string(),
        extra: BTreeMap::new(),
    }
}

fn make_node(
    id: &str,
    item_id: &str,
    parent_node_id: Option<&str>,
    node_kind: CatalogNodeKind,
    monitored: bool,
    index_number: i32,
) -> CatalogNode {
    let now = Utc::now();
    CatalogNode {
        id: id.to_string(),
        catalog_item_id: item_id.to_string(),
        parent_node_id: parent_node_id.map(str::to_string),
        node_kind,
        index_number: Some(index_number),
        secondary_index: None,
        title: format!("Node {id}"),
        monitored,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    }
}

#[tokio::test]
async fn catalog_coverage_interactive_search_requires_exact_monitored_occurrence_without_fetching_on_invalid_or_ambiguous(
) {
    let dir = tempdir().unwrap();
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = provider_calls.clone();

    let app = Router::new().route(
        "/api",
        get(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            async {
                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Test.Release.2024.FLAC-GROUP</title>
      <guid>guid-1</guid>
      <link>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
    </item>
  </channel>
</rss>"#
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");

    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();
    let indexers = IndexerHub::from_configs(
        &[IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Torznab,
            categories: Vec::new(),
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }],
        db.clone(),
        events.clone(),
    )
    .unwrap();

    let cfg = MediaConfig {
        tv_root: dir.path().join("tv"),
        movie_root: dir.path().join("movies"),
        music_root: dir.path().join("music"),
        book_root: dir.path().join("books"),
        ..Default::default()
    };
    let mgr = MediaManager::new(
        cfg,
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        indexers,
        TransferRouter::new(ExternalClientsConfig::default()),
        events,
    );

    let music_item = make_item(
        "music-1",
        MediaKind::Music,
        "Album One",
        dir.path().join("music/a1"),
    );
    db.upsert_catalog_item(&music_item).await.unwrap();
    for node in [
        make_node(
            "non-occ",
            &music_item.id,
            None,
            CatalogNodeKind::Season,
            true,
            1,
        ),
        make_node(
            "track-1",
            &music_item.id,
            None,
            CatalogNodeKind::Track,
            true,
            1,
        ),
        make_node(
            "track-2",
            &music_item.id,
            None,
            CatalogNodeKind::Track,
            true,
            2,
        ),
        make_node(
            "track-unmon",
            &music_item.id,
            None,
            CatalogNodeKind::Track,
            false,
            3,
        ),
    ] {
        db.upsert_catalog_node(&node).await.unwrap();
    }

    // Ambiguous (two monitored occurrences, node_id omitted) must fail without fetching.
    assert!(mgr
        .interactive_search(&music_item.id, InteractiveSearchRequest::default())
        .await
        .is_err());
    assert_eq!(provider_calls.load(Ordering::SeqCst), 0);

    // Invalid, unmonitored, empty, or non-occurrence node_id must fail without fetching.
    for bad_node in ["missing", "track-unmon", "non-occ", ""] {
        assert!(
            mgr.interactive_search(
                &music_item.id,
                InteractiveSearchRequest {
                    node_id: Some(bad_node.to_string()),
                    ..Default::default()
                },
            )
            .await
            .is_err(),
            "expected rejection for node_id={bad_node:?}"
        );
        assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
    }

    // Exact valid monitored occurrence succeeds and sets target_node_ids.
    let report = mgr
        .interactive_search(
            &music_item.id,
            InteractiveSearchRequest {
                node_id: Some("track-1".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
    assert!(!report.results.is_empty());
    for res in &report.results {
        assert_eq!(res.target_node_ids, vec!["track-1".to_string()]);
        assert!(res.policy_revision.is_some());
    }

    // Single eligible occurrence is inferred when node_id is omitted across remaining kinds.
    let mut expected_calls = 1;
    for (kind, occ_kind) in [
        (MediaKind::Book, CatalogNodeKind::Edition),
        (MediaKind::Audiobook, CatalogNodeKind::Chapter),
        (MediaKind::Comic, CatalogNodeKind::Issue),
        (MediaKind::Manga, CatalogNodeKind::Chapter),
    ] {
        let item_id = format!("item-{}", kind.as_str());
        let occ_id = format!("occ-{}", kind.as_str());
        let unmon_id = format!("unmon-{}", kind.as_str());
        let item = make_item(
            &item_id,
            kind,
            "Single Target",
            dir.path().join(kind.as_str()),
        );
        db.upsert_catalog_item(&item).await.unwrap();
        db.upsert_catalog_node(&make_node(&occ_id, &item.id, None, occ_kind, true, 1))
            .await
            .unwrap();
        db.upsert_catalog_node(&make_node(&unmon_id, &item.id, None, occ_kind, false, 2))
            .await
            .unwrap();

        let report = mgr
            .interactive_search(&item.id, InteractiveSearchRequest::default())
            .await
            .unwrap();
        expected_calls += 1;
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);
        assert!(!report.results.is_empty());
        for res in &report.results {
            assert_eq!(res.target_node_ids, vec![occ_id.clone()]);
            assert!(res.policy_revision.is_some());
        }
    }

    // Non-CatalogCoverage fallback kind keeps existing empty target_node_ids behavior.
    let sub_item = make_item(
        "sub-1",
        MediaKind::Subtitle,
        "Subtitle Item",
        dir.path().join("sub"),
    );
    db.upsert_catalog_item(&sub_item).await.unwrap();
    let sub_report = mgr
        .interactive_search(&sub_item.id, InteractiveSearchRequest::default())
        .await
        .unwrap();
    expected_calls += 1;
    assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);
    assert!(!sub_report.results.is_empty());
    for res in &sub_report.results {
        assert!(res.target_node_ids.is_empty());
    }

    server.abort();
}

#[test]
fn resolve_catalog_coverage_target_node_ids_rejects_unmonitored_parent_and_empty_selection() {
    let item = make_item(
        "music-1",
        MediaKind::Music,
        "Album",
        PathBuf::from("/tmp/music"),
    );
    let unmon_parent = make_node("album-1", &item.id, None, CatalogNodeKind::Season, false, 1);
    let child_under_unmon = make_node(
        "track-1",
        &item.id,
        Some("album-1"),
        CatalogNodeKind::Track,
        true,
        1,
    );
    let mon_track = make_node("track-2", &item.id, None, CatalogNodeKind::Track, true, 2);

    assert!(resolve_catalog_coverage_target_node_ids(
        &item,
        std::slice::from_ref(&mon_track),
        Some("")
    )
    .is_err());
    assert!(resolve_catalog_coverage_target_node_ids(&item, &[], None).is_err());
    assert!(resolve_catalog_coverage_target_node_ids(
        &item,
        &[unmon_parent, child_under_unmon],
        None,
    )
    .is_err());
    assert_eq!(
        resolve_catalog_coverage_target_node_ids(&item, &[mon_track], None).unwrap(),
        vec!["track-2".to_string()]
    );
}

#[tokio::test]
async fn catalog_coverage_preview_and_review_share_policy_revision_and_enforce_exact_targets() {
    let dir = tempdir().unwrap();
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = provider_calls.clone();
    let feed_title = Arc::new(Mutex::new(String::from("Golden Hour Daybreak FLAC")));
    let feed_title_ref = feed_title.clone();

    let app = Router::new().route(
        "/api",
        get(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            let title = feed_title_ref.lock().unwrap().clone();
            async move {
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{title}</title>
      <guid>guid-1</guid>
      <link>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
    </item>
  </channel>
</rss>"#
                )
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");

    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();
    let indexers = IndexerHub::from_configs(
        &[IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Torznab,
            categories: Vec::new(),
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }],
        db.clone(),
        events.clone(),
    )
    .unwrap();

    let cfg = MediaConfig {
        tv_root: dir.path().join("tv"),
        movie_root: dir.path().join("movies"),
        music_root: dir.path().join("music"),
        book_root: dir.path().join("books"),
        ..Default::default()
    };
    let mgr = MediaManager::new(
        cfg,
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        indexers,
        TransferRouter::new(ExternalClientsConfig::default()),
        events,
    );

    let mut expected_calls = 0usize;
    for (kind, parent_kind, occ_kind, release_title) in [
        (
            MediaKind::Music,
            CatalogNodeKind::Album,
            CatalogNodeKind::Track,
            "Golden Hour Daybreak FLAC",
        ),
        (
            MediaKind::Book,
            CatalogNodeKind::Work,
            CatalogNodeKind::Edition,
            "Golden Hour Daybreak EPUB",
        ),
        (
            MediaKind::Audiobook,
            CatalogNodeKind::Edition,
            CatalogNodeKind::Chapter,
            "Golden Hour Daybreak AAC M4B",
        ),
        (
            MediaKind::Comic,
            CatalogNodeKind::Collection,
            CatalogNodeKind::Issue,
            "Golden Hour Daybreak CBZ",
        ),
        (
            MediaKind::Manga,
            CatalogNodeKind::Collection,
            CatalogNodeKind::Chapter,
            "Golden Hour Daybreak CBZ",
        ),
    ] {
        let slug = kind.as_str();
        let item_id = format!("item-pr-{slug}");
        let parent_id = format!("parent-pr-{slug}");
        let occ_id = format!("occ-pr-{slug}");

        let item = make_item(&item_id, kind, "Golden Hour", dir.path().join(slug));
        db.upsert_catalog_item(&item).await.unwrap();
        db.upsert_catalog_node(&make_titled_node(
            &parent_id,
            &item.id,
            None,
            parent_kind,
            "Golden Hour",
            true,
            1,
        ))
        .await
        .unwrap();
        db.upsert_catalog_node(&make_titled_node(
            &occ_id,
            &item.id,
            Some(&parent_id),
            occ_kind,
            "Daybreak",
            true,
            1,
        ))
        .await
        .unwrap();

        *feed_title.lock().unwrap() = release_title.to_string();
        let preview = mgr
            .interactive_search(&item.id, InteractiveSearchRequest::default())
            .await
            .unwrap();
        expected_calls += 1;
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);

        let preview_row = preview
            .results
            .iter()
            .find(|r| r.candidate.title == release_title)
            .expect("matching preview result");
        assert!(
            preview_row.approved,
            "preview should approve {release_title}"
        );
        assert!(preview_row.title_matched);
        assert_eq!(preview_row.target_node_ids, vec![occ_id.clone()]);
        let preview_revision = preview_row
            .policy_revision
            .clone()
            .expect("preview policy_revision");

        let candidate = make_candidate(&format!("cand-{slug}"), release_title);
        let (reviewed_nodes, explanation) = mgr
            .review_manual_grab(&item.id, &candidate, None, vec![occ_id.clone()], false)
            .await
            .unwrap();
        assert_eq!(
            provider_calls.load(Ordering::SeqCst),
            expected_calls,
            "supplied candidate review must make 0 extra indexer calls"
        );
        assert_eq!(reviewed_nodes, vec![occ_id.clone()]);
        assert!(explanation.accepted);
        assert_eq!(
            explanation.policy_revision.as_deref(),
            Some(preview_revision.as_str())
        );

        let wrong_format = make_candidate(&format!("bad-fmt-{slug}"), "Golden Hour Daybreak EXE");
        let wrong_title = make_candidate(&format!("bad-title-{slug}"), "Silver Night Dusk FLAC");
        for force in [false, true] {
            assert!(
                mgr.review_manual_grab(&item.id, &wrong_format, None, vec![occ_id.clone()], force)
                    .await
                    .is_err(),
                "wrong format must be rejected for {slug} (force={force})"
            );
            assert!(
                mgr.review_manual_grab(&item.id, &wrong_title, None, vec![occ_id.clone()], force)
                    .await
                    .is_err(),
                "wrong title must be rejected for {slug} (force={force})"
            );
            assert!(
                mgr.review_manual_grab(
                    &item.id,
                    &candidate,
                    None,
                    vec![format!("changed-edition-{slug}")],
                    force,
                )
                .await
                .is_err(),
                "changed edition selection must be rejected for {slug} (force={force})"
            );
            assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);
        }
    }

    // Ambiguous monitored occurrences must fail both preview and review without extra indexer calls.
    db.upsert_catalog_node(&make_titled_node(
        "occ-pr-music-2",
        "item-pr-music",
        Some("parent-pr-music"),
        CatalogNodeKind::Track,
        "Daybreak",
        true,
        2,
    ))
    .await
    .unwrap();
    let music_candidate = make_candidate("cand-music-ambig", "Golden Hour Daybreak FLAC");
    assert!(mgr
        .interactive_search("item-pr-music", InteractiveSearchRequest::default())
        .await
        .is_err());
    for force in [false, true] {
        assert!(mgr
            .review_manual_grab("item-pr-music", &music_candidate, None, Vec::new(), force)
            .await
            .is_err());
    }
    assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);

    // Unmonitored occurrence must fail both preview and review without extra indexer calls.
    let unmon_item = make_item(
        "item-pr-unmon",
        MediaKind::Book,
        "Golden Hour",
        dir.path().join("book-unmon"),
    );
    db.upsert_catalog_item(&unmon_item).await.unwrap();
    db.upsert_catalog_node(&make_titled_node(
        "parent-pr-unmon",
        &unmon_item.id,
        None,
        CatalogNodeKind::Work,
        "Golden Hour",
        true,
        1,
    ))
    .await
    .unwrap();
    db.upsert_catalog_node(&make_titled_node(
        "occ-pr-unmon",
        &unmon_item.id,
        Some("parent-pr-unmon"),
        CatalogNodeKind::Edition,
        "Daybreak",
        false,
        1,
    ))
    .await
    .unwrap();
    let book_candidate = make_candidate("cand-book-unmon", "Golden Hour Daybreak EPUB");
    assert!(mgr
        .interactive_search(&unmon_item.id, InteractiveSearchRequest::default())
        .await
        .is_err());
    for force in [false, true] {
        assert!(mgr
            .review_manual_grab(
                &unmon_item.id,
                &book_candidate,
                None,
                vec!["occ-pr-unmon".to_string()],
                force,
            )
            .await
            .is_err());
    }
    assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);

    server.abort();
}

#[test]
fn resolve_catalog_coverage_target_node_ids_expands_eligible_parent_and_rejects_ineligible_packs() {
    let music_item = make_item(
        "music-pack",
        MediaKind::Music,
        "Artist",
        PathBuf::from("/tmp/music-pack"),
    );
    let album = make_titled_node(
        "album-1",
        &music_item.id,
        None,
        CatalogNodeKind::Album,
        "Deluxe Album",
        true,
        1,
    );
    let track_2 = make_titled_node(
        "track-2",
        &music_item.id,
        Some("album-1"),
        CatalogNodeKind::Track,
        "Finale",
        true,
        2,
    );
    let track_1 = make_titled_node(
        "track-1",
        &music_item.id,
        Some("album-1"),
        CatalogNodeKind::Track,
        "Opening",
        true,
        1,
    );
    let music_nodes = vec![album.clone(), track_2.clone(), track_1.clone()];
    assert_eq!(
        resolve_catalog_coverage_target_node_ids(&music_item, &music_nodes, Some("album-1"))
            .unwrap(),
        vec!["track-1".to_string(), "track-2".to_string()]
    );
    assert!(resolve_catalog_coverage_target_node_ids(&music_item, &music_nodes, None).is_err());

    let track_unmon = make_titled_node(
        "track-3",
        &music_item.id,
        Some("album-1"),
        CatalogNodeKind::Track,
        "Bonus",
        false,
        3,
    );
    assert!(resolve_catalog_coverage_target_node_ids(
        &music_item,
        &[album, track_2, track_1, track_unmon],
        Some("album-1"),
    )
    .is_err());

    let comic_item = make_item(
        "comic-pack",
        MediaKind::Comic,
        "Hero",
        PathBuf::from("/tmp/comic-pack"),
    );
    let collection = make_titled_node(
        "col-1",
        &comic_item.id,
        None,
        CatalogNodeKind::Collection,
        "Omnibus",
        true,
        1,
    );
    let issue_2 = make_titled_node(
        "issue-2",
        &comic_item.id,
        Some("col-1"),
        CatalogNodeKind::Issue,
        "Second",
        true,
        2,
    );
    let issue_1 = make_titled_node(
        "issue-1",
        &comic_item.id,
        Some("col-1"),
        CatalogNodeKind::Issue,
        "First",
        true,
        1,
    );
    let comic_nodes = vec![collection, issue_2, issue_1];
    assert_eq!(
        resolve_catalog_coverage_target_node_ids(&comic_item, &comic_nodes, Some("col-1")).unwrap(),
        vec!["issue-1".to_string(), "issue-2".to_string()]
    );
    assert!(resolve_catalog_coverage_target_node_ids(&comic_item, &comic_nodes, None).is_err());

    let book_item = make_item(
        "book-pack",
        MediaKind::Book,
        "Novel",
        PathBuf::from("/tmp/book-pack"),
    );
    let work = make_titled_node(
        "work-1",
        &book_item.id,
        None,
        CatalogNodeKind::Work,
        "Novel",
        true,
        1,
    );
    let ed_1 = make_titled_node(
        "ed-1",
        &book_item.id,
        Some("work-1"),
        CatalogNodeKind::Edition,
        "Hardcover",
        true,
        1,
    );
    let ed_2 = make_titled_node(
        "ed-2",
        &book_item.id,
        Some("work-1"),
        CatalogNodeKind::Edition,
        "Paperback",
        true,
        2,
    );
    assert!(resolve_catalog_coverage_target_node_ids(
        &book_item,
        &[work, ed_1, ed_2],
        Some("work-1"),
    )
    .is_err());
}

#[tokio::test]
async fn catalog_coverage_pack_preview_and_review_expand_parent_and_reject_changed_sets() {
    let dir = tempdir().unwrap();
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = provider_calls.clone();
    let feed_title = Arc::new(Mutex::new(String::from("Artist Deluxe Album FLAC")));
    let feed_title_ref = feed_title.clone();

    let app = Router::new().route(
        "/api",
        get(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            let title = feed_title_ref.lock().unwrap().clone();
            async move {
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{title}</title>
      <guid>guid-pack-1</guid>
      <link>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
    </item>
  </channel>
</rss>"#
                )
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");

    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();
    let indexers = IndexerHub::from_configs(
        &[IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Torznab,
            categories: Vec::new(),
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }],
        db.clone(),
        events.clone(),
    )
    .unwrap();

    let cfg = MediaConfig {
        tv_root: dir.path().join("tv"),
        movie_root: dir.path().join("movies"),
        music_root: dir.path().join("music"),
        book_root: dir.path().join("books"),
        ..Default::default()
    };
    let mgr = MediaManager::new(
        cfg,
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        indexers,
        TransferRouter::new(ExternalClientsConfig::default()),
        events,
    );

    let mut expected_calls = 0usize;
    for (kind, item_title, parent_kind, parent_title, leaf_kind, release_title) in [
        (
            MediaKind::Music,
            "Artist",
            CatalogNodeKind::Album,
            "Deluxe Album",
            CatalogNodeKind::Track,
            "Artist Deluxe Album FLAC",
        ),
        (
            MediaKind::Comic,
            "Hero",
            CatalogNodeKind::Collection,
            "Omnibus",
            CatalogNodeKind::Issue,
            "Hero Omnibus CBZ",
        ),
    ] {
        let slug = kind.as_str();
        let item_id = format!("item-pack-{slug}");
        let parent_id = format!("parent-pack-{slug}");
        let leaf_1 = format!("leaf-pack-{slug}-1");
        let leaf_2 = format!("leaf-pack-{slug}-2");
        let leaf_3 = format!("leaf-pack-{slug}-3");

        let item = make_item(&item_id, kind, item_title, dir.path().join(slug));
        db.upsert_catalog_item(&item).await.unwrap();
        db.upsert_catalog_node(&make_titled_node(
            &parent_id,
            &item.id,
            None,
            parent_kind,
            parent_title,
            true,
            1,
        ))
        .await
        .unwrap();
        for (idx, (leaf_id, leaf_title)) in [
            (&leaf_1, "Opening"),
            (&leaf_2, "Middle"),
            (&leaf_3, "Finale"),
        ]
        .into_iter()
        .enumerate()
        {
            db.upsert_catalog_node(&make_titled_node(
                leaf_id,
                &item.id,
                Some(&parent_id),
                leaf_kind,
                leaf_title,
                true,
                (idx + 1) as i32,
            ))
            .await
            .unwrap();
        }

        // Omitted node_id never auto-selects a pack.
        assert!(mgr
            .interactive_search(&item.id, InteractiveSearchRequest::default())
            .await
            .is_err());
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);

        *feed_title.lock().unwrap() = release_title.to_string();
        let preview = mgr
            .interactive_search(
                &item.id,
                InteractiveSearchRequest {
                    node_id: Some(parent_id.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        expected_calls += 1;
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);
        assert_eq!(preview.queries.len(), 1);
        assert_eq!(
            preview.queries[0].text.as_deref(),
            Some(format!("{item_title} {parent_title}").as_str())
        );

        let preview_row = preview
            .results
            .iter()
            .find(|r| r.candidate.title == release_title)
            .expect("matching pack preview result");
        assert!(
            preview_row.approved,
            "pack preview should approve {release_title}"
        );
        assert!(preview_row.title_matched);
        let expected_leaves = vec![leaf_1.clone(), leaf_2.clone(), leaf_3.clone()];
        assert_eq!(preview_row.target_node_ids, expected_leaves);
        let preview_revision = preview_row
            .policy_revision
            .clone()
            .expect("pack preview policy_revision");

        let candidate = make_candidate(&format!("cand-pack-{slug}"), release_title);
        let (reviewed_nodes, explanation) = mgr
            .review_manual_grab(&item.id, &candidate, None, expected_leaves.clone(), false)
            .await
            .unwrap();
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);
        assert_eq!(reviewed_nodes, expected_leaves);
        assert!(explanation.accepted);
        assert_eq!(
            explanation.policy_revision.as_deref(),
            Some(preview_revision.as_str())
        );

        let wrong_format = make_candidate(
            &format!("bad-pack-fmt-{slug}"),
            &format!("{item_title} {parent_title} EXE"),
        );
        let wrong_title = make_candidate(
            &format!("bad-pack-title-{slug}"),
            &format!("Unrelated Other {slug} FLAC"),
        );
        for force in [false, true] {
            for bad_nodes in [
                vec![leaf_1.clone(), leaf_2.clone()],
                vec![leaf_2.clone(), leaf_1.clone(), leaf_3.clone()],
                vec![parent_id.clone()],
                vec![leaf_1.clone(), leaf_2.clone(), format!("changed-{slug}")],
            ] {
                assert!(
                    mgr.review_manual_grab(&item.id, &candidate, None, bad_nodes.clone(), force)
                        .await
                        .is_err(),
                    "changed/partial/parent set {bad_nodes:?} must be rejected for {slug} (force={force})"
                );
            }
            assert!(
                mgr.review_manual_grab(
                    &item.id,
                    &wrong_format,
                    None,
                    expected_leaves.clone(),
                    force
                )
                .await
                .is_err(),
                "wrong format must be rejected for {slug} pack (force={force})"
            );
            assert!(
                mgr.review_manual_grab(
                    &item.id,
                    &wrong_title,
                    None,
                    expected_leaves.clone(),
                    force
                )
                .await
                .is_err(),
                "wrong title must be rejected for {slug} pack (force={force})"
            );
            assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);
        }
    }

    server.abort();
}

#[tokio::test]
async fn shelfmark_edition_identifier_search_selects_requested_medium_and_holds_wrong_language() {
    let dir = tempdir().unwrap();
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = provider_calls.clone();
    let feed_title = Arc::new(Mutex::new(String::from(
        "Dune Standard Edition English EPUB",
    )));
    let feed_title_ref = feed_title.clone();

    let app = Router::new().route(
        "/api",
        get(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            let title = feed_title_ref.lock().unwrap().clone();
            async move {
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{title}</title>
      <guid>guid-shelfmark-1</guid>
      <link>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
    </item>
  </channel>
</rss>"#
                )
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");

    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();
    let indexers = IndexerHub::from_configs(
        &[IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Torznab,
            categories: Vec::new(),
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }],
        db.clone(),
        events.clone(),
    )
    .unwrap();

    let cfg = MediaConfig {
        tv_root: dir.path().join("tv"),
        movie_root: dir.path().join("movies"),
        music_root: dir.path().join("music"),
        book_root: dir.path().join("books"),
        ..Default::default()
    };
    let mgr = MediaManager::new(
        cfg,
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        indexers,
        TransferRouter::new(ExternalClientsConfig::default()),
        events,
    );

    let work_id = "work-dune-1965";
    let ebook_edition_id = "ed-shelfmark-ebook-1";
    let audio_edition_id = "ed-shelfmark-audio-1";
    let ebook_isbn13 = "9780441172719";
    let audio_isbn13 = "9781427201447";
    let other_isbn13 = "9780593099322";

    // Ebook item & nodes (Work -> Edition)
    let mut ebook_item = make_item(
        "shelfmark-ebook-item",
        MediaKind::Book,
        "Dune",
        dir.path().join("books/dune-ebook"),
    );
    ebook_item.metadata_json = json!({
        "work_id": work_id,
        "language": "en",
    });
    db.upsert_catalog_item(&ebook_item).await.unwrap();

    let mut ebook_work = make_titled_node(
        "work-ebook-1",
        &ebook_item.id,
        None,
        CatalogNodeKind::Work,
        "Dune",
        true,
        1,
    );
    ebook_work.domain_meta = json!({
        "work_id": work_id,
        "language": "en",
    });
    db.upsert_catalog_node(&ebook_work).await.unwrap();

    let mut ebook_edition = make_titled_node(
        "ed-ebook-1",
        &ebook_item.id,
        Some(&ebook_work.id),
        CatalogNodeKind::Edition,
        "Standard Edition",
        true,
        1,
    );
    ebook_edition.domain_meta = json!({
        "work_id": work_id,
        "edition_id": ebook_edition_id,
        "medium": "ebook",
        "language": "en",
        "isbn13": ebook_isbn13,
        "quality": "epub",
    });
    db.upsert_catalog_node(&ebook_edition).await.unwrap();
    let ebook_nodes = vec![ebook_work.clone(), ebook_edition.clone()];

    // Audiobook item & nodes (Work -> Edition -> Chapter) targeting the same work
    let mut audio_item = make_item(
        "shelfmark-audio-item",
        MediaKind::Audiobook,
        "Dune",
        dir.path().join("books/dune-audio"),
    );
    audio_item.metadata_json = json!({
        "work_id": work_id,
        "language": "en",
    });
    db.upsert_catalog_item(&audio_item).await.unwrap();

    let mut audio_work = make_titled_node(
        "work-audio-1",
        &audio_item.id,
        None,
        CatalogNodeKind::Work,
        "Dune",
        true,
        1,
    );
    audio_work.domain_meta = json!({
        "work_id": work_id,
        "language": "en",
    });
    db.upsert_catalog_node(&audio_work).await.unwrap();

    let mut audio_edition = make_titled_node(
        "ed-audio-1",
        &audio_item.id,
        Some(&audio_work.id),
        CatalogNodeKind::Edition,
        "Standard Edition",
        true,
        1,
    );
    audio_edition.domain_meta = json!({
        "work_id": work_id,
        "edition_id": audio_edition_id,
        "medium": "audiobook",
        "language": "en",
        "isbn13": audio_isbn13,
        "quality": "m4b",
    });
    db.upsert_catalog_node(&audio_edition).await.unwrap();

    let mut audio_chapter = make_titled_node(
        "ch-audio-1",
        &audio_item.id,
        Some(&audio_edition.id),
        CatalogNodeKind::Chapter,
        "Dune",
        true,
        1,
    );
    audio_chapter.domain_meta = json!({
        "work_id": work_id,
        "edition_id": audio_edition_id,
        "medium": "audiobook",
        "language": "en",
        "isbn13": audio_isbn13,
        "quality": "m4b",
    });
    db.upsert_catalog_node(&audio_chapter).await.unwrap();
    let audio_nodes = vec![
        audio_work.clone(),
        audio_edition.clone(),
        audio_chapter.clone(),
    ];

    let make_shelfmark_candidate = |id: &str,
                                    title: &str,
                                    ed_id: &str,
                                    medium: &str,
                                    lang: &str,
                                    isbn13: &str,
                                    quality: &str| {
        let mut cand = make_candidate(id, title);
        cand.extra.insert("work_id".into(), work_id.into());
        cand.extra.insert("edition_id".into(), ed_id.into());
        cand.extra.insert("medium".into(), medium.into());
        cand.extra.insert("language".into(), lang.into());
        cand.extra.insert("isbn13".into(), isbn13.into());
        cand.extra.insert("quality".into(), quality.into());
        cand
    };

    // 1. Actual interactive_search selects requested medium and rejects wrong language in title.
    *feed_title.lock().unwrap() = "Dune Standard Edition English EPUB".to_string();
    let ebook_search = mgr
        .interactive_search(
            &ebook_item.id,
            InteractiveSearchRequest {
                node_id: Some(ebook_edition.id.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
    assert_eq!(ebook_search.results.len(), 1);
    assert!(ebook_search.results[0].approved);
    assert!(ebook_search.results[0].title_matched);
    assert_eq!(
        ebook_search.results[0].target_node_ids,
        vec![ebook_edition.id.clone()]
    );
    assert!(ebook_search.results[0].policy_revision.is_some());

    *feed_title.lock().unwrap() = "Dune Standard Edition French EPUB".to_string();
    let ebook_wrong_lang_search = mgr
        .interactive_search(
            &ebook_item.id,
            InteractiveSearchRequest {
                node_id: Some(ebook_edition.id.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(provider_calls.load(Ordering::SeqCst), 2);
    assert_eq!(ebook_wrong_lang_search.results.len(), 1);
    assert!(!ebook_wrong_lang_search.results[0].approved);

    *feed_title.lock().unwrap() = "Dune Standard Edition English M4B".to_string();
    let audio_search = mgr
        .interactive_search(
            &audio_item.id,
            InteractiveSearchRequest {
                node_id: Some(audio_chapter.id.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(provider_calls.load(Ordering::SeqCst), 3);
    assert_eq!(audio_search.results.len(), 1);
    assert!(audio_search.results[0].approved);
    assert!(audio_search.results[0].title_matched);
    assert_eq!(
        audio_search.results[0].target_node_ids,
        vec![audio_chapter.id.clone()]
    );
    assert!(audio_search.results[0].policy_revision.is_some());

    // 2. Supplied interactive search + manual grab review with ReleaseCandidate.extra identifiers.
    let good_ebook = make_shelfmark_candidate(
        "cand-ebook-ok",
        "Dune Standard Edition English EPUB",
        ebook_edition_id,
        "ebook",
        "en",
        ebook_isbn13,
        "epub",
    );
    let ebook_preview = mgr
        .interactive_search_catalog_coverage(
            ebook_item.clone(),
            &ebook_nodes,
            InteractiveSearchRequest {
                node_id: Some(ebook_edition.id.clone()),
                ..Default::default()
            },
            Some(&good_ebook),
            0,
            std::time::Instant::now(),
        )
        .await
        .unwrap();
    assert_eq!(ebook_preview.results.len(), 1);
    assert!(ebook_preview.results[0].approved);
    let (reviewed_ebook_nodes, ebook_explanation) = mgr
        .review_manual_grab(
            &ebook_item.id,
            &good_ebook,
            None,
            vec![ebook_edition.id.clone()],
            false,
        )
        .await
        .unwrap();
    assert_eq!(reviewed_ebook_nodes, vec![ebook_edition.id.clone()]);
    assert!(ebook_explanation.accepted);

    let good_audio = make_shelfmark_candidate(
        "cand-audio-ok",
        "Dune Standard Edition English M4B",
        audio_edition_id,
        "audiobook",
        "en",
        audio_isbn13,
        "m4b",
    );
    let audio_preview = mgr
        .interactive_search_catalog_coverage(
            audio_item.clone(),
            &audio_nodes,
            InteractiveSearchRequest {
                node_id: Some(audio_chapter.id.clone()),
                ..Default::default()
            },
            Some(&good_audio),
            0,
            std::time::Instant::now(),
        )
        .await
        .unwrap();
    assert_eq!(audio_preview.results.len(), 1);
    assert!(audio_preview.results[0].approved);
    let (reviewed_audio_nodes, audio_explanation) = mgr
        .review_manual_grab(
            &audio_item.id,
            &good_audio,
            None,
            vec![audio_chapter.id.clone()],
            false,
        )
        .await
        .unwrap();
    assert_eq!(reviewed_audio_nodes, vec![audio_chapter.id.clone()]);
    assert!(audio_explanation.accepted);

    // 3. Wrong medium, wrong language, or another ISBN in ReleaseCandidate.extra must be held even when title matches.
    let bad_ebook_cases = [
        (
            "wrong-medium",
            make_shelfmark_candidate(
                "cand-ebook-bad-med",
                "Dune Standard Edition English EPUB",
                ebook_edition_id,
                "audiobook",
                "en",
                ebook_isbn13,
                "epub",
            ),
        ),
        (
            "wrong-language",
            make_shelfmark_candidate(
                "cand-ebook-bad-lang",
                "Dune Standard Edition English EPUB",
                ebook_edition_id,
                "ebook",
                "fr",
                ebook_isbn13,
                "epub",
            ),
        ),
        (
            "wrong-isbn13",
            make_shelfmark_candidate(
                "cand-ebook-bad-isbn",
                "Dune Standard Edition English EPUB",
                ebook_edition_id,
                "ebook",
                "en",
                other_isbn13,
                "epub",
            ),
        ),
    ];
    for (label, bad_cand) in bad_ebook_cases {
        let preview = mgr
            .interactive_search_catalog_coverage(
                ebook_item.clone(),
                &ebook_nodes,
                InteractiveSearchRequest {
                    node_id: Some(ebook_edition.id.clone()),
                    ..Default::default()
                },
                Some(&bad_cand),
                0,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        assert_eq!(preview.results.len(), 1);
        assert!(
            !preview.results[0].approved,
            "ebook interactive search must hold {label}"
        );
        assert!(
            mgr.review_manual_grab(
                &ebook_item.id,
                &bad_cand,
                None,
                vec![ebook_edition.id.clone()],
                false,
            )
            .await
            .is_err(),
            "ebook manual grab review must hold {label}"
        );
    }

    let bad_audio_cases = [
        (
            "wrong-medium",
            make_shelfmark_candidate(
                "cand-audio-bad-med",
                "Dune Standard Edition English M4B",
                audio_edition_id,
                "ebook",
                "en",
                audio_isbn13,
                "m4b",
            ),
        ),
        (
            "wrong-language",
            make_shelfmark_candidate(
                "cand-audio-bad-lang",
                "Dune Standard Edition English M4B",
                audio_edition_id,
                "audiobook",
                "de",
                audio_isbn13,
                "m4b",
            ),
        ),
        (
            "wrong-isbn13",
            make_shelfmark_candidate(
                "cand-audio-bad-isbn",
                "Dune Standard Edition English M4B",
                audio_edition_id,
                "audiobook",
                "en",
                other_isbn13,
                "m4b",
            ),
        ),
    ];
    for (label, bad_cand) in bad_audio_cases {
        let preview = mgr
            .interactive_search_catalog_coverage(
                audio_item.clone(),
                &audio_nodes,
                InteractiveSearchRequest {
                    node_id: Some(audio_chapter.id.clone()),
                    ..Default::default()
                },
                Some(&bad_cand),
                0,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        assert_eq!(preview.results.len(), 1);
        assert!(
            !preview.results[0].approved,
            "audiobook interactive search must hold {label}"
        );
        assert!(
            mgr.review_manual_grab(
                &audio_item.id,
                &bad_cand,
                None,
                vec![audio_chapter.id.clone()],
                false,
            )
            .await
            .is_err(),
            "audiobook manual grab review must hold {label}"
        );
    }

    assert_eq!(provider_calls.load(Ordering::SeqCst), 3);
    server.abort();
}

#[tokio::test]
async fn catalog_coverage_interactive_search_preserves_distinct_guids_with_same_title_and_collapses_duplicates(
) {
    let dir = tempdir().unwrap();
    let app = Router::new().route(
        "/api",
        get(|| async {
            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Golden Hour Daybreak FLAC</title>
      <guid>guid-1</guid>
      <link>magnet:?xt=urn:btih:1111111111111111111111111111111111111111</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
    </item>
    <item>
      <title>Golden Hour Daybreak FLAC</title>
      <guid>guid-1</guid>
      <link>magnet:?xt=urn:btih:1111111111111111111111111111111111111111</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
    </item>
    <item>
      <title>Golden Hour Daybreak FLAC</title>
      <guid>guid-2</guid>
      <link>magnet:?xt=urn:btih:2222222222222222222222222222222222222222</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
    </item>
    <item>
      <title>Golden Hour Daybreak FLAC</title>
      <guid>guid-hash-1</guid>
      <link>magnet:?xt=urn:btih:33333333333333333333333333333333333333aa</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
      <torznab:attr name="infohash" value="33333333333333333333333333333333333333aa" />
    </item>
    <item>
      <title>Golden Hour Daybreak FLAC</title>
      <guid>guid-hash-2</guid>
      <link>magnet:?xt=urn:btih:4444444444444444444444444444444444444444</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
      <torznab:attr name="infohash" value="33333333333333333333333333333333333333AA" />
    </item>
  </channel>
</rss>"#
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");

    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();
    let indexers = IndexerHub::from_configs(
        &[IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Torznab,
            categories: Vec::new(),
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }],
        db.clone(),
        events.clone(),
    )
    .unwrap();

    let cfg = MediaConfig {
        tv_root: dir.path().join("tv"),
        movie_root: dir.path().join("movies"),
        music_root: dir.path().join("music"),
        book_root: dir.path().join("books"),
        ..Default::default()
    };
    let mgr = MediaManager::new(
        cfg,
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        indexers,
        TransferRouter::new(ExternalClientsConfig::default()),
        events,
    );

    let music_item = make_item(
        "music-dedup-1",
        MediaKind::Music,
        "Golden Hour",
        dir.path().join("music/golden-hour"),
    );
    db.upsert_catalog_item(&music_item).await.unwrap();
    db.upsert_catalog_node(&make_titled_node(
        "track-dedup-1",
        &music_item.id,
        None,
        CatalogNodeKind::Track,
        "Daybreak",
        true,
        1,
    ))
    .await
    .unwrap();

    let report = mgr
        .interactive_search(&music_item.id, InteractiveSearchRequest::default())
        .await
        .unwrap();

    let urls: Vec<&str> = report
        .results
        .iter()
        .map(|r| r.candidate.download_url.as_str())
        .collect();
    assert_eq!(report.results.len(), 3);
    assert!(urls.contains(&"magnet:?xt=urn:btih:1111111111111111111111111111111111111111"));
    assert!(urls.contains(&"magnet:?xt=urn:btih:2222222222222222222222222222222222222222"));
    assert!(urls.contains(&"magnet:?xt=urn:btih:33333333333333333333333333333333333333aa"));
    assert!(!urls.contains(&"magnet:?xt=urn:btih:4444444444444444444444444444444444444444"));

    server.abort();
}
