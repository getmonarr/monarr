use super::*;
use nntp::MAX_BODY_WIRE_BYTES;
use std::time::Duration;
use tokio::time::timeout;

fn server(port: u16, priority: u8) -> NntpServerConfig {
    NntpServerConfig {
        name: "test".into(),
        host: "127.0.0.1".into(),
        port,
        use_tls: false,
        username: None,
        password: None,
        connections: 1,
        priority,
    }
}

fn article() -> ArticleMap {
    ArticleMap::from([(
        "id@test".to_owned(),
        make_yenc_part("movie.mkv", 4, 1, 1, 1, b"data"),
    )])
}

#[tokio::test]
async fn provider_group_uses_free_primary_waits_and_cancels_without_fill() {
    let (a, ca, _, stop_a) = spawn_mock_nntp_server(article(), None).await;
    let (b, cb, _, stop_b) = spawn_mock_nntp_server(article(), None).await;
    let (c, cc, _, stop_c) = spawn_mock_nntp_server(article(), None).await;
    let engine = UsenetEngine::new(UsenetConfig {
        servers: vec![server(c, 10), server(a, 2), server(b, 2)],
        ..Default::default()
    });
    let pools = &engine.inner.servers;
    let blocked = pools[0].semaphore.acquire().await.unwrap();
    let cancel = CancellationToken::new();
    let fetch = || download_and_decode_segment(pools, 0, 0, "id@test", &cancel);
    let body = timeout(Duration::from_secs(2), fetch())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(body.decoded.data, b"data");
    let other = pools[1].semaphore.acquire().await.unwrap();
    let waiting = fetch();
    tokio::pin!(waiting);
    assert!(timeout(Duration::from_millis(20), waiting.as_mut())
        .await
        .is_err());
    drop(other);
    assert!(timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap()
        .is_some());
    let other = pools[1].semaphore.acquire().await.unwrap();
    let waiting = fetch();
    tokio::pin!(waiting);
    assert!(timeout(Duration::from_millis(20), waiting.as_mut())
        .await
        .is_err());
    cancel.cancel();
    assert!(timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap()
        .is_none());
    drop((blocked, other));
    assert_eq!(ca.load(Ordering::SeqCst), 0);
    assert_eq!(cb.load(Ordering::SeqCst), 2);
    assert_eq!(cc.load(Ordering::SeqCst), 0);
    assert!(pools
        .iter()
        .all(|pool| pool.semaphore.available_permits() == 1));
    stop_a.cancel();
    stop_b.cancel();
    stop_c.cancel();
}

#[tokio::test]
async fn provider_group_exhausts_missing_and_corrupt_peers_before_fill_and_skips_latched_auth() {
    let mut corrupt = article();
    let payload = corrupt.get_mut("id@test").unwrap();
    let at = payload.windows(7).position(|v| v == b"pcrc32=").unwrap();
    payload[at + 7] = if payload[at + 7] == b'0' { b'1' } else { b'0' };
    let (a, ca, _, stop_a) = spawn_mock_nntp_server(ArticleMap::new(), None).await;
    let (b, cb, _, stop_b) = spawn_mock_nntp_server(corrupt, None).await;
    let (c, cc, _, stop_c) = spawn_mock_nntp_server(article(), None).await;
    let engine = UsenetEngine::new(UsenetConfig {
        servers: vec![server(a, 1), server(c, 4), server(b, 1)],
        ..Default::default()
    });
    let pools = &engine.inner.servers;
    let cancel = CancellationToken::new();
    let fetch = || download_and_decode_segment(pools, 0, 0, "id@test", &cancel);
    let body = fetch().await.unwrap().unwrap();
    assert_eq!(body.decoded.data, b"data");
    assert_eq!(pools[0].status().missing_articles, 1);
    assert_eq!(pools[1].status().corrupt_articles, 1);
    assert!(pools[1].status().body_wire_bytes > 4);
    assert_eq!(ca.load(Ordering::SeqCst), 1);
    assert_eq!(cb.load(Ordering::SeqCst), 1);
    assert_eq!(cc.load(Ordering::SeqCst), 1);
    pools[0].record_failure(&NntpError::CredentialsUnavailable);
    let _blocked = pools[0].semaphore.acquire().await.unwrap();
    assert!(timeout(Duration::from_secs(2), fetch())
        .await
        .unwrap()
        .unwrap()
        .is_some());
    assert_eq!(ca.load(Ordering::SeqCst), 1);
    pools[2].record_failure(&NntpError::CredentialsUnavailable);
    assert!(matches!(fetch().await, Err(MonarrError::Policy(_))));
    assert_eq!(cc.load(Ordering::SeqCst), 2);
    stop_a.cancel();
    stop_b.cancel();
    stop_c.cancel();
}

#[tokio::test]
async fn provider_limits_default_and_reject_invalid_or_undurable_settings() {
    let cfg: UsenetConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(cfg.max_active_downloads, 4);
    assert_eq!(cfg.daily_quota_bytes, None);
    for limit in [0, MAX_IN_FLIGHT_SEGMENTS + 1] {
        assert!(UsenetEngine::new(UsenetConfig {
            max_active_downloads: limit,
            ..cfg.clone()
        })
        .ensure_jobs_loaded()
        .await
        .is_err());
    }
    for connections in [0, usize::MAX] {
        let mut provider = server(0, 0);
        provider.connections = connections;
        assert!(UsenetEngine::new(UsenetConfig {
            servers: vec![provider],
            ..cfg.clone()
        })
        .ensure_jobs_loaded()
        .await
        .is_err());
    }
    let timed = UsenetConfig {
        daily_quota_bytes: Some(MAX_BODY_WIRE_BYTES),
        ..cfg
    };
    assert!(UsenetEngine::new(timed.clone())
        .ensure_jobs_loaded()
        .await
        .is_err());
    let dir = tempdir().unwrap();
    let db = Database::open(&dir.path().join("quota.db")).unwrap();
    assert!(UsenetEngine::new_with_db(
        UsenetConfig {
            daily_quota_bytes: Some(MAX_BODY_WIRE_BYTES - 1),
            ..timed
        },
        db
    )
    .ensure_jobs_loaded()
    .await
    .is_err());
}

fn single(id: &str, front: bool, paused: bool) -> AddTransferRequest {
    let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(make_nzb(
        id,
        &[(1, 4, "id@test")],
    )));
    req.paused = paused;
    req.add_to_top_of_queue = Some(front);
    req
}

