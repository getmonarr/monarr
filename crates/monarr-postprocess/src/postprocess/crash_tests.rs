use super::*;
use crate::providers::{upsert_subtitle_track, SubtitleLanguageProfile, SubtitleTrackRow};
use crate::worker::{
    get_postprocess_job, retry_postprocess_job_manual, EnqueuePostprocessJob, PostProcessJobStatus,
    PostProcessWorker,
};
use monarr_core::config::PostProcessWorkerConfig;
use monarr_core::CatalogItem;
use monarr_db::MediaFileEntry;
use std::sync::Mutex;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

const CRASH_EXIT_CODE: i32 = 86;

const ENV_ROLE: &str = "MONARR_P09C_CRASH_ROLE";
const ENV_DB_PATH: &str = "MONARR_P09C_CRASH_DB";
const ENV_VIDEO_PATH: &str = "MONARR_P09C_CRASH_VIDEO";
const ENV_SIDECAR_PATH: &str = "MONARR_P09C_CRASH_SIDECAR";
const ENV_JOB_ID: &str = "MONARR_P09C_CRASH_JOB_ID";

const ROLE_AFTER_STAGE_RECEIPT: &str = "after_stage_receipt";
const ROLE_AFTER_INSTALL_BEFORE_COMMIT: &str = "after_install_before_commit";

const OLD_SUBTITLE_BYTES: &[u8] = b"1\n00:00:01,000 --> 00:00:03,000\nOriginal trusted subtitle\n";
const NEW_SUBTITLE_BYTES: &[u8] =
    b"1\n00:00:02,000 --> 00:00:04,000\nStaged replacement subtitle\n";
const MANUAL_SUBTITLE_BYTES: &[u8] =
    b"1\n00:00:03,000 --> 00:00:05,000\nManual user edit subtitle\n";

const CHILD_MODULE_ID: &str = "p09c_crash_child";
const PARENT_MODULE_ID: &str = "p09c_crash_parent";
const TRACK_ID: &str = "mf-p09c:CrashTest.2025.en.srt";

fn exact_test_name(fn_name: &str) -> String {
    let mod_path = module_path!()
        .split_once("::")
        .map(|(_, rest)| rest)
        .unwrap_or(module_path!());
    format!("{mod_path}::{fn_name}")
}

fn list_scratch_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with(".monarr-sub-"))
        .collect()
}

fn list_srt_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|name| name.ends_with(".srt"))
        .collect()
}

async fn count_subtitle_receipts(db: &Database) -> i64 {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM kv_settings WHERE key GLOB 'publication.subtitle.v1.*'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap()
}

