use super::*;
use chrono::TimeDelta;

#[tokio::test]
async fn scheduler_defaults_and_invalid_limits_fail_closed() {
    let cfg: UsenetConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(
        (
            cfg.speed_limit_bytes_per_second,
            cfg.pause_until,
            cfg.min_free_space_bytes,
            cfg.propagation_delay_secs
        ),
        (None, None, None, 0)
    );
    for invalid in [
        UsenetConfig {
            speed_limit_bytes_per_second: Some(1),
            ..cfg.clone()
        },
        UsenetConfig {
            propagation_delay_secs: u64::MAX,
            ..cfg.clone()
        },
    ] {
        assert!(UsenetEngine::new(invalid)
            .ensure_jobs_loaded()
            .await
            .is_err());
    }
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("jobs.db")).unwrap();
    assert!(UsenetEngine::new_with_db(
        UsenetConfig {
            speed_limit_bytes_per_second: Some(0),
            ..cfg.clone()
        },
        db.clone()
    )
    .ensure_jobs_loaded()
    .await
    .is_err());
    db.set_kv("usenet.native.body_pacing.v1", &serde_json::json!("bad"))
        .await
        .unwrap();
    assert!(UsenetEngine::new_with_db(
        UsenetConfig {
            speed_limit_bytes_per_second: Some(20),
            ..cfg
        },
        db
    )
    .ensure_jobs_loaded()
    .await
    .is_err());
}

