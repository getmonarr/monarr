use super::*;
use monarr_arr::postops::kometa::db::{upsert_kometa_rule, KometaRuleRow};
use monarr_arr::postops::kometa::sync::{
    PlexCollectionTransport, TransportCollectionInfo, TransportSectionInfo,
};
use monarr_core::config::{CollectionsModuleConfig, PostProcessWorkerConfig};
use monarr_core::PostProcessJobKind;
use monarr_db::plex::PlexItemRow;
use monarr_postprocess::{
    cancel_postprocess_job, claim_next_postprocess_job, retry_postprocess_job_manual,
    EnqueuePostprocessJob, JobContext, JobOutcome, PostProcessJobHandler, PostProcessJobRecord,
    PostProcessWorker,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{oneshot, Notify};
use tokio_util::sync::CancellationToken;

struct TestTempDir(std::path::PathBuf);

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct CaptureContextHandler {
    tx: tokio::sync::Mutex<Option<oneshot::Sender<(JobContext, PostProcessJobRecord)>>>,
    release: Arc<Notify>,
}

#[async_trait]
impl PostProcessJobHandler for CaptureContextHandler {
    fn module_id(&self) -> &'static str {
        "collections"
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        &["kometa_collection_sync"]
    }

    async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
        if let Some(tx) = self.tx.lock().await.take() {
            let _ = tx.send((ctx.clone(), job.clone()));
        }
        self.release.notified().await;
        JobOutcome::Succeeded {
            result_json: json!({ "captured": true }),
        }
    }
}

struct CountingMockPlexTransport {
    list_collections_calls: AtomicUsize,
    write_calls: AtomicUsize,
    on_list_collections: Mutex<Option<Box<dyn FnMut() + Send>>>,
}

impl CountingMockPlexTransport {
    fn new() -> Self {
        Self {
            list_collections_calls: AtomicUsize::new(0),
            write_calls: AtomicUsize::new(0),
            on_list_collections: Mutex::new(None),
        }
    }

    fn with_on_list_collections(f: impl FnMut() + Send + 'static) -> Self {
        Self {
            list_collections_calls: AtomicUsize::new(0),
            write_calls: AtomicUsize::new(0),
            on_list_collections: Mutex::new(Some(Box::new(f))),
        }
    }
}

#[async_trait]
impl PlexCollectionTransport for CountingMockPlexTransport {
    async fn machine_id(&self) -> Result<String> {
        Ok("mid-claim-test".to_string())
    }

    async fn list_sections(&self) -> Result<Vec<TransportSectionInfo>> {
        Ok(vec![TransportSectionInfo {
            key: "1".to_string(),
            title: "Movies".to_string(),
            section_type: "movie".to_string(),
        }])
    }

    async fn list_collections(&self, _section_key: &str) -> Result<Vec<TransportCollectionInfo>> {
        self.list_collections_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(cb) = self.on_list_collections.lock().unwrap().as_mut() {
            cb();
        }
        Ok(vec![])
    }

    async fn collection_items(&self, _collection_rating_key: &str) -> Result<Vec<String>> {
        Ok(vec![])
    }

    async fn create_collection(
        &self,
        _machine_id: &str,
        section_key: &str,
        _plex_type: u8,
        title: &str,
        initial_rating_keys: &[String],
    ) -> Result<TransportCollectionInfo> {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        Ok(TransportCollectionInfo {
            rating_key: "col-1".to_string(),
            title: title.to_string(),
            section_key: section_key.to_string(),
            child_count: initial_rating_keys.len() as u64,
            smart: false,
        })
    }

    async fn add_items_to_collection(
        &self,
        _machine_id: &str,
        _collection_rating_key: &str,
        rating_keys: &[String],
    ) -> Result<usize> {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        Ok(rating_keys.len())
    }