async fn seed_crash_fixture(
    db_path: &Path,
    root_dir: &Path,
    video_path: &Path,
    sidecar_path: &Path,
    job_id: &str,
) {
    std::fs::write(video_path, b"video-p09c-crash-fixture").unwrap();
    std::fs::write(sidecar_path, OLD_SUBTITLE_BYTES).unwrap();

    let db = Database::open(db_path).unwrap();
    let now = Utc::now();

    db.upsert_catalog_item(&CatalogItem {
        id: "mov-p09c".into(),
        kind: MediaKind::Movie,
        title: "CrashTest".into(),
        year: Some(2025),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: root_dir.to_path_buf(),
        status: "available".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();

    db.insert_media_file(&MediaFileEntry {
        id: "mf-p09c".into(),
        quality_label: "1080p".into(),
        score: 100,
        ..MediaFileEntry::discovered(
            "mov-p09c",
            video_path.to_path_buf(),
            &std::fs::metadata(video_path).unwrap(),
        )
    })
    .await
    .unwrap();

    crate::providers::upsert_subtitle_language_profile(&db, &SubtitleLanguageProfile::default())
        .await
        .unwrap();

    upsert_subtitle_track(
        &db,
        &SubtitleTrackRow {
            id: TRACK_ID.into(),
            media_file_id: "mf-p09c".into(),
            catalog_item_id: "mov-p09c".into(),
            path: sidecar_path.to_string_lossy().to_string(),
            language: "en".into(),
            format: "srt".into(),
            forced: false,
            hearing_impaired: false,
            provider: Some("podnapisi".into()),
            provider_sub_id: Some("sub-p09c-orig".into()),
            release_name: None,
            score: Some(85),
            hash_matched: false,
            synced: false,
            sync_engine: "none".into(),
            sync_offset_ms: None,
            sync_error: None,
            size_bytes: OLD_SUBTITLE_BYTES.len() as i64,
            sha256: Some(sha256_hex(OLD_SUBTITLE_BYTES)),
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .unwrap();

    let budget = ContainerMemoryBudget::from_cgroup_limit(None);
    let admission = SharedAdmissionController::new(&budget);
    let worker = PostProcessWorker::new(
        db.clone(),
        PostProcessWorkerConfig::default(),
        admission,
        budget,
    );

    let mut job = EnqueuePostprocessJob::new(
        job_id,
        CHILD_MODULE_ID,
        PostProcessJobKind::SubtitleSync,
        false,
    );
    job.catalog_item_id = Some("mov-p09c".into());
    job.media_file_id = Some("mf-p09c".into());
    job.detail_json = json!({ "track_id": TRACK_ID });
    worker.enqueue(&job).await.unwrap();
}

fn spawn_crash_child(
    child_fn_name: &str,
    role: &str,
    db_path: &Path,
    video_path: &Path,
    sidecar_path: &Path,
    job_id: &str,
) {
    let exe = std::env::current_exe().expect("current_exe");
    let exact_name = exact_test_name(child_fn_name);
    let output = std::process::Command::new(exe)
        .arg("--exact")
        .arg(&exact_name)
        .arg("--nocapture")
        .env(ENV_ROLE, role)
        .env(ENV_DB_PATH, db_path)
        .env(ENV_VIDEO_PATH, video_path)
        .env(ENV_SIDECAR_PATH, sidecar_path)
        .env(ENV_JOB_ID, job_id)
        .output()
        .expect("spawn crash child process");

    assert_eq!(
        output.status.code(),
        Some(CRASH_EXIT_CODE),
        "child {exact_name} must exit with code {CRASH_EXIT_CODE}; status={:?}, stdout={}, stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

struct ChildCrashHandler {
    video_path: PathBuf,
    sidecar_path: PathBuf,
    crash_after_install: bool,
}

#[async_trait]
impl PostProcessJobHandler for ChildCrashHandler {
    fn module_id(&self) -> &'static str {
        CHILD_MODULE_ID
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        &["subtitle_sync"]
    }

    async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
        let target = SidecarInstallTarget {
            media_file_id: job.media_file_id.clone().unwrap(),
            catalog_item_id: job.catalog_item_id.clone().unwrap(),
            track_id: Some(TRACK_ID.into()),
        };
        let staged = stage_and_record_sidecar_replacement(
            ctx,
            &target,
            &self.video_path,
            &self.sidecar_path,
            NEW_SUBTITLE_BYTES,
            Some(OLD_SUBTITLE_BYTES),
        )
        .await
        .expect("stage_and_record_sidecar_replacement")
        .expect("staged replacement");

        if !self.crash_after_install {
            std::process::exit(CRASH_EXIT_CODE);
        }

        let hook: BeforeCommitReceiptHook = Box::new(|_receipt| {
            Box::pin(async move {
                std::process::exit(CRASH_EXIT_CODE);
            })
        });
        let _ = install_staged_sidecar_replacement_with_hook(ctx, staged, hook).await;

        JobOutcome::PermanentFail {
            reason: "child failed to exit before save_subtitle_receipt".into(),
        }
    }
}

struct ParentRecoverHandler {
    pub_key: String,
    observed_verdict: Arc<Mutex<Option<RecoveryVerdict>>>,
}

#[async_trait]
impl PostProcessJobHandler for ParentRecoverHandler {
    fn module_id(&self) -> &'static str {
        PARENT_MODULE_ID
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        &["subtitle_sync"]
    }

    async fn execute(&self, ctx: &JobContext, _job: &PostProcessJobRecord) -> JobOutcome {
        match recover_interrupted_sidecar_for_key(ctx, &self.pub_key).await {
            Ok(verdict) => {
                *self.observed_verdict.lock().unwrap() = Some(verdict);
                JobOutcome::Succeeded {
                    result_json: json!({ "recovered": true }),
                }
            }
            Err(e) => JobOutcome::PermanentFail {
                reason: format!("recover_interrupted_sidecar_for_key failed: {e}"),
            },
        }
    }
}

async fn run_parent_recovery(db: &Database, job_id: &str, pub_key: &str) -> RecoveryVerdict {
    let job_id_owned = job_id.to_string();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE postprocess_jobs SET module_id = ?1 WHERE id = ?2",
            params![PARENT_MODULE_ID, job_id_owned],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    retry_postprocess_job_manual(db, job_id).await.unwrap();

    let budget = ContainerMemoryBudget::from_cgroup_limit(None);
    let admission = SharedAdmissionController::new(&budget);
    let worker = PostProcessWorker::new(
        db.clone(),
        PostProcessWorkerConfig::default(),
        admission,
        budget,
    )
    .with_boot_id("boot-p09c-parent");

    let observed_verdict = Arc::new(Mutex::new(None));
    worker.register_handler(Arc::new(ParentRecoverHandler {
        pub_key: pub_key.to_string(),
        observed_verdict: Arc::clone(&observed_verdict),
    }));

    let cancel = CancellationToken::new();
    assert!(worker.process_once(&cancel).await.unwrap());

    let done = get_postprocess_job(db, job_id).await.unwrap().unwrap();
    assert_eq!(done.status, PostProcessJobStatus::Succeeded);

    let verdict = observed_verdict
        .lock()
        .unwrap()
        .take()
        .expect("recovery verdict must be recorded");
    verdict
}

async fn run_child_for_role(expected_role: &str, crash_after_install: bool) {
    if std::env::var(ENV_ROLE).as_deref() != Ok(expected_role) {
        return;
    }

    let db_path = PathBuf::from(std::env::var(ENV_DB_PATH).expect("ENV_DB_PATH"));
    let video_path = PathBuf::from(std::env::var(ENV_VIDEO_PATH).expect("ENV_VIDEO_PATH"));
    let sidecar_path = PathBuf::from(std::env::var(ENV_SIDECAR_PATH).expect("ENV_SIDECAR_PATH"));
    let _job_id = std::env::var(ENV_JOB_ID).expect("ENV_JOB_ID");

    let db = Database::open(&db_path).unwrap();
    let budget = ContainerMemoryBudget::from_cgroup_limit(None);
    let admission = SharedAdmissionController::new(&budget);
    let worker = PostProcessWorker::new(db, PostProcessWorkerConfig::default(), admission, budget)
        .with_boot_id("boot-p09c-child");

    worker.register_handler(Arc::new(ChildCrashHandler {
        video_path,
        sidecar_path,
        crash_after_install,
    }));

    let cancel = CancellationToken::new();
    let _ = worker.process_once(&cancel).await;
    panic!("child process for role {expected_role} did not exit abruptly");
}

#[tokio::test]
async fn subtitle_crash_child_after_stage_receipt() {
    run_child_for_role(ROLE_AFTER_STAGE_RECEIPT, false).await;
}

#[tokio::test]
async fn subtitle_crash_child_after_install_before_commit_receipt() {
    run_child_for_role(ROLE_AFTER_INSTALL_BEFORE_COMMIT, true).await;
}

#[tokio::test]
async fn subtitle_crash_after_stage_receipt_recovers_original_and_cleans_scratch() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("crash_stage.db");
    let video_path = dir.path().join("CrashTest.2025.mkv");
    let sidecar_path = dir.path().join("CrashTest.2025.en.srt");
    let job_id = "job-p09c-stage-recover";

    seed_crash_fixture(&db_path, dir.path(), &video_path, &sidecar_path, job_id).await;

    spawn_crash_child(
        "subtitle_crash_child_after_stage_receipt",
        ROLE_AFTER_STAGE_RECEIPT,
        &db_path,
        &video_path,
        &sidecar_path,
        job_id,
    );

    // Before recovery: original sidecar is intact, staged receipt and scratch files exist.
    assert_eq!(std::fs::read(&sidecar_path).unwrap(), OLD_SUBTITLE_BYTES);
    assert!(
        !list_scratch_files(dir.path()).is_empty(),
        "abrupt crash after stage receipt should leave scratch files for recovery"
    );

    let db = Database::open(&db_path).unwrap();
    let pub_key = subtitle_publication_key(&sidecar_path);
    let pre_receipt: SubtitlePublicationReceipt =
        serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
    assert_eq!(pre_receipt.state, "staged");
    assert_eq!(count_subtitle_receipts(&db).await, 1);
    let backup_path = PathBuf::from(
        pre_receipt
            .backup_path
            .as_deref()
            .expect("staged receipt must record backup_path"),
    );
    assert!(
        backup_path.exists(),
        "backup file must remain on disk before save_subtitle_receipt commits: {}",
        backup_path.display()
    );
    assert_eq!(
        subtitle_file_revision(&backup_path),
        pre_receipt.backup_revision,
        "backup revision must match staged receipt before recovery"
    );
    assert_eq!(
        Some(sha256_hex(&std::fs::read(&backup_path).unwrap())),
        pre_receipt.old_sha256,
        "backup digest must match original subtitle before recovery"
    );

    let verdict = run_parent_recovery(&db, job_id, &pub_key).await;
    assert_eq!(verdict, RecoveryVerdict::RecoveredOriginal);

    assert_eq!(std::fs::read(&sidecar_path).unwrap(), OLD_SUBTITLE_BYTES);
    assert!(
        list_scratch_files(dir.path()).is_empty(),
        "recovery must clean up all scratch files: {:?}",
        list_scratch_files(dir.path())
    );
    assert_eq!(
        list_srt_files(dir.path()),
        vec!["CrashTest.2025.en.srt".to_string()]
    );
    assert_eq!(count_subtitle_receipts(&db).await, 1);

    let post_receipt: SubtitlePublicationReceipt =
        serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
    assert_eq!(post_receipt.state, "recovered_original");
}

#[tokio::test]
async fn subtitle_crash_after_stage_receipt_preserves_intervening_manual_edit() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("crash_stage_manual.db");
    let video_path = dir.path().join("CrashTest.2025.mkv");
    let sidecar_path = dir.path().join("CrashTest.2025.en.srt");
    let job_id = "job-p09c-stage-manual";

    seed_crash_fixture(&db_path, dir.path(), &video_path, &sidecar_path, job_id).await;

    spawn_crash_child(
        "subtitle_crash_child_after_stage_receipt",
        ROLE_AFTER_STAGE_RECEIPT,
        &db_path,
        &video_path,
        &sidecar_path,
        job_id,
    );

    // Simulate an intervening manual edit on disk before recovery runs.
    std::fs::write(&sidecar_path, MANUAL_SUBTITLE_BYTES).unwrap();

    let db = Database::open(&db_path).unwrap();
    let pub_key = subtitle_publication_key(&sidecar_path);
    let verdict = run_parent_recovery(&db, job_id, &pub_key).await;
    assert_eq!(verdict, RecoveryVerdict::PreservedManualEdit);

    assert_eq!(std::fs::read(&sidecar_path).unwrap(), MANUAL_SUBTITLE_BYTES);
    assert!(
        list_scratch_files(dir.path()).is_empty(),
        "recovery must clean up all scratch files: {:?}",
        list_scratch_files(dir.path())
    );
    assert_eq!(
        list_srt_files(dir.path()),
        vec!["CrashTest.2025.en.srt".to_string()]
    );
    assert_eq!(count_subtitle_receipts(&db).await, 1);

    let post_receipt: SubtitlePublicationReceipt =
        serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
    assert_eq!(post_receipt.state, "preserved_manual_edit");
}

#[tokio::test]
async fn subtitle_crash_after_install_before_save_subtitle_receipt_restores_original() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("crash_install_restore.db");
    let video_path = dir.path().join("CrashTest.2025.mkv");
    let sidecar_path = dir.path().join("CrashTest.2025.en.srt");
    let job_id = "job-p09c-install-restore";

    seed_crash_fixture(&db_path, dir.path(), &video_path, &sidecar_path, job_id).await;

    spawn_crash_child(
        "subtitle_crash_child_after_install_before_commit_receipt",
        ROLE_AFTER_INSTALL_BEFORE_COMMIT,
        &db_path,
        &video_path,
        &sidecar_path,
        job_id,
    );

    // Child crashed after renaming staged file onto destination, before save_subtitle_receipt committed.
    assert_eq!(std::fs::read(&sidecar_path).unwrap(), NEW_SUBTITLE_BYTES);

    let db = Database::open(&db_path).unwrap();
    let pub_key = subtitle_publication_key(&sidecar_path);
    let pre_receipt: SubtitlePublicationReceipt =
        serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
    assert_eq!(pre_receipt.state, "staged");
    assert_eq!(count_subtitle_receipts(&db).await, 1);
    let backup_path = PathBuf::from(
        pre_receipt
            .backup_path
            .as_deref()
            .expect("staged receipt must record backup_path"),
    );
    assert!(
        backup_path.exists(),
        "backup file must remain on disk before save_subtitle_receipt commits: {}",
        backup_path.display()
    );
    assert_eq!(
        subtitle_file_revision(&backup_path),
        pre_receipt.backup_revision,
        "backup revision must match staged receipt before recovery"
    );
    assert_eq!(
        Some(sha256_hex(&std::fs::read(&backup_path).unwrap())),
        pre_receipt.old_sha256,
        "backup digest must match original subtitle before recovery"
    );

    let verdict = run_parent_recovery(&db, job_id, &pub_key).await;
    assert_eq!(verdict, RecoveryVerdict::RestoredOriginal);

    assert_eq!(std::fs::read(&sidecar_path).unwrap(), OLD_SUBTITLE_BYTES);
    assert!(
        list_scratch_files(dir.path()).is_empty(),
        "recovery must clean up all scratch files: {:?}",
        list_scratch_files(dir.path())
    );
    assert_eq!(
        list_srt_files(dir.path()),
        vec!["CrashTest.2025.en.srt".to_string()]
    );
    assert_eq!(count_subtitle_receipts(&db).await, 1);

    let post_receipt: SubtitlePublicationReceipt =
        serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
    assert_eq!(post_receipt.state, "restored_original");
}

