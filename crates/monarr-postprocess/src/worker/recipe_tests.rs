use super::*;
use std::sync::atomic::AtomicUsize;

struct CountingSubtitleHandler {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl PostProcessJobHandler for CountingSubtitleHandler {
    fn module_id(&self) -> &'static str {
        "subtitles"
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        &["subtitle_sync", "subtitle_fetch"]
    }

    async fn execute(&self, _ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        JobOutcome::Succeeded {
            result_json: json!({
                "dispatched": true,
                "job_kind": job.job_kind,
            }),
        }
    }
}

async fn seed_registered_media(
    db: &Database,
    root: &std::path::Path,
    catalog_id: &str,
    kind: monarr_core::MediaKind,
    filename: &str,
    contents: &[u8],
) -> Result<monarr_db::MediaFileEntry> {
    let path = root.join(filename);
    std::fs::write(&path, contents)?;
    let now = Utc::now();
    let item = monarr_core::CatalogItem {
        id: catalog_id.into(),
        kind,
        title: format!("Title {catalog_id}"),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: root.to_owned(),
        status: "available".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    let file =
        monarr_db::MediaFileEntry::discovered(catalog_id, path.clone(), &std::fs::metadata(&path)?);
    db.register_discovered_media(&[item], vec![file.clone()])
        .await?;
    Ok(file)
}

fn new_worker(db: &Database, calls: Arc<AtomicUsize>) -> PostProcessWorker {
    let worker = PostProcessWorker::new(
        db.clone(),
        PostProcessWorkerConfig::default(),
        SharedAdmissionController::detect(),
        ContainerMemoryBudget::from_cgroup_limit(None),
    );
    worker.register_handler(Arc::new(CountingSubtitleHandler { calls }));
    worker
}

fn standard_branched_recipe(kind: &str, min_bytes: u64, max_bytes: u64) -> Value {
    json!({
        "version": 1,
        "steps": [
            { "id": "min", "op": "min_bytes", "bytes": min_bytes, "after": [] },
            { "id": "max", "op": "max_bytes", "bytes": max_bytes, "after": [] },
            { "id": "kind", "op": "media_kind", "kind": kind, "after": ["min"] },
            { "id": "run", "op": "dispatch", "after": ["max", "kind"] }
        ]
    })
}

fn step_outcomes(job: &PostProcessJobRecord) -> Vec<(String, String)> {
    job.detail_json["_recipe_state"]["steps"]
        .as_array()
        .expect("_recipe_state.steps must be an array")
        .iter()
        .map(|s| {
            (
                s["id"].as_str().unwrap_or_default().to_string(),
                s["outcome"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

#[tokio::test]
async fn recipe_branched_success_runs_once_and_persists_across_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("recipe_success.db");
    let db = Database::open(&db_path)?;
    let file = seed_registered_media(
        &db,
        dir.path(),
        "tv-show-1",
        monarr_core::MediaKind::Tv,
        "episode.mkv",
        &[b'x'; 256],
    )
    .await?;

    let calls = Arc::new(AtomicUsize::new(0));
    let worker = new_worker(&db, Arc::clone(&calls));

    let mut spec = EnqueuePostprocessJob::new(
        "job-recipe-ok",
        "subtitles",
        PostProcessJobKind::SubtitleSync,
        false,
    );
    spec.catalog_item_id = Some("tv-show-1".into());
    spec.media_file_id = Some(file.id.clone());
    spec.detail_json = json!({
        "recipe": standard_branched_recipe("tv", 10, 5000)
    });
    worker.enqueue(&spec).await?;

    let cancel = CancellationToken::new();
    assert!(worker.process_once(&cancel).await?);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let job = get_postprocess_job(&db, "job-recipe-ok")
        .await?
        .expect("recipe job exists");
    assert_eq!(job.status, PostProcessJobStatus::Succeeded);

    let state = &job.detail_json["_recipe_state"];
    assert_eq!(state["version"], json!(1));
    let sha = state["source_sha256"]
        .as_str()
        .expect("source_sha256 present");
    assert_eq!(sha.len(), 64);
    assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()));
    let file_id = file.id.clone();
    let expected_sha256: String = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT lower(hex(sha256)) FROM media_file_revisions WHERE media_file_id = ?1",
                params![file_id],
                |row| row.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
    assert_eq!(expected_sha256.len(), 64);
    assert_eq!(sha, expected_sha256);
    assert_eq!(
        step_outcomes(&job),
        vec![
            ("min".into(), "passed".into()),
            ("max".into(), "passed".into()),
            ("kind".into(), "passed".into()),
            ("run".into(), "claimed".into()),
        ]
    );

    // Reopen DB from disk and verify durable state + force_requeue protection.
    drop(worker);
    drop(db);
    let reopened = Database::open(&db_path)?;
    let persisted = get_postprocess_job(&reopened, "job-recipe-ok")
        .await?
        .expect("persisted recipe job exists after reopen");
    assert_eq!(persisted.status, PostProcessJobStatus::Succeeded);
    assert_eq!(persisted.detail_json["_recipe_state"], *state);

    let mut requeue = spec.clone();
    requeue.force_requeue = true;
    let _ = enqueue_or_requeue_postprocess_job(&reopened, &requeue).await;
    let worker2 = new_worker(&reopened, Arc::clone(&calls));
    let _ = worker2.process_once(&cancel).await?;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    Ok(())
}

#[tokio::test]
async fn recipe_min_bytes_failure_runs_independent_max_skips_dependents_and_inhibits_dispatch(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("recipe_min_fail.db"))?;
    let file = seed_registered_media(
        &db,
        dir.path(),
        "tv-show-small",
        monarr_core::MediaKind::Tv,
        "small.mkv",
        b"tiny",
    )
    .await?;

    let calls = Arc::new(AtomicUsize::new(0));
    let worker = new_worker(&db, Arc::clone(&calls));

    let mut spec = EnqueuePostprocessJob::new(
        "job-recipe-min-fail",
        "subtitles",
        PostProcessJobKind::SubtitleSync,
        false,
    );
    spec.catalog_item_id = Some("tv-show-small".into());
    spec.media_file_id = Some(file.id);
    spec.detail_json = json!({
        "recipe": standard_branched_recipe("tv", 100, 5000)
    });
    worker.enqueue(&spec).await?;

    assert!(worker.process_once(&CancellationToken::new()).await?);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let job = get_postprocess_job(&db, "job-recipe-min-fail")
        .await?
        .expect("recipe job exists");
    assert!(
        matches!(
            job.status,
            PostProcessJobStatus::Blocked | PostProcessJobStatus::DeadLetter
        ),
        "unexpected terminal status {:?}",
        job.status
    );
    assert_eq!(
        step_outcomes(&job),
        vec![
            ("min".into(), "failed".into()),
            ("max".into(), "passed".into()),
            ("kind".into(), "skipped".into()),
            ("run".into(), "skipped".into()),
        ]
    );

    Ok(())
}

#[tokio::test]
async fn recipe_media_kind_failure_skips_dispatch_while_independent_checks_pass() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("recipe_kind_fail.db"))?;
    let file = seed_registered_media(
        &db,
        dir.path(),
        "movie-1",
        monarr_core::MediaKind::Movie,
        "movie.mkv",
        &[b'm'; 256],
    )
    .await?;

    let calls = Arc::new(AtomicUsize::new(0));
    let worker = new_worker(&db, Arc::clone(&calls));

    let mut spec = EnqueuePostprocessJob::new(
        "job-recipe-kind-fail",
        "subtitles",
        PostProcessJobKind::SubtitleFetch,
        false,
    );
    spec.catalog_item_id = Some("movie-1".into());
    spec.media_file_id = Some(file.id);
    spec.detail_json = json!({
        "recipe": standard_branched_recipe("tv", 10, 5000)
    });
    worker.enqueue(&spec).await?;

    assert!(worker.process_once(&CancellationToken::new()).await?);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let job = get_postprocess_job(&db, "job-recipe-kind-fail")
        .await?
        .expect("recipe job exists");
    assert!(
        matches!(
            job.status,
            PostProcessJobStatus::Blocked | PostProcessJobStatus::DeadLetter
        ),
        "unexpected terminal status {:?}",
        job.status
    );
    assert_eq!(
        step_outcomes(&job),
        vec![
            ("min".into(), "passed".into()),
            ("max".into(), "passed".into()),
            ("kind".into(), "failed".into()),
            ("run".into(), "skipped".into()),
        ]
    );

    Ok(())
}