    async fn remove_item_from_collection(
        &self,
        _collection_rating_key: &str,
        _item_rating_key: &str,
    ) -> Result<()> {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn delete_collection(&self, _collection_rating_key: &str) -> Result<()> {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn update_collection_metadata(
        &self,
        _collection_rating_key: &str,
        _summary: Option<&str>,
        _sort_title: Option<&str>,
        _collection_mode: Option<i32>,
        _collection_sort: Option<i32>,
    ) -> Result<()> {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn sync_collection_labels(
        &self,
        _section_key: &str,
        _collection_rating_key: &str,
        _labels: &[String],
    ) -> Result<()> {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn fetch_overlay_source_poster(
        &self,
        _thumb_path: &str,
        _max_w: u32,
        _max_h: u32,
    ) -> Result<(Vec<u8>, String)> {
        Ok((vec![1, 2, 3], "image/png".to_string()))
    }

    async fn upload_poster(
        &self,
        _rating_key: &str,
        _bytes: Vec<u8>,
        _content_type: &str,
    ) -> Result<Option<String>> {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some("/library/metadata/1/thumb/new".to_string()))
    }

    fn should_defer_maintenance(&self) -> Option<String> {
        None
    }
}

async fn setup_captured_claim(
    db: &Database,
    job_id: &str,
    root_cancel: &CancellationToken,
) -> (
    JobContext,
    PostProcessJobRecord,
    Arc<Notify>,
    tokio::task::JoinHandle<()>,
) {
    let worker = PostProcessWorker::new(
        db.clone(),
        PostProcessWorkerConfig::default(),
        SharedAdmissionController::detect(),
        ContainerMemoryBudget::from_cgroup_limit(None),
    );
    let (tx, rx) = oneshot::channel();
    let release = Arc::new(Notify::new());
    worker.register_handler(Arc::new(CaptureContextHandler {
        tx: tokio::sync::Mutex::new(Some(tx)),
        release: Arc::clone(&release),
    }));
    worker
        .enqueue(&EnqueuePostprocessJob::new(
            job_id,
            "collections",
            PostProcessJobKind::parse("kometa_collection_sync"),
            false,
        ))
        .await
        .expect("enqueue job");
    let cancel_clone = root_cancel.clone();
    let handle = tokio::spawn(async move {
        let _ = worker.process_once(&cancel_clone).await;
    });
    let (ctx, job) = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
        .await
        .expect("capture timeout")
        .expect("capture channel");
    (ctx, job, release, handle)
}

async fn seed_collection_sync_fixture(db: &Database) {
    let now = chrono::Utc::now();
    let item = CatalogItem {
        id: "cat-claim-1".to_string(),
        kind: MediaKind::Movie,
        title: "Claim Test Movie".to_string(),
        year: Some(2024),
        external_id: Some("tmdb:101".to_string()),
        monitored: true,
        quality_profile: "default".to_string(),
        root_path: std::path::PathBuf::from("/movies/claim-test"),
        status: "available".to_string(),
        metadata_json: json!({ "tmdb_id": 101 }),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_item(&item).await.unwrap();
    let pitem = PlexItemRow {
        rating_key: "rk-claim-1".to_string(),
        section_key: "1".to_string(),
        item_type: "movie".to_string(),
        parent_rating_key: None,
        title: "Claim Test Movie".to_string(),
        year: Some(2024),
        catalog_item_id: Some("cat-claim-1".to_string()),
        catalog_node_id: None,
        match_confidence: None,
        file_path: None,
        guids: vec!["tmdb://101".to_string()],
        thumb_path: Some("/library/metadata/rk-claim-1/thumb/orig".to_string()),
        art_path: None,
        view_count: 0,
        last_viewed_at: None,
        added_at: Some(now),
        updated_at: now,
    };
    db.upsert_plex_items_batch(&[pitem]).await.unwrap();
    let rule = KometaRuleRow {
        id: "rule-claim-1".to_string(),
        name: "Claim Test Collection".to_string(),
        rule_kind: "collection".to_string(),
        media_kind: "movie".to_string(),
        enabled: true,
        priority: 50,
        plex_section_keys: vec!["1".to_string()],
        include_channel_feeds: false,
        builder_type: "smart_filter".to_string(),
        builder_config_json: json!({ "all_items": true }),
        presentation_json: json!({ "sync_mode": "sync" }),
        overlay_style_json: json!({}),
        schedule_cron: None,
        source_yaml_hash: None,
        created_at: now,
        updated_at: now,
    };
    upsert_kometa_rule(db, &rule).await.unwrap();
}

async fn assert_all_mutations_blocked_with_zero_writes(
    ctx: &JobContext,
    mock: &CountingMockPlexTransport,
) {
    let wrapped = ClaimedPlexCollectionTransport { inner: mock, ctx };
    let r1 = wrapped
        .create_collection("mid", "1", 1, "Title", &["rk-1".to_string()])
        .await;
    assert!(matches!(r1, Err(MonarrError::Policy(_))));
    let r2 = wrapped
        .add_items_to_collection("mid", "col-1", &["rk-1".to_string()])
        .await;
    assert!(matches!(r2, Err(MonarrError::Policy(_))));
    let r3 = wrapped.remove_item_from_collection("col-1", "rk-1").await;
    assert!(matches!(r3, Err(MonarrError::Policy(_))));
    let r4 = wrapped.delete_collection("col-1").await;
    assert!(matches!(r4, Err(MonarrError::Policy(_))));
    let r5 = wrapped
        .update_collection_metadata("col-1", Some("s"), None, None, None)
        .await;
    assert!(matches!(r5, Err(MonarrError::Policy(_))));
    let r6 = wrapped
        .sync_collection_labels("1", "col-1", &["lbl".to_string()])
        .await;
    assert!(matches!(r6, Err(MonarrError::Policy(_))));
    let r7 = wrapped
        .upload_poster("rk-1", vec![1, 2, 3], "image/jpeg")
        .await;
    assert!(matches!(r7, Err(MonarrError::Policy(_))));
    assert_eq!(mock.write_calls.load(Ordering::SeqCst), 0);
}

async fn make_kometa_handler(dir: &std::path::Path, db: &Database) -> KometaPostProcessHandler {
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = dir.to_path_buf();
    let plex = PlexEngine::new(&cfg, db.clone(), EventBus::default(), vec![7u8; 32])
        .await
        .expect("plex engine");
    let kometa = CollectionsEngine::new(CollectionsModuleConfig::default(), db.clone());
    KometaPostProcessHandler { kometa, plex }
}

#[tokio::test]
async fn kometa_handler_gates_entry_and_mutations_on_inactive_and_expired_claim() {
    let tmp = TestTempDir::new("monarr-kometa-claim-inactive-exp");
    let db = Database::open(&tmp.0.join("kometa_claim.db")).unwrap();
    let root_cancel = CancellationToken::new();
    let (ctx, job, release, handle) =
        setup_captured_claim(&db, "kometa:test_inactive_exp", &root_cancel).await;
    let handler = make_kometa_handler(&tmp.0, &db).await;

    // 1. Expired lease -> handler entry gate returns Retry (no PermanentFail) and all mutations blocked.
    let job_id = job.id.clone();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE postprocess_jobs SET lease_expires_at = '2000-01-01T00:00:00Z' WHERE id = ?1",
            monarr_db::rusqlite::params![job_id],
        )
        .map(|_| ())
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    let outcome_expired = handler.execute(&ctx, &job).await;
    assert!(matches!(
        outcome_expired,
        monarr_postprocess::JobOutcome::Retry { .. }
    ));

    let mock = CountingMockPlexTransport::new();
    assert_all_mutations_blocked_with_zero_writes(&ctx, &mock).await;

    // 2. Inactive (queued / no owner) -> handler entry gate returns Retry and all mutations blocked.
    let job_id2 = job.id.clone();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE postprocess_jobs SET status = 'queued', lease_owner = NULL, lease_expires_at = NULL WHERE id = ?1",
            monarr_db::rusqlite::params![job_id2],
        )
        .map(|_| ())
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    let outcome_inactive = handler.execute(&ctx, &job).await;
    assert!(matches!(
        outcome_inactive,
        monarr_postprocess::JobOutcome::Retry { .. }
    ));
    assert_all_mutations_blocked_with_zero_writes(&ctx, &mock).await;

    release.notify_one();
    let _ = handle.await;
}

#[tokio::test]
async fn kometa_handler_gates_reassigned_and_cancelled_claims_with_zero_mutations() {
    let tmp = TestTempDir::new("monarr-kometa-claim-reassign-cancel");
    let db = Database::open(&tmp.0.join("kometa_claim_rc.db")).unwrap();
    let root_cancel = CancellationToken::new();
    let (ctx, job, release, handle) =
        setup_captured_claim(&db, "kometa:test_reassign_cancel", &root_cancel).await;
    let handler = make_kometa_handler(&tmp.0, &db).await;

    // 1. Reassign job via manual retry + new claimant -> stale ctx is rejected with Retry & 0 writes.
    retry_postprocess_job_manual(&db, &job.id).await.unwrap();
    let reassigned = claim_next_postprocess_job(
        &db,
        &["collections"],
        "new-claimant-boot",
        30,
        chrono::Utc::now(),
    )
    .await
    .unwrap()
    .expect("reassigned claim");
    assert_ne!(
        reassigned.lease_owner.as_deref(),
        Some(ctx.lease_owner.as_str())
    );

    let outcome_reassigned = handler.execute(&ctx, &job).await;
    assert!(matches!(
        outcome_reassigned,
        monarr_postprocess::JobOutcome::Retry { .. }
    ));
    let mock = CountingMockPlexTransport::new();
    assert_all_mutations_blocked_with_zero_writes(&ctx, &mock).await;

    // 2. Cancel job in DB -> rejected with Retry & 0 writes.
    cancel_postprocess_job(&db, &job.id).await.unwrap();
    let outcome_cancelled_db = handler.execute(&ctx, &job).await;
    assert!(matches!(
        outcome_cancelled_db,
        monarr_postprocess::JobOutcome::Retry { .. }
    ));
    assert_all_mutations_blocked_with_zero_writes(&ctx, &mock).await;

    // 3. Cancel token -> rejected with Retry & 0 writes.
    root_cancel.cancel();
    let outcome_cancelled_tok = handler.execute(&ctx, &job).await;
    assert!(matches!(
        outcome_cancelled_tok,
        monarr_postprocess::JobOutcome::Retry { .. }
    ));
    assert_all_mutations_blocked_with_zero_writes(&ctx, &mock).await;

    release.notify_one();
    let _ = handle.await;
}

type KometaMemberRow = (
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    String,
    String,
);

type KometaOverlayRow = (
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
);

#[derive(Debug, PartialEq, Eq)]
struct KometaWriteSnapshot {
    members: Vec<KometaMemberRow>,
    overlays: Vec<KometaOverlayRow>,
    kv: Vec<(String, String, String)>,
}

async fn snapshot_kometa_write_tables(db: &Database) -> KometaWriteSnapshot {
    db.with_conn(|conn| {
        let mut stmt_members = conn
            .prepare(
                "SELECT rule_id, collection_name, plex_section_key, plex_collection_rating_key,
                        plex_item_rating_key, catalog_item_id, match_source, synced_at
                 FROM kometa_collection_members
                 ORDER BY rule_id, collection_name, plex_section_key, plex_item_rating_key",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let members = stmt_members
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let mut stmt_overlays = conn
            .prepare(
                "SELECT plex_item_rating_key, plex_section_key, catalog_item_id,
                        original_rel_path, original_sha256, original_plex_thumb_path,
                        applied_hash, applied_badges_json, applied_plex_thumb_path,
                        applied_at, last_error, updated_at
                 FROM kometa_overlay_state
                 ORDER BY plex_item_rating_key",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let overlays = stmt_overlays
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                ))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let mut stmt_kv = conn
            .prepare(
                "SELECT key, value_json, updated_at
                 FROM kv_settings
                 ORDER BY key",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let kv = stmt_kv
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        Ok(KometaWriteSnapshot {
            members,
            overlays,
            kv,
        })
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn kometa_sync_stops_without_retry_when_claim_lost_after_wait() {
    let tmp = TestTempDir::new("monarr-kometa-midflight-loss");
    let db = Database::open(&tmp.0.join("kometa_midflight.db")).unwrap();
    seed_collection_sync_fixture(&db).await;

    let root_cancel = CancellationToken::new();
    let (ctx, job, release, handle) =
        setup_captured_claim(&db, "kometa:test_midflight", &root_cancel).await;
    assert!(ctx.is_claim_active().await);

    // Simulate claim cancellation/loss after the list_collections wait before create_collection.
    let cancel_trigger = root_cancel.clone();
    let mock = CountingMockPlexTransport::with_on_list_collections(move || {
        cancel_trigger.cancel();
    });
    let wrapped = ClaimedPlexCollectionTransport {
        inner: &mock,
        ctx: &ctx,
    };
    let before_writes = snapshot_kometa_write_tables(&db).await;
    let kometa = CollectionsEngine::new(
        CollectionsModuleConfig {
            dry_run: false,
            ..Default::default()
        },
        db.clone(),
    );
    let err = kometa
        .handle_postprocess_job(&job.job_kind, &job.detail_json, false, Some(&wrapped))
        .await
        .unwrap_err();
    assert!(matches!(err, MonarrError::Policy(ref msg) if msg == KOMETA_CLAIM_LOST_REASON));
    // Propagates immediately with no retry on cancel/claim-lost and zero external Plex mutations.
    assert_eq!(mock.list_collections_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mock.write_calls.load(Ordering::SeqCst), 0);
    let after_writes = snapshot_kometa_write_tables(&db).await;
    assert_eq!(
        after_writes.members, before_writes.members,
        "expected zero new Kometa membership writes while lease is lost"
    );
    assert_eq!(
        after_writes.overlays, before_writes.overlays,
        "expected zero new Kometa overlay writes while lease is lost"
    );
    assert_eq!(
        after_writes.kv, before_writes.kv,
        "expected zero new KV writes while lease is lost"
    );

    release.notify_one();
    let _ = handle.await;
}

#[tokio::test]
async fn claimed_plex_transport_supplies_job_claim_and_direct_returns_none() {
    let tmp = TestTempDir::new("monarr-kometa-job-claim");
    let db = Database::open(&tmp.0.join("kometa_job_claim.db")).unwrap();
    let root_cancel = CancellationToken::new();
    let (ctx, _job, release, handle) =
        setup_captured_claim(&db, "kometa:test_job_claim", &root_cancel).await;

    let mock = CountingMockPlexTransport::new();
    assert!(mock.job_claim().is_none());

    let wrapped = ClaimedPlexCollectionTransport {
        inner: &mock,
        ctx: &ctx,
    };
    let claim = wrapped
        .job_claim()
        .expect("ClaimedPlexCollectionTransport should supply KometaClaim");
    assert_eq!(claim.job_id, ctx.job_id);
    assert_eq!(claim.lease_owner, ctx.lease_owner);
    assert!(!claim.cancel.is_cancelled());
    root_cancel.cancel();
    assert!(claim.cancel.is_cancelled());

    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    let plex = PlexEngine::new(&cfg, db.clone(), EventBus::default(), vec![8u8; 32])
        .await
        .expect("plex engine");
    let direct = RuntimePlexCollectionTransport { plex };
    assert!(direct.job_claim().is_none());

    release.notify_one();
    let _ = handle.await;
}

#[tokio::test]
async fn kometa_dry_run_and_direct_runtime_transport_preserved() {
    let tmp = TestTempDir::new("monarr-kometa-dry-run-direct");
    let db = Database::open(&tmp.0.join("kometa_dry_direct.db")).unwrap();
    seed_collection_sync_fixture(&db).await;

    let root_cancel = CancellationToken::new();
    let (ctx, mut job, release, handle) =
        setup_captured_claim(&db, "kometa:test_dry_run", &root_cancel).await;

    // Even when the claim is cancelled, dry-run evaluation succeeds with zero external mutations.
    root_cancel.cancel();
    job.dry_run = true;
    let mock = CountingMockPlexTransport::new();
    let wrapped = ClaimedPlexCollectionTransport {
        inner: &mock,
        ctx: &ctx,
    };
    let kometa = CollectionsEngine::new(CollectionsModuleConfig::default(), db.clone());
    let val = kometa
        .handle_postprocess_job(&job.job_kind, &job.detail_json, true, Some(&wrapped))
        .await
        .expect("dry-run succeeds");
    assert_eq!(val.get("dry_run").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(mock.write_calls.load(Ordering::SeqCst), 0);

    // Direct RuntimePlexCollectionTransport works without a worker claim.
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.0.clone();
    let plex = PlexEngine::new(&cfg, db.clone(), EventBus::default(), vec![9u8; 32])
        .await
        .expect("plex engine");
    let direct = RuntimePlexCollectionTransport { plex };
    assert!(direct.should_defer_maintenance().is_none());
    assert!(matches!(
        direct.machine_id().await,
        Err(MonarrError::Config(_))
    ));

    release.notify_one();
    let _ = handle.await;
}