#[tokio::test]
async fn subtitle_crash_after_install_before_save_subtitle_receipt_preserves_manual_edit() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("crash_install_manual.db");
    let video_path = dir.path().join("CrashTest.2025.mkv");
    let sidecar_path = dir.path().join("CrashTest.2025.en.srt");
    let job_id = "job-p09c-install-manual";

    seed_crash_fixture(&db_path, dir.path(), &video_path, &sidecar_path, job_id).await;

    spawn_crash_child(
        "subtitle_crash_child_after_install_before_commit_receipt",
        ROLE_AFTER_INSTALL_BEFORE_COMMIT,
        &db_path,
        &video_path,
        &sidecar_path,
        job_id,
    );

    assert_eq!(std::fs::read(&sidecar_path).unwrap(), NEW_SUBTITLE_BYTES);

    // Simulate an intervening manual edit on disk before recovery runs.
    std::fs::write(&sidecar_path, MANUAL_SUBTITLE_BYTES).unwrap();

    let db = Database::open(&db_path).unwrap();
    let pub_key = subtitle_publication_key(&sidecar_path);
    let verdict = run_parent_recovery(&db, job_id, &pub_key).await;
    assert_eq!(verdict, RecoveryVerdict::PreservedManualEdit);

    assert_eq!(std::fs::read(&sidecar_path).unwrap(), MANUAL_SUBTITLE_BYTES);
    assert!(
        list_scratch_files(dir.path()).is_empty(),
        "recovery must clean up all scratch files: {:?}",
        list_scratch_files(dir.path())
    );
    assert_eq!(
        list_srt_files(dir.path()),
        vec!["CrashTest.2025.en.srt".to_string()]
    );
    assert_eq!(count_subtitle_receipts(&db).await, 1);

    let post_receipt: SubtitlePublicationReceipt =
        serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
    assert_eq!(post_receipt.state, "preserved_manual_edit");
}

