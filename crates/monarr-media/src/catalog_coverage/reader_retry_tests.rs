use super::*;
use crate::AddCatalogRequest;
use async_trait::async_trait;
use axum::{routing::get, Router};
use monarr_clients::TransferRouter;
use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig};
use monarr_core::{
    AddTransferRequest, CatalogNode, CatalogNodeKind, DeletePolicy, EventBus, ImportMode,
    MutationPolicy, NodeStatus, TransferAction, TransferBackend, TransferBackendKind,
    TransferBinding, TransferBindingState, TransferInfo, TransferSource, TransferState,
};
use monarr_db::Database;
use monarr_indexers::IndexerHub;
use monarr_storage::StorageEngine;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

struct MockReaderQbit {
    instance: &'static str,
    rows: StdMutex<HashMap<String, TransferInfo>>,
    submissions: StdMutex<Vec<AddTransferRequest>>,
}

impl MockReaderQbit {
    fn new(instance: &'static str) -> Arc<Self> {
        Arc::new(Self {
            instance,
            rows: StdMutex::new(HashMap::new()),
            submissions: StdMutex::new(Vec::new()),
        })
    }

    fn submission_count(&self) -> usize {
        self.submissions.lock().unwrap().len()
    }

    fn last_category(&self) -> Option<String> {
        self.submissions
            .lock()
            .unwrap()
            .last()
            .and_then(|r| r.category.clone())
    }
}

#[async_trait]
impl TransferBackend for MockReaderQbit {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Qbittorrent
    }

    fn name(&self) -> &str {
        self.instance
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(self.rows.lock().unwrap().values().cloned().collect())
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .get(&info_hash.to_ascii_lowercase())
            .cloned())
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        let info_hash = match &req.source {
            TransferSource::Magnet(uri) => uri
                .split("btih:")
                .nth(1)
                .and_then(|rest| rest.split('&').next())
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase(),
            _ => String::new(),
        };
        let mut subs = self.submissions.lock().unwrap();
        subs.push(req.clone());
        let info = TransferInfo {
            id: format!("qbit-reader-{}", subs.len()),
            info_hash: info_hash.clone(),
            name: "Reader Replacement".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: self.instance.to_string(),
            state: TransferState::Downloading,
            tags: req.tags,
            ..Default::default()
        };
        self.rows.lock().unwrap().insert(info_hash, info.clone());
        Ok(info)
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

struct ReaderKindSpec {
    kind: MediaKind,
    item_title: &'static str,
    node_kind: CatalogNodeKind,
    node_title: &'static str,
    category: &'static str,
    failed_release: &'static str,
    replacement_release: &'static str,
}

const READER_SPECS: [ReaderKindSpec; 4] = [
    ReaderKindSpec {
        kind: MediaKind::Book,
        item_title: "Dune",
        node_kind: CatalogNodeKind::Edition,
        node_title: "First Edition",
        category: "books-live",
        failed_release: "Dune First Edition English EPUB-BAD",
        replacement_release: "Dune First Edition English EPUB-GOOD",
    },
    ReaderKindSpec {
        kind: MediaKind::Audiobook,
        item_title: "Dune Audio",
        node_kind: CatalogNodeKind::Chapter,
        node_title: "Chapter 1",
        category: "audiobooks-live",
        failed_release: "Dune Audio Chapter 1 English MP3-BAD",
        replacement_release: "Dune Audio Chapter 1 English M4B-GOOD",
    },
    ReaderKindSpec {
        kind: MediaKind::Comic,
        item_title: "Saga",
        node_kind: CatalogNodeKind::Issue,
        node_title: "Issue 1",
        category: "comics-live",
        failed_release: "Saga Issue 1 English CBZ-BAD",
        replacement_release: "Saga Issue 1 English CBZ-GOOD",
    },
    ReaderKindSpec {
        kind: MediaKind::Manga,
        item_title: "Vagabond",
        node_kind: CatalogNodeKind::Chapter,
        node_title: "Chapter 1",
        category: "manga-live",
        failed_release: "Vagabond Chapter 1 English CBZ-BAD",
        replacement_release: "Vagabond Chapter 1 English CBZ-GOOD",
    },
];