#[tokio::test]
async fn duplicate_backup_survives_failed_promotion_then_recovers_and_blocks_lower_scores() {
    use monarr_core::{
        config::{UsenetCompatConfig, UsenetQueueDriver::Nzbget},
        UsenetDuplicateMode, UsenetQueueCommand as Command,
    };
    let temp = tempdir().unwrap();
    let (port, calls, _, stop) = spawn_mock_nntp_server(article(), None).await;
    let cfg = UsenetConfig {
        download_dir: temp.path().into(),
        servers: vec![server(port, 0)],
        verify_par2: false,
        ..Default::default()
    };
    let scope = UsenetCompatConfig {
        enabled: true,
        writable: true,
        categories: vec!["tv".into()],
        ..Default::default()
    };
    let db = Database::open_in_memory().unwrap();
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let append = |id: &str, score, paused| Command::Append {
        bytes: make_nzb(id, &[(1, 4, id)]),
        category: "tv".into(),
        paused,
        marker: None,
        verified_handoff: false,
        duplicate: Some(UsenetDuplicatePolicy {
            initial_priority: None,
            initial_top: false,
            name: format!("release-{score}"),
            key: "tv-42".into(),
            score,
            mode: if id == "id@test" {
                UsenetDuplicateMode::All
            } else {
                UsenetDuplicateMode::Score
            },
        }),
    };
    let hash = |id| monarr_core::usenet_job_id("usenet", &make_nzb(id, &[(1, 4, id)]));
    let mut ids = Vec::new();
    for cmd in [
        append("id@test", 5, false),
        append("missing@test", 10, false),
        append("other@test", 3, true),
    ] {
        let reply = engine.queue_command(Nzbget, cmd, &scope).await.unwrap();
        let id = reply["result"].as_i64().unwrap() as i32;
        assert!(id > 0);
        ids.push(id);
    }
    let resume = Command::Toggle {
        id: ids[0],
        paused: false,
    };
    assert!(engine.queue_command(Nzbget, resume, &scope).await.is_err());
    assert_eq!(
        engine
            .queue_command(Nzbget, append("id@test", 15, false), &scope)
            .await
            .unwrap()["result"],
        0
    );
    // Simulate losing the promotion write after committing the terminal
    // provider result. No backup may go live until its own write commits.
    db.with_conn(|conn| conn.execute_batch(
        "CREATE TRIGGER deny_promotion BEFORE UPDATE OF checkpoint ON usenet_jobs
         WHEN json_extract(OLD.checkpoint,'$.backup') IS NOT NULL AND json_extract(NEW.checkpoint,'$.backup') IS NULL
         BEGIN SELECT RAISE(ABORT,'promotion denied'); END;"
    ).map_err(|e| MonarrError::Database(e.to_string()))).await.unwrap();
    let cancel = CancellationToken::new();
    let mut workers = tokio::task::JoinSet::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 1);
    timeout(Duration::from_secs(5), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let failed = engine
        .get_transfer(&hash("missing@test"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed.client_state.as_deref(), Some("failed"));
    let backup = engine
        .get_transfer(&hash("id@test"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(backup.client_state.as_deref(), Some("dupe_backup"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(engine);
    db.with_conn(|conn| {
        conn.execute_batch("DROP TRIGGER deny_promotion")
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let promoted = engine.get_transfer(&backup.id).await.unwrap().unwrap();
    assert_eq!(promoted.added_at, backup.added_at);
    assert_eq!(promoted.state, TransferState::Queued);
    assert_eq!(
        engine
            .queue_command(Nzbget, append("id@test", 5, false), &scope)
            .await
            .unwrap()["result"],
        ids[0]
    );
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 1);
    timeout(Duration::from_secs(5), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        engine
            .get_transfer(&backup.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TransferState::Completed
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    // A lower score gets a durable history ID even when a successful
    // release prevents dispatch. The reference reports DELETED/DUPE.
    let lower = engine
        .queue_command(Nzbget, append("lower@test", 4, false), &scope)
        .await
        .unwrap()["result"]
        .as_i64()
        .unwrap();
    assert!(lower > 0);
    let history = engine
        .queue_command(
            Nzbget,
            Command::List {
                history: true,
                start: 0,
                limit: 100,
                filters: Default::default(),
            },
            &scope,
        )
        .await
        .unwrap();
    assert!(history["result"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["NZBID"] == lower && row["Status"] == "DELETED/DUPE"));
    // Removing the promoted job must never spend the same failure again.
    engine
        .control_native(
            &backup.id,
            TransferAction::Remove,
            DeletePolicy::TorrentOnly,
            crate::ControlGuard::Direct,
        )
        .await
        .unwrap();
    drop(engine);
    let engine = UsenetEngine::new_with_db(cfg, db);
    assert_eq!(
        engine
            .get_transfer(&hash("other@test"))
            .await
            .unwrap()
            .unwrap()
            .client_state
            .as_deref(),
        Some("dupe_backup")
    );
    stop.cancel();
}

#[tokio::test]
async fn provider_dispatch_bounds_activity_keeps_front_order_and_group_holds_after_restart() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let cfg = UsenetConfig {
        download_dir: dir.path().join("downloads"),
        servers: vec![server(0, 0)],
        max_active_downloads: 1,
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
    let mut jobs = Vec::new();
    for (name, front, pause) in [
        ("one", false, false),
        ("two", false, false),
        ("front", true, false),
        ("held", true, true),
    ] {
        jobs.push(
            engine
                .add_transfer(single(name, front, pause))
                .await
                .unwrap(),
        );
    }
    drop(engine);
    let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
    assert_eq!(engine.status().await.queued_jobs, 3);
    let _blocked = engine.inner.servers[0].semaphore.acquire().await.unwrap();
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    for (index, remaining) in [(2, 2), (0, 1), (1, 0)] {
        engine.dispatch_queued_jobs(&cancel, &mut workers).await;
        engine.dispatch_queued_jobs(&cancel, &mut workers).await;
        let status = engine.status().await;
        assert_eq!(workers.len(), 1);
        assert_eq!((status.active_jobs, status.queued_jobs), (1, remaining));
        assert_eq!(
            engine
                .get_transfer(&jobs[index].id)
                .await
                .unwrap()
                .unwrap()
                .state,
            TransferState::Downloading
        );
        engine
            .control_transfer(
                &jobs[index].id,
                TransferAction::Pause,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(2), workers.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    assert_eq!(engine.status().await.active_jobs, 0);
    assert_eq!(
        engine
            .get_transfer(&jobs[3].id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TransferState::Paused
    );
    assert_eq!(
        engine.inner.network_slots.available_permits(),
        MAX_IN_FLIGHT_SEGMENTS
    );
}

#[tokio::test]
async fn provider_quota_holds_one_article_through_restart_and_never_replays_paid_bytes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let first = make_yenc_part("movie.mkv", 8, 1, 2, 1, b"data");
    let second = make_yenc_part("movie.mkv", 8, 2, 2, 5, b"more");
    let first_wire = first.len() as u64 + 3;
    let total_wire = first_wire + second.len() as u64 + 3;
    let (port, calls, _, stop) = spawn_mock_nntp_server(
        ArticleMap::from([("1@test".into(), first), ("2@test".into(), second)]),
        None,
    )
    .await;
    let mut cfg = UsenetConfig {
        download_dir: dir.path().join("downloads"),
        servers: vec![server(port, 0)],
        daily_quota_bytes: Some(MAX_BODY_WIRE_BYTES),
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
    let added = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            make_nzb("two parts", &[(1, 4, "1@test"), (2, 4, "2@test")]),
        )))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    timeout(Duration::from_secs(3), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let rec = engine.get_transfer(&added.id).await.unwrap().unwrap();
    assert_eq!(rec.state, TransferState::Queued);
    assert_eq!(rec.client_state.as_deref(), Some("daily_quota"));
    assert_eq!(rec.downloaded_bytes, 4);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(engine);

    let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
    let status = engine.status().await.daily_quota.unwrap();
    assert_eq!(status.charged_bytes, first_wire);
    assert!(status.blocked);
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert!(workers.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(engine);

    cfg.daily_quota_bytes = Some(MAX_BODY_WIRE_BYTES + first_wire);
    let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
    assert_eq!(engine.status().await.queued_jobs, 1);
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    timeout(Duration::from_secs(3), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let done = engine.get_transfer(&added.id).await.unwrap().unwrap();
    assert_eq!(done.state, TransferState::Completed);
    assert_eq!(
        tokio::fs::read(&done.files[0].path).await.unwrap(),
        b"datamore"
    );
    assert_eq!(
        engine.status().await.daily_quota.unwrap().charged_bytes,
        total_wire
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    stop.cancel();
}

#[tokio::test]
async fn provider_global_article_budget_caps_concurrent_jobs_and_returns_on_cancel() {
    let dir = tempdir().unwrap();
    let mut provider = server(0, 0);
    provider.connections = MAX_IN_FLIGHT_SEGMENTS * 2;
    let engine = UsenetEngine::new(UsenetConfig {
        servers: vec![provider],
        download_dir: dir.path().join("downloads"),
        max_active_downloads: 2,
        ..Default::default()
    });
    let segments: Vec<_> = (1..=128).map(|i| (i, 4, "id@test")).collect();
    for name in ["a", "b", "c"] {
        engine
            .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
                make_nzb(name, &segments),
            )))
            .await
            .unwrap();
    }
    let _blocked = engine.inner.servers[0]
        .semaphore
        .acquire_many((MAX_IN_FLIGHT_SEGMENTS * 2) as u32)
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert_eq!(workers.len(), 2);
    timeout(Duration::from_secs(2), async {
        while engine.inner.network_slots.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let submitted = engine
        .inner
        .jobs
        .read()
        .await
        .values()
        .map(|job| job.active_articles[0].load(Ordering::SeqCst))
        .sum::<usize>();
    assert_eq!(submitted, MAX_IN_FLIGHT_SEGMENTS);
    cancel.cancel();
    timeout(Duration::from_secs(2), async {
        while let Some(result) = workers.join_next().await {
            result.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        engine.inner.network_slots.available_permits(),
        MAX_IN_FLIGHT_SEGMENTS
    );
    assert_eq!(engine.status().await.queued_jobs, 3);
    assert!(engine
        .inner
        .jobs
        .read()
        .await
        .values()
        .all(|job| job.active_articles[0].load(Ordering::SeqCst) == 0));
}

#[tokio::test]
async fn provider_reopens_after_durable_write_without_segment_checkpoint() {
    for denied in [0, 1] {
        reopen_after_denied_article(denied).await;
    }
}

async fn reopen_after_denied_article(denied: usize) {
    use monarr_db::UsenetImport;

    let dir = tempdir().unwrap();
    let path = dir.path().join("interrupted.db");
    let db = Database::open(&path).unwrap();
    let second = make_yenc_part("show.mkv", 8, 2, 2, 5, b"tail");
    let (port, calls, _, stop) = spawn_mock_nntp_server(
        ArticleMap::from([
            (
                "one@test".into(),
                make_yenc_part("show.mkv", 8, 1, 2, 1, b"head"),
            ),
            ("two@test".into(), second.clone()),
        ]),
        None,
    )
    .await;
    // A single connection orders the writes. Reject every checkpoint after
    // the selected sync, including the worker's attempt to save its error.
    let mut cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![server(port, 0)],
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let bytes = make_nzb("show", &[(1, 4, "one@test"), (2, 4, "two@test")]);
    let job = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            bytes,
        )))
        .await
        .unwrap();
    db.with_conn(move |conn| {
        conn.execute_batch(&format!(
            "CREATE TRIGGER deny_article BEFORE INSERT ON usenet_article_progress
             WHEN NEW.segment_index = {denied}
             BEGIN SELECT RAISE(ABORT, 'fixture article denied'); END;
             CREATE TRIGGER deny_second_checkpoint BEFORE UPDATE OF checkpoint ON usenet_jobs
             WHEN json_array_length(NEW.checkpoint, '$.completed_segments') > {denied}
             BEGIN SELECT RAISE(ABORT, 'fixture checkpoint denied'); END;"
        ))
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    timeout(Duration::from_secs(5), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let held = engine.get_transfer(&job.id).await.unwrap().unwrap();
    assert_eq!(held.client_state.as_deref(), Some("needs_attention"));
    assert_eq!(calls.load(Ordering::SeqCst), denied + 1);
    let part = part_file_path(&job.save_path, &job.id, 0, "show.mkv");
    let output = job.save_path.join("show.mkv");
    assert_eq!(
        tokio::fs::read(&part).await.unwrap(),
        &b"headtail"[..(denied + 1) * 4]
    );
    assert!(!output.exists());
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));
    drop(engine);
    drop(db);
    stop.cancel();

    // Damage the uncommitted range. A replacement provider offers only
    // the articles that still need to be fetched.
    let mut replacement = ArticleMap::from([("two@test".into(), second)]);
    if denied == 0 {
        tokio::fs::write(&part, b"LOST").await.unwrap();
        replacement.insert(
            "one@test".into(),
            make_yenc_part("show.mkv", 8, 1, 2, 1, b"head"),
        );
    } else {
        tokio::fs::write(&part, b"headLOST").await.unwrap();
    }
    let db = Database::open(&path).unwrap();
    db.with_conn(|conn| {
        conn.execute_batch("DROP TRIGGER deny_article; DROP TRIGGER deny_second_checkpoint")
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    let (port, calls, _, stop) = spawn_mock_nntp_server(replacement, None).await;
    cfg.servers = vec![server(port, 0)];
    let engine = UsenetEngine::new_with_db(cfg, db.clone());
    let restored = engine.get_transfer(&job.id).await.unwrap().unwrap();
    assert_eq!(restored.added_at, job.added_at);
    assert_eq!(restored.downloaded_bytes, denied as u64 * 4);
    assert_eq!(restored.state, TransferState::Queued);
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    timeout(Duration::from_secs(5), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let UsenetImport::Ready(done) = db.usenet_import(&job.id).await.unwrap() else {
        panic!("expected the recovered manifest")
    };
    assert_eq!(done.added_at, job.added_at);
    assert_eq!(done.files.len(), 1);
    assert_eq!(done.files[0].path, output);
    assert_eq!(tokio::fs::read(&output).await.unwrap(), b"headtail");
    assert!(!part.exists());
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    assert!(workers.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 2 - denied);
    stop.cancel();
}

#[tokio::test]
async fn provider_restores_article_progress_and_late_crc_before_refetching_damaged_ranges() {
    use monarr_db::UsenetImport;

    let dir = tempdir().unwrap();
    let path = dir.path().join("article-progress.db");
    let db = Database::open(&path).unwrap();
    let data = b"headgoodbodytail";
    let whole_crc = crc32(data);
    let third = make_yenc_part("show.mkv", 16, 3, 4, 9, b"body");
    let fourth = make_yenc_part("show.mkv", 16, 4, 4, 13, b"tail");
    // Only the last article from the original provider carries a file CRC.
    let mut last = fourth.clone();
    last.truncate(last.len() - 2);
    last.extend_from_slice(format!(" crc32={whole_crc:08x}\r\n").as_bytes());
    let articles = ArticleMap::from([
        (
            "1@test".into(),
            make_yenc_part("show.mkv", 16, 1, 4, 1, b"head"),
        ),
        (
            "2@test".into(),
            make_yenc_part("show.mkv", 16, 2, 4, 5, b"good"),
        ),
        ("3@test".into(), third.clone()),
        ("4@test".into(), last),
    ]);
    let (port, calls, _, stop) = spawn_mock_nntp_server(articles, None).await;
    let mut cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![server(port, 0)],
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let nzb = make_nzb(
        "show",
        &[
            (1, 4, "1@test"),
            (2, 4, "2@test"),
            (3, 4, "3@test"),
            (4, 4, "4@test"),
        ],
    );
    let job = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            nzb,
        )))
        .await
        .unwrap();
    // Leave the same durable state as a crash just before the rename
    // checkpoint. The worker must not replace it with an error snapshot.
    db.with_conn(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER stop_before_rename BEFORE UPDATE OF checkpoint ON usenet_jobs
             WHEN json_array_length(NEW.checkpoint, '$.completed_segments') = 4
             BEGIN SELECT RAISE(ABORT, 'fixture stopped before rename'); END;",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    timeout(Duration::from_secs(5), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    let part = part_file_path(&job.save_path, &job.id, 0, "show.mkv");
    assert_eq!(tokio::fs::read(&part).await.unwrap(), data);
    assert!(!job.save_path.join("show.mkv").exists());
    drop(engine);
    drop(db);
    stop.cancel();

    // Keep the first two ranges, corrupt the third and truncate the fourth.
    // The replacement provider has only those two articles and no file CRC.
    tokio::fs::write(&part, b"headgoodLOST").await.unwrap();
    let db = Database::open(&path).unwrap();
    let rows: usize = db
        .with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER stop_before_rename")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.query_row("SELECT count(*) FROM usenet_article_progress", [], |r| {
                r.get(0)
            })
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(rows, 4);
    let replacement = ArticleMap::from([("3@test".into(), third), ("4@test".into(), fourth)]);
    let (port, calls, _, stop) = spawn_mock_nntp_server(replacement, None).await;
    cfg.servers = vec![server(port, 0)];
    let engine = UsenetEngine::new_with_db(cfg, db.clone());
    let restored = engine.get_transfer(&job.id).await.unwrap().unwrap();
    assert_eq!(restored.state, TransferState::Queued);
    assert_eq!(restored.downloaded_bytes, 8);
    {
        let jobs = engine.inner.jobs.read().await;
        let rec = &jobs[&job.id];
        assert_eq!(rec.file_states[0].expected_crc, Some(whole_crc));
        assert_eq!(rec.completed_segments, BTreeSet::from([(0, 0), (0, 1)]));
    }
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    timeout(Duration::from_secs(5), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let UsenetImport::Ready(done) = db.usenet_import(&job.id).await.unwrap() else {
        panic!("expected a verified output after refetch");
    };
    assert_eq!(tokio::fs::read(&done.files[0].path).await.unwrap(), data);
    stop.cancel();
}

async fn scheduled_article(engine: &UsenetEngine, id: &str) -> Vec<u8> {
    timeout(
        Duration::from_secs(3),
        download_and_decode_segment(&engine.inner.servers, 0, 0, id, &CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap()
    .decoded
    .data
}

#[tokio::test]
async fn provider_temporary_auth_outage_uses_fill_then_recovers_without_credential_reload() {
    for at_password in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let primary = tokio::spawn(async move {
            for first in [true, false] {
                let (socket, _) = listener.accept().await.unwrap();
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                write.write_all(b"200 ready\r\n").await.unwrap();
                assert_eq!(
                    lines.next_line().await.unwrap().unwrap(),
                    "AUTHINFO USER fixture"
                );
                if first && !at_password {
                    write
                        .write_all(b"400 temporarily closing\r\n")
                        .await
                        .unwrap();
                    continue;
                }
                write.write_all(b"381 pass\r\n").await.unwrap();
                assert_eq!(
                    lines.next_line().await.unwrap().unwrap(),
                    "AUTHINFO PASS test-only"
                );
                if first {
                    write
                        .write_all(b"403 backend unavailable\r\n")
                        .await
                        .unwrap();
                    continue;
                }
                write.write_all(b"281 accepted\r\n").await.unwrap();
                assert_eq!(lines.next_line().await.unwrap().unwrap(), "BODY <id@test>");
                write.write_all(b"222 0 <id@test>\r\n").await.unwrap();
                write
                    .write_all(&make_yenc_part("clip.mkv", 4, 1, 1, 1, b"main"))
                    .await
                    .unwrap();
                write.write_all(b".\r\n").await.unwrap();
            }
        });
        let (fill, calls, _, stop) = spawn_mock_nntp_server(article(), None).await;
        let mut provider = server(port, 0);
        provider.username = Some("fixture".into());
        provider.password = Some("test-only".into());
        let engine = UsenetEngine::new(UsenetConfig {
            servers: vec![provider, server(fill, 1)],
            ..Default::default()
        });
        assert_eq!(scheduled_article(&engine, "id@test").await, b"data");
        let status = engine.inner.servers[0].status();
        assert!(!status.auth_rejected);
        assert_eq!(status.last_failure_class.as_deref(), Some("protocol"));
        assert_eq!(scheduled_article(&engine, "id@test").await, b"main");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(engine.inner.servers[0].status().last_success_at.is_some());
        primary.await.unwrap();
        stop.cancel();
    }
}

#[tokio::test]
async fn provider_transport_outage_tries_peer_before_retry_and_retry_before_fill() {
    for peer_has_article in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let primary = tokio::spawn(async move {
            // First connection closes before the greeting. A second connection
            // may only happen once the peer has also reported a miss.
            drop(listener.accept().await.unwrap());
            if !peer_has_article {
                let (socket, _) = listener.accept().await.unwrap();
                let (read, mut write) = socket.into_split();
                write.write_all(b"200 ready\r\n").await.unwrap();
                assert_eq!(
                    BufReader::new(read)
                        .lines()
                        .next_line()
                        .await
                        .unwrap()
                        .unwrap(),
                    "BODY <id@test>"
                );
                write.write_all(b"222 0 <id@test>\r\n").await.unwrap();
                write
                    .write_all(&make_yenc_part("clip.mkv", 4, 1, 1, 1, b"main"))
                    .await
                    .unwrap();
                write.write_all(b".\r\n").await.unwrap();
            }
            listener
        });
        let (peer, peer_calls, _, stop_peer) = spawn_mock_nntp_server(
            if peer_has_article {
                article()
            } else {
                ArticleMap::new()
            },
            None,
        )
        .await;
        let (fill, fill_calls, _, stop_fill) = spawn_mock_nntp_server(article(), None).await;
        let engine = UsenetEngine::new(UsenetConfig {
            servers: vec![server(port, 0), server(peer, 0), server(fill, 1)],
            ..Default::default()
        });
        let expected = if peer_has_article { b"data" } else { b"main" };
        assert_eq!(scheduled_article(&engine, "id@test").await, expected);
        assert_eq!(peer_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fill_calls.load(Ordering::SeqCst), 0);
        let idle = primary.await.unwrap();
        assert!(timeout(Duration::from_millis(20), idle.accept())
            .await
            .is_err());
        assert!(engine
            .inner
            .servers
            .iter()
            .all(|s| s.semaphore.available_permits() == 1));
        stop_peer.cancel();
        stop_fill.cancel();
    }
}

#[tokio::test]
async fn provider_stale_pooled_body_discards_partial_reply_and_reconnects_before_fill() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let good = make_yenc_part("clip.mkv", 4, 1, 1, 1, b"good");
    let charged = 2 * (good.len() as u64 + 3) + 9;
    let primary = tokio::spawn(async move {
        for first in [true, false] {
            let (socket, _) = listener.accept().await.unwrap();
            let (read, mut write) = socket.into_split();
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"200 ready\r\n").await.unwrap();
            let id = if first { "one@test" } else { "id@test" };
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                format!("BODY <{id}>")
            );
            write
                .write_all(format!("222 0 <{id}>\r\n").as_bytes())
                .await
                .unwrap();
            write.write_all(&good).await.unwrap();
            write.write_all(b".\r\n").await.unwrap();
            if first {
                assert_eq!(lines.next_line().await.unwrap().unwrap(), "BODY <id@test>");
                write
                    .write_all(b"222 0 <id@test>\r\npartial\r\n")
                    .await
                    .unwrap();
            }
        }
    });
    let (fill, calls, _, stop) = spawn_mock_nntp_server(article(), None).await;
    let dir = tempdir().unwrap();
    let engine = UsenetEngine::new_with_db(
        UsenetConfig {
            servers: vec![server(port, 0), server(fill, 1)],
            daily_quota_bytes: Some(2 * MAX_BODY_WIRE_BYTES),
            ..Default::default()
        },
        Database::open(&dir.path().join("quota.db")).unwrap(),
    );
    engine.ensure_jobs_loaded().await.unwrap();
    assert_eq!(scheduled_article(&engine, "one@test").await, b"good");
    assert_eq!(scheduled_article(&engine, "id@test").await, b"good");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let status = engine.status().await;
    assert_eq!(
        status.servers[0].last_failure_class.as_deref(),
        Some("transport")
    );
    assert_eq!(status.servers[0].body_wire_bytes, charged);
    assert_eq!(status.daily_quota.unwrap().charged_bytes, charged);
    primary.await.unwrap();
    stop.cancel();
}

#[tokio::test]
async fn provider_tls_refuses_a_cleartext_endpoint_without_downgrade() {
    let (plain, plain_calls, _, stop_plain) = spawn_mock_nntp_server(article(), None).await;
    let (fill, fill_calls, _, stop_fill) = spawn_mock_nntp_server(article(), None).await;
    let mut primary = server(plain, 0);
    primary.use_tls = true;
    let engine = UsenetEngine::new(UsenetConfig {
        servers: vec![primary, server(fill, 1)],
        ..Default::default()
    });
    assert_eq!(scheduled_article(&engine, "id@test").await, b"data");
    let status = engine.inner.servers[0].status();
    assert_eq!(status.last_failure_class.as_deref(), Some("tls"));
    assert!(!status.auth_rejected);
    assert_eq!(plain_calls.load(Ordering::SeqCst), 0);
    assert_eq!(fill_calls.load(Ordering::SeqCst), 1);
    stop_plain.cancel();
    stop_fill.cancel();
}

#[derive(Clone, Copy)]
enum TlsLeaf {
    Valid,
    Expired,
    WrongAddress,
}

// Minimal self-issued X.509 v3 leaf. The private key and
// test-only trust anchor exist in memory for this listener alone.
fn loopback_tls(leaf: TlsLeaf) -> (tokio_rustls::TlsAcceptor, tokio_rustls::TlsConnector) {
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

    // The three DER sequences in this fixture fit in one length octet.
    fn sequence(fields: &[&[u8]]) -> Vec<u8> {
        let data = fields.concat();
        let length = u8::try_from(data.len()).unwrap();
        let mut out = vec![0x30];
        if length >= 128 {
            out.push(0x81);
        }
        out.push(length);
        out.extend(data);
        out
    }
    let private = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    let key = Ed25519KeyPair::from_pkcs8(private.as_ref()).unwrap();
    let algorithm = b"\x30\x05\x06\x03\x2b\x65\x70"; // Ed25519
    let name = b"\x30\x13\x31\x11\x30\x0f\x06\x03\x55\x04\x03\x0c\x08loopback";
    let validity = match leaf {
        TlsLeaf::Expired => b"\x30\x1e\x17\x0d000101000000Z\x17\x0d010101000000Z",
        _ => b"\x30\x1e\x17\x0d200101000000Z\x17\x0d491231235959Z",
    };
    let spki = sequence(&[algorithm, b"\x03\x21\0", key.public_key().as_ref()]);
    let mut ip_san =
        *b"\xa3\x13\x30\x11\x30\x0f\x06\x03\x55\x1d\x11\x04\x08\x30\x06\x87\x04\x7f\0\0\x01";
    if matches!(leaf, TlsLeaf::WrongAddress) {
        *ip_san.last_mut().unwrap() = 2;
    }
    let tbs = sequence(&[
        b"\xa0\x03\x02\x01\x02\x02\x01\x01", // version 3, serial 1
        algorithm,
        name,
        validity,
        name,
        &spki,
        &ip_san,
    ]);
    let cert = CertificateDer::from(sequence(&[
        &tbs,
        algorithm,
        b"\x03\x41\0",
        key.sign(&tbs).as_ref(),
    ]));
    // Workspace pins ring to avoid aws-lc-rs C/assembly toolchain in static musl builds.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.clone()],
            PrivatePkcs8KeyDer::from(private.as_ref().to_vec()).into(),
        )
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let trusted = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (Arc::new(server).into(), Arc::new(trusted).into())
}

#[tokio::test]
async fn provider_tls_rejects_untrusted_certificate_and_uses_healthy_peer() {
    let (tls, trusted) = loopback_tls(TlsLeaf::Valid);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let primary = tokio::spawn(async move {
        let mut control = tls
            .accept(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        control.write_all(b"200 ready\r\n").await.unwrap();
        assert!(tls
            .accept(listener.accept().await.unwrap().0)
            .await
            .is_err());
    });
    // A pinned control proves the certificate, signature, name and listener
    // are usable before the scheduler encounters the same untrusted issuer.
    let mut candidate = server(address.port(), 0);
    candidate.use_tls = true;
    nntp::TEST_TLS_CONFIG
        .scope(trusted.config().clone(), NntpClient::connect(&candidate))
        .await
        .unwrap();
    let (peer, calls, _, stop) = spawn_mock_nntp_server(article(), None).await;
    let engine = UsenetEngine::new(UsenetConfig {
        servers: vec![candidate, server(peer, 0)],
        ..Default::default()
    });
    assert_eq!(scheduled_article(&engine, "id@test").await, b"data");
    let status = engine.inner.servers[0].status();
    assert_eq!(status.last_failure_class.as_deref(), Some("tls"));
    assert!(!status.auth_rejected);
    assert_eq!(status.body_wire_bytes, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    timeout(Duration::from_secs(3), primary)
        .await
        .unwrap()
        .unwrap();
    stop.cancel();
}

mod recorded {
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::net::TcpStream;

    /// Server end of a loopback socket that keeps every byte the client sent.
    pub(super) struct Recorded(pub(super) TcpStream, pub(super) Vec<u8>);

    impl AsyncRead for Recorded {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            let start = buf.filled().len();
            let polled = Pin::new(&mut this.0).poll_read(cx, buf);
            this.1.extend_from_slice(&buf.filled()[start..]);
            polled
        }
    }

    impl AsyncWrite for Recorded {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.get_mut().0).poll_write(cx, data)
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().0).poll_flush(cx)
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
        }
    }
}

#[tokio::test]
async fn provider_tls_rejects_expired_and_wrong_identity_before_article() {
    use recorded::Recorded;
    use rustls::{pki_types::ServerName, CertificateError, Error::InvalidCertificate};
    use tokio::net::TcpStream;
    // Synthetic credentials that must never cross a failed handshake.
    const USER: &str = "synthetic-user-7f3a";
    const PASS: &str = "synthetic-pass-c41e";

    for leaf in [TlsLeaf::Expired, TlsLeaf::WrongAddress] {
        let (tls, trusted) = loopback_tls(leaf);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let primary = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let raw = Recorded(listener.accept().await.unwrap().0, Vec::new());
                let Err((_, mut raw)) = tls.accept(raw).into_fallible().await else {
                    panic!("a rejected certificate completed the handshake");
                };
                // Read on after the alert so a cleartext fallback on the
                // same socket would also be recorded.
                let _ = timeout(Duration::from_secs(3), raw.read_to_end(&mut Vec::new()))
                    .await
                    .unwrap();
                seen.push(raw.1);
            }
            (listener, seen)
        });

        // Check the actual validation failure with the same trusted issuer.
        // A generic handshake failure would also make the scheduler use fill.
        let socket = TcpStream::connect(address).await.unwrap();
        let error = trusted
            .connect(ServerName::from(address.ip()), socket)
            .await
            .unwrap_err();
        let Some(InvalidCertificate(reason)) = error
            .get_ref()
            .and_then(|e| e.downcast_ref::<rustls::Error>())
        else {
            panic!("expected certificate failure, got {error}");
        };
        assert!(
            matches!(
                (leaf, reason),
                (TlsLeaf::Expired, CertificateError::ExpiredContext { .. })
                    | (
                        TlsLeaf::WrongAddress,
                        CertificateError::NotValidForNameContext { .. }
                    )
            ),
            "{reason:?}"
        );

        let (fill, calls, _, stop) = spawn_mock_nntp_server(article(), None).await;
        let mut candidate = server(address.port(), 0);
        candidate.use_tls = true;
        candidate.username = Some(USER.into());
        candidate.password = Some(PASS.into());
        let engine = UsenetEngine::new(UsenetConfig {
            servers: vec![candidate, server(fill, 1)],
            ..Default::default()
        });
        let data = nntp::TEST_TLS_CONFIG
            .scope(
                trusted.config().clone(),
                scheduled_article(&engine, "id@test"),
            )
            .await;
        assert_eq!(data, b"data");
        let status = engine.inner.servers[0].status();
        assert_eq!(status.last_failure_class.as_deref(), Some("tls"));
        assert!(!status.auth_rejected);
        assert_eq!(status.body_wire_bytes, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let (idle, seen) = timeout(Duration::from_secs(3), primary)
            .await
            .unwrap()
            .unwrap();
        // Neither the direct check nor the scheduler retried in cleartext.
        assert!(timeout(Duration::from_millis(20), idle.accept())
            .await
            .is_err());
        for raw in seen {
            // Each connection opened with a TLS handshake record and carried
            // no NNTP command, credential or message ID in cleartext.
            assert_eq!(raw.first(), Some(&0x16));
            for plain in [
                &b"AUTHINFO"[..],
                b"BODY",
                b"id@test",
                USER.as_bytes(),
                PASS.as_bytes(),
            ] {
                assert!(!raw.windows(plain.len()).any(|w| w == plain));
            }
        }
        stop.cancel();
    }
}

#[tokio::test]
async fn provider_fresh_truncated_body_charges_attempts_and_fails_over_to_fill() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let partial = b"partial\r\n";
    let primary = tokio::spawn(async move {
        // Initial attempt plus one priority-group retry, both truncated before '.'.
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            let (read, mut write) = socket.into_split();
            write.write_all(b"200 ready\r\n").await.unwrap();
            assert_eq!(
                BufReader::new(read)
                    .lines()
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap(),
                "BODY <id@test>"
            );
            write.write_all(b"222 0 <id@test>\r\n").await.unwrap();
            write.write_all(partial).await.unwrap();
        }
        listener
    });
    let expected_articles = article();
    let fill_wire = expected_articles["id@test"].len() as u64 + 3;
    let primary_wire = 2 * partial.len() as u64;
    let (fill, fill_calls, _, stop_fill) = spawn_mock_nntp_server(expected_articles, None).await;
    let dir = tempdir().unwrap();
    let engine = UsenetEngine::new_with_db(
        UsenetConfig {
            servers: vec![server(port, 0), server(fill, 1)],
            daily_quota_bytes: Some(2 * MAX_BODY_WIRE_BYTES),
            ..Default::default()
        },
        Database::open(&dir.path().join("quota.db")).unwrap(),
    );
    engine.ensure_jobs_loaded().await.unwrap();
    assert_eq!(scheduled_article(&engine, "id@test").await, b"data");
    let status = engine.status().await;
    assert_eq!(
        status.servers[0].last_failure_class.as_deref(),
        Some("transport")
    );
    assert_eq!(status.servers[0].body_wire_bytes, primary_wire);
    assert_eq!(fill_calls.load(Ordering::SeqCst), 1);
    assert_eq!(status.servers[1].body_wire_bytes, fill_wire);
    assert_eq!(
        status.daily_quota.unwrap().charged_bytes,
        primary_wire + fill_wire
    );
    let idle = timeout(Duration::from_secs(3), primary)
        .await
        .unwrap()
        .unwrap();
    assert!(timeout(Duration::from_millis(20), idle.accept())
        .await
        .is_err());
    stop_fill.cancel();
}

#[tokio::test]
async fn provider_failed_transfer_preserves_completed_segments_and_fill_charges_remaining() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("failed-retry.db");
    let db = Database::open(&path).unwrap();
    let first = make_yenc_part("show.mkv", 8, 1, 2, 1, b"head");
    let second = make_yenc_part("show.mkv", 8, 2, 2, 5, b"tail");
    let first_wire = first.len() as u64 + 3;
    let second_wire = second.len() as u64 + 3;
    let (port, calls, _, stop) =
        spawn_mock_nntp_server(ArticleMap::from([("1@test".into(), first)]), None).await;
    let mut cfg = UsenetConfig {
        download_dir: dir.path().join("downloads"),
        servers: vec![server(port, 0)],
        daily_quota_bytes: Some(2 * MAX_BODY_WIRE_BYTES),
        verify_par2: false,
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let job = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            make_nzb("show", &[(1, 4, "1@test"), (2, 4, "2@test")]),
        )))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    timeout(Duration::from_secs(5), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let failed = engine.get_transfer(&job.id).await.unwrap().unwrap();
    assert_eq!(failed.state, TransferState::Error);
    assert_eq!(failed.client_state.as_deref(), Some("failed"));
    assert_eq!(failed.downloaded_bytes, 4);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let status = engine.status().await;
    assert_eq!(status.servers[0].missing_articles, 1);
    assert_eq!(status.servers[0].body_wire_bytes, first_wire);
    assert_eq!(status.daily_quota.unwrap().charged_bytes, first_wire);
    drop(engine);
    drop(db);
    stop.cancel();

    let (p2, p2_calls, _, stop_p2) = spawn_mock_nntp_server(ArticleMap::new(), None).await;
    let (fill, fill_calls, _, stop_fill) =
        spawn_mock_nntp_server(ArticleMap::from([("2@test".into(), second)]), None).await;
    cfg.servers = vec![server(p2, 0), server(fill, 1)];
    let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
    engine
        .control_transfer(&job.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    engine.dispatch_queued_jobs(&cancel, &mut workers).await;
    timeout(Duration::from_secs(5), workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let done = engine.get_transfer(&job.id).await.unwrap().unwrap();
    assert_eq!(done.state, TransferState::Completed);
    assert_eq!(
        tokio::fs::read(&done.files[0].path).await.unwrap(),
        b"headtail"
    );
    assert_eq!(p2_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fill_calls.load(Ordering::SeqCst), 1);
    let status = engine.status().await;
    assert_eq!(status.servers[0].missing_articles, 1);
    assert_eq!(status.servers[0].body_wire_bytes, 0);
    assert_eq!(status.servers[1].body_wire_bytes, second_wire);
    assert_eq!(
        status.daily_quota.unwrap().charged_bytes,
        first_wire + second_wire
    );
    stop_p2.cancel();
    stop_fill.cancel();
}

mod tls_chain_fixture {
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
    use std::sync::Arc;

    fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let len = body.len();
        let mut out = Vec::with_capacity(len + 4);
        out.push(tag);
        if len < 128 {
            out.push(len as u8);
        } else if len < 256 {
            out.push(0x81);
            out.push(len as u8);
        } else {
            out.push(0x82);
            out.push((len >> 8) as u8);
            out.push((len & 0xff) as u8);
        }
        out.extend_from_slice(body);
        out
    }

    fn der_seq(parts: &[&[u8]]) -> Vec<u8> {
        der_tlv(0x30, &parts.concat())
    }

    fn der_cn(cn: &str) -> Vec<u8> {
        let atv = der_seq(&[
            &[0x06, 0x03, 0x55, 0x04, 0x03],
            &der_tlv(0x0c, cn.as_bytes()),
        ]);
        der_seq(&[&der_tlv(0x31, &atv)])
    }

    fn sign_cert(
        serial: u8,
        issuer_cn: &str,
        subject_cn: &str,
        subject_pub: &[u8],
        signer: &Ed25519KeyPair,
        expired: bool,
        extensions: &[Vec<u8>],
    ) -> CertificateDer<'static> {
        let alg = &[0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70]; // Ed25519
        let validity: &[u8] = if expired {
            b"\x30\x1e\x17\x0d000101000000Z\x17\x0d010101000000Z"
        } else {
            b"\x30\x1e\x17\x0d200101000000Z\x17\x0d491231235959Z"
        };
        let mut pub_bits = Vec::with_capacity(1 + subject_pub.len());
        pub_bits.push(0);
        pub_bits.extend_from_slice(subject_pub);
        let spki = der_seq(&[alg, &der_tlv(0x03, &pub_bits)]);
        let ext_refs: Vec<&[u8]> = extensions.iter().map(Vec::as_slice).collect();
        let ext_wrap = der_tlv(0xa3, &der_seq(&ext_refs));
        let serial_der = [0x02, 0x01, serial];
        let tbs = der_seq(&[
            b"\xa0\x03\x02\x01\x02",
            &serial_der,
            alg,
            &der_cn(issuer_cn),
            validity,
            &der_cn(subject_cn),
            &spki,
            &ext_wrap,
        ]);
        let sig = signer.sign(&tbs);
        let mut sig_bits = Vec::with_capacity(1 + sig.as_ref().len());
        sig_bits.push(0);
        sig_bits.extend_from_slice(sig.as_ref());
        CertificateDer::from(der_seq(&[&tbs, alg, &der_tlv(0x03, &sig_bits)]))
    }

    fn ca_extensions() -> Vec<Vec<u8>> {
        let bc = der_seq(&[
            &[0x06, 0x03, 0x55, 0x1d, 0x13],
            &[0x01, 0x01, 0xff],
            &der_tlv(0x04, &[0x30, 0x03, 0x01, 0x01, 0xff]),
        ]);
        let ku = der_seq(&[
            &[0x06, 0x03, 0x55, 0x1d, 0x0f],
            &[0x01, 0x01, 0xff],
            &der_tlv(0x04, &[0x03, 0x02, 0x02, 0x04]),
        ]);
        vec![bc, ku]
    }

    fn leaf_extensions(ip: Option<[u8; 4]>, dns: Option<&str>) -> Vec<Vec<u8>> {
        let bc = der_seq(&[
            &[0x06, 0x03, 0x55, 0x1d, 0x13],
            &[0x01, 0x01, 0xff],
            &der_tlv(0x04, &[0x30, 0x00]),
        ]);
        let eku = der_seq(&[
            &[0x06, 0x03, 0x55, 0x1d, 0x25],
            &der_tlv(
                0x04,
                &der_seq(&[&[0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01]]),
            ),
        ]);
        let mut san_items = Vec::new();
        if let Some(octets) = ip {
            san_items.push(der_tlv(0x87, &octets));
        }
        if let Some(name) = dns {
            san_items.push(der_tlv(0x82, name.as_bytes()));
        }
        let san_refs: Vec<&[u8]> = san_items.iter().map(Vec::as_slice).collect();
        let san = der_seq(&[
            &[0x06, 0x03, 0x55, 0x1d, 0x11],
            &der_tlv(0x04, &der_seq(&san_refs)),
        ]);
        vec![bc, eku, san]
    }

    pub(super) enum ChainKind {
        ValidFullChain,
        MissingIntermediate,
        ExpiredIntermediate,
        DnsMismatch,
    }

    pub(super) fn build(
        kind: ChainKind,
    ) -> (tokio_rustls::TlsAcceptor, tokio_rustls::TlsConnector) {
        let rng = SystemRandom::new();
        let root_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let root_key = Ed25519KeyPair::from_pkcs8(root_pkcs8.as_ref()).unwrap();
        let inter_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let inter_key = Ed25519KeyPair::from_pkcs8(inter_pkcs8.as_ref()).unwrap();
        let leaf_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let leaf_key = Ed25519KeyPair::from_pkcs8(leaf_pkcs8.as_ref()).unwrap();

        let root_cert = sign_cert(
            1,
            "monarr-test-root",
            "monarr-test-root",
            root_key.public_key().as_ref(),
            &root_key,
            false,
            &ca_extensions(),
        );
        let inter_expired = matches!(kind, ChainKind::ExpiredIntermediate);
        let inter_cert = sign_cert(
            2,
            "monarr-test-root",
            "monarr-test-intermediate",
            inter_key.public_key().as_ref(),
            &root_key,
            inter_expired,
            &ca_extensions(),
        );
        let leaf_ext = match kind {
            ChainKind::DnsMismatch => leaf_extensions(None, Some("wrong.nntp.invalid")),
            _ => leaf_extensions(Some([127, 0, 0, 1]), Some("localhost")),
        };
        let leaf_cert = sign_cert(
            3,
            "monarr-test-intermediate",
            "monarr-test-leaf",
            leaf_key.public_key().as_ref(),
            &inter_key,
            false,
            &leaf_ext,
        );
        let server_chain = match kind {
            ChainKind::MissingIntermediate => vec![leaf_cert],
            _ => vec![leaf_cert, inter_cert],
        };

        // Workspace pins ring to avoid aws-lc-rs C/assembly toolchain in static musl builds.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_cfg = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                server_chain,
                PrivatePkcs8KeyDer::from(leaf_pkcs8.as_ref().to_vec()).into(),
            )
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(root_cert).unwrap();
        let client_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (Arc::new(server_cfg).into(), Arc::new(client_cfg).into())
    }
}