#[tokio::test]
async fn subtitle_sync_manual_edit_racing_final_rename_preserves_edit_and_video_playable() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("race_final_rename.db");
    let video_path = dir.path().join("CrashTest.2025.mkv");
    let sidecar_path = dir.path().join("CrashTest.2025.en.srt");
    let job_id = "job-p09c-race-final-rename";

    seed_crash_fixture(&db_path, dir.path(), &video_path, &sidecar_path, job_id).await;
    let orig_video_bytes = std::fs::read(&video_path).unwrap();
    let db = Database::open(&db_path).unwrap();

    struct RaceFinalRenameHandler {
        video_path: PathBuf,
        sidecar_path: PathBuf,
    }

    #[async_trait]
    impl PostProcessJobHandler for RaceFinalRenameHandler {
        fn module_id(&self) -> &'static str {
            CHILD_MODULE_ID
        }

        fn job_kinds(&self) -> &'static [&'static str] {
            &["subtitle_sync"]
        }

        async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
            let target = SidecarInstallTarget {
                media_file_id: job.media_file_id.clone().unwrap(),
                catalog_item_id: job.catalog_item_id.clone().unwrap(),
                track_id: Some(TRACK_ID.into()),
            };
            let staged = stage_and_record_sidecar_replacement(
                ctx,
                &target,
                &self.video_path,
                &self.sidecar_path,
                NEW_SUBTITLE_BYTES,
                Some(OLD_SUBTITLE_BYTES),
            )
            .await
            .expect("stage_and_record_sidecar_replacement")
            .expect("staged replacement");

            // Simulate user editing the sidecar after staging/preflight and right before final rename.
            std::fs::write(&self.sidecar_path, MANUAL_SUBTITLE_BYTES).unwrap();

            match install_staged_sidecar_replacement(ctx, staged).await {
                Ok(()) => JobOutcome::PermanentFail {
                    reason: "rename must not overwrite racing manual edit".into(),
                },
                Err(e) => JobOutcome::Blocked {
                    reason: e.to_string(),
                },
            }
        }
    }

    let budget = ContainerMemoryBudget::from_cgroup_limit(None);
    let admission = SharedAdmissionController::new(&budget);
    let worker = PostProcessWorker::new(
        db.clone(),
        PostProcessWorkerConfig::default(),
        admission,
        budget,
    )
    .with_boot_id("boot-race-rename");
    worker.register_handler(Arc::new(RaceFinalRenameHandler {
        video_path: video_path.clone(),
        sidecar_path: sidecar_path.clone(),
    }));

    let cancel = CancellationToken::new();
    assert!(worker.process_once(&cancel).await.unwrap());

    let job = get_postprocess_job(&db, job_id).await.unwrap().unwrap();
    assert_eq!(job.status, PostProcessJobStatus::Blocked);

    // User's manual edit survived and video remains untouched/playable.
    assert_eq!(std::fs::read(&sidecar_path).unwrap(), MANUAL_SUBTITLE_BYTES);
    assert_eq!(std::fs::read(&video_path).unwrap(), orig_video_bytes);
    assert!(
        list_scratch_files(dir.path()).is_empty(),
        "manual edit race must clean up staged and backup scratch files: {:?}",
        list_scratch_files(dir.path())
    );
    let pub_key = subtitle_publication_key(&sidecar_path);
    let receipt: SubtitlePublicationReceipt =
        serde_json::from_value(db.get_kv(&pub_key).await.unwrap().unwrap()).unwrap();
    assert_eq!(receipt.state, "preserved_manual_edit");
    assert_eq!(
        receipt.old_sha256.as_deref(),
        Some(sha256_hex(OLD_SUBTITLE_BYTES).as_str())
    );
    assert!(receipt.old_mtime_ns.is_some());
}