fn set_reader_domain_cfg(
    cfg: &mut MediaConfig,
    kind: MediaKind,
    enabled: bool,
    dry_run: bool,
    canary_item_ids: Vec<String>,
    category: &str,
) {
    let slot = match kind {
        MediaKind::Book => &mut cfg.reader_automation.book,
        MediaKind::Audiobook => &mut cfg.reader_automation.audiobook,
        MediaKind::Comic => &mut cfg.reader_automation.comic,
        MediaKind::Manga => &mut cfg.reader_automation.manga,
        _ => panic!("unexpected reader kind: {kind:?}"),
    };
    slot.enabled = enabled;
    slot.dry_run = dry_run;
    slot.canary_item_ids = canary_item_ids;
    slot.download_category = category.to_string();
}

async fn setup_reader_mgr(
    indexer_url: Option<String>,
) -> Result<(
    tempfile::TempDir,
    Database,
    Arc<MockReaderQbit>,
    MediaManager,
)> {
    let dir = tempfile::tempdir()?;
    let book_root = dir.path().join("books");
    std::fs::create_dir_all(&book_root)?;
    let db = Database::open_in_memory()?;
    let events = EventBus::default();
    let indexer_cfgs = indexer_url
        .into_iter()
        .map(|url| IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url,
            kind: IndexerKind::Torznab,
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
    let backend = MockReaderQbit::new("qbit-reader-mock");
    let router = TransferRouter::new(ExternalClientsConfig::default());
    router.register_backend(backend.clone()).await;

    let cfg = MediaConfig {
        book_root,
        ..Default::default()
    };
    let mgr = MediaManager::new(
        cfg,
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        indexers,
        router,
        events,
    );
    Ok((dir, db, backend, mgr))
}

async fn seed_reader_item(
    mgr: &MediaManager,
    db: &Database,
    spec: &ReaderKindSpec,
    suffix: &str,
) -> Result<(CatalogItem, String)> {
    let domain_root = mgr.default_root_for(spec.kind)?;
    std::fs::create_dir_all(&domain_root)?;
    let item_root = domain_root.join(format!("{}-{suffix}", spec.kind.as_str()));
    std::fs::create_dir_all(&item_root)?;
    let item = mgr
        .add_item(AddCatalogRequest {
            kind: spec.kind,
            title: spec.item_title.into(),
            year: Some(2024),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: Some(item_root),
        })
        .await?;
    let now = Utc::now();
    let node_id = format!("{}-node-{suffix}", spec.kind.as_str());
    db.upsert_catalog_node(&CatalogNode {
        id: node_id.clone(),
        catalog_item_id: item.id.clone(),
        parent_node_id: None,
        node_kind: spec.node_kind,
        index_number: Some(1),
        secondary_index: None,
        title: spec.node_title.into(),
        monitored: true,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: serde_json::json!({"language": "en"}),
        created_at: now,
        updated_at: now,
    })
    .await?;
    Ok((item, node_id))
}

async fn seed_binding(
    db: &Database,
    id: &str,
    hash: &str,
    item_id: &str,
    node_id: &str,
    title: &str,
    state: TransferBindingState,
) -> Result<()> {
    let now = Utc::now();
    db.upsert_transfer_binding(&TransferBinding {
        id: id.into(),
        info_hash: hash.into(),
        catalog_item_id: item_id.into(),
        node_ids: vec![node_id.into()],
        indexer_id: Some("loopback".into()),
        release_title: title.into(),
        grab_score: Some(100),
        grab_cf_score: 0,
        grab_explanation: serde_json::json!({}),
        state,
        hnr_protected: false,
        blocklisted: false,
        blocklist_reason: None,
        created_at: now,
        updated_at: now,
    })
    .await
}

fn make_failed_event(
    kind: MediaKind,
    hash: &str,
    item_id: Option<&str>,
    node_id: &str,
    title: &str,
    category: &str,
) -> MonarrEvent {
    MonarrEvent::TransferFailed {
        info_hash: hash.into(),
        catalog_item_id: item_id.map(str::to_string),
        node_ids: vec![node_id.into()],
        kind: Some(kind),
        release_title: title.into(),
        category: Some(category.into()),
        verdict: "failed".into(),
        reason: "stalled".into(),
        should_blocklist: true,
        already_blocklisted: false,
        auto_retry: true,
        at: Utc::now(),
    }
}

#[tokio::test]
async fn reader_transfer_failed_gates_deny_dispatch_for_all_reader_kinds() -> Result<()> {
    let (dir, db, backend, mgr) = setup_reader_mgr(None).await?;

    for (idx, spec) in READER_SPECS.iter().enumerate() {
        let (item, node_id) = seed_reader_item(&mgr, &db, spec, "gate").await?;
        let h_failed = format!("{:040x}", idx + 1);
        seed_binding(
            &db,
            &format!("tb-gate-{idx}"),
            &h_failed,
            &item.id,
            &node_id,
            spec.failed_release,
            TransferBindingState::Failed,
        )
        .await?;
        let ev = make_failed_event(
            spec.kind,
            &h_failed,
            Some(&item.id),
            &node_id,
            spec.failed_release,
            spec.category,
        );

        // 1. Cancelled token -> no dispatch, not handled, not blocklisted.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let out_cancel = mgr
            .handle_catalog_transfer_failed_with_cancel(spec.kind, &ev, Some(&cancel))
            .await?;
        assert!(!out_cancel.handled);
        assert!(!out_cancel.blocklisted_inserted);
        assert!(!out_cancel.retry_triggered);
        assert_eq!(
            out_cancel.retry_skipped_reason.as_deref(),
            Some("cancelled")
        );

        // 2. Disabled automation -> no dispatch.
        let mut cfg = mgr.media_cfg();
        set_reader_domain_cfg(
            &mut cfg,
            spec.kind,
            false,
            false,
            vec![item.id.clone()],
            spec.category,
        );
        mgr.update_media_config(cfg);
        let out_disabled = mgr
            .handle_catalog_transfer_failed_with_cancel(spec.kind, &ev, None)
            .await?;
        assert!(!out_disabled.retry_triggered);
        assert_eq!(
            out_disabled.retry_skipped_reason.as_deref(),
            Some("automation_disabled")
        );

        // 3. Dry-run enabled -> no dispatch.
        let mut cfg = mgr.media_cfg();
        set_reader_domain_cfg(
            &mut cfg,
            spec.kind,
            true,
            true,
            vec![item.id.clone()],
            spec.category,
        );
        mgr.update_media_config(cfg);
        let out_dry = mgr
            .handle_catalog_transfer_failed_with_cancel(spec.kind, &ev, None)
            .await?;
        assert!(!out_dry.retry_triggered);
        assert_eq!(
            out_dry.retry_skipped_reason.as_deref(),
            Some("automation_dry_run")
        );

        // 4. Non-canary item -> no dispatch.
        let mut cfg = mgr.media_cfg();
        set_reader_domain_cfg(
            &mut cfg,
            spec.kind,
            true,
            false,
            vec!["other-canary".into()],
            spec.category,
        );
        mgr.update_media_config(cfg);
        let out_non_canary = mgr
            .handle_catalog_transfer_failed_with_cancel(spec.kind, &ev, None)
            .await?;
        assert!(!out_non_canary.retry_triggered);
        assert_eq!(
            out_non_canary.retry_skipped_reason.as_deref(),
            Some("item_not_in_canary")
        );

        // 5. Blank download category -> no dispatch.
        let mut cfg = mgr.media_cfg();
        set_reader_domain_cfg(
            &mut cfg,
            spec.kind,
            true,
            false,
            vec![item.id.clone()],
            "   ",
        );
        mgr.update_media_config(cfg);
        match mgr
            .handle_catalog_transfer_failed_with_cancel(spec.kind, &ev, None)
            .await
        {
            Ok(out) => {
                assert!(!out.retry_triggered);
                assert_eq!(
                    out.retry_skipped_reason.as_deref(),
                    Some("blank_download_category")
                );
            }
            Err(MonarrError::Policy(_)) => {}
            Err(err) => return Err(err),
        }

        // 6. Write-unauthorized MutationPolicy -> Policy error, no dispatch.
        let mut cfg = mgr.media_cfg();
        set_reader_domain_cfg(
            &mut cfg,
            spec.kind,
            true,
            false,
            vec![item.id.clone()],
            spec.category,
        );
        mgr.update_media_config(cfg);
        mgr.set_mutation_policy(MutationPolicy {
            lock_runtime_mutations: true,
            ..Default::default()
        });
        let err = mgr
            .handle_catalog_transfer_failed_with_cancel(spec.kind, &ev, None)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        mgr.set_mutation_policy(MutationPolicy::default());

        // 7. Unavailable library root -> no dispatch.
        let domain_root = mgr.default_root_for(spec.kind)?;
        let aside_root = dir.path().join(format!("aside-gate-{idx}"));
        std::fs::rename(&domain_root, &aside_root)?;
        let out_unavail = mgr
            .handle_catalog_transfer_failed_with_cancel(spec.kind, &ev, None)
            .await?;
        std::fs::rename(&aside_root, &domain_root)?;
        assert!(!out_unavail.retry_triggered);
        assert_eq!(
            out_unavail.retry_skipped_reason.as_deref(),
            Some("library_root_unavailable")
        );

        // 8. Stale binding (Imported / Held) -> no dispatch.
        for (s_idx, state) in [
            (10usize, TransferBindingState::Imported),
            (20usize, TransferBindingState::Held),
        ] {
            let h_stale = format!("{:040x}", (idx + 1) * 100 + s_idx);
            seed_binding(
                &db,
                &format!("tb-stale-{idx}-{s_idx}"),
                &h_stale,
                &item.id,
                &node_id,
                spec.failed_release,
                state,
            )
            .await?;
            let ev_stale = make_failed_event(
                spec.kind,
                &h_stale,
                Some(&item.id),
                &node_id,
                spec.failed_release,
                spec.category,
            );
            let out_stale = mgr
                .handle_catalog_transfer_failed_with_cancel(spec.kind, &ev_stale, None)
                .await?;
            assert!(!out_stale.blocklisted_inserted);
            assert!(!out_stale.retry_triggered);
            assert_eq!(
                out_stale.retry_skipped_reason.as_deref(),
                Some("binding_not_fresh_failed")
            );
        }

        // 9. Wrong expected_kind -> no dispatch.
        let other_kind = if spec.kind == MediaKind::Book {
            MediaKind::Manga
        } else {
            MediaKind::Book
        };
        let out_wrong_kind = mgr
            .handle_catalog_transfer_failed_with_cancel(other_kind, &ev, None)
            .await?;
        assert!(!out_wrong_kind.handled);
        assert!(!out_wrong_kind.retry_triggered);
        assert_eq!(out_wrong_kind.retry_skipped_reason, None);
    }

    assert_eq!(backend.submission_count(), 0);
    Ok(())
}

#[tokio::test]
async fn reader_transfer_failed_blocklists_only_exact_owned_failed_release() -> Result<()> {
    let (_dir, db, backend, mgr) = setup_reader_mgr(None).await?;
    let book_spec = &READER_SPECS[0];
    let comic_spec = &READER_SPECS[2];
    let (book_item, book_node) = seed_reader_item(&mgr, &db, book_spec, "own").await?;
    let (comic_item, comic_node) = seed_reader_item(&mgr, &db, comic_spec, "other").await?;

    let mut cfg = mgr.media_cfg();
    set_reader_domain_cfg(
        &mut cfg,
        MediaKind::Book,
        true,
        false,
        vec![book_item.id.clone()],
        book_spec.category,
    );
    mgr.update_media_config(cfg);

    let h_unowned = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let h_other_owned = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let h_owned = "cccccccccccccccccccccccccccccccccccccccc";
    seed_binding(
        &db,
        "tb-other-owned",
        h_other_owned,
        &comic_item.id,
        &comic_node,
        comic_spec.failed_release,
        TransferBindingState::Failed,
    )
    .await?;
    seed_binding(
        &db,
        "tb-book-owned",
        h_owned,
        &book_item.id,
        &book_node,
        book_spec.failed_release,
        TransferBindingState::Failed,
    )
    .await?;

    // Unowned hash must not be blocklisted or retried.
    let ev_unowned = make_failed_event(
        MediaKind::Book,
        h_unowned,
        Some(&book_item.id),
        &book_node,
        "Unowned Release EPUB",
        book_spec.category,
    );
    let out_unowned = mgr
        .handle_catalog_transfer_failed_with_cancel(MediaKind::Book, &ev_unowned, None)
        .await?;
    assert!(!out_unowned.retry_triggered);
    assert!(!out_unowned.blocklisted_inserted);
    assert_eq!(
        out_unowned.retry_skipped_reason.as_deref(),
        Some("missing_failed_binding")
    );
    assert!(
        !db.is_release_blocklisted(Some(h_unowned), "Unowned Release EPUB")
            .await?
    );

    // Binding owned by another catalog item must not be blocklisted under Book.
    let ev_cross = make_failed_event(
        MediaKind::Book,
        h_other_owned,
        Some(&book_item.id),
        &book_node,
        comic_spec.failed_release,
        book_spec.category,
    );
    let out_cross = mgr
        .handle_catalog_transfer_failed_with_cancel(MediaKind::Book, &ev_cross, None)
        .await?;
    assert!(!out_cross.retry_triggered);
    assert!(!out_cross.blocklisted_inserted);
    assert_eq!(
        out_cross.retry_skipped_reason.as_deref(),
        Some("binding_item_mismatch")
    );
    assert!(
        !db.is_release_blocklisted(Some(h_other_owned), comic_spec.failed_release)
            .await?
    );

    // Exact owned failed release IS blocklisted.
    let ev_owned = make_failed_event(
        MediaKind::Book,
        h_owned,
        Some(&book_item.id),
        &book_node,
        book_spec.failed_release,
        book_spec.category,
    );
    let out_owned = mgr
        .handle_catalog_transfer_failed_with_cancel(MediaKind::Book, &ev_owned, None)
        .await?;
    assert!(out_owned.handled);
    assert!(out_owned.blocklisted_inserted);
    assert!(
        db.is_release_blocklisted(Some(h_owned), book_spec.failed_release)
            .await?
    );
    assert_eq!(backend.submission_count(), 0);
    Ok(())
}

#[tokio::test]
async fn reader_transfer_failed_rate_limit_and_conflicting_job_prevent_dispatch() -> Result<()> {
    let (_dir, db, backend, mgr) = setup_reader_mgr(None).await?;
    let spec = &READER_SPECS[3];
    let (item, node_id) = seed_reader_item(&mgr, &db, spec, "cap").await?;

    let mut cfg = mgr.media_cfg();
    set_reader_domain_cfg(
        &mut cfg,
        spec.kind,
        true,
        false,
        vec![item.id.clone()],
        spec.category,
    );
    mgr.update_media_config(cfg);

    // Active outstanding job blocks retry without spending retry budget.
    let h_active = "1010101010101010101010101010101010101010";
    seed_binding(
        &db,
        "tb-active",
        h_active,
        &item.id,
        &node_id,
        "Vagabond Chapter 1 English CBZ-ACTIVE",
        TransferBindingState::Downloading,
    )
    .await?;

    let h_overlap = "2020202020202020202020202020202020202020";
    seed_binding(
        &db,
        "tb-overlap",
        h_overlap,
        &item.id,
        &node_id,
        spec.failed_release,
        TransferBindingState::Failed,
    )
    .await?;
    let out_overlap = mgr
        .handle_catalog_transfer_failed_with_cancel(
            spec.kind,
            &make_failed_event(
                spec.kind,
                h_overlap,
                Some(&item.id),
                &node_id,
                spec.failed_release,
                spec.category,
            ),
            None,
        )
        .await?;
    assert!(!out_overlap.retry_triggered);
    assert_eq!(out_overlap.retries_in_window, 0);
    assert_eq!(
        out_overlap.retry_skipped_reason.as_deref(),
        Some("pending_transfer_overlap")
    );

    // Clear active job, then exhaust the 2-per-window rate limit.
    seed_binding(
        &db,
        "tb-active",
        h_active,
        &item.id,
        &node_id,
        "Vagabond Chapter 1 English CBZ-ACTIVE",
        TransferBindingState::Failed,
    )
    .await?;

    for (idx, h) in [
        "3030303030303030303030303030303030303030",
        "4040404040404040404040404040404040404040",
        "5050505050505050505050505050505050505050",
    ]
    .into_iter()
    .enumerate()
    {
        seed_binding(
            &db,
            &format!("tb-cap-{idx}"),
            h,
            &item.id,
            &node_id,
            spec.failed_release,
            TransferBindingState::Failed,
        )
        .await?;
        let out = mgr
            .handle_catalog_transfer_failed_with_cancel(
                spec.kind,
                &make_failed_event(
                    spec.kind,
                    h,
                    Some(&item.id),
                    &node_id,
                    spec.failed_release,
                    spec.category,
                ),
                None,
            )
            .await?;
        assert!(!out.retry_triggered);
        if idx < 2 {
            assert_eq!(out.retries_in_window, idx + 1);
            assert_eq!(
                out.retry_skipped_reason.as_deref(),
                Some("no_approved_replacement")
            );
        } else {
            assert_eq!(out.retries_in_window, 2);
            assert_eq!(
                out.retry_skipped_reason.as_deref(),
                Some("retry_budget_exhausted")
            );
        }
    }

    assert_eq!(backend.submission_count(), 0);
    Ok(())
}

#[tokio::test]
async fn reader_transfer_failed_positive_replacement_dispatches_category_and_prevents_replay(
) -> Result<()> {
    let spec = &READER_SPECS[0];
    let h_failed = "1111111111111111111111111111111111111111";
    let h_replacement = "2222222222222222222222222222222222222222";
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = calls.clone();
    let failed_title = spec.failed_release;
    let replacement_title = spec.replacement_release;

    let app = Router::new().route(
        "/api",
        get(move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            async move {
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{failed_title}</title>
      <guid>guid-reader-failed</guid>
      <link>magnet:?xt=urn:btih:{h_failed}</link>
      <size>4194304</size>
      <torznab:attr name="seeders" value="8" />
    </item>
    <item>
      <title>{replacement_title}</title>
      <guid>guid-reader-replacement</guid>
      <link>magnet:?xt=urn:btih:{h_replacement}</link>
      <size>4194304</size>
      <torznab:attr name="seeders" value="15" />
    </item>
  </channel>
</rss>"#
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (_dir, db, backend, mgr) = setup_reader_mgr(Some(format!("http://{addr}/api"))).await?;
    let (item, node_id) = seed_reader_item(&mgr, &db, spec, "live").await?;

    let mut cfg = mgr.media_cfg();
    set_reader_domain_cfg(
        &mut cfg,
        spec.kind,
        true,
        false,
        vec![item.id.clone()],
        spec.category,
    );
    mgr.update_media_config(cfg);

    seed_binding(
        &db,
        "tb-reader-failed",
        h_failed,
        &item.id,
        &node_id,
        spec.failed_release,
        TransferBindingState::Failed,
    )
    .await?;
    let ev = make_failed_event(
        spec.kind,
        h_failed,
        Some(&item.id),
        &node_id,
        spec.failed_release,
        spec.category,
    );

    let out = mgr
        .handle_catalog_transfer_failed_with_cancel(spec.kind, &ev, None)
        .await?;
    assert!(out.handled);
    assert!(out.blocklisted_inserted);
    assert!(out.retry_triggered);
    assert_eq!(out.retry_skipped_reason, None);
    assert_eq!(out.target_node_ids, vec![node_id.clone()]);
    assert_eq!(out.replacement_info_hash.as_deref(), Some(h_replacement));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.submission_count(), 1);
    assert_eq!(backend.last_category().as_deref(), Some(spec.category));
    assert!(
        db.is_release_blocklisted(Some(h_failed), spec.failed_release)
            .await?
    );
    assert!(
        !db.is_release_blocklisted(Some(h_replacement), spec.replacement_release)
            .await?
    );

    let bindings = db.find_transfer_bindings_by_hash(h_replacement).await?;
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].catalog_item_id, item.id);
    assert_eq!(bindings[0].node_ids, vec![node_id]);
    assert_eq!(bindings[0].state, TransferBindingState::Snatched);

    // Replaying the same failure must not dispatch a repeated job.
    let out_replay = mgr
        .handle_catalog_transfer_failed_with_cancel(spec.kind, &ev, None)
        .await?;
    assert!(!out_replay.blocklisted_inserted);
    assert!(!out_replay.retry_triggered);
    assert!(matches!(
        out_replay.retry_skipped_reason.as_deref(),
        Some("pending_transfer_overlap" | "duplicate_failed_transfer")
    ));
    assert_eq!(backend.submission_count(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    server.abort();
    Ok(())
}

#[tokio::test]
async fn reader_transfer_failed_absent_item_under_domain_root_allowed_and_outside_denied(
) -> Result<()> {
    let (dir, db, backend, mgr) = setup_reader_mgr(None).await?;

    // Absent item directory beneath an accessible configured domain root is allowed for first download.
    for (idx, spec) in READER_SPECS.iter().enumerate() {
        let domain_root = mgr.default_root_for(spec.kind)?;
        std::fs::create_dir_all(&domain_root)?;
        let absent_item_root = domain_root.join(format!("{}-absent", spec.kind.as_str()));
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: spec.kind,
                title: spec.item_title.into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(absent_item_root),
            })
            .await?;
        let now = Utc::now();
        let node_id = format!("{}-absent-node", spec.kind.as_str());
        db.upsert_catalog_node(&CatalogNode {
            id: node_id.clone(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: spec.node_kind,
            index_number: Some(1),
            secondary_index: None,
            title: spec.node_title.into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let mut cfg = mgr.media_cfg();
        set_reader_domain_cfg(
            &mut cfg,
            spec.kind,
            true,
            false,
            vec![item.id.clone()],
            spec.category,
        );
        mgr.update_media_config(cfg);

        let h_failed = format!("{:040x}", 900 + idx);
        seed_binding(
            &db,
            &format!("tb-absent-{idx}"),
            &h_failed,
            &item.id,
            &node_id,
            spec.failed_release,
            TransferBindingState::Failed,
        )
        .await?;
        let out = mgr
            .handle_catalog_transfer_failed_with_cancel(
                spec.kind,
                &make_failed_event(
                    spec.kind,
                    &h_failed,
                    Some(&item.id),
                    &node_id,
                    spec.failed_release,
                    spec.category,
                ),
                None,
            )
            .await?;
        assert!(!out.retry_triggered);
        assert_eq!(
            out.retry_skipped_reason.as_deref(),
            Some("no_approved_replacement")
        );
    }

    // Item placed outside its configured domain root (e.g. Manga directly under book_root) is denied.
    // Seed directly into SQLite because add_item enforces domain-root confinement (MP-P0-06).
    let manga_spec = &READER_SPECS[3];
    let outside_root = dir.path().join("books").join("manga-outside");
    std::fs::create_dir_all(&outside_root)?;
    let seed_now = Utc::now();
    let outside_item = CatalogItem {
        id: "manga-outside-item".into(),
        kind: manga_spec.kind,
        title: manga_spec.item_title.into(),
        year: Some(2024),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: outside_root,
        status: "wanted".into(),
        metadata_json: serde_json::json!({}),
        created_at: seed_now,
        updated_at: seed_now,
    };
    db.upsert_catalog_item(&outside_item).await?;
    let now = Utc::now();
    let outside_node = "manga-outside-node".to_string();
    db.upsert_catalog_node(&CatalogNode {
        id: outside_node.clone(),
        catalog_item_id: outside_item.id.clone(),
        parent_node_id: None,
        node_kind: manga_spec.node_kind,
        index_number: Some(1),
        secondary_index: None,
        title: manga_spec.node_title.into(),
        monitored: true,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: serde_json::json!({"language": "en"}),
        created_at: now,
        updated_at: now,
    })
    .await?;
    let mut cfg = mgr.media_cfg();
    set_reader_domain_cfg(
        &mut cfg,
        manga_spec.kind,
        true,
        false,
        vec![outside_item.id.clone()],
        manga_spec.category,
    );
    mgr.update_media_config(cfg);
    let h_outside = "9999999999999999999999999999999999999999";
    seed_binding(
        &db,
        "tb-outside-manga",
        h_outside,
        &outside_item.id,
        &outside_node,
        manga_spec.failed_release,
        TransferBindingState::Failed,
    )
    .await?;
    let out_outside = mgr
        .handle_catalog_transfer_failed_with_cancel(
            manga_spec.kind,
            &make_failed_event(
                manga_spec.kind,
                h_outside,
                Some(&outside_item.id),
                &outside_node,
                manga_spec.failed_release,
                manga_spec.category,
            ),
            None,
        )
        .await?;
    assert!(!out_outside.retry_triggered);
    assert_eq!(
        out_outside.retry_skipped_reason.as_deref(),
        Some("library_root_unavailable")
    );
    assert_eq!(backend.submission_count(), 0);
    Ok(())
}