#[tokio::test]
async fn provider_tls_rejects_dns_hostname_mismatch_before_auth_and_fails_over() {
    use recorded::Recorded;
    use rustls::{pki_types::ServerName, CertificateError, Error::InvalidCertificate};
    use tokio::net::TcpStream;

    const USER: &str = "synthetic-dns-user";
    const PASS: &str = "synthetic-dns-pass";

    let (tls, trusted) = tls_chain_fixture::build(tls_chain_fixture::ChainKind::DnsMismatch);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let primary = tokio::spawn(async move {
        let mut seen = Vec::new();
        for _ in 0..2 {
            let raw = Recorded(listener.accept().await.unwrap().0, Vec::new());
            let Err((_, mut raw)) = tls.accept(raw).into_fallible().await else {
                panic!("mismatched DNS SAN certificate unexpectedly completed handshake");
            };
            let _ = timeout(Duration::from_secs(3), raw.read_to_end(&mut Vec::new()))
                .await
                .unwrap();
            seen.push(raw.1);
        }
        seen
    });

    // Direct validation must fail specifically for DNS hostname mismatch.
    let socket = TcpStream::connect(address).await.unwrap();
    let sni = ServerName::try_from("news.example.invalid").unwrap();
    let err = trusted.connect(sni, socket).await.unwrap_err();
    let Some(InvalidCertificate(reason)) = err
        .get_ref()
        .and_then(|e| e.downcast_ref::<rustls::Error>())
    else {
        panic!("expected DNS certificate failure, got {err}");
    };
    assert!(
        matches!(reason, CertificateError::NotValidForNameContext { .. }),
        "{reason:?}"
    );

    // Scheduler path using DNS host ("localhost") must reject before auth/BODY and fail over.
    let (fill, calls, _, stop) = spawn_mock_nntp_server(article(), None).await;
    let mut candidate = server(address.port(), 0);
    candidate.host = "localhost".into();
    candidate.use_tls = true;
    candidate.username = Some(USER.into());
    candidate.password = Some(PASS.into());
    let engine = UsenetEngine::new(UsenetConfig {
        servers: vec![candidate, server(fill, 1)],
        ..Default::default()
    });
    let data = nntp::TEST_TLS_CONFIG
        .scope(
            trusted.config().clone(),
            scheduled_article(&engine, "id@test"),
        )
        .await;
    assert_eq!(data, b"data");
    let status = engine.inner.servers[0].status();
    assert_eq!(status.last_failure_class.as_deref(), Some("tls"));
    assert!(!status.auth_rejected);
    assert_eq!(status.body_wire_bytes, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let seen = timeout(Duration::from_secs(3), primary)
        .await
        .unwrap()
        .unwrap();
    for raw in seen {
        assert_eq!(raw.first(), Some(&0x16));
        for plain in [
            &b"AUTHINFO"[..],
            b"BODY",
            b"id@test",
            USER.as_bytes(),
            PASS.as_bytes(),
        ] {
            assert!(!raw.windows(plain.len()).any(|w| w == plain));
        }
    }
    stop.cancel();
}

#[tokio::test]
async fn provider_tls_verifies_intermediate_ca_chain_and_rejects_missing_or_expired_intermediate() {
    use recorded::Recorded;
    use rustls::{pki_types::ServerName, CertificateError, Error::InvalidCertificate};
    use tokio::net::TcpStream;

    const USER: &str = "synthetic-chain-user";
    const PASS: &str = "synthetic-chain-pass";

    // 1. Positive control: full 3-tier Root -> Intermediate -> Leaf chain succeeds
    //    when only the Root CA is trusted.
    {
        let (tls, trusted) = tls_chain_fixture::build(tls_chain_fixture::ChainKind::ValidFullChain);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let payload = article()["id@test"].clone();
        let primary = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let stream = tls.accept(sock).await.unwrap();
            let (r, mut w) = tokio::io::split(stream);
            let mut lines = BufReader::new(r).lines();
            w.write_all(b"200 ready\r\n").await.unwrap();
            w.flush().await.unwrap();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                format!("AUTHINFO USER {USER}")
            );
            w.write_all(b"381 pass\r\n").await.unwrap();
            w.flush().await.unwrap();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                format!("AUTHINFO PASS {PASS}")
            );
            w.write_all(b"281 ok\r\n").await.unwrap();
            w.flush().await.unwrap();
            assert_eq!(lines.next_line().await.unwrap().unwrap(), "BODY <id@test>");
            w.write_all(b"222 0 <id@test> body\r\n").await.unwrap();
            w.write_all(&payload).await.unwrap();
            w.write_all(b".\r\n").await.unwrap();
            w.flush().await.unwrap();
            let _ = w.shutdown().await;
        });
        let (fill, fill_calls, _, stop_fill) = spawn_mock_nntp_server(article(), None).await;
        let mut candidate = server(port, 0);
        candidate.use_tls = true;
        candidate.username = Some(USER.into());
        candidate.password = Some(PASS.into());
        let engine = UsenetEngine::new(UsenetConfig {
            servers: vec![candidate, server(fill, 1)],
            ..Default::default()
        });
        let data = nntp::TEST_TLS_CONFIG
            .scope(
                trusted.config().clone(),
                scheduled_article(&engine, "id@test"),
            )
            .await;
        assert_eq!(data, b"data");
        assert_eq!(fill_calls.load(Ordering::SeqCst), 0);
        let status = engine.inner.servers[0].status();
        assert!(status.last_success_at.is_some());
        assert!(status.last_failure_class.is_none());
        assert!(status.body_wire_bytes > 0);
        timeout(Duration::from_secs(3), primary)
            .await
            .unwrap()
            .unwrap();
        stop_fill.cancel();
    }

    // 2. Negative controls: missing intermediate & expired intermediate both fail
    //    before any AUTHINFO/BODY command and fail over to fill.
    for (kind, expect_expired) in [
        (tls_chain_fixture::ChainKind::MissingIntermediate, false),
        (tls_chain_fixture::ChainKind::ExpiredIntermediate, true),
    ] {
        let (tls, trusted) = tls_chain_fixture::build(kind);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let primary = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let raw = Recorded(listener.accept().await.unwrap().0, Vec::new());
                let Err((_, mut raw)) = tls.accept(raw).into_fallible().await else {
                    panic!("invalid intermediate chain unexpectedly completed handshake");
                };
                let _ = timeout(Duration::from_secs(3), raw.read_to_end(&mut Vec::new()))
                    .await
                    .unwrap();
                seen.push(raw.1);
            }
            seen
        });

        let socket = TcpStream::connect(address).await.unwrap();
        let err = trusted
            .connect(ServerName::from(address.ip()), socket)
            .await
            .unwrap_err();
        let Some(InvalidCertificate(reason)) = err
            .get_ref()
            .and_then(|e| e.downcast_ref::<rustls::Error>())
        else {
            panic!("expected certificate error, got {err}");
        };
        if expect_expired {
            assert!(
                matches!(reason, CertificateError::ExpiredContext { .. }),
                "{reason:?}"
            );
        } else {
            assert!(
                matches!(reason, CertificateError::UnknownIssuer),
                "{reason:?}"
            );
        }

        let (fill, calls, _, stop) = spawn_mock_nntp_server(article(), None).await;
        let mut candidate = server(address.port(), 0);
        candidate.use_tls = true;
        candidate.username = Some(USER.into());
        candidate.password = Some(PASS.into());
        let engine = UsenetEngine::new(UsenetConfig {
            servers: vec![candidate, server(fill, 1)],
            ..Default::default()
        });
        let data = nntp::TEST_TLS_CONFIG
            .scope(
                trusted.config().clone(),
                scheduled_article(&engine, "id@test"),
            )
            .await;
        assert_eq!(data, b"data");
        let status = engine.inner.servers[0].status();
        assert_eq!(status.last_failure_class.as_deref(), Some("tls"));
        assert!(!status.auth_rejected);
        assert_eq!(status.body_wire_bytes, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let seen = timeout(Duration::from_secs(3), primary)
            .await
            .unwrap()
            .unwrap();
        for raw in seen {
            assert_eq!(raw.first(), Some(&0x16));
            for plain in [
                &b"AUTHINFO"[..],
                b"BODY",
                b"id@test",
                USER.as_bytes(),
                PASS.as_bytes(),
            ] {
                assert!(!raw.windows(plain.len()).any(|w| w == plain));
            }
        }
        stop.cancel();
    }
}