#[tokio::test]
async fn recipe_claimed_interrupted_replay_and_force_requeue_never_redispatch() -> Result<()> {
    struct InterruptibleSyncHandler {
        calls: Arc<AtomicUsize>,
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl PostProcessJobHandler for InterruptibleSyncHandler {
        fn module_id(&self) -> &'static str {
            "subtitles"
        }

        fn job_kinds(&self) -> &'static [&'static str] {
            &["subtitle_sync"]
        }

        async fn execute(&self, _ctx: &JobContext, _job: &PostProcessJobRecord) -> JobOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            self.release.notified().await;
            JobOutcome::Succeeded {
                result_json: json!({ "dispatched": true }),
            }
        }
    }

    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("recipe_claimed_replay.db");
    let db = Database::open(&db_path)?;
    let file = seed_registered_media(
        &db,
        dir.path(),
        "tv-claimed",
        monarr_core::MediaKind::Tv,
        "claimed.mkv",
        &[b'c'; 256],
    )
    .await?;

    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let worker = PostProcessWorker::new(
        db.clone(),
        PostProcessWorkerConfig::default(),
        SharedAdmissionController::detect(),
        ContainerMemoryBudget::from_cgroup_limit(None),
    );
    worker.register_handler(Arc::new(InterruptibleSyncHandler {
        calls: Arc::clone(&calls),
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    }));

    let mut spec = EnqueuePostprocessJob::new(
        "job-recipe-claimed",
        "subtitles",
        PostProcessJobKind::SubtitleSync,
        false,
    );
    spec.catalog_item_id = Some("tv-claimed".into());
    spec.media_file_id = Some(file.id.clone());
    spec.detail_json = json!({
        "recipe": standard_branched_recipe("tv", 10, 5000)
    });
    worker.enqueue(&spec).await?;

    let cancel = CancellationToken::new();
    let run_handle = {
        let w = worker.clone();
        let c = cancel.clone();
        tokio::spawn(async move { w.process_once(&c).await })
    };
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("handler should start after claim");

    // Simulate crash/lease expiry while handler is in flight, before completion is persisted.
    let mid_flight = get_postprocess_job(&db, "job-recipe-claimed")
        .await?
        .expect("in-flight job exists");
    assert_eq!(
        step_outcomes(&mid_flight),
        vec![
            ("min".into(), "passed".into()),
            ("max".into(), "passed".into()),
            ("kind".into(), "passed".into()),
            ("run".into(), "claimed".into()),
        ]
    );

    let past = fmt_utc(Utc::now() - ChronoDuration::minutes(5));
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE postprocess_jobs SET lease_expires_at = ?1 WHERE id = 'job-recipe-claimed'",
            params![past],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await?;

    // Release old handler task; its stale completion must be fenced.
    release.notify_one();
    let _ = run_handle.await.expect("process_once joins")?;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Reopen DB on a new boot, recover stale leases, and attempt replay + force_requeue.
    drop(worker);
    drop(db);
    let reopened = Database::open(&db_path)?;
    let _ = recover_stale_postprocess_leases(
        &reopened,
        "boot-restarted",
        Utc::now() + ChronoDuration::minutes(5),
        true,
    )
    .await?;

    let worker2 = new_worker(&reopened, Arc::clone(&calls));
    let _ = worker2.process_once(&CancellationToken::new()).await?;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let mut force_spec = spec.clone();
    force_spec.force_requeue = true;
    let _ = enqueue_or_requeue_postprocess_job(&reopened, &force_spec).await;
    let _ = worker2.process_once(&CancellationToken::new()).await?;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let final_job = get_postprocess_job(&reopened, "job-recipe-claimed")
        .await?
        .expect("job still exists");
    let final_outcomes = step_outcomes(&final_job);
    assert_eq!(
        final_outcomes
            .last()
            .map(|(id, out)| (id.as_str(), out.as_str())),
        Some(("run", "claimed"))
    );

    Ok(())
}