#[tokio::test]
async fn scheduler_restores_rank_and_deadline_rejects_reused_generation_and_busy_group() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("jobs.db");
    let cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![server(0, 0)],
        max_active_downloads: 1,
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
    let low = engine
        .add_transfer(single("first", false, false))
        .await
        .unwrap();
    let high = engine
        .add_transfer(single("later", false, false))
        .await
        .unwrap();
    let timed = engine
        .add_transfer(single("timed", true, false))
        .await
        .unwrap();
    let deadline = Utc::now() + TimeDelta::hours(1);
    engine
        .set_group_schedule(&timed.id, timed.added_at, i32::MAX, Some(deadline))
        .await
        .unwrap();
    engine
        .set_group_schedule(&high.id, high.added_at, 4, None)
        .await
        .unwrap();
    drop(engine);

    let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
    let schedule = engine.group_schedule(&timed.id).await.unwrap();
    assert!(schedule.editable);
    assert_eq!(
        (schedule.priority, schedule.resume_at, schedule.eligible_at),
        (i32::MAX, Some(deadline), Some(deadline))
    );
    let _blocked = engine.inner.servers[0].semaphore.acquire().await.unwrap();
    let mut workers = JoinSet::new();
    let cancel = CancellationToken::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 1);
    assert_eq!(
        engine.get_transfer(&high.id).await.unwrap().unwrap().state,
        TransferState::Downloading
    );
    assert!(engine
        .set_group_schedule(&high.id, high.added_at, -1, None)
        .await
        .is_err());
    let busy = engine.group_schedule(&high.id).await.unwrap();
    assert!(!busy.editable);
    assert_eq!(busy.priority, 4);
    assert_eq!(
        engine.get_transfer(&low.id).await.unwrap().unwrap().state,
        TransferState::Queued
    );
    engine
        .control_transfer(&timed.id, TransferAction::Remove, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    let new = engine
        .add_transfer(single("timed", true, false))
        .await
        .unwrap();
    assert_eq!(new.id, timed.id);
    assert!(engine
        .set_group_schedule(&new.id, timed.added_at, 1, None)
        .await
        .is_err());
    assert_eq!(engine.group_schedule(&new.id).await.unwrap().priority, 0);
    cancel.cancel();
    timeout(Duration::from_secs(2), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn scheduler_automatic_wake_respects_pause_propagation_and_independent_manual_hold() {
    let dir = tempdir().unwrap();
    let (port, calls, _, stop) = spawn_mock_nntp_server(article(), None).await;
    let pause_until = Utc::now() + TimeDelta::minutes(1);
    let mut cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![server(port, 0)],
        pause_until: Some(pause_until),
        propagation_delay_secs: 120,
        ..Default::default()
    };
    let path = dir.path().join("jobs.db");
    let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
    let manual = engine
        .add_transfer(single("manual", true, true))
        .await
        .unwrap();
    let fresh = engine
        .add_transfer(single("fresh", true, false))
        .await
        .unwrap();
    let xml = String::from_utf8(make_nzb("old", &[(1, 4, "id@test")]))
        .unwrap()
        .replace("<file ", r#"<file date="100" "#);
    let old = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            xml.into_bytes(),
        )))
        .await
        .unwrap();
    assert_eq!(
        engine.group_schedule(&old.id).await.unwrap().eligible_at,
        Some(pause_until)
    );
    assert_eq!(
        engine.group_schedule(&fresh.id).await.unwrap().eligible_at,
        Some(fresh.added_at + TimeDelta::seconds(120))
    );
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert!(workers.is_empty());
    drop(engine);

    cfg.pause_until = None;
    let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
    engine.ensure_jobs_loaded().await.unwrap();
    let deadline = Utc::now() + TimeDelta::milliseconds(250);
    for job in [&manual, &old] {
        engine
            .set_group_schedule(&job.id, job.added_at, i32::MAX, Some(deadline))
            .await
            .unwrap();
    }
    let runner = engine.clone();
    let token = cancel.clone();
    let module = tokio::spawn(async move { runner.run(token).await });
    let done = wait_for_state(&engine, &old.id, TransferState::Completed).await;
    assert!(done.completed_at.unwrap() >= deadline);
    assert!(!engine.group_schedule(&old.id).await.unwrap().editable);
    assert!(engine.group_schedule(&manual.id).await.unwrap().editable);
    assert_eq!(
        engine
            .get_transfer(&manual.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TransferState::Paused
    );
    assert_eq!(
        engine.get_transfer(&fresh.id).await.unwrap().unwrap().state,
        TransferState::Queued
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(engine
        .set_group_schedule(&old.id, old.added_at, 1, None)
        .await
        .is_err());
    cancel.cancel();
    timeout(Duration::from_secs(2), module)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    stop.cancel();
}

#[tokio::test]
async fn scheduler_global_pacing_cancels_waiters_and_carries_debt_across_restart() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("pace.db");
    let (a, ca, _, stop_a) = spawn_mock_nntp_server(article(), None).await;
    let (b, cb, _, stop_b) = spawn_mock_nntp_server(article(), None).await;
    let cfg = UsenetConfig {
        servers: vec![server(a, 0), server(b, 0)],
        speed_limit_bytes_per_second: Some(1),
        daily_quota_bytes: Some(MAX_BODY_WIRE_BYTES * 2),
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
    assert!(engine.status().await.bandwidth_limit);
    let cancel = CancellationToken::new();
    let mut tasks = JoinSet::new();
    for pool in &engine.inner.servers {
        let pool = Arc::clone(pool);
        let token = cancel.clone();
        tasks.spawn(async move { pool.fetch_body_with_cancel("id@test", &token).await });
    }
    assert!(timeout(Duration::from_secs(2), tasks.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap()
        .is_some());
    assert!(timeout(Duration::from_millis(30), tasks.join_next())
        .await
        .is_err());
    cancel.cancel();
    assert!(timeout(Duration::from_secs(2), tasks.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap()
        .is_none());
    let charged = engine.status().await.daily_quota.unwrap().charged_bytes;
    assert_eq!(charged, article()["id@test"].len() as u64 + 3);
    drop(engine);
    let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
    engine.ensure_jobs_loaded().await.unwrap();
    let cancel = CancellationToken::new();
    assert!(timeout(
        Duration::from_millis(40),
        engine.inner.servers[0].fetch_body_with_cancel("id@test", &cancel)
    )
    .await
    .is_err());
    assert_eq!(ca.load(Ordering::SeqCst) + cb.load(Ordering::SeqCst), 1);
    assert_eq!(
        engine.status().await.daily_quota.unwrap().charged_bytes,
        charged
    );
    stop_a.cancel();
    stop_b.cancel();
}

#[cfg(unix)]
#[tokio::test]
async fn scheduler_low_space_priority_and_missing_scratch_hold_then_resume_without_refetch() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("space.db");
    let (port, calls, _, stop) = spawn_mock_nntp_server(article(), None).await;
    let mut cfg = UsenetConfig {
        servers: vec![server(port, 0)],
        download_dir: dir.path().join("raw"),
        min_free_space_bytes: Some(u64::MAX),
        ..Default::default()
    };
    let scratch = dir.path().join("scratch");
    cfg.processing.enabled = true;
    cfg.processing.max_output_bytes = 4096;
    cfg.processing.worker_dir = Some(scratch.clone());
    let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
    let job = engine
        .add_transfer(single("first", true, false))
        .await
        .unwrap();
    engine
        .set_group_schedule(&job.id, job.added_at, i32::MAX, None)
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    std::fs::create_dir(&scratch).unwrap();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert!(workers.is_empty());
    assert!(engine.group_schedule(&job.id).await.unwrap().space_blocked);
    drop(engine);
    std::fs::remove_dir(&scratch).unwrap();
    cfg.min_free_space_bytes = Some(0);
    let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
    engine.ensure_jobs_loaded().await.unwrap();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert!(workers.is_empty());
    assert!(engine.group_schedule(&job.id).await.unwrap().space_blocked);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    std::fs::create_dir(&scratch).unwrap();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    timeout(Duration::from_secs(2), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        engine.get_transfer(&job.id).await.unwrap().unwrap().state,
        TransferState::Completed
    );
    assert!(!engine.group_schedule(&job.id).await.unwrap().space_blocked);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    stop.cancel();
}

#[tokio::test]
async fn scheduler_load_multigroup_restart_measures_checkpoints_and_verifies_outputs() {
    use monarr_kernel::{ContainerMemoryBudget, SharedAdmissionController, MIB};
    use sha2::{Digest, Sha256};
    const CHUNK: usize = 128 * 1024;
    const AT_RESTART: u64 = 53;
    const CONNECTIONS: usize = 4;
    let dir = tempdir().unwrap();
    let path = dir.path().join("load.db");
    let db = Database::open(&path).unwrap();
    let admission = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(
        Some(4 * 1024 * MIB),
    ));
    // Count each committed write, including claims and restart rewrites.
    // NULL marks a relational article write with no checkpoint JSON.
    db.with_conn(|conn| {
        conn.execute_batch(
            "CREATE TABLE measured_checkpoints (bytes INTEGER);
             CREATE TRIGGER measure_new AFTER INSERT ON usenet_jobs WHEN NEW.checkpoint IS NOT NULL
             BEGIN INSERT INTO measured_checkpoints VALUES(length(CAST(NEW.checkpoint AS BLOB))); END;
             CREATE TRIGGER measure_save AFTER UPDATE OF checkpoint ON usenet_jobs WHEN NEW.checkpoint IS NOT NULL
             BEGIN INSERT INTO measured_checkpoints VALUES(length(CAST(NEW.checkpoint AS BLOB))); END;
             CREATE TRIGGER measure_article AFTER INSERT ON usenet_article_progress
             BEGIN INSERT INTO measured_checkpoints VALUES(NULL); END;"
        ).map_err(|e| MonarrError::Database(e.to_string()))
    }).await.unwrap();

    let mut articles = ArticleMap::new();
    let mut expected = BTreeMap::new();
    let mut groups = Vec::new();
    for (group, files, parts) in [("pack", 3, 24), ("other", 2, 8)] {
        let mut xml = String::from("<nzb>");
        for file in 0..files {
            let name = format!("{group}-{file}.mkv");
            let mut digest = Sha256::new();
            let mut keys = Vec::new();
            for index in 0..parts {
                let key = format!("{group}-{file}-{index}@test");
                let chunk = vec![33 + articles.len() as u8; CHUNK];
                digest.update(&chunk);
                let body = make_yenc_part(
                    &name,
                    parts * CHUNK,
                    index as u32 + 1,
                    parts as u32,
                    index * CHUNK + 1,
                    &chunk,
                );
                articles.insert(key.clone(), body);
                keys.push(key);
            }
            let segments: Vec<_> = keys
                .iter()
                .enumerate()
                .map(|(i, k)| (i as u32 + 1, CHUNK, k.as_str()))
                .collect();
            let file_xml = String::from_utf8(make_nzb(&name, &segments)).unwrap();
            xml.push_str(
                &file_xml[file_xml.find("<file ").unwrap()..file_xml.find("</nzb>").unwrap()],
            );
            expected.insert(name, hex::encode(digest.finalize()));
        }
        xml.push_str("</nzb>");
        groups.push(AddTransferRequest::from_source(TransferSource::NzbBytes(
            xml.into_bytes(),
        )));
    }
    let lengths: Vec<_> = articles.values().map(|v| v.len() as u64 + 3).collect();
    let total_wire: u64 = lengths.iter().sum();
    // The budget admits exactly 53 replies regardless of completion order.
    // A full reservation then no longer fits. 37/72 pack segments are durable.
    let first = *lengths.iter().max().unwrap() * (AT_RESTART - 1);
    assert!(first < *lengths.iter().min().unwrap() * AT_RESTART);
    let (port, calls, active, stop) =
        spawn_mock_nntp_server(articles, Some(Duration::from_millis(2))).await;
    let mut provider = server(port, 0);
    provider.connections = CONNECTIONS;
    let mut cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![provider],
        max_active_downloads: 2,
        daily_quota_bytes: Some(MAX_BODY_WIRE_BYTES + first),
        min_free_space_bytes: cfg!(unix).then_some(0),
        ..Default::default()
    };
    let engine =
        UsenetEngine::new_with_db(cfg.clone(), db.clone()).with_admission(admission.clone());
    let other = engine.add_transfer(groups.pop().unwrap()).await.unwrap();
    let pack = engine.add_transfer(groups.pop().unwrap()).await.unwrap();

    struct DrainMetrics {
        slots: usize,
        sockets: usize,
        article_slots: usize,
        db_wait_samples_us: Vec<u64>,
        playback_admission_samples_us: Vec<u64>,
    }

    async fn sample_probes(
        db: &Database,
        admission: &SharedAdmissionController,
        db_wait_samples_us: &mut Vec<u64>,
        playback_admission_samples_us: &mut Vec<u64>,
    ) {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<Instant>();
        let queued_at = Instant::now();
        let probe_val = db
            .with_conn(move |conn| {
                let _ = started_tx.send(Instant::now());
                conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(probe_val, 1);
        let started_at = started_rx.await.unwrap();
        db_wait_samples_us.push(started_at.saturating_duration_since(queued_at).as_micros() as u64);

        let adm_started = Instant::now();
        let permit = admission.acquire_ffmpeg().await.unwrap();
        playback_admission_samples_us.push(adm_started.elapsed().as_micros() as u64);
        drop(permit);
    }

    async fn drain(
        engine: &UsenetEngine,
        db: &Database,
        admission: &SharedAdmissionController,
        active: &AtomicUsize,
        count: usize,
    ) -> DrainMetrics {
        let mut workers = JoinSet::new();
        let cancel = CancellationToken::new();
        engine.dispatch_queued_jobs(&cancel, &mut workers).await;
        assert_eq!(workers.len(), count);
        timeout(Duration::from_secs(60), async {
            let (mut slots, mut sockets, mut article_slots) = (0, 0, 0);
            let mut db_wait_samples_us = Vec::new();
            let mut playback_admission_samples_us = Vec::new();
            sample_probes(
                db,
                admission,
                &mut db_wait_samples_us,
                &mut playback_admission_samples_us,
            )
            .await;
            while !workers.is_empty() {
                slots =
                    slots.max(CONNECTIONS - engine.inner.servers[0].semaphore.available_permits());
                sockets = sockets.max(active.load(Ordering::SeqCst));
                article_slots = article_slots
                    .max(MAX_IN_FLIGHT_SEGMENTS - engine.inner.network_slots.available_permits());
                tokio::select! {
                    worker=workers.join_next()=>worker.unwrap().unwrap(),
                    _=tokio::time::sleep(Duration::from_millis(1))=>{
                        if db_wait_samples_us.len() < 16 {
                            sample_probes(
                                db,
                                admission,
                                &mut db_wait_samples_us,
                                &mut playback_admission_samples_us,
                            )
                            .await;
                        }
                    }
                }
            }
            assert_eq!(
                engine.inner.servers[0].semaphore.available_permits(),
                CONNECTIONS
            );
            assert_eq!(
                engine.inner.network_slots.available_permits(),
                MAX_IN_FLIGHT_SEGMENTS
            );
            assert_eq!(admission.snapshot().heavy_available, 1);
            DrainMetrics {
                slots,
                sockets,
                article_slots,
                db_wait_samples_us,
                playback_admission_samples_us,
            }
        })
        .await
        .unwrap()
    }

    let first_peak = drain(&engine, &db, &admission, &active, 2).await;
    let independent = engine.get_transfer(&other.id).await.unwrap().unwrap();
    assert_eq!(independent.state, TransferState::Completed);
    let partial = engine.get_transfer(&pack.id).await.unwrap().unwrap();
    assert_eq!(partial.client_state.as_deref(), Some("daily_quota"));
    assert_eq!(partial.downloaded_bytes, (AT_RESTART - 16) * CHUNK as u64);
    assert_eq!(calls.load(Ordering::SeqCst), AT_RESTART as usize);
    drop(engine);
    drop(db);
    timeout(Duration::from_secs(5), async {
        while active.load(Ordering::SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();

    cfg.daily_quota_bytes = Some(MAX_BODY_WIRE_BYTES * 5);
    let db = Database::open(&path).unwrap();
    let engine =
        UsenetEngine::new_with_db(cfg.clone(), db.clone()).with_admission(admission.clone());
    engine.ensure_jobs_loaded().await.unwrap();
    let restored = engine.get_transfer(&pack.id).await.unwrap().unwrap();
    assert_eq!(restored.downloaded_bytes, partial.downloaded_bytes);
    let second_peak = drain(&engine, &db, &admission, &active, 1).await;
    let slots = first_peak.slots.max(second_peak.slots);
    let sockets = first_peak.sockets.max(second_peak.sockets);
    let article_slots = first_peak.article_slots.max(second_peak.article_slots);
    assert_eq!(slots, CONNECTIONS);
    assert!((1..=MAX_IN_FLIGHT_SEGMENTS).contains(&article_slots));
    assert_eq!(calls.load(Ordering::SeqCst), lengths.len());
    assert_eq!(
        engine.status().await.daily_quota.unwrap().charged_bytes,
        total_wire
    );
    for job in [&pack, &other] {
        let done = engine.get_transfer(&job.id).await.unwrap().unwrap();
        assert_eq!(done.state, TransferState::Completed);
        if job.id == other.id {
            assert_eq!(done.completed_at, independent.completed_at);
        }
        for file in done.files {
            let bytes = tokio::fs::read(&file.path).await.unwrap();
            let name = file.path.file_name().unwrap().to_str().unwrap();
            assert_eq!(
                hex::encode(Sha256::digest(bytes)),
                expected.remove(name).unwrap()
            );
        }
    }
    assert!(expected.is_empty());
    let (writes, full, bytes, largest): (i64, i64, i64, i64) = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT count(*),count(bytes),sum(bytes),max(bytes) FROM measured_checkpoints",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert!(writes >= lengths.len() as i64 && bytes >= largest && largest > 0);
    let articles = writes - full;
    assert!(articles > full && full < lengths.len() as i64);
    stop.cancel();
    drop(engine);
    drop(db);

    // Measure cancellation latency with a held sibling and verify permits after reopen.
    let cancel_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cancel_port = cancel_listener.local_addr().unwrap().port();
    let cancel_srv_stop = CancellationToken::new();
    let (in_flight_tx, in_flight_rx) = tokio::sync::oneshot::channel::<()>();
    let in_flight_tx = Arc::new(Mutex::new(Some(in_flight_tx)));
    {
        let srv_stop = cancel_srv_stop.clone();
        let in_flight_tx = Arc::clone(&in_flight_tx);
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = srv_stop.cancelled() => break,
                    res = cancel_listener.accept() => res,
                };
                let Ok((socket, _)) = accepted else { break };
                let conn_stop = srv_stop.clone();
                let in_flight_tx = Arc::clone(&in_flight_tx);
                tokio::spawn(async move {
                    let (r, mut w) = socket.into_split();
                    let mut lines = BufReader::new(r).lines();
                    let _ = w.write_all(b"200 Mock NNTP ready\r\n").await;
                    loop {
                        let line = tokio::select! {
                            _ = conn_stop.cancelled() => break,
                            res = lines.next_line() => match res {
                                Ok(Some(l)) => l,
                                _ => break,
                            }
                        };
                        if line.starts_with("BODY ") {
                            if let Some(tx) = in_flight_tx.lock().await.take() {
                                let _ = tx.send(());
                            }
                            conn_stop.cancelled().await;
                            break;
                        } else if line.eq_ignore_ascii_case("QUIT") {
                            let _ = w.write_all(b"205 Bye\r\n").await;
                            break;
                        } else {
                            let _ = w.write_all(b"500 Unknown command\r\n").await;
                        }
                    }
                });
            }
        });
    }
    let mut cancel_provider = server(cancel_port, 0);
    cancel_provider.connections = CONNECTIONS;
    let cancel_cfg = UsenetConfig {
        servers: vec![cancel_provider],
        ..cfg
    };
    let db = Database::open(&path).unwrap();
    let engine =
        UsenetEngine::new_with_db(cancel_cfg.clone(), db.clone()).with_admission(admission.clone());
    engine.ensure_jobs_loaded().await.unwrap();
    let held_sibling = engine
        .add_transfer(single("held-sibling", true, true))
        .await
        .unwrap();
    let cancel_job = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            make_nzb("cancel-probe", &[(1, 4, "cancel-1@test")]),
        )))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 1);
    timeout(Duration::from_secs(5), in_flight_rx)
        .await
        .unwrap()
        .unwrap();
    let mut db_wait_samples_us = first_peak.db_wait_samples_us;
    db_wait_samples_us.extend(second_peak.db_wait_samples_us);
    let mut playback_admission_samples_us = first_peak.playback_admission_samples_us;
    playback_admission_samples_us.extend(second_peak.playback_admission_samples_us);
    let adm_started = Instant::now();
    let permit = admission.acquire_ffmpeg().await.unwrap();
    playback_admission_samples_us.push(adm_started.elapsed().as_micros() as u64);
    drop(permit);
    let cancel_in_flight = MAX_IN_FLIGHT_SEGMENTS - engine.inner.network_slots.available_permits();
    assert!((1..=MAX_IN_FLIGHT_SEGMENTS).contains(&cancel_in_flight));

    let cancel_started = Instant::now();
    cancel.cancel();
    timeout(Duration::from_secs(5), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let cancel_latency_us = cancel_started.elapsed().as_micros() as u64;
    assert!(cancel_latency_us < 5_000_000);
    assert!(!db_wait_samples_us.is_empty());
    assert!(db_wait_samples_us.iter().all(|&us| us < 5_000_000));
    assert!(!playback_admission_samples_us.is_empty());
    assert!(playback_admission_samples_us
        .iter()
        .all(|&us| us < 2_000_000));
    assert_eq!(
        engine.inner.network_slots.available_permits(),
        MAX_IN_FLIGHT_SEGMENTS
    );
    assert_eq!(
        engine.inner.servers[0].semaphore.available_permits(),
        CONNECTIONS
    );
    assert_eq!(admission.snapshot().heavy_available, 1);
    assert_eq!(admission.snapshot().ffmpeg_available, 1);
    assert_eq!(
        engine
            .get_transfer(&held_sibling.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TransferState::Paused
    );
    drop(engine);
    drop(db);

    let db = Database::open(&path).unwrap();
    let engine = UsenetEngine::new_with_db(cancel_cfg, db).with_admission(admission.clone());
    engine.ensure_jobs_loaded().await.unwrap();
    assert_eq!(
        engine.inner.network_slots.available_permits(),
        MAX_IN_FLIGHT_SEGMENTS
    );
    assert_eq!(
        engine.inner.servers[0].semaphore.available_permits(),
        CONNECTIONS
    );
    assert_eq!(admission.snapshot().heavy_available, 1);
    assert_eq!(
        engine
            .get_transfer(&held_sibling.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TransferState::Paused
    );
    assert_eq!(
        engine
            .get_transfer(&cancel_job.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TransferState::Queued
    );
    cancel_srv_stop.cancel();

    let db_wait_min_us = *db_wait_samples_us.iter().min().unwrap();
    let db_wait_max_us = *db_wait_samples_us.iter().max().unwrap();
    let playback_adm_max_us = *playback_admission_samples_us.iter().max().unwrap();
    eprintln!(
        "native scheduler load groups=2 files=5 decoded_bytes={} wire_bytes={total_wire} body_calls={} \
         peak_permits={slots} sampled_peak_connections={sockets} peak_article_concurrency={article_slots} \
         db_actor_wait_samples={} db_actor_wait_min_us={db_wait_min_us} db_actor_wait_max_us={db_wait_max_us} \
         playback_admission_samples={} playback_admission_max_us={playback_adm_max_us} \
         cancel_latency_us={cancel_latency_us} checkpoint_writes={writes} \
         full_checkpoint_writes={full} article_progress_writes={articles} \
         checkpoint_json_bytes={bytes} largest_checkpoint_bytes={largest}",
        lengths.len() * CHUNK,
        lengths.len(),
        db_wait_samples_us.len(),
        playback_admission_samples_us.len(),
    );
}

#[tokio::test]
async fn scheduler_playback_admission_preempts_transfer_under_parallel_nntp_and_cancel_reopen() {
    use monarr_kernel::{AdmissionKind, ContainerMemoryBudget, SharedAdmissionController, MIB};

    let dir = tempdir().unwrap();
    let path = dir.path().join("admission-load.db");
    let db = Database::open(&path).unwrap();
    let admission = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(
        Some(4 * 1024 * MIB),
    ));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = CancellationToken::new();
    let (body_seen_tx, mut body_seen_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    {
        let srv_stop = stop.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = srv_stop.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((socket, _)) = accepted else { break };
                let conn_stop = srv_stop.clone();
                let body_seen_tx = body_seen_tx.clone();
                tokio::spawn(async move {
                    let (r, mut w) = socket.into_split();
                    let mut lines = BufReader::new(r).lines();
                    let _ = w.write_all(b"200 Mock NNTP ready\r\n").await;
                    loop {
                        let line = tokio::select! {
                            _ = conn_stop.cancelled() => break,
                            res = lines.next_line() => match res {
                                Ok(Some(l)) => l,
                                _ => break,
                            }
                        };
                        if line.starts_with("BODY ") {
                            let _ = body_seen_tx.send(());
                            conn_stop.cancelled().await;
                            break;
                        } else if line.eq_ignore_ascii_case("QUIT") {
                            let _ = w.write_all(b"205 Bye\r\n").await;
                            break;
                        } else {
                            let _ = w.write_all(b"500 Unknown command\r\n").await;
                        }
                    }
                });
            }
        });
    }

    let mut provider = server(port, 0);
    provider.connections = 2;
    let cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![provider],
        max_active_downloads: 2,
        verify_par2: false,
        ..Default::default()
    };
    let engine =
        UsenetEngine::new_with_db(cfg.clone(), db.clone()).with_admission(admission.clone());
    let held = engine
        .add_transfer(single("held", true, true))
        .await
        .unwrap();
    let job_a = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            make_nzb("job-a", &[(1, 4, "a1@test")]),
        )))
        .await
        .unwrap();
    let job_b = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            make_nzb("job-b", &[(1, 4, "b1@test")]),
        )))
        .await
        .unwrap();

    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 2);
    for _ in 0..2 {
        timeout(Duration::from_secs(5), body_seen_rx.recv())
            .await
            .unwrap()
            .unwrap();
    }
    let peak_articles = MAX_IN_FLIGHT_SEGMENTS - engine.inner.network_slots.available_permits();
    assert!((2..=MAX_IN_FLIGHT_SEGMENTS).contains(&peak_articles));

    // Hold the Heavy slot with a background transfer permit, queue a second transfer
    // waiter, and verify foreground playback admission preempts it deterministically.
    let active_transfer = admission
        .try_acquire(AdmissionKind::UsenetProcessing)
        .unwrap();
    let transfer_waiter = tokio::spawn({
        let admission = admission.clone();
        async move { admission.acquire(AdmissionKind::UsenetProcessing).await }
    });
    timeout(Duration::from_secs(2), async {
        while admission.snapshot().heavy_waiting < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let playback_started = Instant::now();
    let playback_task = tokio::spawn({
        let admission = admission.clone();
        async move { admission.acquire_ffmpeg().await }
    });
    timeout(Duration::from_secs(2), async {
        while admission.snapshot().heavy_waiting < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(active_transfer);

    let playback_permit = timeout(Duration::from_secs(2), playback_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let playback_admission_us = playback_started.elapsed().as_micros() as u64;
    assert!(playback_admission_us < 2_000_000);
    assert_eq!(admission.snapshot().heavy_waiting, 1);
    drop(playback_permit);

    let transfer_permit = timeout(Duration::from_secs(2), transfer_waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(transfer_permit);

    let cancel_started = Instant::now();
    cancel.cancel();
    for _ in 0..2 {
        timeout(Duration::from_secs(5), workers.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    let cancel_latency_us = cancel_started.elapsed().as_micros() as u64;
    assert!(cancel_latency_us < 5_000_000);
    assert_eq!(
        engine.inner.network_slots.available_permits(),
        MAX_IN_FLIGHT_SEGMENTS
    );
    assert_eq!(engine.inner.servers[0].semaphore.available_permits(), 2);
    assert_eq!(admission.snapshot().heavy_available, 1);
    assert_eq!(admission.snapshot().ffmpeg_available, 1);
    drop(engine);
    drop(db);

    let db = Database::open(&path).unwrap();
    let engine = UsenetEngine::new_with_db(cfg, db).with_admission(admission.clone());
    engine.ensure_jobs_loaded().await.unwrap();
    assert_eq!(
        engine.inner.network_slots.available_permits(),
        MAX_IN_FLIGHT_SEGMENTS
    );
    assert_eq!(engine.inner.servers[0].semaphore.available_permits(), 2);
    assert_eq!(admission.snapshot().heavy_available, 1);
    assert_eq!(
        engine.get_transfer(&held.id).await.unwrap().unwrap().state,
        TransferState::Paused
    );
    for id in [&job_a.id, &job_b.id] {
        assert_eq!(
            engine.get_transfer(id).await.unwrap().unwrap().state,
            TransferState::Queued
        );
    }
    eprintln!(
        "scheduler admission cancel regression peak_article_concurrency={peak_articles} \
         playback_admission_us={playback_admission_us} cancel_latency_us={cancel_latency_us}"
    );
    stop.cancel();
}

#[tokio::test]
async fn usenet_group_priority_survives_reopen_and_preserves_holds_and_scope() {
    use monarr_core::{
        config::{UsenetCompatConfig, UsenetQueueDriver::Nzbget},
        UsenetDuplicateMode, UsenetQueueCommand as Cmd,
    };

    let dir = tempdir().unwrap();
    let path = dir.path().join("priority.db");
    let cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![server(0, 0)],
        max_active_downloads: 1,
        ..Default::default()
    };
    let scope = UsenetCompatConfig {
        enabled: true,
        writable: true,
        verified_handoff: true,
        categories: vec!["tv".into()],
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
    let edit = |id, priority| Cmd::GroupSetPriority { id, priority };
    let append = |name: &str, key: &str, score, paused, priority| {
        let bytes = make_nzb(name, &[(1, 4, "id@test")]);
        let hash = monarr_core::usenet_job_id("usenet", &bytes);
        let peer = name == "peer";
        let append = Cmd::Append {
            bytes,
            category: "tv".into(),
            paused,
            marker: peer.then(|| "a".repeat(32)),
            verified_handoff: peer,
            duplicate: (!peer).then(|| UsenetDuplicatePolicy {
                name: name.into(),
                key: key.into(),
                score,
                mode: UsenetDuplicateMode::Score,
                initial_priority: std::num::NonZeroI32::new(priority),
                initial_top: false,
            }),
        };
        (append, hash)
    };
    let later_upload = || append("later", "two", 30, false, 3);
    let mut jobs = Vec::new();
    for (append, hash) in [
        append("first", "one", 30, false, 4),
        later_upload(),
        append("held", "three", 30, true, 0),
        append("backup", "two", 10, true, 0),
        append("peer", "", 0, true, 0),
    ] {
        let row = engine.queue_command(Nzbget, append, &scope).await.unwrap();
        let id = row["result"].as_i64().filter(|i| *i > 0).unwrap() as i32;
        jobs.push((id, hash));
    }
    let [first, later, held, backup, peer] = jobs.as_slice() else {
        unreachable!()
    };
    assert_eq!(engine.group_schedule(&first.1).await.unwrap().priority, 4);
    assert_eq!(engine.group_schedule(&later.1).await.unwrap().priority, 3);
    let deadline = Utc::now() + TimeDelta::hours(1);
    let added = engine.group_schedule(&held.1).await.unwrap().added_at;
    engine
        .set_group_schedule(&held.1, added, 0, Some(deadline))
        .await
        .unwrap();
    for (id, priority) in [(later.0, 50), (held.0, 100)] {
        assert_eq!(
            engine
                .queue_command(Nzbget, edit(id, priority), &scope)
                .await
                .unwrap()["result"],
            true
        );
    }
    let read_only = UsenetCompatConfig {
        writable: false,
        ..scope.clone()
    };
    assert!(engine
        .queue_command(Nzbget, edit(later.0, -50), &read_only)
        .await
        .is_err());
    let other = UsenetCompatConfig {
        categories: vec!["movies".into()],
        ..scope.clone()
    };
    for (id, grant) in [(later.0, &other), (backup.0, &scope), (peer.0, &scope)] {
        assert_eq!(
            engine
                .queue_command(Nzbget, edit(id, -50), grant)
                .await
                .unwrap()["result"],
            false
        );
    }
    drop(engine);

    let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
    // The original upload remains idempotent, even though its initial rank is now stale.
    assert_eq!(engine.group_schedule(&later.1).await.unwrap().priority, 50);
    let replay = engine
        .queue_command(Nzbget, later_upload().0, &scope)
        .await
        .unwrap();
    assert_eq!(replay["result"], later.0);
    assert_eq!(engine.group_schedule(&later.1).await.unwrap().priority, 50);
    let list = Cmd::List {
        history: false,
        start: 0,
        limit: 10,
        filters: Default::default(),
    };
    let rows = engine
        .queue_command(Nzbget, list, &read_only)
        .await
        .unwrap();
    let group = rows["result"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["NZBID"] == held.0)
        .unwrap();
    assert_eq!(group["Status"], "PAUSED");
    assert_eq!(group["MinPriority"], 100);
    assert_eq!(group["MaxPriority"], 100);
    assert_eq!(group["DupeScore"], 30);
    let files = Cmd::Files {
        group: Some(held.0),
        range: None,
    };
    let result = engine
        .queue_command(Nzbget, files, &read_only)
        .await
        .unwrap();
    assert_eq!(result["result"][0]["Priority"], 100);
    assert_eq!(result["result"][0]["Paused"], true);
    assert_eq!(
        engine.group_schedule(&held.1).await.unwrap().resume_at,
        Some(deadline)
    );
    assert_eq!(engine.group_schedule(&first.1).await.unwrap().priority, 4);
    for job in [backup, peer] {
        assert_eq!(engine.group_schedule(&job.1).await.unwrap().priority, 0);
    }

    // Hold the sole connection so the selected worker cannot finish or contact a provider.
    let _blocked = engine.inner.servers[0].semaphore.acquire().await.unwrap();
    let mut workers = JoinSet::new();
    let cancel = CancellationToken::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 1);
    for (job, state) in [
        (later, TransferState::Downloading),
        (first, TransferState::Queued),
        (held, TransferState::Paused),
    ] {
        assert_eq!(
            engine.get_transfer(&job.1).await.unwrap().unwrap().state,
            state
        );
    }
    assert_eq!(
        engine
            .queue_command(Nzbget, edit(later.0, -50), &scope)
            .await
            .unwrap()["result"],
        false
    );
    assert_eq!(engine.group_schedule(&later.1).await.unwrap().priority, 50);
    cancel.cancel();
    timeout(Duration::from_secs(2), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn scheduler_cancel_during_article_checkpoint_returns_capacity_and_reopens() {
    use monarr_db::UsenetImport;

    let dir = tempdir().unwrap();
    let path = dir.path().join("cancel-checkpoint.db");
    let db = Database::open(&path).unwrap();

    let p1 = make_yenc_part("show.mkv", 8, 1, 2, 1, b"head");
    let p2 = make_yenc_part("show.mkv", 8, 2, 2, 5, b"tail");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(AtomicUsize::new(0));
    let (seg2_req_tx, seg2_req_rx) = tokio::sync::oneshot::channel::<()>();
    let (allow_seg2_tx, allow_seg2_rx) = tokio::sync::oneshot::channel::<()>();
    let seg2_req_tx = Arc::new(Mutex::new(Some(seg2_req_tx)));
    let allow_seg2_rx = Arc::new(Mutex::new(Some(allow_seg2_rx)));
    let stop = CancellationToken::new();

    {
        let calls = Arc::clone(&calls);
        let seg2_req_tx = Arc::clone(&seg2_req_tx);
        let allow_seg2_rx = Arc::clone(&allow_seg2_rx);
        let stop_srv = stop.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = stop_srv.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((socket, _)) = accepted else { break };
                let p1 = p1.clone();
                let p2 = p2.clone();
                let calls = Arc::clone(&calls);
                let seg2_req_tx = Arc::clone(&seg2_req_tx);
                let allow_seg2_rx = Arc::clone(&allow_seg2_rx);
                let conn_stop = stop_srv.clone();
                tokio::spawn(async move {
                    let (r, mut w) = socket.into_split();
                    let mut lines = BufReader::new(r).lines();
                    let _ = w.write_all(b"200 Mock NNTP ready\r\n").await;
                    loop {
                        let line = tokio::select! {
                            _ = conn_stop.cancelled() => break,
                            res = lines.next_line() => match res {
                                Ok(Some(l)) => l,
                                _ => break,
                            }
                        };
                        if let Some(rest) = line.strip_prefix("BODY ") {
                            calls.fetch_add(1, Ordering::SeqCst);
                            let key = rest.trim().trim_start_matches('<').trim_end_matches('>');
                            if key == "1@test" {
                                let _ = w.write_all(b"222 0 <1@test> body\r\n").await;
                                let _ = w.write_all(&p1).await;
                                let _ = w.write_all(b".\r\n").await;
                            } else if key == "2@test" {
                                if let Some(tx) = seg2_req_tx.lock().await.take() {
                                    let _ = tx.send(());
                                }
                                let rx = allow_seg2_rx.lock().await.take();
                                if let Some(rx) = rx {
                                    tokio::select! {
                                        _ = conn_stop.cancelled() => break,
                                        res = rx => {
                                            if res.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                }
                                let _ = w.write_all(b"222 0 <2@test> body\r\n").await;
                                let _ = w.write_all(&p2).await;
                                let _ = w.write_all(b".\r\n").await;
                            } else {
                                let _ = w.write_all(b"430 No such article\r\n").await;
                            }
                        } else if line.eq_ignore_ascii_case("QUIT") {
                            let _ = w.write_all(b"205 Bye\r\n").await;
                            break;
                        } else {
                            let _ = w.write_all(b"500 Unknown command\r\n").await;
                        }
                    }
                });
            }
        });
    }

    let cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![server(port, 0)],
        verify_par2: false,
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let nzb = make_nzb("show", &[(1, 4, "1@test"), (2, 4, "2@test")]);
    let job = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            nzb,
        )))
        .await
        .unwrap();

    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 1);

    // With connections=1, segment 1's identity checkpoint, positional write, and
    // article progress have committed before segment 2 is requested.
    timeout(Duration::from_secs(5), seg2_req_rx)
        .await
        .unwrap()
        .unwrap();
    let part = part_file_path(&job.save_path, &job.id, 0, "show.mkv");
    assert_eq!(tokio::fs::read(&part).await.unwrap(), b"head");

    let (occupied_article_slots, actor_queue_delay, cancel_latency) = {
        // Hold the SQLite actor thread via a bounded sync channel before returning segment 2,
        // then queue a real second query to measure actor queue delay once released.
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (gate_tx, gate_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let db_hold = db.clone();
        let holder = tokio::spawn(async move {
            db_hold
                .with_conn(move |_conn| {
                    let _ = entered_tx.send(());
                    gate_rx.recv_timeout(Duration::from_secs(5)).map_err(|e| {
                        MonarrError::Database(format!("sqlite holder gate failed: {e}"))
                    })
                })
                .await
        });
        timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();

        let (probe_started_tx, probe_started_rx) = tokio::sync::oneshot::channel::<Instant>();
        let probe = db.with_conn(move |conn| {
            let _ = probe_started_tx.send(Instant::now());
            conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                .map_err(|e| MonarrError::Database(format!("sqlite probe failed: {e}")))
        });
        tokio::pin!(probe);
        let probe_queued_at = Instant::now();
        tokio::select! {
            biased;
            res = &mut probe => panic!("sqlite probe ran before holder released actor: {res:?}"),
            _ = tokio::task::yield_now() => {}
        }

        // Release segment 2 from loopback and observe the second positional write while
        // execute_download_job holds inner.jobs.write() across the blocked SQLite checkpoint.
        allow_seg2_tx.send(()).unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                let bytes_written = tokio::fs::read(&part)
                    .await
                    .is_ok_and(|bytes| bytes == b"headtail");
                if bytes_written && engine.inner.jobs.try_read().is_err() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        // Network permit remains held across the disk write and blocked article checkpoint.
        let occupied_article_slots =
            MAX_IN_FLIGHT_SEGMENTS - engine.inner.network_slots.available_permits();
        assert_eq!(occupied_article_slots, 1);

        let cancel_started = Instant::now();
        cancel.cancel();
        gate_tx.send(()).unwrap();
        timeout(Duration::from_secs(5), holder)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let probe_val = timeout(Duration::from_secs(5), &mut probe)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(probe_val, 1);
        let probe_started_at = timeout(Duration::from_secs(5), probe_started_rx)
            .await
            .unwrap()
            .unwrap();
        let actor_queue_delay = probe_started_at.saturating_duration_since(probe_queued_at);
        timeout(Duration::from_secs(5), workers.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let cancel_latency = cancel_started.elapsed();
        (occupied_article_slots, actor_queue_delay, cancel_latency)
    };

    assert_eq!(
        engine.inner.network_slots.available_permits(),
        MAX_IN_FLIGHT_SEGMENTS
    );
    assert_eq!(engine.inner.servers[0].semaphore.available_permits(), 1);
    assert_eq!(
        engine.inner.jobs.read().await[&job.id].active_articles[0].load(Ordering::SeqCst),
        0
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    drop(engine);
    drop(db);

    // Reopen from durable state without double-fetching or duplicating the import manifest.
    let db = Database::open(&path).unwrap();
    let engine = UsenetEngine::new_with_db(cfg, db.clone());
    let reopened = engine.get_transfer(&job.id).await.unwrap().unwrap();
    assert_eq!(reopened.added_at, job.added_at);
    assert_eq!(reopened.state, TransferState::Queued);
    assert_eq!(reopened.downloaded_bytes, 8);
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));

    let cancel = CancellationToken::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 1);
    timeout(Duration::from_secs(5), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let UsenetImport::Ready(done) = db.usenet_import(&job.id).await.unwrap() else {
        panic!("expected ready import manifest after reopen");
    };
    assert_eq!(done.added_at, job.added_at);
    assert_eq!(done.files.len(), 1);
    let output = job.save_path.join("show.mkv");
    assert_eq!(done.files[0].path, output);
    assert_eq!(tokio::fs::read(&output).await.unwrap(), b"headtail");
    assert!(!part.exists());
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert!(workers.is_empty());
    assert_eq!(
        engine.inner.network_slots.available_permits(),
        MAX_IN_FLIGHT_SEGMENTS
    );
    eprintln!(
        "scheduler cancel checkpoint occupied_article_slots={occupied_article_slots} \
         actor_queue_delay_us={} cancel_latency_us={}",
        actor_queue_delay.as_micros(),
        cancel_latency.as_micros()
    );
    stop.cancel();
}

#[derive(Debug)]
struct QueueSnapshotSample {
    elapsed_us: u64,
    sab: serde_json::Value,
    nzb: serde_json::Value,
}

#[derive(Debug, Default)]
struct QueueSnapshotReport {
    snapshot_count: usize,
    max_snapshot_us: u64,
    active_article_peak: usize,
    saw_downloading_pair: bool,
    saw_post_cancel_queued: bool,
}

#[derive(Debug, Default)]
struct QueueSnapshotProgress {
    snapshots_seen: AtomicUsize,
    saw_downloading_pair: std::sync::atomic::AtomicBool,
    saw_post_cancel_queued: std::sync::atomic::AtomicBool,
}

struct ExpectedQueueJob {
    role: &'static str,
    identity: monarr_db::UsenetQueueIdentity,
    expected_sab_priority: Option<i32>,
}

fn readonly_queue_scope() -> monarr_core::config::UsenetCompatConfig {
    monarr_core::config::UsenetCompatConfig {
        enabled: true,
        writable: false,
        categories: vec![String::new()],
        ..Default::default()
    }
}

// Polls the exact runtime underlying consumer API (`queue_command`) because
// unit tests in `monarr-usenet` do not mount the HTTP web layer.
fn spawn_readonly_queue_poller(
    engine: UsenetEngine,
    poll_cancel: CancellationToken,
    tx: tokio::sync::mpsc::Sender<QueueSnapshotSample>,
) -> tokio::task::JoinHandle<Result<()>> {
    use monarr_core::config::UsenetQueueDriver;
    use monarr_core::UsenetQueueCommand;

    let scope = readonly_queue_scope();
    tokio::spawn(async move {
        loop {
            if poll_cancel.is_cancelled() {
                break;
            }
            let started = Instant::now();
            let sab = tokio::select! {
                biased;
                _ = poll_cancel.cancelled() => break,
                res = timeout(
                    Duration::from_secs(5),
                    engine.queue_command(
                        UsenetQueueDriver::Sabnzbd,
                        UsenetQueueCommand::List {
                            history: false,
                            start: 0,
                            limit: 100,
                            filters: Default::default(),
                        },
                        &scope,
                    ),
                ) => res.map_err(|_| MonarrError::Network("sab queue snapshot timed out".into()))??,
            };
            let nzb = tokio::select! {
                biased;
                _ = poll_cancel.cancelled() => break,
                res = timeout(
                    Duration::from_secs(5),
                    engine.queue_command(
                        UsenetQueueDriver::Nzbget,
                        UsenetQueueCommand::List {
                            history: false,
                            start: 0,
                            limit: 100,
                            filters: Default::default(),
                        },
                        &scope,
                    ),
                ) => res.map_err(|_| MonarrError::Network("nzbget queue snapshot timed out".into()))??,
            };
            let sample = QueueSnapshotSample {
                elapsed_us: started.elapsed().as_micros() as u64,
                sab,
                nzb,
            };
            tokio::select! {
                biased;
                _ = poll_cancel.cancelled() => break,
                res = timeout(Duration::from_secs(2), tx.send(sample)) => {
                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) | Err(_) => break,
                    }
                }
            }
            tokio::task::yield_now().await;
        }
        Ok(())
    })
}

fn verify_queue_snapshot(
    sample: &QueueSnapshotSample,
    expected: &[ExpectedQueueJob],
    report: &mut QueueSnapshotReport,
) {
    let by_sab_id: BTreeMap<String, &ExpectedQueueJob> = expected
        .iter()
        .map(|job| (format!("SABnzbd_nzo_{}", job.identity.id), job))
        .collect();
    let by_nzb_id: BTreeMap<i64, &ExpectedQueueJob> = expected
        .iter()
        .map(|job| (i64::from(job.identity.id), job))
        .collect();

    report.snapshot_count += 1;
    report.max_snapshot_us = report.max_snapshot_us.max(sample.elapsed_us);

    let noofslots = sample.sab["queue"]["noofslots"]
        .as_u64()
        .expect("sab noofslots") as usize;
    let slots = sample.sab["queue"]["slots"]
        .as_array()
        .expect("sab slots array");
    assert_eq!(noofslots, expected.len());
    assert_eq!(slots.len(), expected.len());

    let mut seen_sab = BTreeSet::new();
    let mut sab_downloading = BTreeSet::new();
    for slot in slots {
        let nzo_id = slot["nzo_id"].as_str().expect("sab nzo_id");
        let job = by_sab_id
            .get(nzo_id)
            .unwrap_or_else(|| panic!("unexpected SAB nzo_id: {nzo_id}"));
        assert!(seen_sab.insert(nzo_id.to_string()), "duplicate SAB nzo_id");
        assert_eq!(
            slot["filename"].as_str().expect("sab filename"),
            format!("monarr_{}", job.identity.marker)
        );
        let status = slot["status"].as_str().expect("sab status");
        assert!(
            matches!(status, "Downloading" | "Queued"),
            "unexpected SAB status: {status}"
        );
        if let Some(priority) = job.expected_sab_priority {
            assert_eq!(slot["priority"], priority);
        }
        if status == "Downloading" {
            sab_downloading.insert(job.role);
        }
    }
    assert!(
        !sab_downloading.contains("waiting"),
        "waiting job must not be Downloading in SAB snapshot"
    );
    if let Some(urgent) = expected.iter().find(|job| job.role == "urgent") {
        assert_eq!(
            slots[0]["nzo_id"].as_str().expect("first sab nzo_id"),
            format!("SABnzbd_nzo_{}", urgent.identity.id)
        );
    }

    let groups = sample.nzb["result"]
        .as_array()
        .expect("nzbget result array");
    assert_eq!(groups.len(), expected.len());

    let mut seen_nzb = BTreeSet::new();
    let mut nzb_downloading = BTreeSet::new();
    let mut snapshot_active_articles = 0usize;
    for group in groups {
        let nzb_id = group["NZBID"].as_i64().expect("nzbget NZBID");
        let job = by_nzb_id
            .get(&nzb_id)
            .unwrap_or_else(|| panic!("unexpected NZBGet NZBID: {nzb_id}"));
        assert!(seen_nzb.insert(nzb_id), "duplicate NZBGet NZBID");
        assert_eq!(
            group["NZBName"].as_str().expect("nzbget NZBName"),
            format!("monarr_{}", job.identity.marker)
        );
        let status = group["Status"].as_str().expect("nzbget Status");
        assert!(
            matches!(status, "DOWNLOADING" | "QUEUED"),
            "unexpected NZBGet status: {status}"
        );
        let active = group["ActiveDownloads"]
            .as_u64()
            .expect("nzbget ActiveDownloads") as usize;
        snapshot_active_articles += active;
        if status == "DOWNLOADING" {
            nzb_downloading.insert(job.role);
        }
        if job.role == "waiting" {
            assert_eq!(active, 0, "waiting job must have 0 ActiveDownloads");
        }
    }
    assert!(
        !nzb_downloading.contains("waiting"),
        "waiting job must not be DOWNLOADING in NZBGet snapshot"
    );
    assert!(
        snapshot_active_articles <= MAX_IN_FLIGHT_SEGMENTS,
        "active articles {snapshot_active_articles} exceeded slot cap {MAX_IN_FLIGHT_SEGMENTS}"
    );
    report.active_article_peak = report.active_article_peak.max(snapshot_active_articles);

    if sab_downloading.contains("bg")
        && sab_downloading.contains("urgent")
        && nzb_downloading.contains("bg")
        && nzb_downloading.contains("urgent")
    {
        report.saw_downloading_pair = true;
    }
    if report.saw_downloading_pair && sab_downloading.is_empty() && nzb_downloading.is_empty() {
        report.saw_post_cancel_queued = true;
    }
}

fn spawn_queue_snapshot_verifier(
    mut rx: tokio::sync::mpsc::Receiver<QueueSnapshotSample>,
    expected: Vec<ExpectedQueueJob>,
    progress: Arc<QueueSnapshotProgress>,
) -> tokio::task::JoinHandle<QueueSnapshotReport> {
    tokio::spawn(async move {
        let mut report = QueueSnapshotReport::default();
        while let Some(sample) = rx.recv().await {
            verify_queue_snapshot(&sample, &expected, &mut report);
            if report.saw_downloading_pair {
                progress.saw_downloading_pair.store(true, Ordering::SeqCst);
            }
            if report.saw_post_cancel_queued {
                progress
                    .saw_post_cancel_queued
                    .store(true, Ordering::SeqCst);
            }
            progress.snapshots_seen.fetch_add(1, Ordering::SeqCst);
        }
        report
    })
}

#[tokio::test]
async fn scheduler_urgent_checkpoint_playback_reopen() {
    use monarr_db::UsenetImport;
    use monarr_kernel::{AdmissionKind, ContainerMemoryBudget, SharedAdmissionController, MIB};

    async fn wait_active_bodies_zero(active_bodies: &AtomicUsize) {
        timeout(Duration::from_secs(5), async {
            while active_bodies.load(Ordering::SeqCst) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    let dir = tempdir().unwrap();
    let path = dir.path().join("urgent-checkpoint-playback.db");
    let db = Database::open(&path).unwrap();
    let admission = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(
        Some(4 * 1024 * MIB),
    ));

    let p1 = make_yenc_part("show.mkv", 8, 1, 2, 1, b"head");
    let p2 = make_yenc_part("show.mkv", 8, 2, 2, 5, b"tail");
    let p_urgent = make_yenc_part("urgent.mkv", 4, 1, 1, 1, b"fast");
    let p_wait = make_yenc_part("wait.mkv", 4, 1, 1, 1, b"slow");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let bg1_calls = Arc::new(AtomicUsize::new(0));
    let bg2_calls = Arc::new(AtomicUsize::new(0));
    let urgent_calls = Arc::new(AtomicUsize::new(0));
    let wait_calls = Arc::new(AtomicUsize::new(0));
    let bg1_completed = Arc::new(AtomicUsize::new(0));
    let bg2_completed = Arc::new(AtomicUsize::new(0));
    let urgent_completed = Arc::new(AtomicUsize::new(0));
    let wait_completed = Arc::new(AtomicUsize::new(0));
    let total_calls = Arc::new(AtomicUsize::new(0));
    let total_completed = Arc::new(AtomicUsize::new(0));
    let active_bodies = Arc::new(AtomicUsize::new(0));
    let peak_active_bodies = Arc::new(AtomicUsize::new(0));
    let (seg2_req_tx, seg2_req_rx) = tokio::sync::oneshot::channel::<()>();
    let (allow_seg2_tx, allow_seg2_rx) = tokio::sync::oneshot::channel::<()>();
    let (urgent_req_tx, urgent_req_rx) = tokio::sync::oneshot::channel::<()>();
    let (allow_urgent_tx, allow_urgent_rx) = tokio::sync::oneshot::channel::<()>();
    let seg2_req_tx = Arc::new(Mutex::new(Some(seg2_req_tx)));
    let allow_seg2_rx = Arc::new(Mutex::new(Some(allow_seg2_rx)));
    let urgent_req_tx = Arc::new(Mutex::new(Some(urgent_req_tx)));
    let allow_urgent_rx = Arc::new(Mutex::new(Some(allow_urgent_rx)));
    let stop = CancellationToken::new();

    {
        let bg1_calls = Arc::clone(&bg1_calls);
        let bg2_calls = Arc::clone(&bg2_calls);
        let urgent_calls = Arc::clone(&urgent_calls);
        let wait_calls = Arc::clone(&wait_calls);
        let bg1_completed = Arc::clone(&bg1_completed);
        let bg2_completed = Arc::clone(&bg2_completed);
        let urgent_completed = Arc::clone(&urgent_completed);
        let wait_completed = Arc::clone(&wait_completed);
        let total_calls = Arc::clone(&total_calls);
        let total_completed = Arc::clone(&total_completed);
        let active_bodies = Arc::clone(&active_bodies);
        let peak_active_bodies = Arc::clone(&peak_active_bodies);
        let seg2_req_tx = Arc::clone(&seg2_req_tx);
        let allow_seg2_rx = Arc::clone(&allow_seg2_rx);
        let urgent_req_tx = Arc::clone(&urgent_req_tx);
        let allow_urgent_rx = Arc::clone(&allow_urgent_rx);
        let stop_srv = stop.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = stop_srv.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((socket, _)) = accepted else { break };
                let p1 = p1.clone();
                let p2 = p2.clone();
                let p_urgent = p_urgent.clone();
                let p_wait = p_wait.clone();
                let bg1_calls = Arc::clone(&bg1_calls);
                let bg2_calls = Arc::clone(&bg2_calls);
                let urgent_calls = Arc::clone(&urgent_calls);
                let wait_calls = Arc::clone(&wait_calls);
                let bg1_completed = Arc::clone(&bg1_completed);
                let bg2_completed = Arc::clone(&bg2_completed);
                let urgent_completed = Arc::clone(&urgent_completed);
                let wait_completed = Arc::clone(&wait_completed);
                let total_calls = Arc::clone(&total_calls);
                let total_completed = Arc::clone(&total_completed);
                let active_bodies = Arc::clone(&active_bodies);
                let peak_active_bodies = Arc::clone(&peak_active_bodies);
                let seg2_req_tx = Arc::clone(&seg2_req_tx);
                let allow_seg2_rx = Arc::clone(&allow_seg2_rx);
                let urgent_req_tx = Arc::clone(&urgent_req_tx);
                let allow_urgent_rx = Arc::clone(&allow_urgent_rx);
                let conn_stop = stop_srv.clone();
                tokio::spawn(async move {
                    let (r, mut w) = socket.into_split();
                    let mut lines = BufReader::new(r).lines();
                    let _ = w.write_all(b"200 Mock NNTP ready\r\n").await;
                    loop {
                        let line = tokio::select! {
                            _ = conn_stop.cancelled() => break,
                            res = lines.next_line() => match res {
                                Ok(Some(l)) => l,
                                _ => break,
                            }
                        };
                        if let Some(rest) = line.strip_prefix("BODY ") {
                            struct ActiveBody<'a>(&'a AtomicUsize);
                            impl Drop for ActiveBody<'_> {
                                fn drop(&mut self) {
                                    self.0.fetch_sub(1, Ordering::SeqCst);
                                }
                            }
                            let current_bodies = active_bodies.fetch_add(1, Ordering::SeqCst) + 1;
                            peak_active_bodies.fetch_max(current_bodies, Ordering::SeqCst);
                            let _active_body = ActiveBody(&active_bodies);
                            total_calls.fetch_add(1, Ordering::SeqCst);
                            let key = rest.trim().trim_start_matches('<').trim_end_matches('>');
                            match key {
                                "bg-1@test" => {
                                    bg1_calls.fetch_add(1, Ordering::SeqCst);
                                    bg1_completed.fetch_add(1, Ordering::SeqCst);
                                    total_completed.fetch_add(1, Ordering::SeqCst);
                                    let _ = w.write_all(b"222 0 <bg-1@test> body\r\n").await;
                                    let _ = w.write_all(&p1).await;
                                    let _ = w.write_all(b".\r\n").await;
                                }
                                "bg-2@test" => {
                                    bg2_calls.fetch_add(1, Ordering::SeqCst);
                                    if let Some(tx) = seg2_req_tx.lock().await.take() {
                                        let _ = tx.send(());
                                    }
                                    if let Some(rx) = allow_seg2_rx.lock().await.take() {
                                        tokio::select! {
                                            _ = conn_stop.cancelled() => break,
                                            res = rx => {
                                                if res.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    bg2_completed.fetch_add(1, Ordering::SeqCst);
                                    total_completed.fetch_add(1, Ordering::SeqCst);
                                    let _ = w.write_all(b"222 0 <bg-2@test> body\r\n").await;
                                    let _ = w.write_all(&p2).await;
                                    let _ = w.write_all(b".\r\n").await;
                                }
                                "urgent@test" => {
                                    urgent_calls.fetch_add(1, Ordering::SeqCst);
                                    if let Some(tx) = urgent_req_tx.lock().await.take() {
                                        let _ = tx.send(());
                                    }
                                    if let Some(rx) = allow_urgent_rx.lock().await.take() {
                                        tokio::select! {
                                            _ = conn_stop.cancelled() => break,
                                            res = rx => {
                                                if res.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    urgent_completed.fetch_add(1, Ordering::SeqCst);
                                    total_completed.fetch_add(1, Ordering::SeqCst);
                                    let _ = w.write_all(b"222 0 <urgent@test> body\r\n").await;
                                    let _ = w.write_all(&p_urgent).await;
                                    let _ = w.write_all(b".\r\n").await;
                                }
                                "wait@test" => {
                                    wait_calls.fetch_add(1, Ordering::SeqCst);
                                    wait_completed.fetch_add(1, Ordering::SeqCst);
                                    total_completed.fetch_add(1, Ordering::SeqCst);
                                    let _ = w.write_all(b"222 0 <wait@test> body\r\n").await;
                                    let _ = w.write_all(&p_wait).await;
                                    let _ = w.write_all(b".\r\n").await;
                                }
                                _ => {
                                    let _ = w.write_all(b"430 No such article\r\n").await;
                                }
                            }
                        } else if line.eq_ignore_ascii_case("QUIT") {
                            let _ = w.write_all(b"205 Bye\r\n").await;
                            break;
                        } else {
                            let _ = w.write_all(b"500 Unknown command\r\n").await;
                        }
                    }
                });
            }
        });
    }

    let cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![server(port, 0)],
        max_active_downloads: 2,
        verify_par2: false,
        ..Default::default()
    };
    let engine =
        UsenetEngine::new_with_db(cfg.clone(), db.clone()).with_admission(admission.clone());
    let bg = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            make_nzb("show", &[(1, 4, "bg-1@test"), (2, 4, "bg-2@test")]),
        )))
        .await
        .unwrap();

    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 1);

    // With connections=1, bg-1@test is written and checkpointed before bg-2@test is requested.
    timeout(Duration::from_secs(5), seg2_req_rx)
        .await
        .unwrap()
        .unwrap();
    let part = part_file_path(&bg.save_path, &bg.id, 0, "show.mkv");
    assert_eq!(tokio::fs::read(&part).await.unwrap(), b"head");

    let waiting = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            make_nzb("wait", &[(1, 4, "wait@test")]),
        )))
        .await
        .unwrap();
    let urgent = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            make_nzb("urgent", &[(1, 4, "urgent@test")]),
        )))
        .await
        .unwrap();
    engine
        .set_group_schedule(&urgent.id, urgent.added_at, 10, None)
        .await
        .unwrap();

    let mut identities: BTreeMap<String, monarr_db::UsenetQueueIdentity> = db
        .native_queue_identities(monarr_db::UsenetQueueLookup::Hashes(vec![
            bg.id.clone(),
            urgent.id.clone(),
            waiting.id.clone(),
        ]))
        .await
        .unwrap()
        .into_iter()
        .map(|id| (id.info_hash.clone(), id))
        .collect();
    assert_eq!(identities.len(), 3);

    let poll_cancel = CancellationToken::new();
    let (snapshot_tx, snapshot_rx) = tokio::sync::mpsc::channel::<QueueSnapshotSample>(64);
    let snapshot_progress = Arc::new(QueueSnapshotProgress::default());
    let poller_handle =
        spawn_readonly_queue_poller(engine.clone(), poll_cancel.clone(), snapshot_tx);
    let verifier_handle = spawn_queue_snapshot_verifier(
        snapshot_rx,
        vec![
            ExpectedQueueJob {
                role: "bg",
                identity: identities.remove(&bg.id).unwrap(),
                expected_sab_priority: None,
            },
            ExpectedQueueJob {
                role: "urgent",
                identity: identities.remove(&urgent.id).unwrap(),
                expected_sab_priority: Some(10),
            },
            ExpectedQueueJob {
                role: "waiting",
                identity: identities.remove(&waiting.id).unwrap(),
                expected_sab_priority: None,
            },
        ],
        Arc::clone(&snapshot_progress),
    );

    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 2);
    assert_eq!(
        engine
            .get_transfer(&urgent.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TransferState::Downloading
    );
    assert_eq!(
        engine
            .get_transfer(&waiting.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TransferState::Queued
    );

    // While bg holds the single provider connection in BODY <bg-2@test>, urgent acquires a
    // second global network_slots permit and active_articles count while waiting on the server
    // semaphore. Mock active_bodies remains 1 despite 2 overlapping jobs.
    timeout(Duration::from_secs(5), async {
        loop {
            let jobs = engine.inner.jobs.read().await;
            let bg_active = jobs[&bg.id].active_articles[0].load(Ordering::SeqCst);
            let urgent_active = jobs[&urgent.id].active_articles[0].load(Ordering::SeqCst);
            let used_slots =
                MAX_IN_FLIGHT_SEGMENTS - engine.inner.network_slots.available_permits();
            if bg_active == 1 && urgent_active == 1 && used_slots == 2 {
                break;
            }
            drop(jobs);
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let overlap_network_slots =
        MAX_IN_FLIGHT_SEGMENTS - engine.inner.network_slots.available_permits();
    assert_eq!(overlap_network_slots, 2);
    assert!(overlap_network_slots <= MAX_IN_FLIGHT_SEGMENTS);
    assert_eq!(engine.inner.servers[0].semaphore.available_permits(), 0);
    assert_eq!(active_bodies.load(Ordering::SeqCst), 1);
    assert_eq!(peak_active_bodies.load(Ordering::SeqCst), 1);

    timeout(Duration::from_secs(2), async {
        while !snapshot_progress
            .saw_downloading_pair
            .load(Ordering::SeqCst)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // Shared admission: playback preempts queued UsenetProcessing work.
    let active_proc = admission
        .try_acquire(AdmissionKind::UsenetProcessing)
        .unwrap();
    let proc_waiter = tokio::spawn({
        let admission = admission.clone();
        async move { admission.acquire(AdmissionKind::UsenetProcessing).await }
    });
    timeout(Duration::from_secs(2), async {
        while admission.snapshot().heavy_waiting < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let playback_started = Instant::now();
    let playback_task = tokio::spawn({
        let admission = admission.clone();
        async move { admission.acquire_ffmpeg().await }
    });
    timeout(Duration::from_secs(2), async {
        while admission.snapshot().heavy_waiting < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(active_proc);
    let playback_permit = timeout(Duration::from_secs(2), playback_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let playback_wait_us = playback_started.elapsed().as_micros() as u64;
    assert!(playback_wait_us < 2_000_000);
    assert_eq!(admission.snapshot().heavy_waiting, 1);
    drop(playback_permit);
    let proc_permit = timeout(Duration::from_secs(2), proc_waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(proc_permit);

    // Hold SQLite actor across bg-2@test checkpoint, count peak article permits, then cancel.
    let (peak_article_permits, actor_queue_delay_us, cancel_latency_us) = {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (gate_tx, gate_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let db_hold = db.clone();
        let holder = tokio::spawn(async move {
            db_hold
                .with_conn(move |_conn| {
                    let _ = entered_tx.send(());
                    gate_rx.recv_timeout(Duration::from_secs(5)).map_err(|e| {
                        MonarrError::Database(format!("sqlite holder gate failed: {e}"))
                    })
                })
                .await
        });
        timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();

        let (probe_started_tx, probe_started_rx) = tokio::sync::oneshot::channel::<Instant>();
        let probe = db.with_conn(move |conn| {
            let _ = probe_started_tx.send(Instant::now());
            conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                .map_err(|e| MonarrError::Database(format!("sqlite probe failed: {e}")))
        });
        tokio::pin!(probe);
        let probe_queued_at = Instant::now();
        tokio::select! {
            biased;
            res = &mut probe => panic!("sqlite probe ran before holder released actor: {res:?}"),
            _ = tokio::task::yield_now() => {}
        }

        allow_seg2_tx.send(()).unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                let bytes_written = tokio::fs::read(&part)
                    .await
                    .is_ok_and(|bytes| bytes == b"headtail");
                if bytes_written && engine.inner.jobs.try_read().is_err() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        timeout(Duration::from_secs(5), urgent_req_rx)
            .await
            .unwrap()
            .unwrap();

        let peak_article_permits =
            MAX_IN_FLIGHT_SEGMENTS - engine.inner.network_slots.available_permits();
        assert_eq!(peak_article_permits, 2);
        assert!(peak_article_permits <= MAX_IN_FLIGHT_SEGMENTS);
        assert_eq!(peak_active_bodies.load(Ordering::SeqCst), 1);

        let cancel_started = Instant::now();
        cancel.cancel();
        gate_tx.send(()).unwrap();
        timeout(Duration::from_secs(5), holder)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            timeout(Duration::from_secs(5), &mut probe)
                .await
                .unwrap()
                .unwrap(),
            1
        );
        let probe_started_at = timeout(Duration::from_secs(5), probe_started_rx)
            .await
            .unwrap()
            .unwrap();
        let actor_queue_delay_us = probe_started_at
            .saturating_duration_since(probe_queued_at)
            .as_micros() as u64;
        while let Some(res) = timeout(Duration::from_secs(5), workers.join_next())
            .await
            .unwrap()
        {
            res.unwrap();
        }
        drop(allow_urgent_tx);
        wait_active_bodies_zero(&active_bodies).await;
        let cancel_latency_us = cancel_started.elapsed().as_micros() as u64;
        (
            peak_article_permits,
            actor_queue_delay_us,
            cancel_latency_us,
        )
    };
    assert!(cancel_latency_us < 5_000_000);
    timeout(Duration::from_secs(2), async {
        while !snapshot_progress
            .saw_post_cancel_queued
            .load(Ordering::SeqCst)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let poller_cancel_started = Instant::now();
    poll_cancel.cancel();
    timeout(Duration::from_secs(2), poller_handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let poller_cancel_latency_us = poller_cancel_started.elapsed().as_micros() as u64;
    assert!(poller_cancel_latency_us < 2_000_000);
    let snapshot_report = timeout(Duration::from_secs(2), verifier_handle)
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot_report.snapshot_count > 0);
    assert!(snapshot_report.max_snapshot_us < 5_000_000);
    assert!(snapshot_report.saw_downloading_pair);
    assert!(snapshot_report.saw_post_cancel_queued);
    assert!(snapshot_report.active_article_peak >= 1);
    assert!(snapshot_report.active_article_peak <= MAX_IN_FLIGHT_SEGMENTS);
    assert_eq!(
        engine.inner.network_slots.available_permits(),
        MAX_IN_FLIGHT_SEGMENTS
    );
    assert_eq!(engine.inner.servers[0].semaphore.available_permits(), 1);
    assert_eq!(
        engine.inner.jobs.read().await[&bg.id].active_articles[0].load(Ordering::SeqCst),
        0
    );
    assert_eq!(
        engine.inner.jobs.read().await[&urgent.id].active_articles[0].load(Ordering::SeqCst),
        0
    );
    assert_eq!(
        engine.inner.jobs.read().await[&waiting.id].active_articles[0].load(Ordering::SeqCst),
        0
    );
    assert_eq!(active_bodies.load(Ordering::SeqCst), 0);
    assert_eq!(admission.snapshot().heavy_available, 1);
    assert_eq!(admission.snapshot().ffmpeg_available, 1);
    assert_eq!(bg1_calls.load(Ordering::SeqCst), 1);
    assert_eq!(bg2_calls.load(Ordering::SeqCst), 1);
    assert_eq!(urgent_calls.load(Ordering::SeqCst), 1);
    assert_eq!(wait_calls.load(Ordering::SeqCst), 0);
    assert_eq!(bg1_completed.load(Ordering::SeqCst), 1);
    assert_eq!(bg2_completed.load(Ordering::SeqCst), 1);
    assert_eq!(urgent_completed.load(Ordering::SeqCst), 0);
    assert_eq!(wait_completed.load(Ordering::SeqCst), 0);
    let calls_before_reopen = total_calls.load(Ordering::SeqCst);
    assert_eq!(calls_before_reopen, 3);
    assert_eq!(total_completed.load(Ordering::SeqCst), 2);
    drop(engine);
    drop(db);

    // Reopen from durable state: no repeated completed article, all permits restored.
    let db = Database::open(&path).unwrap();
    let engine = UsenetEngine::new_with_db(cfg, db.clone()).with_admission(admission.clone());
    engine.ensure_jobs_loaded().await.unwrap();
    let reopened = engine.get_transfer(&bg.id).await.unwrap().unwrap();
    assert_eq!(reopened.state, TransferState::Queued);
    assert_eq!(reopened.downloaded_bytes, 8);
    assert!(matches!(
        db.usenet_import(&bg.id).await.unwrap(),
        UsenetImport::Pending
    ));
    let urgent_reopened = engine.get_transfer(&urgent.id).await.unwrap().unwrap();
    assert_eq!(urgent_reopened.state, TransferState::Queued);
    assert_eq!(urgent_reopened.downloaded_bytes, 0);
    assert!(matches!(
        db.usenet_import(&urgent.id).await.unwrap(),
        UsenetImport::Pending
    ));
    let waiting_reopened = engine.get_transfer(&waiting.id).await.unwrap().unwrap();
    assert_eq!(waiting_reopened.state, TransferState::Queued);
    assert_eq!(waiting_reopened.downloaded_bytes, 0);
    assert!(matches!(
        db.usenet_import(&waiting.id).await.unwrap(),
        UsenetImport::Pending
    ));
    assert_eq!(
        engine.group_schedule(&urgent.id).await.unwrap().priority,
        10
    );

    let cancel = CancellationToken::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 2);
    assert_eq!(
        engine
            .get_transfer(&waiting.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TransferState::Queued
    );
    while let Some(res) = timeout(Duration::from_secs(5), workers.join_next())
        .await
        .unwrap()
    {
        res.unwrap();
    }
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 1);
    while let Some(res) = timeout(Duration::from_secs(5), workers.join_next())
        .await
        .unwrap()
    {
        res.unwrap();
    }
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert!(workers.is_empty());
    wait_active_bodies_zero(&active_bodies).await;

    assert_eq!(bg1_calls.load(Ordering::SeqCst), 1);
    assert_eq!(bg2_calls.load(Ordering::SeqCst), 1);
    assert_eq!(wait_calls.load(Ordering::SeqCst), 1);
    assert_eq!(urgent_calls.load(Ordering::SeqCst), 2);
    assert_eq!(bg1_completed.load(Ordering::SeqCst), 1);
    assert_eq!(bg2_completed.load(Ordering::SeqCst), 1);
    assert_eq!(wait_completed.load(Ordering::SeqCst), 1);
    assert_eq!(urgent_completed.load(Ordering::SeqCst), 1);
    let total_calls_after_reopen = total_calls.load(Ordering::SeqCst);
    assert_eq!(total_calls_after_reopen, calls_before_reopen + 2);
    assert_eq!(total_completed.load(Ordering::SeqCst), 4);
    assert_eq!(peak_active_bodies.load(Ordering::SeqCst), 1);
    assert_eq!(active_bodies.load(Ordering::SeqCst), 0);
    let UsenetImport::Ready(done) = db.usenet_import(&bg.id).await.unwrap() else {
        panic!("expected ready import manifest after reopen");
    };
    assert_eq!(
        tokio::fs::read(&done.files[0].path).await.unwrap(),
        b"headtail"
    );
    assert!(!part.exists());
    for id in [&urgent.id, &waiting.id] {
        assert_eq!(
            engine.get_transfer(id).await.unwrap().unwrap().state,
            TransferState::Completed
        );
    }
    assert_eq!(
        engine.inner.network_slots.available_permits(),
        MAX_IN_FLIGHT_SEGMENTS
    );
    assert_eq!(engine.inner.servers[0].semaphore.available_permits(), 1);
    for id in [&bg.id, &urgent.id, &waiting.id] {
        assert_eq!(
            engine.inner.jobs.read().await[id].active_articles[0].load(Ordering::SeqCst),
            0
        );
    }
    assert_eq!(admission.snapshot().heavy_available, 1);
    assert_eq!(admission.snapshot().ffmpeg_available, 1);
    eprintln!(
        "scheduler urgent checkpoint playback reopen overlap_network_slots={overlap_network_slots} \
         peak_article_permits={peak_article_permits} peak_active_bodies={} \
         calls_before_reopen={calls_before_reopen} total_calls={total_calls_after_reopen} \
         playback_wait_us={playback_wait_us} actor_queue_delay_us={actor_queue_delay_us} \
         cancel_latency_us={cancel_latency_us} snapshot_count={} max_snapshot_us={} \
         snapshot_active_article_peak={} slot_cap={MAX_IN_FLIGHT_SEGMENTS} \
         poller_cancel_latency_us={poller_cancel_latency_us}",
        peak_active_bodies.load(Ordering::SeqCst),
        snapshot_report.snapshot_count,
        snapshot_report.max_snapshot_us,
        snapshot_report.active_article_peak,
    );
    stop.cancel();
}

#[tokio::test]
async fn scheduler_readonly_queue_snapshots_are_consistent_and_cancel_immediately() {
    use monarr_core::config::UsenetQueueDriver;
    use monarr_core::UsenetQueueCommand;

    let dir = tempdir().unwrap();
    let path = dir.path().join("readonly-snapshots.db");
    let (port, _, _, stop) = spawn_mock_nntp_server(article(), None).await;
    let db = Database::open(&path).unwrap();
    let cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![server(port, 0)],
        max_active_downloads: 1,
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg, db.clone());
    let blocked = engine.inner.servers[0].semaphore.acquire().await.unwrap();
    let first = engine
        .add_transfer(single("first", true, false))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    // Dispatch `first` before queueing `second`: both use `at_front = true`, which orders
    // newer `added_at` ahead of older if both are queued before the first dispatch pass.
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 1);
    timeout(Duration::from_secs(2), async {
        while engine.inner.jobs.read().await[&first.id].active_articles[0].load(Ordering::SeqCst)
            != 1
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let second = engine
        .add_transfer(single("second", true, false))
        .await
        .unwrap();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 1);
    let mut identities: BTreeMap<String, monarr_db::UsenetQueueIdentity> = db
        .native_queue_identities(monarr_db::UsenetQueueLookup::Hashes(vec![
            first.id.clone(),
            second.id.clone(),
        ]))
        .await
        .unwrap()
        .into_iter()
        .map(|id| (id.info_hash.clone(), id))
        .collect();
    assert_eq!(identities.len(), 2);

    let scope = readonly_queue_scope();
    assert!(matches!(
        engine
            .queue_command(
                UsenetQueueDriver::Sabnzbd,
                UsenetQueueCommand::SabPriority {
                    id: identities[&second.id].id,
                    priority: 1,
                },
                &scope,
            )
            .await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        engine
            .queue_command(
                UsenetQueueDriver::Nzbget,
                UsenetQueueCommand::GroupSetPriority {
                    id: identities[&second.id].id,
                    priority: 1,
                },
                &scope,
            )
            .await,
        Err(MonarrError::Policy(_))
    ));

    let poll_cancel = CancellationToken::new();
    let (snapshot_tx, snapshot_rx) = tokio::sync::mpsc::channel::<QueueSnapshotSample>(32);
    let snapshot_progress = Arc::new(QueueSnapshotProgress::default());
    let poller_handle =
        spawn_readonly_queue_poller(engine.clone(), poll_cancel.clone(), snapshot_tx);
    let verifier_handle = spawn_queue_snapshot_verifier(
        snapshot_rx,
        vec![
            ExpectedQueueJob {
                role: "first",
                identity: identities.remove(&first.id).unwrap(),
                expected_sab_priority: None,
            },
            ExpectedQueueJob {
                role: "waiting",
                identity: identities.remove(&second.id).unwrap(),
                expected_sab_priority: None,
            },
        ],
        Arc::clone(&snapshot_progress),
    );

    timeout(Duration::from_secs(2), async {
        while snapshot_progress.snapshots_seen.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    cancel.cancel();
    while let Some(res) = timeout(Duration::from_secs(2), workers.join_next())
        .await
        .unwrap()
    {
        res.unwrap();
    }
    let poller_cancel_started = Instant::now();
    poll_cancel.cancel();
    timeout(Duration::from_secs(2), poller_handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(poller_cancel_started.elapsed() < Duration::from_secs(2));
    let report = timeout(Duration::from_secs(2), verifier_handle)
        .await
        .unwrap()
        .unwrap();
    assert!(report.snapshot_count >= 2);
    assert_eq!(report.active_article_peak, 1);
    assert!(report.active_article_peak <= MAX_IN_FLIGHT_SEGMENTS);

    drop(blocked);
    assert_eq!(
        engine.inner.network_slots.available_permits(),
        MAX_IN_FLIGHT_SEGMENTS
    );
    assert_eq!(engine.inner.servers[0].semaphore.available_permits(), 1);
    stop.cancel();
}

#[tokio::test]
async fn scheduler_queue_snapshot_verifier_and_poller_cancel_under_backpressure() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("poller-backpressure.db");
    let db = Database::open(&path).unwrap();
    let cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        max_active_downloads: 2,
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg, db.clone());
    let bg = engine
        .add_transfer(single("bg", true, false))
        .await
        .unwrap();
    let urgent = engine
        .add_transfer(single("urgent", true, false))
        .await
        .unwrap();
    engine
        .set_group_schedule(&urgent.id, urgent.added_at, 10, None)
        .await
        .unwrap();

    let mut identities: BTreeMap<String, monarr_db::UsenetQueueIdentity> = db
        .native_queue_identities(monarr_db::UsenetQueueLookup::Hashes(vec![
            bg.id.clone(),
            urgent.id.clone(),
        ]))
        .await
        .unwrap()
        .into_iter()
        .map(|id| (id.info_hash.clone(), id))
        .collect();
    let bg_id = identities.remove(&bg.id).unwrap();
    let urgent_id = identities.remove(&urgent.id).unwrap();
    let bg_num = bg_id.id;
    let bg_marker = bg_id.marker.clone();
    let urgent_num = urgent_id.id;
    let urgent_marker = urgent_id.marker.clone();

    let make_sample = |bg_downloading: bool, urgent_downloading: bool| {
        let sab_status = |active: bool| if active { "Downloading" } else { "Queued" };
        let nzb_status = |active: bool| if active { "DOWNLOADING" } else { "QUEUED" };
        QueueSnapshotSample {
            elapsed_us: 100,
            sab: serde_json::json!({
                "queue": {
                    "noofslots": 2,
                    "slots": [
                        {
                            "nzo_id": format!("SABnzbd_nzo_{urgent_num}"),
                            "filename": format!("monarr_{urgent_marker}"),
                            "status": sab_status(urgent_downloading),
                            "priority": 10,
                        },
                        {
                            "nzo_id": format!("SABnzbd_nzo_{bg_num}"),
                            "filename": format!("monarr_{bg_marker}"),
                            "status": sab_status(bg_downloading),
                        }
                    ]
                }
            }),
            nzb: serde_json::json!({
                "result": [
                    {
                        "NZBID": urgent_num,
                        "NZBName": format!("monarr_{urgent_marker}"),
                        "Status": nzb_status(urgent_downloading),
                        "ActiveDownloads": usize::from(urgent_downloading),
                    },
                    {
                        "NZBID": bg_num,
                        "NZBName": format!("monarr_{bg_marker}"),
                        "Status": nzb_status(bg_downloading),
                        "ActiveDownloads": usize::from(bg_downloading),
                    }
                ]
            }),
        }
    };

    let expected = vec![
        ExpectedQueueJob {
            role: "bg",
            identity: bg_id,
            expected_sab_priority: None,
        },
        ExpectedQueueJob {
            role: "urgent",
            identity: urgent_id,
            expected_sab_priority: Some(10),
        },
    ];
    let mut report = QueueSnapshotReport::default();
    // Startup queued snapshot before overlap must not satisfy saw_post_cancel_queued.
    verify_queue_snapshot(&make_sample(false, false), &expected, &mut report);
    assert!(!report.saw_downloading_pair);
    assert!(!report.saw_post_cancel_queued);

    verify_queue_snapshot(&make_sample(true, true), &expected, &mut report);
    assert!(report.saw_downloading_pair);
    assert!(!report.saw_post_cancel_queued);

    verify_queue_snapshot(&make_sample(false, false), &expected, &mut report);
    assert!(report.saw_post_cancel_queued);
    assert_eq!(report.active_article_peak, 2);

    // Poller must cancel promptly even when the snapshot channel is full and undrained.
    let poll_cancel = CancellationToken::new();
    let (snapshot_tx, _snapshot_rx) = tokio::sync::mpsc::channel::<QueueSnapshotSample>(1);
    let poller_handle =
        spawn_readonly_queue_poller(engine.clone(), poll_cancel.clone(), snapshot_tx.clone());
    timeout(Duration::from_secs(2), async {
        while snapshot_tx.capacity() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let cancel_started = Instant::now();
    poll_cancel.cancel();
    timeout(Duration::from_secs(2), poller_handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(cancel_started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn scheduler_at_front_competing_groups_dispatch_front_winner_deterministically() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("at-front-winner.db");
    let (port, _, _, stop) = spawn_mock_nntp_server(article(), None).await;
    let db = Database::open(&path).unwrap();
    let cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![server(port, 0)],
        max_active_downloads: 1,
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg, db);
    let first = engine
        .add_transfer(single("first", true, false))
        .await
        .unwrap();
    let second = engine
        .add_transfer(single("second", true, false))
        .await
        .unwrap();

    let (winner, loser) = if (std::cmp::Reverse(first.added_at), first.id.as_str())
        <= (std::cmp::Reverse(second.added_at), second.id.as_str())
    {
        (&first, &second)
    } else {
        (&second, &first)
    };

    let blocked = engine.inner.servers[0].semaphore.acquire().await.unwrap();
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 1);
    assert_eq!(
        engine
            .get_transfer(&winner.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TransferState::Downloading
    );
    assert_eq!(
        engine.get_transfer(&loser.id).await.unwrap().unwrap().state,
        TransferState::Queued
    );
    timeout(Duration::from_secs(2), async {
        while engine.inner.jobs.read().await[&winner.id].active_articles[0].load(Ordering::SeqCst)
            != 1
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        engine.inner.jobs.read().await[&loser.id].active_articles[0].load(Ordering::SeqCst),
        0
    );

    cancel.cancel();
    while let Some(res) = timeout(Duration::from_secs(2), workers.join_next())
        .await
        .unwrap()
    {
        res.unwrap();
    }
    drop(blocked);
    assert_eq!(
        engine.inner.network_slots.available_permits(),
        MAX_IN_FLIGHT_SEGMENTS
    );
    assert_eq!(engine.inner.servers[0].semaphore.available_permits(), 1);
    stop.cancel();
}

#[tokio::test]
async fn scheduler_promotion_checkpoint_replays_across_two_restarts_without_second_extraction() {
    use monarr_db::UsenetImport;
    use serde_json::json;

    let dir = tempdir().unwrap();
    let path = dir.path().join("promo-replay.db");
    let (port, calls, _, stop) = spawn_mock_nntp_server(ArticleMap::new(), None).await;
    let mut cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![server(port, 0)],
        verify_par2: false,
        ..Default::default()
    };
    cfg.processing.enabled = true;
    // Point worker_dir at a nonexistent path so any attempted second extraction
    // would fail closed immediately.
    cfg.processing.worker_dir = Some(dir.path().join("missing-worker-dir"));

    let nzb = make_nzb("packed.zip", &[(1, 4, "p@test")]);
    let payload = b"verified-episode";
    let expected_digest = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(payload))
    };

    let job_id = {
        let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
        let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(nzb.clone()));
        req.paused = true;
        let info = engine.add_transfer(req).await.unwrap();
        let mut jobs = engine.inner.jobs.write().await;
        let rec = jobs.get_mut(&info.id).unwrap();
        let raw_path = rec.info.save_path.join("packed.zip");
        std::fs::write(&raw_path, b"raw!").unwrap();
        let stage = rec.info.save_path.join(".stage-replay1");
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join("clip.mkv"), payload).unwrap();

        let promotion: processing::Promotion = serde_json::from_value(json!({
            "staging": ".stage-replay1",
            "output": "verified-0123456789abcdef",
            "files": [["clip.mkv", payload.len(), expected_digest]],
            "parity_checked": true,
            "unpacked": true,
            "provenance": {
                "par2_helper": "monarr-par2",
                "archive_helpers": ["monarr-archive"],
                "repaired": true,
                "verify_ms": 4,
                "repair_ms": 9,
                "extract_ms": 15
            }
        }))
        .unwrap();
        rec.file_states[0].sanitized_name = Some("packed.zip".into());
        rec.file_states[0].expected_size = 4;
        rec.file_states[0].downloaded_bytes = 4;
        rec.file_states[0].completed_segments = 1;
        rec.file_states[0].finalized = true;
        rec.completed_segments.insert((0, 0));
        rec.promotion = Some(promotion);
        rec.info.state = TransferState::Queued;
        rec.info.client_state = Some("publishing".into());
        checkpoint(&engine.inner, rec).await.unwrap();
        info.id
    };

    // Restart 1: publishes directly from the persisted Promotion checkpoint
    // without invoking prepare_with_passwords or fetching any articles.
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    {
        let db = Database::open(&path).unwrap();
        let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
        engine.ensure_jobs_loaded().await.unwrap();
        engine.dispatch_queued_jobs(&cancel, &mut workers).await;
        timeout(Duration::from_secs(5), workers.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let done = engine.get_transfer(&job_id).await.unwrap().unwrap();
        assert_eq!(done.state, TransferState::Completed);
        assert_eq!(done.client_state.as_deref(), Some("verified"));
        assert_eq!(done.files.len(), 1);
        assert_eq!(std::fs::read(&done.files[0].path).unwrap(), payload);
        assert!(matches!(
            db.usenet_import(&job_id).await.unwrap(),
            UsenetImport::Ready(_)
        ));
        let jobs = engine.inner.jobs.read().await;
        let prov = jobs[&job_id]
            .promotion
            .as_ref()
            .unwrap()
            .provenance
            .as_ref()
            .unwrap();
        assert_eq!(prov.par2_helper.as_deref(), Some("monarr-par2"));
        assert_eq!(prov.archive_helpers, vec!["monarr-archive"]);
        assert!(prov.repaired);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Restart 2: reopened engine preserves completed manifest with zero fetches or re-extraction.
    {
        let db = Database::open(&path).unwrap();
        let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
        engine.ensure_jobs_loaded().await.unwrap();
        engine.dispatch_queued_jobs(&cancel, &mut workers).await;
        assert!(workers.is_empty());
        let done = engine.get_transfer(&job_id).await.unwrap().unwrap();
        assert_eq!(done.state, TransferState::Completed);
        assert_eq!(done.client_state.as_deref(), Some("verified"));
        assert!(matches!(
            db.usenet_import(&job_id).await.unwrap(),
            UsenetImport::Ready(_)
        ));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Corrupt control: mutating a staged file before reopen fails closed and publishes nothing.
    let bad_path = dir.path().join("promo-corrupt.db");
    let bad_id = {
        let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&bad_path).unwrap());
        let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(nzb));
        req.paused = true;
        let info = engine.add_transfer(req).await.unwrap();
        let mut jobs = engine.inner.jobs.write().await;
        let rec = jobs.get_mut(&info.id).unwrap();
        std::fs::write(rec.info.save_path.join("packed.zip"), b"raw!").unwrap();
        let stage = rec.info.save_path.join(".stage-corrupt");
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join("clip.mkv"), b"tampered-episode").unwrap();
        let promotion: processing::Promotion = serde_json::from_value(json!({
            "staging": ".stage-corrupt",
            "output": "verified-fedcba9876543210",
            "files": [["clip.mkv", payload.len(), expected_digest]],
            "parity_checked": true,
            "unpacked": true
        }))
        .unwrap();
        rec.file_states[0].sanitized_name = Some("packed.zip".into());
        rec.file_states[0].expected_size = 4;
        rec.file_states[0].downloaded_bytes = 4;
        rec.file_states[0].completed_segments = 1;
        rec.file_states[0].finalized = true;
        rec.completed_segments.insert((0, 0));
        rec.promotion = Some(promotion);
        rec.info.state = TransferState::Queued;
        rec.info.client_state = Some("publishing".into());
        checkpoint(&engine.inner, rec).await.unwrap();
        info.id
    };
    {
        let db = Database::open(&bad_path).unwrap();
        let engine = UsenetEngine::new_with_db(cfg, db.clone());
        engine.ensure_jobs_loaded().await.unwrap();
        engine.dispatch_queued_jobs(&cancel, &mut workers).await;
        timeout(Duration::from_secs(5), workers.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let held = engine.get_transfer(&bad_id).await.unwrap().unwrap();
        assert_ne!(held.state, TransferState::Completed);
        assert!(!matches!(
            db.usenet_import(&bad_id).await.unwrap(),
            UsenetImport::Ready(_)
        ));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    stop.cancel();
}

#[cfg(unix)]
#[tokio::test]
async fn scheduler_disk_headroom_pause_and_two_restart_checkpoint_recovery_never_refetches() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("headroom-two-restarts.db");
    let seg1 = make_yenc_part("show.mkv", 12, 1, 3, 1, b"AAAA");
    let seg2 = make_yenc_part("show.mkv", 12, 2, 3, 5, b"BBBB");
    let seg3 = make_yenc_part("show.mkv", 12, 3, 3, 9, b"CCCC");
    let nzb = make_nzb(
        "show",
        &[(1, 4, "s1@test"), (2, 4, "s2@test"), (3, 4, "s3@test")],
    );

    // Phase 1: Serve only segment 1 so it commits to SQLite article journal, then job fails on missing s2/s3.
    let (p1, calls1, _, stop1) =
        spawn_mock_nntp_server(ArticleMap::from([("s1@test".into(), seg1)]), None).await;
    let mut cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![server(p1, 0)],
        verify_par2: false,
        ..Default::default()
    };
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    let job_id = {
        let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
        let job = engine
            .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
                nzb,
            )))
            .await
            .unwrap();
        engine.dispatch_queued_jobs(&cancel, &mut workers).await;
        timeout(Duration::from_secs(5), workers.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let after_p1 = engine.get_transfer(&job.id).await.unwrap().unwrap();
        assert_eq!(after_p1.downloaded_bytes, 4);
        assert_eq!(after_p1.state, TransferState::Error);
        // Re-queue for recovery after transient outage.
        engine
            .control_transfer(&job.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        job.id
    };
    assert_eq!(calls1.load(Ordering::SeqCst), 2);
    stop1.cancel();

    // Restart 1: Disk headroom drops below min_free_space_bytes -> dispatch blocks with zero BODY fetches.
    let (p2, calls2, _, stop2) = spawn_mock_nntp_server(
        ArticleMap::from([("s2@test".into(), seg2), ("s3@test".into(), seg3)]),
        None,
    )
    .await;
    cfg.servers = vec![server(p2, 0)];
    cfg.min_free_space_bytes = Some(u64::MAX);
    {
        let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
        engine.ensure_jobs_loaded().await.unwrap();
        engine.dispatch_queued_jobs(&cancel, &mut workers).await;
        assert!(workers.is_empty());
        let sched = engine.group_schedule(&job_id).await.unwrap();
        assert!(sched.space_blocked);
        assert_eq!(sched.state, TransferState::Queued);
        assert_eq!(
            engine
                .get_transfer(&job_id)
                .await
                .unwrap()
                .unwrap()
                .downloaded_bytes,
            4
        );
    }
    assert_eq!(calls2.load(Ordering::SeqCst), 0);

    // Restart 2: Still under low disk headroom -> remains blocked with zero BODY fetches,
    // then once headroom recovers, fetches ONLY s2 and s3 (never s1).
    {
        let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
        engine.ensure_jobs_loaded().await.unwrap();
        engine.dispatch_queued_jobs(&cancel, &mut workers).await;
        assert!(workers.is_empty());
        assert!(engine.group_schedule(&job_id).await.unwrap().space_blocked);
    }
    assert_eq!(calls2.load(Ordering::SeqCst), 0);

    cfg.min_free_space_bytes = Some(0);
    {
        let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
        engine.ensure_jobs_loaded().await.unwrap();
        engine.dispatch_queued_jobs(&cancel, &mut workers).await;
        timeout(Duration::from_secs(5), workers.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let done = engine.get_transfer(&job_id).await.unwrap().unwrap();
        assert_eq!(done.state, TransferState::Completed);
        assert_eq!(std::fs::read(&done.files[0].path).unwrap(), b"AAAABBBBCCCC");
        assert!(!engine.group_schedule(&job_id).await.unwrap().space_blocked);
    }
    assert_eq!(calls2.load(Ordering::SeqCst), 2);
    stop2.cancel();
}

#[tokio::test]
async fn scheduler_provider_utc_quota_failover_persists_across_restart_and_rolls_over() {
    use chrono::TimeZone;
    use providers::{download_and_decode_segment_with_quotas, ProviderQuotaPolicy, QuotaWindow};

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("utc-provider-failover.db");
    let seg1 = make_yenc_part("ep.mkv", 8, 1, 2, 1, b"head");
    let seg2 = make_yenc_part("ep.mkv", 8, 2, 2, 5, b"tail");
    let w1 = seg1.len() as u64 + 3;
    let w2 = seg2.len() as u64 + 3;

    let (p_port, p_calls, _, stop_p) = spawn_mock_nntp_server(
        ArticleMap::from([
            ("u1@test".into(), seg1.clone()),
            ("u2@test".into(), seg2.clone()),
        ]),
        None,
    )
    .await;
    let (f_port, f_calls, _, stop_f) = spawn_mock_nntp_server(
        ArticleMap::from([("u1@test".into(), seg1), ("u2@test".into(), seg2)]),
        None,
    )
    .await;

    let mut primary = server(p_port, 0);
    primary.name = "primary-daily".into();
    let mut fill = server(f_port, 1);
    fill.name = "fill-monthly".into();

    let policies = vec![
        ProviderQuotaPolicy {
            provider_name: "primary-daily".into(),
            window: QuotaWindow::Daily,
            limit_bytes: nntp::MAX_BODY_WIRE_BYTES,
        },
        ProviderQuotaPolicy {
            provider_name: "fill-monthly".into(),
            window: QuotaWindow::Monthly,
            limit_bytes: nntp::MAX_BODY_WIRE_BYTES * 2,
        },
    ];

    let day1 = Utc.with_ymd_and_hms(2026, 12, 13, 23, 50, 0).unwrap();
    let cancel = CancellationToken::new();

    // Run 1: primary serves u1 (leaving < 16 MiB remaining -> exhausted) and persists to SQLite.
    {
        let db = Database::open(&db_path).unwrap();
        let engine = UsenetEngine::new_with_db(
            UsenetConfig {
                servers: vec![primary.clone(), fill.clone()],
                ..Default::default()
            },
            db,
        );
        engine
            .set_provider_quota_policies(policies.clone())
            .await
            .unwrap();
        // A stale empty editor must not be able to clear the configured quotas.
        assert!(engine
            .replace_provider_quota_policies(vec![], Some(vec![]))
            .await
            .is_err());
        let r1 = download_and_decode_segment_with_quotas(
            &engine.inner.servers,
            &engine.inner.provider_quotas,
            0,
            0,
            "u1@test",
            Some(day1),
            &cancel,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r1.decoded.data, b"head");
        assert_eq!(p_calls.load(Ordering::SeqCst), 1);
        assert_eq!(f_calls.load(Ordering::SeqCst), 0);
        let st = engine
            .inner
            .provider_quotas
            .status_for("primary-daily", day1)
            .unwrap();
        assert!(st.exhausted);
        assert_eq!(st.used_bytes, w1);
    }

    // Reopen same UTC day: primary remains exhausted after restart -> u2 automatically fails over to fill.
    {
        let db = Database::open(&db_path).unwrap();
        let engine = UsenetEngine::new_with_db(
            UsenetConfig {
                servers: vec![primary.clone(), fill.clone()],
                ..Default::default()
            },
            db,
        );
        engine.ensure_jobs_loaded().await.unwrap();
        let st = engine
            .inner
            .provider_quotas
            .status_for("primary-daily", day1)
            .unwrap();
        assert!(st.exhausted);
        assert_eq!(st.used_bytes, w1);
        assert_eq!(st.reset_countdown_secs, 600);

        let r2 = download_and_decode_segment_with_quotas(
            &engine.inner.servers,
            &engine.inner.provider_quotas,
            0,
            1,
            "u2@test",
            Some(day1),
            &cancel,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r2.decoded.data, b"tail");
        assert_eq!(p_calls.load(Ordering::SeqCst), 1);
        assert_eq!(f_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            engine
                .inner
                .provider_quotas
                .status_for("fill-monthly", day1)
                .unwrap()
                .used_bytes,
            w2
        );
    }

    // Next UTC day (00:00:05Z): primary-daily rolls over cleanly and serves u1 again without touching fill.
    let day2 = Utc.with_ymd_and_hms(2026, 12, 14, 0, 0, 5).unwrap();
    {
        let db = Database::open(&db_path).unwrap();
        let engine = UsenetEngine::new_with_db(
            UsenetConfig {
                servers: vec![primary, fill],
                ..Default::default()
            },
            db,
        );
        engine.ensure_jobs_loaded().await.unwrap();
        assert!(
            !engine
                .inner
                .provider_quotas
                .status_for("primary-daily", day2)
                .unwrap()
                .exhausted
        );
        let r3 = download_and_decode_segment_with_quotas(
            &engine.inner.servers,
            &engine.inner.provider_quotas,
            0,
            0,
            "u1@test",
            Some(day2),
            &cancel,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r3.decoded.data, b"head");
        assert_eq!(p_calls.load(Ordering::SeqCst), 2);
        assert_eq!(f_calls.load(Ordering::SeqCst), 1);
    }
    stop_p.cancel();
    stop_f.cancel();
}

#[tokio::test]
async fn native_engine_enforces_live_provider_quotas_failover_and_autonomous_schedule_across_reopen(
) {
    use compat::{
        ProviderQuotaPolicy, QuotaWindow, RecurringScheduleRule, ScheduleAction, ScheduleDay,
    };

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("live-engine-policy.db");
    let raw_dir = dir.path().join("raw");

    let j1_s1 = make_yenc_part("job1.bin", 8, 1, 2, 1, b"HEAD");
    let j1_s2 = make_yenc_part("job1.bin", 8, 2, 2, 5, b"TAIL");
    let j2_s1 = make_yenc_part("job2.bin", 6, 1, 1, 1, b"REOPEN");
    let j3_s1 = make_yenc_part("job3.bin", 5, 1, 1, 1, b"SCHED");
    let j4_s1 = make_yenc_part("job4.bin", 6, 1, 1, 1, b"MANUAL");
    let primary_limit = nntp::MAX_BODY_WIRE_BYTES;

    let articles = ArticleMap::from([
        ("j1s1@live".into(), j1_s1),
        ("j1s2@live".into(), j1_s2),
        ("j2s1@live".into(), j2_s1),
        ("j3s1@live".into(), j3_s1),
        ("j4s1@live".into(), j4_s1),
    ]);
    let (p_port, p_calls, _, stop_p) = spawn_mock_nntp_server(articles.clone(), None).await;
    let (f_port, f_calls, _, stop_f) = spawn_mock_nntp_server(articles, None).await;

    let mut primary = server(p_port, 0);
    primary.name = "primary".into();
    primary.connections = 1;
    let mut fill = server(f_port, 1);
    fill.name = "fill".into();
    fill.connections = 1;

    let cfg = UsenetConfig {
        download_dir: raw_dir,
        verify_par2: false,
        max_active_downloads: 1,
        speed_limit_bytes_per_second: Some(5_000_000),
        servers: vec![primary, fill],
        ..Default::default()
    };

    let make_nzb = |subject: &str, segs: &[(&str, u32, u64)]| -> AddTransferRequest {
        let mut xml = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><nzb><file poster="p@test" subject="{subject}"><groups><group>alt.test</group></groups><segments>"#
        );
        for (id, num, bytes) in segs {
            xml.push_str(&format!(
                r#"<segment bytes="{bytes}" number="{num}">{id}</segment>"#
            ));
        }
        xml.push_str("</segments></file></nzb>");
        AddTransferRequest::from_source(TransferSource::NzbBytes(xml.into_bytes()))
    };

    let wait_completed = |engine: UsenetEngine, job_id: String| async move {
        timeout(Duration::from_secs(6), async {
            loop {
                if let Some(info) = engine.get_transfer(&job_id).await.unwrap() {
                    if info.state == TransferState::Completed {
                        return info;
                    }
                    assert_ne!(
                        info.state,
                        TransferState::Error,
                        "job {job_id} unexpectedly failed: {:?}",
                        info.tracker_status
                    );
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("timed out waiting for Usenet job completion")
    };

    // Phase (a): Live mid-job primary quota exhaustion & automatic failover to fill.
    {
        let db = Database::open(&db_path).unwrap();
        let engine = UsenetEngine::new_with_db(cfg.clone(), db);
        engine
            .set_provider_quota_policies(vec![
                ProviderQuotaPolicy {
                    provider_name: "primary".into(),
                    window: QuotaWindow::Daily,
                    limit_bytes: primary_limit,
                },
                ProviderQuotaPolicy {
                    provider_name: "fill".into(),
                    window: QuotaWindow::Monthly,
                    limit_bytes: nntp::MAX_BODY_WIRE_BYTES * 4,
                },
            ])
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let run_engine = engine.clone();
        let run_cancel = cancel.clone();
        let runner = tokio::spawn(async move { run_engine.run(run_cancel).await });

        let job1 = engine
            .add_transfer(make_nzb(
                "job1.bin",
                &[("j1s1@live", 1, 4), ("j1s2@live", 2, 4)],
            ))
            .await
            .unwrap();
        let done1 = wait_completed(engine.clone(), job1.id).await;
        assert_eq!(std::fs::read(&done1.files[0].path).unwrap(), b"HEADTAIL");
        assert_eq!(p_calls.load(Ordering::SeqCst), 1);
        assert_eq!(f_calls.load(Ordering::SeqCst), 1);

        cancel.cancel();
        runner.await.unwrap().unwrap();
    }

    // Reopen SQLite -> primary exhaustion persists across restart; Phase (b) autonomous schedule & dynamic pacer.
    let job4_id: String;
    {
        let db = Database::open(&db_path).unwrap();
        let engine = UsenetEngine::new_with_db(cfg.clone(), db);
        let cancel = CancellationToken::new();
        let run_engine = engine.clone();
        let run_cancel = cancel.clone();
        let runner = tokio::spawn(async move { run_engine.run(run_cancel).await });

        // Job 2 goes straight to fill without touching exhausted primary.
        let job2 = engine
            .add_transfer(make_nzb("job2.bin", &[("j2s1@live", 1, 6)]))
            .await
            .unwrap();
        let done2 = wait_completed(engine.clone(), job2.id).await;
        assert_eq!(std::fs::read(&done2.files[0].path).unwrap(), b"REOPEN");
        assert_eq!(p_calls.load(Ordering::SeqCst), 1);
        assert_eq!(f_calls.load(Ordering::SeqCst), 2);

        // Dynamic BodyPacer enforces min(base, scheduled) and preserves global base speed cap.
        let all_days = vec![
            ScheduleDay::Mon,
            ScheduleDay::Tue,
            ScheduleDay::Wed,
            ScheduleDay::Thu,
            ScheduleDay::Fri,
            ScheduleDay::Sat,
            ScheduleDay::Sun,
        ];
        engine
            .set_recurring_schedule(
                vec![RecurringScheduleRule {
                    id: "throttle-lower".into(),
                    days: all_days.clone(),
                    hour_utc: 0,
                    minute_utc: 0,
                    action: ScheduleAction::SpeedLimit {
                        bytes_per_second: 1_234_567,
                    },
                    enabled: true,
                }],
                Some(5_000_000),
                Utc::now(),
            )
            .await
            .unwrap();
        assert!(engine
            .replace_recurring_schedule(vec![], None, Utc::now(), Some((vec![], None)))
            .await
            .is_err());
        assert_eq!(engine.inner.pacer.current_rate(), Some(1_234_567));

        engine
            .set_recurring_schedule(
                vec![RecurringScheduleRule {
                    id: "throttle-higher-than-base".into(),
                    days: all_days,
                    hour_utc: 0,
                    minute_utc: 0,
                    action: ScheduleAction::SpeedLimit {
                        bytes_per_second: 9_000_000,
                    },
                    enabled: true,
                }],
                Some(5_000_000),
                Utc::now(),
            )
            .await
            .unwrap();
        assert_eq!(engine.inner.pacer.current_rate(), Some(5_000_000));

        // Autonomous 1-second timed pause blocks dispatch and auto-resumes WITHOUT caller polling status().
        engine
            .set_global_pause(true, Some(1), false, Utc::now())
            .await
            .unwrap();
        let job3 = engine
            .add_transfer(make_nzb("job3.bin", &[("j3s1@live", 1, 5)]))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            engine.get_transfer(&job3.id).await.unwrap().unwrap().state,
            TransferState::Queued
        );
        assert_eq!(f_calls.load(Ordering::SeqCst), 2);

        let done3 = wait_completed(engine.clone(), job3.id).await;
        assert_eq!(std::fs::read(&done3.files[0].path).unwrap(), b"SCHED");
        assert_eq!(engine.inner.pacer.current_rate(), Some(5_000_000));
        assert_eq!(p_calls.load(Ordering::SeqCst), 1);
        assert_eq!(f_calls.load(Ordering::SeqCst), 3);

        // Phase (c): Explicit manual pause survives autonomous timed-pause resume AND SQLite reopen.
        engine
            .set_global_pause(true, None, false, Utc::now())
            .await
            .unwrap();
        engine
            .set_global_pause(true, Some(1), false, Utc::now())
            .await
            .unwrap();
        let job4 = engine
            .add_transfer(make_nzb("job4.bin", &[("j4s1@live", 1, 6)]))
            .await
            .unwrap();
        job4_id = job4.id;

        // Wait past the 1s timed-pause expiry so engine.run() fires the autonomous transition tick.
        tokio::time::sleep(Duration::from_millis(1400)).await;
        assert_eq!(
            engine.get_transfer(&job4_id).await.unwrap().unwrap().state,
            TransferState::Queued
        );
        assert_eq!(f_calls.load(Ordering::SeqCst), 3);

        cancel.cancel();
        runner.await.unwrap().unwrap();
    }

    // Reopen SQLite again: manual pause persists across restart until explicit manual resume.
    {
        let db = Database::open(&db_path).unwrap();
        let engine = UsenetEngine::new_with_db(cfg, db);
        let cancel = CancellationToken::new();
        let run_engine = engine.clone();
        let run_cancel = cancel.clone();
        let runner = tokio::spawn(async move { run_engine.run(run_cancel).await });

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            engine.get_transfer(&job4_id).await.unwrap().unwrap().state,
            TransferState::Queued
        );
        assert_eq!(f_calls.load(Ordering::SeqCst), 3);

        engine
            .set_global_pause(false, None, true, Utc::now())
            .await
            .unwrap();
        let done4 = wait_completed(engine.clone(), job4_id).await;
        assert_eq!(std::fs::read(&done4.files[0].path).unwrap(), b"MANUAL");
        assert_eq!(p_calls.load(Ordering::SeqCst), 1);
        assert_eq!(f_calls.load(Ordering::SeqCst), 4);

        cancel.cancel();
        runner.await.unwrap().unwrap();
    }

    stop_p.cancel();
    stop_f.cancel();
}

#[tokio::test]
async fn overlapping_two_connection_provider_quota_charges_exact_per_attempt_wire_bytes_without_double_count_or_excess_admission(
) {
    use compat::{ProviderQuotaPolicy, QuotaWindow};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::{Barrier, Notify};

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("overlap-provider-quota.db");
    let raw_dir = dir.path().join("raw");

    let seg_a = make_yenc_part("overlap.bin", 16, 1, 2, 1, b"AAAA");
    let seg_b = make_yenc_part("overlap.bin", 16, 2, 2, 5, b"BBBBBBBBBBBB");
    let seg_c = make_yenc_part("after.bin", 4, 1, 1, 1, b"CCCC");
    let w_a = seg_a.len() as u64 + 3;
    let w_b = seg_b.len() as u64 + 3;
    assert_ne!(w_a, w_b, "seg_a and seg_b must have distinct wire sizes");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p_port = listener.local_addr().unwrap().port();
    let p_calls = Arc::new(AtomicUsize::new(0));
    let stop_p = CancellationToken::new();
    let both_in_body = Arc::new(Barrier::new(2));
    let release_a = Arc::new(Notify::new());

    {
        let calls = Arc::clone(&p_calls);
        let stop = stop_p.clone();
        let barrier = Arc::clone(&both_in_body);
        let rel_a = Arc::clone(&release_a);
        let a_bytes = seg_a.clone();
        let b_bytes = seg_b.clone();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = stop.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((socket, _)) = accepted else { break };
                let calls = Arc::clone(&calls);
                let conn_stop = stop.clone();
                let barrier = Arc::clone(&barrier);
                let rel_a = Arc::clone(&rel_a);
                let a_bytes = a_bytes.clone();
                let b_bytes = b_bytes.clone();
                tokio::spawn(async move {
                    let (r, mut w) = socket.into_split();
                    let mut lines = BufReader::new(r).lines();
                    let _ = w.write_all(b"200 Overlap NNTP ready\r\n").await;
                    let _ = w.flush().await;
                    loop {
                        let line = tokio::select! {
                            _ = conn_stop.cancelled() => break,
                            res = lines.next_line() => match res {
                                Ok(Some(l)) => l,
                                _ => break,
                            }
                        };
                        if let Some(rest) = line.strip_prefix("BODY ") {
                            let id = rest.trim().trim_start_matches('<').trim_end_matches('>');
                            calls.fetch_add(1, Ordering::SeqCst);
                            match id {
                                "seg_a@ov" => {
                                    // Synchronize with Socket B so BOTH connections are inside BODY simultaneously.
                                    barrier.wait().await;
                                    // Hold Socket A mid-BODY until Socket B has completely settled w_b.
                                    rel_a.notified().await;
                                    let _ = w.write_all(b"222 0 <seg_a@ov>\r\n").await;
                                    let _ = w.write_all(&a_bytes).await;
                                    let _ = w.write_all(b".\r\n").await;
                                    let _ = w.flush().await;
                                }
                                "seg_b@ov" => {
                                    barrier.wait().await;
                                    let _ = w.write_all(b"222 0 <seg_b@ov>\r\n").await;
                                    let _ = w.write_all(&b_bytes).await;
                                    let _ = w.write_all(b".\r\n").await;
                                    let _ = w.flush().await;
                                }
                                _ => {
                                    let _ = w.write_all(b"430 No such article\r\n").await;
                                    let _ = w.flush().await;
                                }
                            }
                        } else if line.eq_ignore_ascii_case("QUIT") {
                            let _ = w.write_all(b"205 Bye\r\n").await;
                            let _ = w.flush().await;
                            break;
                        }
                    }
                });
            }
        });
    }

    let (f_port, f_calls, _, stop_f) = spawn_mock_nntp_server(
        ArticleMap::from([
            ("seg_a@ov".into(), seg_a),
            ("seg_b@ov".into(), seg_b),
            ("seg_c@ov".into(), seg_c),
        ]),
        None,
    )
    .await;

    let mut primary = server(p_port, 0);
    primary.name = "primary".into();
    primary.connections = 2;
    let mut fill = server(f_port, 1);
    fill.name = "fill".into();
    fill.connections = 2;

    let cfg = UsenetConfig {
        download_dir: raw_dir,
        verify_par2: false,
        max_active_downloads: 1,
        servers: vec![primary, fill],
        ..Default::default()
    };

    let make_nzb = |subject: &str, segs: &[(&str, u32, u64)]| -> AddTransferRequest {
        let mut xml = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><nzb><file poster="p@test" subject="{subject}"><groups><group>alt.test</group></groups><segments>"#
        );
        for (id, num, bytes) in segs {
            xml.push_str(&format!(
                r#"<segment bytes="{bytes}" number="{num}">{id}</segment>"#
            ));
        }
        xml.push_str("</segments></file></nzb>");
        AddTransferRequest::from_source(TransferSource::NzbBytes(xml.into_bytes()))
    };

    // Run 1: Socket A and Socket B overlap on primary; Socket B settles w_b while Socket A is held mid-BODY.
    {
        let db = Database::open(&db_path).unwrap();
        let engine = UsenetEngine::new_with_db(cfg.clone(), db);
        engine
            .set_provider_quota_policies(vec![
                ProviderQuotaPolicy {
                    provider_name: "primary".into(),
                    window: QuotaWindow::Daily,
                    limit_bytes: nntp::MAX_BODY_WIRE_BYTES * 2,
                },
                ProviderQuotaPolicy {
                    provider_name: "fill".into(),
                    window: QuotaWindow::Daily,
                    limit_bytes: nntp::MAX_BODY_WIRE_BYTES * 4,
                },
            ])
            .await
            .unwrap();

        let cancel = CancellationToken::new();
        let run_engine = engine.clone();
        let run_cancel = cancel.clone();
        let runner = tokio::spawn(async move { run_engine.run(run_cancel).await });

        let job1 = engine
            .add_transfer(make_nzb(
                "overlap.bin",
                &[("seg_a@ov", 1, 4), ("seg_b@ov", 2, 12)],
            ))
            .await
            .unwrap();

        // Wait until Socket B has completely settled w_b while Socket A STILL holds its 16 MiB reservation.
        timeout(Duration::from_secs(5), async {
            loop {
                let st = engine
                    .inner
                    .provider_quotas
                    .status_for("primary", Utc::now())
                    .unwrap();
                if st.used_bytes == nntp::MAX_BODY_WIRE_BYTES + w_b {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("Socket B must settle w_b while Socket A is held mid-BODY");

        // Now release Socket A and wait for Job 1 completion.
        release_a.notify_one();
        let done1 = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(info) = engine.get_transfer(&job1.id).await.unwrap() {
                    if info.state == TransferState::Completed {
                        return info;
                    }
                    assert_ne!(
                        info.state,
                        TransferState::Error,
                        "{:?}",
                        info.tracker_status
                    );
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("Job 1 timed out");
        assert_eq!(
            std::fs::read(&done1.files[0].path).unwrap(),
            b"AAAABBBBBBBBBBBB"
        );
        assert_eq!(p_calls.load(Ordering::SeqCst), 2);
        assert_eq!(f_calls.load(Ordering::SeqCst), 0);

        let st = engine
            .inner
            .provider_quotas
            .status_for("primary", Utc::now())
            .unwrap();
        assert_eq!(
            st.used_bytes,
            w_a + w_b,
            "overlapping connections must charge exact w_a + w_b without double-counting"
        );

        cancel.cancel();
        runner.await.unwrap().unwrap();
    }

    // Run 2: Reopen from SQLite, verify w_a + w_b persisted, tighten primary to leave MAX_BODY_WIRE_BYTES - 1,
    // and confirm zero additional BODY requests reach primary while job2 completes on fill.
    {
        let db = Database::open(&db_path).unwrap();
        let engine = UsenetEngine::new_with_db(cfg, db);
        engine.ensure_jobs_loaded().await.unwrap();

        let reopened = engine
            .inner
            .provider_quotas
            .status_for("primary", Utc::now())
            .unwrap();
        assert_eq!(reopened.used_bytes, w_a + w_b);

        // Leave exactly MAX_BODY_WIRE_BYTES - 1 remaining (> 1 byte, < one 16 MiB BODY reservation).
        engine
            .set_provider_quota_policies(vec![
                ProviderQuotaPolicy {
                    provider_name: "primary".into(),
                    window: QuotaWindow::Daily,
                    limit_bytes: nntp::MAX_BODY_WIRE_BYTES + w_a + w_b - 1,
                },
                ProviderQuotaPolicy {
                    provider_name: "fill".into(),
                    window: QuotaWindow::Daily,
                    limit_bytes: nntp::MAX_BODY_WIRE_BYTES * 4,
                },
            ])
            .await
            .unwrap();
        let tightened = engine
            .inner
            .provider_quotas
            .status_for("primary", Utc::now())
            .unwrap();
        assert_eq!(tightened.remaining_bytes, nntp::MAX_BODY_WIRE_BYTES - 1);
        assert!(tightened.exhausted);

        let cancel = CancellationToken::new();
        let run_engine = engine.clone();
        let run_cancel = cancel.clone();
        let runner = tokio::spawn(async move { run_engine.run(run_cancel).await });

        let job2 = engine
            .add_transfer(make_nzb("after.bin", &[("seg_c@ov", 1, 4)]))
            .await
            .unwrap();
        let done2 = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(info) = engine.get_transfer(&job2.id).await.unwrap() {
                    if info.state == TransferState::Completed {
                        return info;
                    }
                    assert_ne!(
                        info.state,
                        TransferState::Error,
                        "{:?}",
                        info.tracker_status
                    );
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("Job 2 timed out");
        assert_eq!(std::fs::read(&done2.files[0].path).unwrap(), b"CCCC");
        assert_eq!(
            p_calls.load(Ordering::SeqCst),
            2,
            "zero additional BODY requests may reach primary with < 16 MiB remaining"
        );
        assert_eq!(f_calls.load(Ordering::SeqCst), 1);

        cancel.cancel();
        runner.await.unwrap().unwrap();
    }

    stop_p.cancel();
    stop_f.cancel();
}

#[tokio::test]
async fn usn13_live_schedule_snapshot_does_not_mutate_live_state() {
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("usn13.db")).unwrap();
    let cfg = UsenetConfig {
        download_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    engine.ensure_jobs_loaded().await.unwrap();
    let now = Utc::now();
    let past_expiry = now - chrono::Duration::seconds(5);
    {
        let mut state = engine.inner.live_schedule.lock().await;
        state.timed_pause_until = Some(past_expiry);
        state.save(&db).await.unwrap();
    }
    // Future snapshot must NOT clear active pause in live_schedule.
    let snap = engine
        .live_schedule_snapshot(now + chrono::Duration::hours(1))
        .await;
    assert!(snap.timed_pause_until.is_none());
    assert_eq!(
        engine.inner.live_schedule.lock().await.timed_pause_until,
        Some(past_expiry)
    );
    // apply_autonomous_schedule_tick MUST still see timed_expired == true and persist None to SQLite.
    let _ = engine.apply_autonomous_schedule_tick().await;
    let reloaded = scheduler::LiveScheduleState::load(&db, None).await.unwrap();
    assert!(reloaded.timed_pause_until.is_none());
}