#[tokio::test]
async fn subtitle_sync_ambiguous_alignment_holds_without_corrupting_utf16_bom_or_tags() {
    let dir = tempdir().unwrap();
    let video_path = dir.path().join("Ambiguous.2025.mkv");
    let sidecar_path = dir.path().join("Ambiguous.2025.en.srt");
    std::fs::write(&video_path, b"video-bytes-intact").unwrap();

    // BOM-marked UTF-16LE SRT with cue positioning tags and CRLF line endings.
    let raw_text = "\u{feff}11\r\n00:00:02,000 --> 00:00:04,000 X1:42\r\nFirst line\r\n\r\n12\r\n00:00:06,000 --> 00:00:08,000 X1:42\r\nSecond line\r\n\r\n13\r\n00:00:10,000 --> 00:00:12,000 X1:42\r\nThird line\r\n";
    let utf16le_bytes: Vec<u8> = raw_text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    std::fs::write(&sidecar_path, &utf16le_bytes).unwrap();

    // Sparse/insufficient reference track (1 distant cue at +15m, outside max_offset_ms / min cue evidence) must hold.
    let conflicting_ref = "\
1
00:15:00,000 --> 00:15:02,000
Unalignable distant reference cue
";

    let budget = ContainerMemoryBudget::from_cgroup_limit(None);
    let admission = SharedAdmissionController::new(&budget);
    let engine = SubtitleSyncEngine::new(
        admission,
        budget,
        &monarr_core::config::SubtitlesModuleConfig::default(),
        "ffmpeg",
    )
    .with_mode(SyncMode::RustRefOnly);

    let outcome = engine
        .sync_sidecar(&video_path, &sidecar_path, Some(conflicting_ref))
        .await;
    assert!(!outcome.synced);
    assert_eq!(outcome.sync_engine, "failed");

    // Exact UTF-16LE BOM, cue positioning tags, and CRLF line endings remain intact on disk.
    assert_eq!(std::fs::read(&sidecar_path).unwrap(), utf16le_bytes);
    assert_eq!(std::fs::read(&video_path).unwrap(), b"video-bytes-intact");
}