#[tokio::test]
async fn recipe_rejects_invalid_specs_and_reserved_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("recipe_invalid.db"))?;
    let file = seed_registered_media(
        &db,
        dir.path(),
        "tv-valid",
        monarr_core::MediaKind::Tv,
        "valid.mkv",
        &[b'v'; 64],
    )
    .await?;

    let make_spec = |detail: Value| {
        let mut s = EnqueuePostprocessJob::new(
            "job-recipe-invalid",
            "subtitles",
            PostProcessJobKind::SubtitleSync,
            false,
        );
        s.catalog_item_id = Some("tv-valid".into());
        s.media_file_id = Some(file.id.clone());
        s.detail_json = detail;
        s
    };

    // Reserved _recipe_state on incoming specification must be rejected.
    let err = enqueue_or_requeue_postprocess_job(
        &db,
        &make_spec(json!({
            "recipe": standard_branched_recipe("tv", 10, 5000),
            "_recipe_state": { "version": 1, "source_sha256": "abc", "steps": [] }
        })),
    )
    .await
    .unwrap_err();
    assert!(!err.to_string().is_empty());

    // Missing catalog_item_id or media_file_id must be rejected.
    let mut missing_parent = make_spec(json!({
        "recipe": standard_branched_recipe("tv", 10, 5000)
    }));
    missing_parent.catalog_item_id = None;
    assert!(enqueue_or_requeue_postprocess_job(&db, &missing_parent)
        .await
        .is_err());

    let mut missing_file = make_spec(json!({
        "recipe": standard_branched_recipe("tv", 10, 5000)
    }));
    missing_file.media_file_id = None;
    assert!(enqueue_or_requeue_postprocess_job(&db, &missing_file)
        .await
        .is_err());

    // Out-of-scope module_id or job_kind must be rejected.
    let mut wrong_kind = make_spec(json!({
        "recipe": standard_branched_recipe("tv", 10, 5000)
    }));
    wrong_kind.job_kind = PostProcessJobKind::IntegrityCheck;
    assert!(enqueue_or_requeue_postprocess_job(&db, &wrong_kind)
        .await
        .is_err());

    let mut wrong_module = make_spec(json!({
        "recipe": standard_branched_recipe("tv", 10, 5000)
    }));
    wrong_module.module_id = "transcode".into();
    assert!(enqueue_or_requeue_postprocess_job(&db, &wrong_module)
        .await
        .is_err());

    // Invalid DAGs / ops / ids must be rejected.
    let invalid_recipes = [
        // Only 1 step (must be 2..=16)
        json!({ "version": 1, "steps": [{ "id": "run", "op": "dispatch", "after": [] }] }),
        // Invalid uppercase step id
        json!({
            "version": 1,
            "steps": [
                { "id": "Min", "op": "min_bytes", "bytes": 10, "after": [] },
                { "id": "run", "op": "dispatch", "after": ["Min"] }
            ]
        }),
        // Forward/unknown dependency in after
        json!({
            "version": 1,
            "steps": [
                { "id": "min", "op": "min_bytes", "bytes": 10, "after": ["max"] },
                { "id": "max", "op": "max_bytes", "bytes": 5000, "after": [] },
                { "id": "run", "op": "dispatch", "after": ["min", "max"] }
            ]
        }),
        // Orphan step not feeding dispatch
        json!({
            "version": 1,
            "steps": [
                { "id": "min", "op": "min_bytes", "bytes": 10, "after": [] },
                { "id": "orphan", "op": "max_bytes", "bytes": 5000, "after": [] },
                { "id": "run", "op": "dispatch", "after": ["min"] }
            ]
        }),
        // Untrusted/unknown op
        json!({
            "version": 1,
            "steps": [
                { "id": "cmd", "op": "shell", "cmd": "rm -rf /", "after": [] },
                { "id": "run", "op": "dispatch", "after": ["cmd"] }
            ]
        }),
        // Invalid media_kind
        json!({
            "version": 1,
            "steps": [
                { "id": "kind", "op": "media_kind", "kind": "adult", "after": [] },
                { "id": "run", "op": "dispatch", "after": ["kind"] }
            ]
        }),
    ];

    for bad in invalid_recipes {
        assert!(
            enqueue_or_requeue_postprocess_job(&db, &make_spec(json!({ "recipe": bad })))
                .await
                .is_err(),
            "expected invalid recipe to be rejected: {bad}"
        );
    }

    Ok(())
}