#[tokio::test]
async fn provider_quota_two_restart_checkpoint_and_rollover_never_refetches_completed_segments() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("quota-two-restarts.db");
    let p1 = make_yenc_part("clip.mkv", 12, 1, 3, 1, b"1111");
    let p2 = make_yenc_part("clip.mkv", 12, 2, 3, 5, b"2222");
    let p3 = make_yenc_part("clip.mkv", 12, 3, 3, 9, b"3333");
    let w1 = p1.len() as u64 + 3;
    let w2 = p2.len() as u64 + 3;
    let w3 = p3.len() as u64 + 3;
    let (port, calls, _, stop) = spawn_mock_nntp_server(
        ArticleMap::from([
            ("q1@test".into(), p1),
            ("q2@test".into(), p2),
            ("q3@test".into(), p3),
        ]),
        None,
    )
    .await;
    let nzb = make_nzb(
        "clip",
        &[(1, 4, "q1@test"), (2, 4, "q2@test"), (3, 4, "q3@test")],
    );
    let mut cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        servers: vec![server(port, 0)],
        daily_quota_bytes: Some(MAX_BODY_WIRE_BYTES),
        verify_par2: false,
        ..Default::default()
    };
    let cancel = CancellationToken::new();
    let mut workers = JoinSet::new();

    // Run 1: fetches segment 1 and hits the single-reservation daily quota cap.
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
        let held = engine.get_transfer(&job.id).await.unwrap().unwrap();
        assert_eq!(held.client_state.as_deref(), Some("daily_quota"));
        assert_eq!(held.downloaded_bytes, 4);
        assert_eq!(engine.status().await.daily_quota.unwrap().charged_bytes, w1);
        job.id
    };
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Restart 1: same exhausted daily quota -> remains blocked, 0 new BODY fetches.
    {
        let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
        engine.ensure_jobs_loaded().await.unwrap();
        engine.dispatch_queued_jobs(&cancel, &mut workers).await;
        assert!(workers.is_empty());
        assert!(engine.status().await.daily_quota.unwrap().blocked);
        assert_eq!(engine.status().await.daily_quota.unwrap().charged_bytes, w1);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Restart 2: raised allowance -> fetches ONLY segments 2 and 3, exact 3 BODY requests total.
    cfg.daily_quota_bytes = Some(MAX_BODY_WIRE_BYTES * 4);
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
        assert_eq!(std::fs::read(&done.files[0].path).unwrap(), b"111122223333");
        assert_eq!(
            engine.status().await.daily_quota.unwrap().charged_bytes,
            w1 + w2 + w3
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    stop.cancel();
}