#[cfg(unix)]
#[tokio::test]
async fn subtitle_handler_claim_fenced_delete_track_and_paths_sync() {
    use crate::providers::{get_subtitle_track, list_subtitle_history};
    use monarr_core::config::SubtitlesModuleConfig;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("delete_and_paths.db")).unwrap();
    let now = Utc::now();

    let video_path = dir.path().join("PathsOps.2026.mkv");
    std::fs::write(&video_path, b"synthetic-video-for-delete-and-paths").unwrap();
    let tracked_srt = dir.path().join("PathsOps.2026.en.srt");
    let untracked_srt = dir.path().join("PathsOps.2026.es.srt");
    let orig_en =
        "1\n00:00:01,000 --> 00:00:03,000\nLine 1\n\n2\n00:00:05,000 --> 00:00:07,000\nLine 2\n";
    let orig_es =
        "1\n00:00:01,000 --> 00:00:03,000\nLinea 1\n\n2\n00:00:05,000 --> 00:00:07,000\nLinea 2\n";
    std::fs::write(&tracked_srt, orig_en).unwrap();
    std::fs::write(&untracked_srt, orig_es).unwrap();

    let stub = dir.path().join("stub_alass_paths.sh");
    std::fs::write(
        &stub,
        "#!/bin/sh\nout=\"$3\"\nprintf '1\\n00:00:02,500 --> 00:00:04,500\\nLinea 1\\n\\n2\\n00:00:06,500 --> 00:00:08,500\\nLinea 2\\n' > \"$out\"\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&stub).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&stub, perms).unwrap();

    let item = CatalogItem {
        id: "mov-paths-ops".into(),
        kind: MediaKind::Movie,
        title: "PathsOps".into(),
        year: Some(2026),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: dir.path().to_path_buf(),
        status: "available".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    let mut file = MediaFileEntry::discovered(
        "mov-paths-ops",
        video_path.clone(),
        &std::fs::metadata(&video_path).unwrap(),
    );
    file.id = "mf-paths-ops".into();
    db.register_discovered_media(&[item], vec![file.clone()])
        .await
        .unwrap();
    let media_sha = Database::capture_media_revision(&file)
        .await
        .unwrap()
        .sha256();

    let track_id = "mf-paths-ops:PathsOps.2026.en.srt";
    upsert_subtitle_track(
        &db,
        &SubtitleTrackRow {
            id: track_id.into(),
            media_file_id: "mf-paths-ops".into(),
            catalog_item_id: "mov-paths-ops".into(),
            path: tracked_srt.to_string_lossy().to_string(),
            language: "en".into(),
            format: "srt".into(),
            forced: false,
            hearing_impaired: false,
            provider: Some("manual_upload".into()),
            provider_sub_id: None,
            release_name: None,
            score: Some(100),
            hash_matched: false,
            synced: false,
            sync_engine: "none".into(),
            sync_offset_ms: None,
            sync_error: None,
            size_bytes: orig_en.len() as i64,
            sha256: Some(sha256_hex(orig_en.as_bytes())),
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .unwrap();
    let track = get_subtitle_track(&db, track_id).await.unwrap().unwrap();

    let budget = ContainerMemoryBudget::from_cgroup_limit(None);
    let admission = SharedAdmissionController::new(&budget);
    let sync_engine = SubtitleSyncEngine::new(
        admission.clone(),
        budget.clone(),
        &SubtitlesModuleConfig::default(),
        "ffmpeg",
    )
    .with_mode(SyncMode::AlassOnly)
    .with_bins(stub.to_string_lossy().to_string(), "ffsubsync");
    let handler = SubtitlePostProcessHandler::new(
        db.clone(),
        Vec::new(),
        sync_engine,
        admission.clone(),
        "ffmpeg",
    );
    let worker = PostProcessWorker::new(
        db.clone(),
        PostProcessWorkerConfig::default(),
        admission,
        budget,
    );
    worker.register_handler(Arc::new(handler));
    let cancel = CancellationToken::new();

    // 1. Paths sync holds on stale expected_sidecar_revision.
    let mut stale_paths_sync = EnqueuePostprocessJob::new(
        "job-paths-sync-stale",
        "subtitles",
        PostProcessJobKind::SubtitleSync,
        false,
    );
    stale_paths_sync.catalog_item_id = Some("mov-paths-ops".into());
    stale_paths_sync.media_file_id = Some("mf-paths-ops".into());
    stale_paths_sync.detail_json = json!({
        "video_path": untracked_srt.with_file_name("PathsOps.2026.mkv"),
        "sidecar_path": untracked_srt,
        "expected_media_sha256": media_sha,
        "expected_sidecar_revision": "stale-rev",
        "expected_sidecar_sha256": sha256_hex(orig_es.as_bytes()),
    });
    worker.enqueue(&stale_paths_sync).await.unwrap();
    assert!(worker.process_once(&cancel).await.unwrap());
    let done_stale_sync = get_postprocess_job(&db, "job-paths-sync-stale")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done_stale_sync.status, PostProcessJobStatus::Blocked);
    assert_eq!(std::fs::read_to_string(&untracked_srt).unwrap(), orig_es);

    // 2. Paths sync succeeds with valid revision/digest and records SubtitleHistoryRow + receipt.
    let es_rev = subtitle_file_revision(&untracked_srt).unwrap();
    let mut ok_paths_sync = EnqueuePostprocessJob::new(
        "job-paths-sync-ok",
        "subtitles",
        PostProcessJobKind::SubtitleSync,
        false,
    );
    ok_paths_sync.catalog_item_id = Some("mov-paths-ops".into());
    ok_paths_sync.media_file_id = Some("mf-paths-ops".into());
    ok_paths_sync.detail_json = json!({
        "video_path": video_path,
        "sidecar_path": untracked_srt,
        "expected_media_sha256": media_sha,
        "expected_sidecar_revision": es_rev,
        "expected_sidecar_sha256": sha256_hex(orig_es.as_bytes()),
    });
    worker.enqueue(&ok_paths_sync).await.unwrap();
    assert!(worker.process_once(&cancel).await.unwrap());
    let done_ok_sync = get_postprocess_job(&db, "job-paths-sync-ok")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done_ok_sync.status, PostProcessJobStatus::Succeeded);
    assert_eq!(done_ok_sync.result_json["synced"], true);
    assert_eq!(done_ok_sync.result_json["sync_offset_ms"], 1500);
    assert!(std::fs::read_to_string(&untracked_srt)
        .unwrap()
        .contains("00:00:02,500"));

    // 3. delete_track respects manual-lock check (explicit lock and respect_manual_lock).
    let lock_key = format!("subtitle.manual_lock.v1.{track_id}");
    db.set_kv(&lock_key, &json!({ "locked": true }))
        .await
        .unwrap();
    let mut locked_del = EnqueuePostprocessJob::new(
        "job-del-locked",
        "subtitles",
        PostProcessJobKind::SubtitleFetch,
        false,
    );
    locked_del.catalog_item_id = Some("mov-paths-ops".into());
    locked_del.media_file_id = Some("mf-paths-ops".into());
    locked_del.detail_json = json!({
        "action": "delete_track",
        "track_id": track_id,
        "expected_track_updated_at": track.updated_at.to_rfc3339(),
        "expected_track_revision": subtitle_file_revision(&tracked_srt).unwrap(),
        "expected_track_sha256": sha256_hex(orig_en.as_bytes()),
    });
    worker.enqueue(&locked_del).await.unwrap();
    assert!(worker.process_once(&cancel).await.unwrap());
    assert_eq!(
        get_postprocess_job(&db, "job-del-locked")
            .await
            .unwrap()
            .unwrap()
            .status,
        PostProcessJobStatus::Blocked
    );
    assert!(tracked_srt.exists());
    assert!(get_subtitle_track(&db, track_id).await.unwrap().is_some());

    // Remove explicit kv lock, but pass respect_manual_lock=true on a manual_upload track -> still blocked.
    db.set_kv(&lock_key, &json!({ "locked": false }))
        .await
        .unwrap();
    let mut respect_del = EnqueuePostprocessJob::new(
        "job-del-respect-manual",
        "subtitles",
        PostProcessJobKind::SubtitleFetch,
        false,
    );
    respect_del.catalog_item_id = Some("mov-paths-ops".into());
    respect_del.media_file_id = Some("mf-paths-ops".into());
    respect_del.detail_json = json!({
        "action": "delete_track",
        "track_id": track_id,
        "respect_manual_lock": true,
        "expected_track_updated_at": track.updated_at.to_rfc3339(),
    });
    worker.enqueue(&respect_del).await.unwrap();
    assert!(worker.process_once(&cancel).await.unwrap());
    assert_eq!(
        get_postprocess_job(&db, "job-del-respect-manual")
            .await
            .unwrap()
            .unwrap()
            .status,
        PostProcessJobStatus::Blocked
    );
    assert!(tracked_srt.exists());

    // 4. Unlocked delete_track with matching revision removes sidecar, deletes track, records history.
    let mut ok_del = EnqueuePostprocessJob::new(
        "job-del-ok",
        "subtitles",
        PostProcessJobKind::SubtitleFetch,
        false,
    );
    ok_del.catalog_item_id = Some("mov-paths-ops".into());
    ok_del.media_file_id = Some("mf-paths-ops".into());
    ok_del.detail_json = json!({
        "action": "delete_track",
        "track_id": track_id,
        "expected_track_path": tracked_srt,
        "expected_track_updated_at": track.updated_at.to_rfc3339(),
        "expected_track_revision": subtitle_file_revision(&tracked_srt).unwrap(),
        "expected_track_sha256": sha256_hex(orig_en.as_bytes()),
        "expected_media_sha256": media_sha,
    });
    worker.enqueue(&ok_del).await.unwrap();
    assert!(worker.process_once(&cancel).await.unwrap());
    let done_del = get_postprocess_job(&db, "job-del-ok")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done_del.status, PostProcessJobStatus::Succeeded);
    assert_eq!(done_del.result_json["deleted"], true);
    assert_eq!(done_del.result_json["file_removed"], true);
    assert!(!tracked_srt.exists());
    assert!(get_subtitle_track(&db, track_id).await.unwrap().is_none());

    let hist = list_subtitle_history(&db, Some("mov-paths-ops"), 10, 0)
        .await
        .unwrap();
    assert!(hist.iter().any(|h| h.action == "synced"));
    assert!(hist.iter().any(|h| h.action == "deleted"));
}