#[tokio::test]
async fn recipe_preserves_non_recipe_jobs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("non_recipe.db"))?;
    let calls = Arc::new(AtomicUsize::new(0));
    let worker = new_worker(&db, Arc::clone(&calls));

    let spec = EnqueuePostprocessJob::new(
        "job-plain-subtitles",
        "subtitles",
        PostProcessJobKind::SubtitleFetch,
        false,
    );
    worker.enqueue(&spec).await?;

    assert!(worker.process_once(&CancellationToken::new()).await?);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let job = get_postprocess_job(&db, "job-plain-subtitles")
        .await?
        .expect("plain job exists");
    assert_eq!(job.status, PostProcessJobStatus::Succeeded);
    assert!(job.detail_json.get("_recipe_state").is_none());

    Ok(())
}

#[tokio::test]
async fn recipe_superseded_media_revision_blocks_before_dispatch() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("recipe_superseded.db"))?;
    let file = seed_registered_media(
        &db,
        dir.path(),
        "tv-superseded",
        monarr_core::MediaKind::Tv,
        "superseded.mkv",
        &[b's'; 256],
    )
    .await?;

    let file_id = file.id.clone();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE media_files SET superseded = 1 WHERE id = ?1",
            params![file_id],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await?;

    let calls = Arc::new(AtomicUsize::new(0));
    let worker = new_worker(&db, Arc::clone(&calls));

    let mut spec = EnqueuePostprocessJob::new(
        "job-recipe-superseded",
        "subtitles",
        PostProcessJobKind::SubtitleSync,
        false,
    );
    spec.catalog_item_id = Some("tv-superseded".into());
    spec.media_file_id = Some(file.id);
    spec.detail_json = json!({
        "recipe": standard_branched_recipe("tv", 10, 5000)
    });
    worker.enqueue(&spec).await?;

    assert!(worker.process_once(&CancellationToken::new()).await?);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let job = get_postprocess_job(&db, "job-recipe-superseded")
        .await?
        .expect("superseded recipe job exists");
    assert_eq!(job.status, PostProcessJobStatus::Blocked);
    assert!(job.detail_json.get("_recipe_state").is_none());

    Ok(())
}

struct GeneralizedRecipeHandler {
    module_id: &'static str,
    job_kinds: &'static [&'static str],
    capabilities: &'static [&'static str],
    enabled: Arc<std::sync::atomic::AtomicBool>,
    calls: Arc<AtomicUsize>,
    execution_log: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl PostProcessJobHandler for GeneralizedRecipeHandler {
    fn module_id(&self) -> &'static str {
        self.module_id
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        self.job_kinds
    }

    fn capabilities(&self) -> &'static [&'static str] {
        self.capabilities
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.execution_log.lock().unwrap().push(job.id.clone());

        let manifest = OutputManifest {
            version: 1,
            manifest_digest: Some(format!("out-{}", job.id)),
            outputs: vec![OutputManifestEntry {
                slot: job
                    .stage_provenance()
                    .ok()
                    .flatten()
                    .and_then(|p| p.target_slot)
                    .unwrap_or_else(|| "primary".into()),
                relative_path: format!("outputs/{}.out", job.id),
                sha256: None,
                size_bytes: Some(256),
                media_file_id: job.media_file_id.clone(),
            }],
        };

        let result_json = JobContext::attach_output_manifest(
            json!({
                "module_id": job.module_id,
                "job_kind": job.job_kind,
                "lease_revision": ctx.lease_revision(),
            }),
            &manifest,
        )
        .expect("attach output manifest");

        if let Err(e) = ctx.install_if_claimed(|| Ok(())).await {
            return JobOutcome::Blocked {
                reason: e.to_string(),
            };
        }

        JobOutcome::Succeeded { result_json }
    }
}

