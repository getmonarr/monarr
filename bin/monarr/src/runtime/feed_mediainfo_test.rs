use super::*;
use monarr_core::config::PostProcessWorkerConfig;
use monarr_core::PostProcessJobKind;
use monarr_db::MediaFileEntry;
use monarr_postprocess::{
    cancel_postprocess_job, claim_next_postprocess_job, retry_postprocess_job_manual,
    EnqueuePostprocessJob, JobContext, JobOutcome, PostProcessJobHandler, PostProcessJobRecord,
    PostProcessWorker,
};
use std::fs;
use std::sync::Arc;
use tokio::sync::{oneshot, Notify};
use tokio_util::sync::CancellationToken;

struct TestTempDir(std::path::PathBuf);

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct CaptureFeedsContextHandler {
    tx: tokio::sync::Mutex<Option<oneshot::Sender<(JobContext, PostProcessJobRecord)>>>,
    release: Arc<Notify>,
}

#[async_trait]
impl PostProcessJobHandler for CaptureFeedsContextHandler {
    fn module_id(&self) -> &'static str {
        "media_feeds"
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        &["feed_mediainfo_probe"]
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

async fn setup_captured_feed_claim(
    db: &Database,
    job_id: &str,
    media_file_id: Option<&str>,
    detail_json: Value,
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
    worker.register_handler(Arc::new(CaptureFeedsContextHandler {
        tx: tokio::sync::Mutex::new(Some(tx)),
        release: Arc::clone(&release),
    }));
    let mut enq = EnqueuePostprocessJob::new(
        job_id,
        "media_feeds",
        PostProcessJobKind::FeedMediainfoProbe,
        false,
    );
    enq.media_file_id = media_file_id.map(ToOwned::to_owned);
    enq.detail_json = detail_json;
    worker.enqueue(&enq).await.expect("enqueue job");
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

async fn seed_verified_media_fixture(
    db: &Database,
    dir: &std::path::Path,
    item_id: &str,
    filename: &str,
    bytes: &[u8],
) -> MediaFileEntry {
    let now = chrono::Utc::now();
    let item = CatalogItem {
        id: item_id.to_string(),
        kind: MediaKind::Tv,
        title: "Feed Test Show".to_string(),
        year: Some(2024),
        external_id: None,
        monitored: true,
        quality_profile: "default".to_string(),
        root_path: dir.to_path_buf(),
        status: "available".to_string(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    let path = dir.join(filename);
    fs::write(&path, bytes).expect("write media fixture");
    let metadata = fs::metadata(&path).expect("stat");
    let file = MediaFileEntry::discovered(item_id, path, &metadata);
    db.register_discovered_media(&[item], vec![file.clone()])
        .await
        .expect("register discovered media");
    file
}

fn make_feeds_handler(
    dir: &std::path::Path,
    db: &Database,
    ffprobe_bin: &std::path::Path,
) -> FeedsPostProcessHandler {
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = dir.to_path_buf();
    cfg.media.ffprobe_bin = ffprobe_bin.to_string_lossy().to_string();
    let admission = SharedAdmissionController::detect();
    let budget = ContainerMemoryBudget::from_cgroup_limit(None);
    let (vault, _) = init_persistent_vault(dir, None, None).expect("vault");
    let youtube = monarr_arr::domains::youtube::YouTubeEngine::with_admission(
        cfg.arr.feeds.clone(),
        db.clone(),
        EventBus::default(),
        vault,
        admission.clone(),
        budget,
    );
    let rss_feeds = monarr_arr::domains::feeds::RssFeedEngine::from_youtube(&youtube);
    FeedsPostProcessHandler {
        db: db.clone(),
        cfg: Arc::new(RwLock::new(cfg)),
        admission,
        http_pool: HttpClientPool::default(),
        rss_feeds,
    }
}

async fn read_mediainfo_details(
    db: &Database,
    media_file_id: &str,
) -> Option<(Option<String>, Option<String>)> {
    let media_file_id = media_file_id.to_string();
    db.with_conn(move |conn| {
        use monarr_db::rusqlite::OptionalExtension;
        conn.query_row(
            "SELECT mediainfo_json, mediainfo_fingerprint
             FROM media_file_details
             WHERE media_file_id = ?1",
            monarr_db::rusqlite::params![media_file_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .expect("query media_file_details")
}

#[cfg(unix)]
fn write_probe_script(
    dir: &std::path::Path,
    started_marker: &std::path::Path,
    proceed_marker: Option<&std::path::Path>,
) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-ffprobe.sh");
    let wait_line = match proceed_marker {
        Some(p) => format!("while [ ! -f '{}' ]; do sleep 0.01; done\n", p.display()),
        None => String::new(),
    };
    let body = format!(
        "#!/bin/sh\ntouch '{}'\n{}printf '%s\\n' '{{\"streams\":[{{\"codec_type\":\"video\",\"codec_name\":\"h264\",\"width\":1920,\"height\":1080}}],\"format\":{{\"duration\":\"12.5\",\"bit_rate\":\"1000000\"}}}}'\n",
        started_marker.display(),
        wait_line,
    );
    fs::write(&script, body).expect("write probe script");
    let mut perms = fs::metadata(&script).expect("stat script").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).expect("chmod script");
    script
}

#[tokio::test]
async fn feed_mediainfo_gates_expired_inactive_reassigned_and_cancelled_claims() {
    let tmp = TestTempDir::new("monarr-feed-mi-gate");
    let db = Database::open(&tmp.0.join("feed_mi_gate.db")).expect("open db");
    let file =
        seed_verified_media_fixture(&db, &tmp.0, "feed-gate-1", "ep1.mkv", b"video-bytes-1").await;
    let started_marker = tmp.0.join("probe-started");
    #[cfg(unix)]
    let ffprobe_bin = write_probe_script(&tmp.0, &started_marker, None);
    #[cfg(not(unix))]
    let ffprobe_bin = tmp.0.join("nonexistent-ffprobe");

    let root_cancel = CancellationToken::new();
    let (ctx, job, release, handle) =
        setup_captured_feed_claim(&db, "feed:mi:gate", Some(&file.id), json!({}), &root_cancel)
            .await;
    let handler = make_feeds_handler(&tmp.0, &db, &ffprobe_bin);

    // 1. Expired lease -> Retry, no probe, no DB write.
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
    assert!(matches!(
        handler.execute(&ctx, &job).await,
        JobOutcome::Retry { .. }
    ));

    // 2. Inactive (queued / no owner) -> Retry, no probe, no DB write.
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
    assert!(matches!(
        handler.execute(&ctx, &job).await,
        JobOutcome::Retry { .. }
    ));

    // 3. Reassigned to another claimant -> Retry, no probe, no DB write.
    retry_postprocess_job_manual(&db, &job.id).await.unwrap();
    let reassigned =
        claim_next_postprocess_job(&db, &["media_feeds"], "other-boot", 30, chrono::Utc::now())
            .await
            .unwrap()
            .expect("reassigned claim");
    assert_ne!(
        reassigned.lease_owner.as_deref(),
        Some(ctx.lease_owner.as_str())
    );
    assert!(matches!(
        handler.execute(&ctx, &job).await,
        JobOutcome::Retry { .. }
    ));

    // 4. Cancelled in DB -> Retry, no probe, no DB write.
    cancel_postprocess_job(&db, &job.id).await.unwrap();
    assert!(matches!(
        handler.execute(&ctx, &job).await,
        JobOutcome::Retry { .. }
    ));

    // 5. Cancelled token -> Retry, no probe, no DB write.
    root_cancel.cancel();
    assert!(matches!(
        handler.execute(&ctx, &job).await,
        JobOutcome::Retry { .. }
    ));

    assert!(!started_marker.exists());
    assert!(read_mediainfo_details(&db, &file.id).await.is_none());

    release.notify_one();
    let _ = handle.await;
}

#[cfg(all(unix, feature = "media-tv"))]
#[tokio::test]
async fn feed_mediainfo_aborts_and_skips_write_when_claim_lost_during_probe() {
    let tmp = TestTempDir::new("monarr-feed-mi-midflight");
    let db = Database::open(&tmp.0.join("feed_mi_midflight.db")).expect("open db");
    let file = seed_verified_media_fixture(
        &db,
        &tmp.0,
        "feed-mid-1",
        "ep_mid.mkv",
        b"midflight-video-bytes",
    )
    .await;
    let started_marker = tmp.0.join("probe-started");
    let proceed_marker = tmp.0.join("probe-proceed");
    let ffprobe_bin = write_probe_script(&tmp.0, &started_marker, Some(&proceed_marker));

    let root_cancel = CancellationToken::new();
    let (ctx, job, release, handle) = setup_captured_feed_claim(
        &db,
        "feed:mi:midflight",
        Some(&file.id),
        json!({}),
        &root_cancel,
    )
    .await;
    let handler = Arc::new(make_feeds_handler(&tmp.0, &db, &ffprobe_bin));

    let handler_exec = Arc::clone(&handler);
    let ctx_exec = ctx.clone();
    let job_exec = job.clone();
    let exec_handle = tokio::spawn(async move { handler_exec.execute(&ctx_exec, &job_exec).await });

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !started_marker.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for probe script to start"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Lose the claim while probe_mediainfo_file is in flight.
    root_cancel.cancel();
    fs::write(&proceed_marker, b"go").expect("release probe script");

    let outcome = exec_handle.await.expect("join execute");
    assert!(matches!(outcome, JobOutcome::Retry { .. }));
    assert!(read_mediainfo_details(&db, &file.id).await.is_none());

    release.notify_one();
    let _ = handle.await;
}

#[cfg(all(unix, feature = "media-tv"))]
#[tokio::test]
async fn feed_mediainfo_rejects_changed_file_and_unbound_path_mismatch() {
    let tmp = TestTempDir::new("monarr-feed-mi-changed");
    let db = Database::open(&tmp.0.join("feed_mi_changed.db")).expect("open db");
    let file = seed_verified_media_fixture(
        &db,
        &tmp.0,
        "feed-chg-1",
        "ep_chg.mkv",
        b"original-media-bytes",
    )
    .await;
    let other_path = tmp.0.join("unbound.mkv");
    fs::write(&other_path, b"unbound-media-bytes").expect("write unbound");

    let started_marker = tmp.0.join("probe-started");
    let proceed_marker = tmp.0.join("probe-proceed");
    let ffprobe_bin = write_probe_script(&tmp.0, &started_marker, Some(&proceed_marker));

    // 1. Bound media_file_id with mismatched detail_json.path is rejected without probing.
    let root_cancel = CancellationToken::new();
    let (ctx_mm, job_mm, release_mm, handle_mm) = setup_captured_feed_claim(
        &db,
        "feed:mi:mismatch",
        Some(&file.id),
        json!({ "path": other_path }),
        &root_cancel,
    )
    .await;
    let handler = Arc::new(make_feeds_handler(&tmp.0, &db, &ffprobe_bin));
    let outcome_mm = handler.execute(&ctx_mm, &job_mm).await;
    assert!(matches!(outcome_mm, JobOutcome::PermanentFail { .. }));
    assert!(!started_marker.exists());
    release_mm.notify_one();
    let _ = handle_mm.await;

    // 2. File replaced (and even re-recorded in DB) while probe is running -> PermanentFail, no write.
    let (ctx, job, release, handle) = setup_captured_feed_claim(
        &db,
        "feed:mi:changed",
        Some(&file.id),
        json!({}),
        &root_cancel,
    )
    .await;
    let handler_exec = Arc::clone(&handler);
    let ctx_exec = ctx.clone();
    let job_exec = job.clone();
    let exec_handle = tokio::spawn(async move { handler_exec.execute(&ctx_exec, &job_exec).await });

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !started_marker.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for probe script to start"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let replacement_tmp = tmp.0.join("replacement.mkv");
    fs::write(&replacement_tmp, b"replaced-media-bytes-different").expect("write replacement");
    fs::rename(&replacement_tmp, &file.path).expect("replace file on disk");
    let replaced_entry = MediaFileEntry::discovered(
        &file.catalog_item_id,
        file.path.clone(),
        &fs::metadata(&file.path).unwrap(),
    );
    let new_rev = Database::capture_media_revision(&replaced_entry)
        .await
        .expect("capture replacement rev");
    let mf_id = file.id.clone();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE media_files SET size_bytes = ?1, dev = ?2, ino = ?3 WHERE id = ?4",
            monarr_db::rusqlite::params![
                replaced_entry.size_bytes as i64,
                replaced_entry.dev as i64,
                replaced_entry.ino as i64,
                mf_id
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute(
            "DELETE FROM media_file_revisions WHERE media_file_id = ?1",
            monarr_db::rusqlite::params![mf_id],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        new_rev.record(conn, &mf_id)
    })
    .await
    .expect("update media_files to replacement");

    fs::write(&proceed_marker, b"go").expect("release probe script");
    let outcome = exec_handle.await.expect("join execute");
    assert!(matches!(outcome, JobOutcome::PermanentFail { .. }));
    assert!(read_mediainfo_details(&db, &file.id).await.is_none());

    release.notify_one();
    let _ = handle.await;
}

#[cfg(all(unix, feature = "media-tv"))]
#[tokio::test]
async fn feed_mediainfo_dry_run_and_valid_bound_probe_succeed() {
    let tmp = TestTempDir::new("monarr-feed-mi-ok");
    let db = Database::open(&tmp.0.join("feed_mi_ok.db")).expect("open db");
    let file =
        seed_verified_media_fixture(&db, &tmp.0, "feed-ok-1", "ep_ok.mkv", b"valid-media-bytes")
            .await;
    let started_marker = tmp.0.join("probe-started");
    let ffprobe_bin = write_probe_script(&tmp.0, &started_marker, None);

    let root_cancel = CancellationToken::new();
    let (ctx, mut job, release, handle) =
        setup_captured_feed_claim(&db, "feed:mi:ok", Some(&file.id), json!({}), &root_cancel).await;
    let handler = make_feeds_handler(&tmp.0, &db, &ffprobe_bin);

    // Dry-run succeeds without probing or writing, even if claim is not checked.
    job.dry_run = true;
    let dry_outcome = handler.execute(&ctx, &job).await;
    match dry_outcome {
        JobOutcome::Succeeded { result_json } => {
            assert_eq!(
                result_json.get("dry_run").and_then(Value::as_bool),
                Some(true)
            );
        }
        other => panic!("expected dry-run Succeeded, got {other:?}"),
    }
    assert!(!started_marker.exists());
    assert!(read_mediainfo_details(&db, &file.id).await.is_none());

    // Live bound probe with active claim and stable revision persists via save_verified_mediainfo_fenced.
    job.dry_run = false;
    let live_outcome = handler.execute(&ctx, &job).await;
    assert!(matches!(live_outcome, JobOutcome::Succeeded { .. }));
    assert!(started_marker.exists());
    let details = read_mediainfo_details(&db, &file.id)
        .await
        .expect("mediainfo details persisted");
    assert!(details.0.is_some());
    assert!(details.1.is_some());

    release.notify_one();
    let _ = handle.await;
}

fn runtime_feed_test_cfg(root: &std::path::Path, feeds_root: &std::path::Path) -> MonarrConfig {
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = root.to_path_buf();
    cfg.general.db_path = Some(root.join("monarr.db"));
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.web = false;
    cfg.modules.media_feeds = true;
    cfg.arr.feeds.root_path = feeds_root.to_path_buf();
    cfg.arr.feeds.allowed_output_roots = vec![feeds_root.to_path_buf()];
    cfg
}

fn bound_restore_payload(action: &str, op: &str, occ: &str, receipt: &str) -> String {
    json!({
        "action": action,
        "operation": op,
        "occurrence_id": occ,
        "receipt_id": receipt,
    })
    .to_string()
}

#[cfg(unix)]
fn file_stamp(path: &std::path::Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    let md = fs::metadata(path).expect("stat file");
    (md.dev(), md.ino())
}

#[cfg(not(unix))]
fn file_stamp(path: &std::path::Path) -> (u64, u64) {
    (fs::metadata(path).expect("stat file").len(), 0)
}

#[tokio::test]
async fn feed_mediainfo_e2e_runtime_rss_youtube_bound_provenance_fence_and_restore_across_reopen() {
    let tmp = TestTempDir::new("monarr-feed-e2e");
    let data_dir = tmp.0.join("data");
    let raw_feeds_root = tmp.0.join("shared-feeds");
    let show_dir = raw_feeds_root.join("SharedShow");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&show_dir).unwrap();
    let data_dir = data_dir.canonicalize().unwrap();
    let feeds_root = raw_feeds_root.canonicalize().unwrap();
    let show_dir = feeds_root.join("SharedShow");

    let rss_1_path = show_dir.join("rss-1.mp3");
    let rss_1_nfo = show_dir.join("rss-1.nfo");
    let rss_neighbor_path = show_dir.join("rss-neighbor.mp3");
    let rss_neighbor_nfo = show_dir.join("rss-neighbor.nfo");
    let rss_prune_path = show_dir.join("rss-prune.mp3");
    let yt_1_path = show_dir.join("yt-1.mp4");
    let yt_1_nfo = show_dir.join("yt-1.nfo");
    let yt_neighbor_path = show_dir.join("yt-neighbor.mp4");

    let rss_1_bytes = b"rss-target-audio-payload-v1";
    let rss_neighbor_bytes = b"rss-neighbor-audio-payload-untouched";
    let rss_prune_bytes = b"rss-prune-old-audio-payload";
    let yt_1_bytes = b"youtube-target-video-payload-v1";
    let yt_neighbor_bytes = b"youtube-neighbor-video-payload-untouched";

    fs::write(&rss_1_path, rss_1_bytes).unwrap();
    fs::write(&rss_1_nfo, b"<rss-nfo/>").unwrap();
    fs::write(&rss_neighbor_path, rss_neighbor_bytes).unwrap();
    fs::write(&rss_neighbor_nfo, b"<rss-neighbor-nfo/>").unwrap();
    fs::write(&rss_prune_path, rss_prune_bytes).unwrap();
    fs::write(&yt_1_path, yt_1_bytes).unwrap();
    fs::write(&yt_1_nfo, b"<yt-nfo/>").unwrap();
    fs::write(&yt_neighbor_path, yt_neighbor_bytes).unwrap();

    let rss_neighbor_stamp = file_stamp(&rss_neighbor_path);
    let yt_neighbor_stamp = file_stamp(&yt_neighbor_path);

    let cfg = runtime_feed_test_cfg(&data_dir, &feeds_root);
    let rt = MonarrRuntime::build(cfg.clone())
        .await
        .expect("build runtime");
    assert!(rt.registry.is_enabled_sync(ModuleId::MediaFeeds));

    let now = chrono::Utc::now();
    let now_s = now.to_rfc3339();
    let cat_rss = CatalogItem {
        id: "cat-rss-e2e".into(),
        kind: MediaKind::ChannelFeed,
        title: "Shared RSS Show".into(),
        year: Some(2026),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: feeds_root.clone(),
        status: "available".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    let cat_yt = CatalogItem {
        id: "cat-yt-e2e".into(),
        kind: MediaKind::ChannelFeed,
        title: "Shared YT Playlist".into(),
        year: Some(2026),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: feeds_root.clone(),
        status: "available".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };

    let mut mf_rss_1 = MediaFileEntry::discovered(
        "cat-rss-e2e",
        rss_1_path.clone(),
        &fs::metadata(&rss_1_path).unwrap(),
    );
    mf_rss_1.id = "mf-rss-1".into();
    let mut mf_rss_n = MediaFileEntry::discovered(
        "cat-rss-e2e",
        rss_neighbor_path.clone(),
        &fs::metadata(&rss_neighbor_path).unwrap(),
    );
    mf_rss_n.id = "mf-rss-n".into();
    let mut mf_rss_p = MediaFileEntry::discovered(
        "cat-rss-e2e",
        rss_prune_path.clone(),
        &fs::metadata(&rss_prune_path).unwrap(),
    );
    mf_rss_p.id = "mf-rss-p".into();
    let mut mf_yt_1 = MediaFileEntry::discovered(
        "cat-yt-e2e",
        yt_1_path.clone(),
        &fs::metadata(&yt_1_path).unwrap(),
    );
    mf_yt_1.id = "mf-yt-1".into();
    let mut mf_yt_n = MediaFileEntry::discovered(
        "cat-yt-e2e",
        yt_neighbor_path.clone(),
        &fs::metadata(&yt_neighbor_path).unwrap(),
    );
    mf_yt_n.id = "mf-yt-n".into();

    rt.db
        .register_verified_media(
            &[cat_rss, cat_yt],
            vec![mf_rss_1, mf_rss_n, mf_rss_p, mf_yt_1, mf_yt_n],
        )
        .await
        .expect("register verified feed media");

    let feeds_root_s = feeds_root.to_string_lossy().to_string();
    let rss_1_s = rss_1_path.to_string_lossy().to_string();
    let rss_n_s = rss_neighbor_path.to_string_lossy().to_string();
    let rss_p_s = rss_prune_path.to_string_lossy().to_string();
    let yt_1_s = yt_1_path.to_string_lossy().to_string();
    let yt_n_s = yt_neighbor_path.to_string_lossy().to_string();
    rt.db
        .with_conn(move |conn| {
            use monarr_db::rusqlite::params;
            conn.execute(
                "INSERT INTO rss_feeds(id,title,feed_url,enabled,output_root,retention_days,catalog_item_id,created_at,updated_at)
                 VALUES ('feed-e2e','Shared RSS','https://example.org/rss.xml',1,?1,7,'cat-rss-e2e',?2,?2)",
                params![feeds_root_s, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,media_file_id,file_path,file_size_bytes,downloaded_at,created_at,updated_at)
                 VALUES ('rss-1','feed-e2e','guid-rss-1','Ep 1','https://example.org/1.mp3',?1,'downloaded','mf-rss-1',?2,?3,?1,?1,?1)",
                params![now_s, rss_1_s, rss_1_bytes.len() as i64],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,media_file_id,file_path,file_size_bytes,downloaded_at,created_at,updated_at)
                 VALUES ('rss-neighbor','feed-e2e','guid-rss-n','Ep Neighbor','https://example.org/n.mp3',?1,'downloaded','mf-rss-n',?2,?3,?1,?1,?1)",
                params![now_s, rss_n_s, rss_neighbor_bytes.len() as i64],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,media_file_id,file_path,file_size_bytes,downloaded_at,created_at,updated_at)
                 VALUES ('rss-prune','feed-e2e','guid-rss-p','Ep Old','https://example.org/p.mp3','2020-01-01T00:00:00Z','downloaded','mf-rss-p',?1,?2,'2020-01-01T00:00:00Z',?3,?3)",
                params![rss_p_s, rss_prune_bytes.len() as i64, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO youtube_channels(channel_id,title,channel_url,source_kind,playlist_id,catalog_item_id,created_at,updated_at)
                 VALUES ('ch-yt-e2e','Shared YT','https://youtube.com/playlist?list=PL-e2e','playlist','PL-e2e','cat-yt-e2e',?1,?1)",
                params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO youtube_videos(video_id,channel_id,title,webpage_url,status,media_file_id,file_path,file_size_bytes,downloaded_at,created_at,updated_at)
                 VALUES ('yt-1','ch-yt-e2e','YT 1','https://youtube.com/watch?v=yt-1','downloaded','mf-yt-1',?1,?2,?3,?3,?3)",
                params![yt_1_s, yt_1_bytes.len() as i64, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO youtube_videos(video_id,channel_id,title,webpage_url,status,media_file_id,file_path,file_size_bytes,downloaded_at,created_at,updated_at)
                 VALUES ('yt-neighbor','ch-yt-e2e','YT N','https://youtube.com/watch?v=yt-neighbor','downloaded','mf-yt-n',?1,?2,?3,?3,?3)",
                params![yt_n_s, yt_neighbor_bytes.len() as i64, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute_batch(
                "INSERT INTO playlist_occurrences(account,provider,source,occurrence_id,video_id,position)
                 VALUES('','youtube','PL-e2e','occ-yt-1','yt-1',0),
                       ('','youtube','PL-e2e','occ-yt-n','yt-neighbor',1);",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("seed shared-root rss + yt provenance");

    // 1) Initial caller provenance discovery via ControlPlane.
    let rss_prov0 = ControlPlane::rss_item_action(&*rt, "rss-1", "provenance")
        .await
        .expect("rss initial provenance");
    assert_eq!(rss_prov0["occurrence_id"], "feed-e2e:rss-1");
    assert_eq!(rss_prov0["catalog_item_id"], "cat-rss-e2e");
    assert_eq!(rss_prov0["media_file_id"], "mf-rss-1");
    assert!(rss_prov0["revision_id"]
        .as_str()
        .is_some_and(|s| s.starts_with("mf-rss-1:")));
    assert!(rss_prov0["receipt_id"].as_str().is_some());

    let yt_prov0 = ControlPlane::youtube_video_action(&*rt, "yt-1", "provenance")
        .await
        .expect("yt initial provenance");
    assert_eq!(yt_prov0["occurrence_id"], "occ-yt-1");
    assert_eq!(yt_prov0["catalog_item_id"], "cat-yt-e2e");
    assert_eq!(yt_prov0["media_file_id"], "mf-yt-1");
    assert!(yt_prov0["revision_id"]
        .as_str()
        .is_some_and(|s| s.starts_with("mf-yt-1:")));
    assert!(yt_prov0["receipt_id"].as_str().is_some());

    // 2) Retention preview vs prune returns recycle_operation_id + provenance without touching neighbors.
    let preview_prune = ControlPlane::rss_prune_retention(&*rt, false)
        .await
        .expect("rss retention preview");
    assert_eq!(preview_prune["applied"], false);
    assert_eq!(preview_prune["eligible_count"], 1);
    assert!(rss_prune_path.exists());

    let applied_prune = ControlPlane::rss_prune_retention(&*rt, true)
        .await
        .expect("rss retention prune");
    assert_eq!(applied_prune["applied"], true);
    assert_eq!(applied_prune["pruned_count"], 1);
    let pruned_arr = applied_prune["pruned"]
        .as_array()
        .expect("pruned summaries");
    assert_eq!(pruned_arr.len(), 1);
    assert_eq!(pruned_arr[0]["item_id"], "rss-prune");
    assert_eq!(pruned_arr[0]["occurrence_id"], "feed-e2e:rss-prune");
    assert_eq!(pruned_arr[0]["catalog_item_id"], "cat-rss-e2e");
    assert_eq!(pruned_arr[0]["media_file_id"], "mf-rss-p");
    assert!(pruned_arr[0]["recycle_operation_id"].as_str().is_some());
    assert!(!rss_prune_path.exists());

    // 3) Explicit manual delete via ControlPlane stages files and returns bound operation/receipt metadata.
    let rss_del = ControlPlane::rss_item_action(&*rt, "rss-1", "delete_file")
        .await
        .expect("rss delete_file");
    let rss_op = rss_del["recycle_operation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let rss_occ = rss_del["occurrence_id"].as_str().unwrap().to_string();
    let rss_rid = rss_del["receipt_id"].as_str().unwrap().to_string();
    assert!(!rss_1_path.exists() && !rss_1_nfo.exists());

    let yt_del = ControlPlane::youtube_video_action(&*rt, "yt-1", "delete_file")
        .await
        .expect("yt delete_file");
    let yt_op = yt_del["recycle_operation_id"].as_str().unwrap().to_string();
    let yt_occ = yt_del["occurrence_id"].as_str().unwrap().to_string();
    let yt_rid = yt_del["receipt_id"].as_str().unwrap().to_string();
    assert_eq!(yt_occ, "occ-yt-1");
    assert!(!yt_1_path.exists() && !yt_1_nfo.exists());

    // 4) Shut down and drop runtime + SQLite handles cleanly, reopen a fresh MonarrRuntime, and rediscover provenance.
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    drop(rt);
    let rt2 = MonarrRuntime::build(cfg.clone())
        .await
        .expect("reopen runtime 2");

    let rss_prov_deleted = ControlPlane::rss_item_action(&*rt2, "rss-1", "provenance")
        .await
        .expect("rss provenance after reopen");
    assert_eq!(rss_prov_deleted["recycle_operation_id"], rss_op);
    assert_eq!(rss_prov_deleted["occurrence_id"], rss_occ);
    assert_eq!(rss_prov_deleted["receipt_id"], rss_rid);
    assert_eq!(rss_prov_deleted["catalog_item_id"], "cat-rss-e2e");

    let yt_prov_deleted = ControlPlane::youtube_video_action(&*rt2, "yt-1", "provenance")
        .await
        .expect("yt provenance after reopen");
    assert_eq!(yt_prov_deleted["recycle_operation_id"], yt_op);
    assert_eq!(yt_prov_deleted["occurrence_id"], yt_occ);
    assert_eq!(yt_prov_deleted["receipt_id"], yt_rid);
    assert_eq!(yt_prov_deleted["catalog_item_id"], "cat-yt-e2e");

    // 5) Shared-root cross-source and cross-item mismatches fail closed.
    assert!(ControlPlane::youtube_video_action(
        &*rt2,
        "yt-1",
        &bound_restore_payload("restore_preview", &rss_op, &yt_occ, &yt_rid),
    )
    .await
    .is_err());
    assert!(ControlPlane::rss_item_action(
        &*rt2,
        "rss-1",
        &bound_restore_payload("restore", &yt_op, &rss_occ, &rss_rid),
    )
    .await
    .is_err());
    assert!(ControlPlane::rss_item_action(
        &*rt2,
        "rss-neighbor",
        &bound_restore_payload("restore", &rss_op, &rss_occ, &rss_rid),
    )
    .await
    .is_err());
    assert!(ControlPlane::youtube_video_action(
        &*rt2,
        "yt-1",
        &bound_restore_payload("restore", &yt_op, "occ-yt-n", &yt_rid),
    )
    .await
    .is_err());
    assert!(ControlPlane::youtube_video_action(
        &*rt2,
        "yt-1",
        &bound_restore_payload(
            "restore",
            &yt_op,
            &yt_occ,
            "publication.youtube.v1.stale:mf-yt-1"
        ),
    )
    .await
    .is_err());

    // 6) Replaced playlist / dropped occurrence / superseded revision fail closed.
    rt2.db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE playlist_occurrences SET position = NULL WHERE occurrence_id = 'occ-yt-1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(ControlPlane::youtube_video_action(
        &*rt2,
        "yt-1",
        &bound_restore_payload("restore", &yt_op, &yt_occ, &yt_rid),
    )
    .await
    .is_err());
    rt2.db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE playlist_occurrences SET position = 0 WHERE occurrence_id = 'occ-yt-1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "UPDATE youtube_channels SET playlist_id = 'PL-REPLACED' WHERE channel_id = 'ch-yt-e2e'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(ControlPlane::youtube_video_action(
        &*rt2,
        "yt-1",
        &bound_restore_payload("restore_preview", &yt_op, &yt_occ, &yt_rid),
    )
    .await
    .is_err());
    rt2.db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE youtube_channels SET playlist_id = 'PL-e2e' WHERE channel_id = 'ch-yt-e2e'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

    // Superseded media_files row claiming old media_file_id blocks RSS restore.
    let dup_s = feeds_root
        .join("SharedShow/superseded-copy.mp3")
        .to_string_lossy()
        .to_string();
    let now_dup = chrono::Utc::now().to_rfc3339();
    rt2.db
        .with_conn(move |conn| {
            use monarr_db::rusqlite::params;
            conn.execute(
                "INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,quality_label,score,source_info_hash,superseded,imported_at)
                 VALUES ('mf-rss-1','cat-rss-e2e',?1,10,999,999,'',0,NULL,1,?2)",
                params![dup_s, now_dup],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(ControlPlane::rss_item_action(
        &*rt2,
        "rss-1",
        &bound_restore_payload("restore", &rss_op, &rss_occ, &rss_rid),
    )
    .await
    .is_err());
    rt2.db
        .with_conn(|conn| {
            conn.execute("DELETE FROM media_files WHERE id = 'mf-rss-1'", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

    // 7) Fenced writer authority blocks mutating restore while read-only provenance remains available.
    rt2.db
        .set_kv("transition:require_fence", &json!(true))
        .await
        .unwrap();
    assert!(ControlPlane::rss_item_action(&*rt2, "rss-1", "provenance")
        .await
        .is_ok());
    assert!(
        ControlPlane::youtube_video_action(&*rt2, "yt-1", "provenance")
            .await
            .is_ok()
    );
    let fenced_rss_prev = ControlPlane::rss_item_action(
        &*rt2,
        "rss-1",
        &bound_restore_payload("restore_preview", &rss_op, &rss_occ, &rss_rid),
    )
    .await
    .expect("fenced preview succeeds read-only with unauthorized flag");
    assert_eq!(fenced_rss_prev["writer_authorized"], false);
    assert_eq!(fenced_rss_prev["restorable"], false);
    assert!(ControlPlane::rss_item_action(
        &*rt2,
        "rss-1",
        &bound_restore_payload("restore", &rss_op, &rss_occ, &rss_rid),
    )
    .await
    .is_err());
    assert!(ControlPlane::youtube_video_action(
        &*rt2,
        "yt-1",
        &bound_restore_payload("restore", &yt_op, &yt_occ, &yt_rid),
    )
    .await
    .is_err());
    assert!(!rss_1_path.exists() && !yt_1_path.exists());
    rt2.db.delete_kv("transition:require_fence").await.unwrap();
    rt2.shutdown(std::time::Duration::from_secs(5)).await;
    drop(rt2);

    // Locked runtime mutations also blocks restore while allowing read-only provenance.
    let mut locked_cfg = cfg.clone();
    locked_cfg.general.lock_runtime_mutations = true;
    let rt_locked = MonarrRuntime::build(locked_cfg)
        .await
        .expect("build locked runtime");
    assert!(
        ControlPlane::rss_item_action(&*rt_locked, "rss-1", "provenance")
            .await
            .is_ok()
    );
    let locked_yt_prev = ControlPlane::youtube_video_action(
        &*rt_locked,
        "yt-1",
        &bound_restore_payload("restore_preview", &yt_op, &yt_occ, &yt_rid),
    )
    .await
    .unwrap();
    assert_eq!(locked_yt_prev["writer_authorized"], false);
    assert!(ControlPlane::youtube_video_action(
        &*rt_locked,
        "yt-1",
        &bound_restore_payload("restore", &yt_op, &yt_occ, &yt_rid),
    )
    .await
    .is_err());
    rt_locked.shutdown(std::time::Duration::from_secs(5)).await;
    drop(rt_locked);

    // 8) Reopen unlocked runtime, execute bound preview + restore, verify neighbors untouched & replay denied.
    let rt3 = MonarrRuntime::build(cfg.clone())
        .await
        .expect("reopen runtime 3");
    let rss_prev_ok = ControlPlane::rss_item_action(
        &*rt3,
        "rss-1",
        &bound_restore_payload("restore_preview", &rss_op, &rss_occ, &rss_rid),
    )
    .await
    .unwrap();
    assert_eq!(rss_prev_ok["restorable"], true);
    let rss_restored = ControlPlane::rss_item_action(
        &*rt3,
        "rss-1",
        &bound_restore_payload("restore", &rss_op, &rss_occ, &rss_rid),
    )
    .await
    .unwrap();
    assert_eq!(rss_restored["restored"], true);
    assert_eq!(fs::read(&rss_1_path).unwrap(), rss_1_bytes);
    assert!(rss_1_nfo.exists());

    let yt_restored = ControlPlane::youtube_video_action(
        &*rt3,
        "yt-1",
        &bound_restore_payload("restore", &yt_op, &yt_occ, &yt_rid),
    )
    .await
    .unwrap();
    assert_eq!(yt_restored["restored"], true);
    assert_eq!(fs::read(&yt_1_path).unwrap(), yt_1_bytes);
    assert!(yt_1_nfo.exists());

    // Neighbors remained completely untouched across delete, failed restores, and successful restore.
    assert_eq!(file_stamp(&rss_neighbor_path), rss_neighbor_stamp);
    assert_eq!(fs::read(&rss_neighbor_path).unwrap(), rss_neighbor_bytes);
    assert!(rss_neighbor_nfo.exists());
    assert_eq!(file_stamp(&yt_neighbor_path), yt_neighbor_stamp);
    assert_eq!(fs::read(&yt_neighbor_path).unwrap(), yt_neighbor_bytes);

    // Post-restore replay fails closed before and after another reopen.
    assert!(ControlPlane::rss_item_action(
        &*rt3,
        "rss-1",
        &bound_restore_payload("restore", &rss_op, &rss_occ, &rss_rid),
    )
    .await
    .is_err());
    assert!(ControlPlane::youtube_video_action(
        &*rt3,
        "yt-1",
        &bound_restore_payload("restore_preview", &yt_op, &yt_occ, &yt_rid),
    )
    .await
    .is_err());
    rt3.shutdown(std::time::Duration::from_secs(5)).await;
    drop(rt3);

    let rt4 = MonarrRuntime::build(cfg).await.expect("reopen runtime 4");
    assert!(ControlPlane::rss_item_action(
        &*rt4,
        "rss-1",
        &bound_restore_payload("restore", &rss_op, &rss_occ, &rss_rid),
    )
    .await
    .is_err());
    let final_rss_prov = ControlPlane::rss_item_action(&*rt4, "rss-1", "provenance")
        .await
        .unwrap();
    assert_eq!(final_rss_prov["status"], "downloaded");
    assert_eq!(final_rss_prov["restored_operation_id"], rss_op);
    rt4.shutdown(std::time::Duration::from_secs(5)).await;
}

#[tokio::test]
async fn feed_mediainfo_e2e_expired_recovery_claim_refuses_rss_and_youtube_restore() {
    let tmp = TestTempDir::new("monarr-feed-claim-expire");
    let data_dir = tmp.0.join("data");
    let raw_root = tmp.0.join("feeds");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&raw_root).unwrap();
    let root = raw_root.canonicalize().unwrap();

    let rss_path = root.join("claim-rss.mp3");
    let yt_path = root.join("claim-yt.mp4");
    fs::write(&rss_path, b"claim-rss-bytes").unwrap();
    fs::write(&yt_path, b"claim-yt-bytes").unwrap();

    let db = Database::open(&data_dir.join("claim.db")).expect("open db");
    let now = chrono::Utc::now();
    let now_s = now.to_rfc3339();
    let cat_rss = CatalogItem {
        id: "cat-claim-rss".into(),
        kind: MediaKind::ChannelFeed,
        title: "Claim RSS".into(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: root.clone(),
        status: "available".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    let cat_yt = CatalogItem {
        id: "cat-claim-yt".into(),
        kind: MediaKind::ChannelFeed,
        title: "Claim YT".into(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: root.clone(),
        status: "available".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    let mut mf_r = MediaFileEntry::discovered(
        "cat-claim-rss",
        rss_path.clone(),
        &fs::metadata(&rss_path).unwrap(),
    );
    mf_r.id = "mf-claim-rss".into();
    let mut mf_y = MediaFileEntry::discovered(
        "cat-claim-yt",
        yt_path.clone(),
        &fs::metadata(&yt_path).unwrap(),
    );
    mf_y.id = "mf-claim-yt".into();
    db.register_verified_media(&[cat_rss, cat_yt], vec![mf_r, mf_y])
        .await
        .unwrap();

    let root_s = root.to_string_lossy().to_string();
    let rss_s = rss_path.to_string_lossy().to_string();
    let yt_s = yt_path.to_string_lossy().to_string();
    db.with_conn(move |conn| {
        use monarr_db::rusqlite::params;
        conn.execute(
            "INSERT INTO rss_feeds(id,title,feed_url,enabled,output_root,retention_days,catalog_item_id,created_at,updated_at)
             VALUES ('feed-claim','Claim RSS','https://example.org/claim.xml',1,?1,30,'cat-claim-rss',?2,?2)",
            params![root_s, now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,media_file_id,file_path,file_size_bytes,downloaded_at,created_at,updated_at)
             VALUES ('rss-claim','feed-claim','guid-claim','Claim Ep','https://example.org/claim.mp3',?1,'downloaded','mf-claim-rss',?2,15,?1,?1,?1)",
            params![now_s, rss_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO youtube_channels(channel_id,title,channel_url,source_kind,catalog_item_id,created_at,updated_at)
             VALUES ('ch-claim-yt','Claim YT','https://youtube.com/channel/ch-claim-yt','channel','cat-claim-yt',?1,?1)",
            params![now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        conn.execute(
            "INSERT INTO youtube_videos(video_id,channel_id,title,webpage_url,status,media_file_id,file_path,file_size_bytes,downloaded_at,created_at,updated_at)
             VALUES ('yt-claim','ch-claim-yt','Claim Vid','https://youtube.com/watch?v=yt-claim','downloaded','mf-claim-yt',?1,14,?2,?2,?2)",
            params![yt_s, now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    let feeds_cfg = monarr_core::config::FeedsDomainConfig {
        root_path: root.clone(),
        allowed_output_roots: vec![root],
        ..Default::default()
    };
    let rss_unscoped = monarr_arr::domains::feeds::RssFeedEngine::new(
        feeds_cfg.clone(),
        db.clone(),
        EventBus::default(),
    );
    let yt_unscoped = monarr_arr::domains::youtube::YouTubeEngine::new(
        feeds_cfg.clone(),
        db.clone(),
        EventBus::default(),
    );
    let rss_del = rss_unscoped
        .item_action("rss-claim", "delete_file")
        .await
        .unwrap();
    let yt_del = yt_unscoped
        .video_action("yt-claim", "delete_file")
        .await
        .unwrap();
    let rss_op = rss_del["recycle_operation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let rss_occ = rss_del["occurrence_id"].as_str().unwrap().to_string();
    let rss_rid = rss_del["receipt_id"].as_str().unwrap().to_string();
    let yt_op = yt_del["recycle_operation_id"].as_str().unwrap().to_string();
    let yt_occ = yt_del["occurrence_id"].as_str().unwrap().to_string();
    let yt_rid = yt_del["receipt_id"].as_str().unwrap().to_string();

    // Seed and claim a real RecoveryWork lease in transfer_recovery, then scope DB handles to it.
    db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO transfer_recovery(kind, id, info_hash, attempt_id, revision, created_at, due_ms, lease_until_ms)
             VALUES ('import', 'feed:restore:claim', '0000000000000000000000000000000000000000', '', 0, '2026-01-01T00:00:00Z', 0, 0)",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();
    let work = db
        .transfer_work(true)
        .await
        .unwrap()
        .into_iter()
        .find(|w| w.id == "feed:restore:claim")
        .expect("seeded due recovery work");
    let claimed = db
        .claim_transfer_work(work)
        .await
        .unwrap()
        .expect("claim live recovery work");
    let scoped_db = db.for_recovery(&claimed);
    let rss_scoped = monarr_arr::domains::feeds::RssFeedEngine::new(
        feeds_cfg.clone(),
        scoped_db.clone(),
        EventBus::default(),
    );
    let yt_scoped =
        monarr_arr::domains::youtube::YouTubeEngine::new(feeds_cfg, scoped_db, EventBus::default());

    let prev = rss_scoped
        .item_action(
            "rss-claim",
            &bound_restore_payload("restore_preview", &rss_op, &rss_occ, &rss_rid),
        )
        .await
        .expect("live claim allows preview");
    assert_eq!(prev["restorable"], true);

    // Expire and fence the worker's RecoveryWork claim in transfer_recovery.
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE transfer_recovery SET lease_until_ms = 0, revision = revision + 1 WHERE id = 'feed:restore:claim'",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    assert!(rss_scoped
        .item_action(
            "rss-claim",
            &bound_restore_payload("restore_preview", &rss_op, &rss_occ, &rss_rid),
        )
        .await
        .is_err());
    assert!(rss_scoped
        .item_action(
            "rss-claim",
            &bound_restore_payload("restore", &rss_op, &rss_occ, &rss_rid),
        )
        .await
        .is_err());
    assert!(yt_scoped
        .video_action(
            "yt-claim",
            &bound_restore_payload("restore", &yt_op, &yt_occ, &yt_rid),
        )
        .await
        .is_err());
    assert!(!rss_path.exists() && !yt_path.exists());
}