#[tokio::test]
async fn recipe_generalizes_to_transcode_integrity_collections_and_feeds_across_reopen(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("recipe_generalized.db");
    let db = Database::open(&db_path)?;

    let movie_file = seed_registered_media(
        &db,
        dir.path(),
        "movie-gen-1",
        monarr_core::MediaKind::Movie,
        "movie.mkv",
        &[b'm'; 512],
    )
    .await?;
    let feed_file = seed_registered_media(
        &db,
        dir.path(),
        "feed-gen-1",
        monarr_core::MediaKind::ChannelFeed,
        "episode.mp4",
        &[b'f'; 300],
    )
    .await?;

    let calls = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));

    let worker = PostProcessWorker::new(
        db.clone(),
        PostProcessWorkerConfig::default(),
        SharedAdmissionController::detect(),
        ContainerMemoryBudget::from_cgroup_limit(None),
    );
    for (module_id, kinds) in [
        ("transcode", &["transcode"][..]),
        ("integrity", &["integrity_check"][..]),
        (
            "collections",
            &["kometa_collection_sync", "kometa_overlay_render"][..],
        ),
        ("feeds", &["feed_mediainfo_probe", "feed_artwork_fetch"][..]),
    ] {
        worker.register_handler(Arc::new(GeneralizedRecipeHandler {
            module_id,
            job_kinds: kinds,
            capabilities: &[],
            enabled: Arc::clone(&enabled),
            calls: Arc::clone(&calls),
            execution_log: Arc::clone(&log),
        }));
    }

    let cases = [
        (
            "job-gen-transcode",
            "transcode",
            PostProcessJobKind::Transcode,
            "movie-gen-1",
            movie_file.id.clone(),
            "movie",
        ),
        (
            "job-gen-integrity",
            "integrity",
            PostProcessJobKind::IntegrityCheck,
            "movie-gen-1",
            movie_file.id.clone(),
            "movie",
        ),
        (
            "job-gen-collections",
            "collections",
            PostProcessJobKind::KometaOverlayRender,
            "movie-gen-1",
            movie_file.id.clone(),
            "movie",
        ),
        (
            "job-gen-feeds",
            "feeds",
            PostProcessJobKind::FeedMediainfoProbe,
            "feed-gen-1",
            feed_file.id.clone(),
            "channel_feed",
        ),
    ];

    for (id, module_id, kind, cat_id, mf_id, recipe_kind) in &cases {
        let mut spec = EnqueuePostprocessJob::new(*id, *module_id, kind.clone(), false);
        spec.catalog_item_id = Some((*cat_id).into());
        spec.media_file_id = Some(mf_id.clone());
        spec.detail_json = json!({
            "recipe": standard_branched_recipe(recipe_kind, 100, 1024)
        });
        worker.enqueue(&spec).await?;
    }

    // Cross-module mismatch must fail closed at enqueue.
    let mut bad_cross = EnqueuePostprocessJob::new(
        "job-cross-fail",
        "transcode",
        PostProcessJobKind::IntegrityCheck,
        false,
    );
    bad_cross.catalog_item_id = Some("movie-gen-1".into());
    bad_cross.media_file_id = Some(movie_file.id.clone());
    bad_cross.detail_json = json!({
        "recipe": standard_branched_recipe("movie", 100, 1024)
    });
    assert!(worker.enqueue(&bad_cross).await.is_err());

    let cancel = CancellationToken::new();
    for _ in 0..4 {
        assert!(worker.process_once(&cancel).await?);
    }
    assert!(!worker.process_once(&cancel).await?);
    assert_eq!(calls.load(Ordering::SeqCst), 4);

    drop(worker);
    drop(db);
    let reopened = Database::open(&db_path)?;
    for (id, _, _, _, _, _) in &cases {
        let row = get_postprocess_job(&reopened, id)
            .await?
            .expect("generalized recipe job exists after reopen");
        assert_eq!(row.status, PostProcessJobStatus::Succeeded, "job {id}");
        assert_eq!(
            row.detail_json["_recipe_state"]["steps"]
                .as_array()
                .and_then(|s| s.last())
                .and_then(|s| s.get("outcome"))
                .and_then(Value::as_str),
            Some("claimed")
        );
    }

    Ok(())
}

#[tokio::test]
async fn stage_provenance_round_trip_and_worker_capability_gate_across_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("stage_provenance.db");
    let db = Database::open(&db_path)?;
    let file = seed_registered_media(
        &db,
        dir.path(),
        "movie-prov-1",
        monarr_core::MediaKind::Movie,
        "prov.mkv",
        &[b'p'; 256],
    )
    .await?;
    let file_sha = Database::capture_media_revision(&file).await?.sha256();

    let calls = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));

    let worker = PostProcessWorker::new(
        db.clone(),
        PostProcessWorkerConfig::default(),
        SharedAdmissionController::detect(),
        ContainerMemoryBudget::from_cgroup_limit(None),
    );
    worker.register_handler(Arc::new(GeneralizedRecipeHandler {
        module_id: "transcode",
        job_kinds: &["transcode"],
        capabilities: &["ffmpeg_cpu"],
        enabled: Arc::clone(&enabled),
        calls: Arc::clone(&calls),
        execution_log: Arc::clone(&log),
    }));

    let expected_prov = StageProvenance::new()
        .with_effect_id("p02-eff-991")
        .with_policy_revision("pol-sha-abc")
        .with_input_manifest_digest(format!("sha256:{file_sha}"))
        .with_target_slot("video_main")
        .with_worker_capability("ffmpeg_cpu")
        .with_lease_revision(7)
        .with_stage(PostProcessStage::Transcode);

    let mut ok_spec = EnqueuePostprocessJob::new(
        "job-prov-ok",
        "transcode",
        PostProcessJobKind::Transcode,
        false,
    )
    .with_stage_provenance(&expected_prov)?;
    ok_spec.catalog_item_id = Some("movie-prov-1".into());
    ok_spec.media_file_id = Some(file.id.clone());
    worker.enqueue(&ok_spec).await?;

    // Missing capability must block with 0 handler invocations.
    let bad_cap_prov = expected_prov
        .clone()
        .with_worker_capability("ffmpeg_nvenc_unavailable");
    let mut bad_cap_spec = EnqueuePostprocessJob::new(
        "job-prov-bad-cap",
        "transcode",
        PostProcessJobKind::Transcode,
        false,
    )
    .with_stage_provenance(&bad_cap_prov)?;
    bad_cap_spec.catalog_item_id = Some("movie-prov-1".into());
    bad_cap_spec.media_file_id = Some(file.id.clone());
    worker.enqueue(&bad_cap_spec).await?;

    let cancel = CancellationToken::new();
    assert!(worker.process_once(&cancel).await?);
    assert!(worker.process_once(&cancel).await?);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(log.lock().unwrap().as_slice(), &["job-prov-ok".to_string()]);

    drop(worker);
    drop(db);
    let reopened = Database::open(&db_path)?;

    let ok_row = get_postprocess_job(&reopened, "job-prov-ok")
        .await?
        .expect("ok job exists");
    assert_eq!(ok_row.status, PostProcessJobStatus::Succeeded);
    assert_eq!(ok_row.stage_provenance()?, Some(expected_prov));
    let out_manifest = ok_row.output_manifest().expect("output_manifest persisted");
    assert_eq!(out_manifest.outputs.len(), 1);
    assert_eq!(out_manifest.outputs[0].slot, "video_main");
    assert_eq!(
        out_manifest.outputs[0].media_file_id.as_deref(),
        Some(file.id.as_str())
    );

    let bad_cap_row = get_postprocess_job(&reopened, "job-prov-bad-cap")
        .await?
        .expect("blocked capability job exists");
    assert_eq!(bad_cap_row.status, PostProcessJobStatus::Blocked);
    assert!(bad_cap_row
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("ffmpeg_nvenc_unavailable")));

    Ok(())
}

#[tokio::test]
async fn stage_dependency_gating_enforces_ordering_waits_for_prereqs_and_blocks_failures(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::open(&dir.path().join("stage_deps.db"))?;
    let file = seed_registered_media(
        &db,
        dir.path(),
        "tv-dep-1",
        monarr_core::MediaKind::Tv,
        "episode.mkv",
        &[b'd'; 256],
    )
    .await?;

    let calls = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));

    let worker = PostProcessWorker::new(
        db.clone(),
        PostProcessWorkerConfig::default(),
        SharedAdmissionController::detect(),
        ContainerMemoryBudget::from_cgroup_limit(None),
    );
    for (module_id, kinds) in [
        ("archive_extract", &["extract"][..]),
        ("media_import", &["import"][..]),
        ("feeds", &["feed_mediainfo_probe"][..]),
        ("transcode", &["transcode"][..]),
        ("subtitles", &["subtitle_sync"][..]),
    ] {
        worker.register_handler(Arc::new(GeneralizedRecipeHandler {
            module_id,
            job_kinds: kinds,
            capabilities: &[],
            enabled: Arc::clone(&enabled),
            calls: Arc::clone(&calls),
            execution_log: Arc::clone(&log),
        }));
    }

    // Enqueue in reverse priority order: subtitle (highest priority) -> transcode -> probe -> import -> extract (lowest).
    let mut extract = EnqueuePostprocessJob::new(
        "stage-1-extract",
        "archive_extract",
        PostProcessJobKind::Custom("extract".into()),
        false,
    )
    .with_stage_provenance(&StageProvenance::new().with_stage(PostProcessStage::Extract))?;
    extract.priority = 10;
    worker.enqueue(&extract).await?;

    let mut import = EnqueuePostprocessJob::new(
        "stage-2-import",
        "media_import",
        PostProcessJobKind::Custom("import".into()),
        false,
    )
    .with_stage_provenance(
        &StageProvenance::new()
            .with_stage(PostProcessStage::Import)
            .with_depends_on(["stage-1-extract"]),
    )?;
    import.priority = 20;
    worker.enqueue(&import).await?;

    let mut probe = EnqueuePostprocessJob::new(
        "stage-3-probe",
        "feeds",
        PostProcessJobKind::FeedMediainfoProbe,
        false,
    )
    .with_stage_provenance(
        &StageProvenance::new()
            .with_stage(PostProcessStage::Probe)
            .with_depends_on(["stage-2-import"]),
    )?;
    probe.priority = 30;
    probe.catalog_item_id = Some("tv-dep-1".into());
    probe.media_file_id = Some(file.id.clone());
    worker.enqueue(&probe).await?;

    let mut transcode = EnqueuePostprocessJob::new(
        "stage-4-transcode",
        "transcode",
        PostProcessJobKind::Transcode,
        false,
    )
    .with_stage_provenance(
        &StageProvenance::new()
            .with_stage(PostProcessStage::Transcode)
            .with_depends_on(["stage-3-probe"]),
    )?;
    transcode.priority = 40;
    transcode.catalog_item_id = Some("tv-dep-1".into());
    transcode.media_file_id = Some(file.id.clone());
    worker.enqueue(&transcode).await?;

    let mut subtitle = EnqueuePostprocessJob::new(
        "stage-5-subtitle",
        "subtitles",
        PostProcessJobKind::SubtitleSync,
        false,
    )
    .with_stage_provenance(
        &StageProvenance::new()
            .with_stage(PostProcessStage::Subtitle)
            .with_depends_on(["stage-4-transcode"]),
    )?;
    subtitle.priority = 100;
    subtitle.catalog_item_id = Some("tv-dep-1".into());
    subtitle.media_file_id = Some(file.id.clone());
    worker.enqueue(&subtitle).await?;

    // Invalid stage inversion (Extract depending on Import) must fail closed at enqueue.
    let bad_order = EnqueuePostprocessJob::new(
        "stage-bad-order",
        "archive_extract",
        PostProcessJobKind::Custom("extract".into()),
        false,
    )
    .with_stage_provenance(
        &StageProvenance::new()
            .with_stage(PostProcessStage::Extract)
            .with_depends_on(["stage-2-import"]),
    )?;
    assert!(worker.enqueue(&bad_order).await.is_err());

    let cancel = CancellationToken::new();
    for _ in 0..5 {
        assert!(worker.process_once(&cancel).await?);
    }
    assert!(!worker.process_once(&cancel).await?);

    assert_eq!(
        log.lock().unwrap().as_slice(),
        &[
            "stage-1-extract".to_string(),
            "stage-2-import".to_string(),
            "stage-3-probe".to_string(),
            "stage-4-transcode".to_string(),
            "stage-5-subtitle".to_string(),
        ]
    );

    // Missing prerequisite blocks dependent job without launching handler.
    let missing_dep = EnqueuePostprocessJob::new(
        "stage-missing-dep",
        "transcode",
        PostProcessJobKind::Transcode,
        false,
    )
    .with_stage_provenance(
        &StageProvenance::new()
            .with_stage(PostProcessStage::Transcode)
            .with_depends_on(["non-existent-prereq"]),
    )?;
    worker.enqueue(&missing_dep).await?;
    assert!(worker.process_once(&cancel).await?);
    assert_eq!(calls.load(Ordering::SeqCst), 5);

    let blocked = get_postprocess_job(&db, "stage-missing-dep")
        .await?
        .expect("missing dep job exists");
    assert_eq!(blocked.status, PostProcessJobStatus::Blocked);

    Ok(())
}

#[tokio::test]
async fn competing_claim_input_replacement_and_disabled_handler_fence_install_across_reopen(
) -> Result<()> {
    struct RacingInputHandler {
        calls: Arc<AtomicUsize>,
        started: Arc<Notify>,
        release: Arc<Notify>,
        install_results: Arc<std::sync::Mutex<Vec<std::result::Result<(), String>>>>,
    }

    #[async_trait]
    impl PostProcessJobHandler for RacingInputHandler {
        fn module_id(&self) -> &'static str {
            "transcode"
        }

        fn job_kinds(&self) -> &'static [&'static str] {
            &["transcode"]
        }

        async fn execute(&self, ctx: &JobContext, job: &PostProcessJobRecord) -> JobOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            self.release.notified().await;

            let job_id = job.id.clone();
            let res = ctx
                .install_in_claim(move |tx| {
                    tx.execute(
                        "UPDATE postprocess_jobs SET result_json = '{\"installed_by\":\"stale_or_live\"}' WHERE id = ?1",
                        params![job_id],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                })
                .await;
            self.install_results
                .lock()
                .unwrap()
                .push(res.as_ref().map(|()| ()).map_err(|e| e.to_string()));
            match res {
                Ok(()) => JobOutcome::Succeeded {
                    result_json: json!({ "installed": true }),
                },
                Err(e) => JobOutcome::Blocked {
                    reason: e.to_string(),
                },
            }
        }
    }

    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("race_input_replace.db");
    let db = Database::open(&db_path)?;

    let file = seed_registered_media(
        &db,
        dir.path(),
        "movie-race-1",
        monarr_core::MediaKind::Movie,
        "race.mkv",
        &[b'r'; 256],
    )
    .await?;
    let initial_sha = Database::capture_media_revision(&file).await?.sha256();

    // 1. Disabled handler launches zero children.
    struct DisabledTranscodeHandler(Arc<AtomicUsize>);
    #[async_trait]
    impl PostProcessJobHandler for DisabledTranscodeHandler {
        fn module_id(&self) -> &'static str {
            "transcode"
        }
        fn job_kinds(&self) -> &'static [&'static str] {
            &["transcode"]
        }
        fn is_enabled(&self) -> bool {
            false
        }
        async fn execute(&self, _ctx: &JobContext, _job: &PostProcessJobRecord) -> JobOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            JobOutcome::Succeeded {
                result_json: json!({}),
            }
        }
    }

    let disabled_calls = Arc::new(AtomicUsize::new(0));
    let disabled_worker = PostProcessWorker::new(
        db.clone(),
        PostProcessWorkerConfig::default(),
        SharedAdmissionController::detect(),
        ContainerMemoryBudget::from_cgroup_limit(None),
    );
    disabled_worker.register_handler(Arc::new(DisabledTranscodeHandler(Arc::clone(
        &disabled_calls,
    ))));

    let mut spec = EnqueuePostprocessJob::new(
        "job-race-input",
        "transcode",
        PostProcessJobKind::Transcode,
        false,
    )
    .with_stage_provenance(
        &StageProvenance::new()
            .with_effect_id("eff-race-1")
            .with_input_manifest_digest(initial_sha.clone())
            .with_stage(PostProcessStage::Transcode),
    )?;
    spec.catalog_item_id = Some("movie-race-1".into());
    spec.media_file_id = Some(file.id.clone());
    disabled_worker.enqueue(&spec).await?;
    assert!(
        !disabled_worker
            .process_once(&CancellationToken::new())
            .await?
    );
    assert_eq!(disabled_calls.load(Ordering::SeqCst), 0);

    // 2. Worker A claims job and pauses before install_in_claim; input file is replaced on disk + DB!
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let install_results = Arc::new(std::sync::Mutex::new(Vec::new()));

    let worker_a = PostProcessWorker::new(
        db.clone(),
        PostProcessWorkerConfig::default(),
        SharedAdmissionController::detect(),
        ContainerMemoryBudget::from_cgroup_limit(None),
    )
    .with_boot_id("boot-a");
    worker_a.register_handler(Arc::new(RacingInputHandler {
        calls: Arc::clone(&calls),
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        install_results: Arc::clone(&install_results),
    }));

    let run_a = {
        let w = worker_a.clone();
        tokio::spawn(async move { w.process_once(&CancellationToken::new()).await })
    };
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("worker A started");

    // Replace input file bytes on disk AND update media_file_revisions to new digest.
    std::fs::write(&file.path, &[b'X'; 256])?;
    let replacement_sha = Database::capture_media_revision(&file).await?.sha256();
    assert_ne!(initial_sha, replacement_sha);
    let mf_id_u = file.id.clone();
    let replacement_bytes: Vec<u8> = (0..replacement_sha.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&replacement_sha[i..i + 2], 16).expect("valid hex byte"))
        .collect();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE media_file_revisions SET sha256 = ?1 WHERE media_file_id = ?2",
            params![replacement_bytes, mf_id_u],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await?;

    // Release worker A: install_in_claim must reject because input_manifest_digest no longer matches!
    release.notify_one();
    assert!(run_a.await.expect("worker A joins")?);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let err_a = install_results
        .lock()
        .unwrap()
        .pop()
        .expect("install result recorded")
        .unwrap_err();
    assert!(
        err_a.contains("input_manifest_digest") || err_a.contains("unavailable"),
        "unexpected install error: {err_a}"
    );

    drop(disabled_worker);
    drop(worker_a);
    drop(db);
    let reopened = Database::open(&db_path)?;
    let stale_row = get_postprocess_job(&reopened, "job-race-input")
        .await?
        .expect("job exists after reopen");
    assert_eq!(stale_row.status, PostProcessJobStatus::Blocked);
    assert_eq!(stale_row.result_json, json!({}));

    // 3. Re-enqueueing a new job for the current replacement digest succeeds, while a competing claim B
    //    wins after lease expiry and fences stale claim A.
    let mut fresh_spec = EnqueuePostprocessJob::new(
        "job-race-fresh",
        "transcode",
        PostProcessJobKind::Transcode,
        false,
    )
    .with_stage_provenance(
        &StageProvenance::new()
            .with_effect_id("eff-race-2")
            .with_input_manifest_digest(replacement_sha)
            .with_stage(PostProcessStage::Transcode),
    )?;
    fresh_spec.catalog_item_id = Some("movie-race-1".into());
    fresh_spec.media_file_id = Some(file.id);
    enqueue_or_requeue_postprocess_job(&reopened, &fresh_spec).await?;

    let started2 = Arc::new(Notify::new());
    let release2 = Arc::new(Notify::new());
    let worker_b = PostProcessWorker::new(
        reopened.clone(),
        PostProcessWorkerConfig::default(),
        SharedAdmissionController::detect(),
        ContainerMemoryBudget::from_cgroup_limit(None),
    )
    .with_boot_id("boot-b");
    worker_b.register_handler(Arc::new(RacingInputHandler {
        calls: Arc::clone(&calls),
        started: Arc::clone(&started2),
        release: Arc::clone(&release2),
        install_results: Arc::clone(&install_results),
    }));

    let run_b1 = {
        let w = worker_b.clone();
        tokio::spawn(async move { w.process_once(&CancellationToken::new()).await })
    };
    tokio::time::timeout(Duration::from_secs(2), started2.notified())
        .await
        .expect("claim 1 started");

    // Expire claim 1 lease, recover stale lease at (now - 2m) so retry_wait backoff is already due, and let claim 2 win.
    let past = fmt_utc(Utc::now() - ChronoDuration::minutes(5));
    reopened
        .with_conn(move |conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET lease_expires_at = ?1 WHERE id = 'job-race-fresh'",
                params![past],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;
    assert_eq!(
        recover_stale_postprocess_leases(
            &reopened,
            "boot-c",
            Utc::now() - ChronoDuration::minutes(2),
            true,
        )
        .await?,
        1
    );

    let worker_c = PostProcessWorker::new(
        reopened.clone(),
        PostProcessWorkerConfig::default(),
        SharedAdmissionController::detect(),
        ContainerMemoryBudget::from_cgroup_limit(None),
    )
    .with_boot_id("boot-c");
    let started3 = Arc::new(Notify::new());
    let release3 = Arc::new(Notify::new());
    release3.notify_one();
    worker_c.register_handler(Arc::new(RacingInputHandler {
        calls: Arc::clone(&calls),
        started: Arc::clone(&started3),
        release: Arc::clone(&release3),
        install_results: Arc::clone(&install_results),
    }));
    assert!(worker_c.process_once(&CancellationToken::new()).await?);

    // Release stale claim 1; it must be fenced and fail install_in_claim.
    release2.notify_one();
    assert!(run_b1.await.expect("claim 1 joins")?);

    let results_snapshot = install_results.lock().unwrap().clone();
    assert_eq!(results_snapshot.len(), 2);
    assert!(results_snapshot[0].is_ok(), "{results_snapshot:?}");
    let stale_err = results_snapshot[1]
        .as_ref()
        .expect_err("stale claim must be fenced");
    assert!(stale_err.contains("lost its claim"), "{stale_err}");

    drop(worker_b);
    drop(worker_c);
    drop(reopened);
    let reopened2 = Database::open(&db_path)?;
    let final_row = get_postprocess_job(&reopened2, "job-race-fresh")
        .await?
        .expect("fresh job exists after second reopen");
    assert_eq!(final_row.status, PostProcessJobStatus::Succeeded);
    assert_eq!(final_row.result_json, json!({ "installed": true }));

    Ok(())
}
