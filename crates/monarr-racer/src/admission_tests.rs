use super::*;
use std::sync::Barrier;

fn make_engine(
    filters: Vec<AutobrrFilterConfig>,
) -> (RacerEngine, tokio::sync::broadcast::Receiver<MonarrEvent>) {
    let events = EventBus::default();
    let rx = events.subscribe();
    let eng = RacerEngine::new(
        RacerConfig {
            listen_only: false,
            ..Default::default()
        },
        events,
    );
    eng.set_autobrr_filters(filters).unwrap();
    (eng, rx)
}

fn make_announce(tracker: &str, title: &str, info_hash: Option<&str>) -> IrcAnnounce {
    IrcAnnounce {
        tracker: tracker.to_string(),
        title: title.to_string(),
        download_url: format!("irc://{tracker}/torrent/1"),
        size_bytes: 2_000_000_000,
        is_freeleech: true,
        metadata: Some(AnnounceMetadata {
            resolution: Some("1080p".to_string()),
            info_hash: info_hash.map(ToString::to_string),
            ..Default::default()
        }),
    }
}

fn drain_release_announced(
    rx: &mut tokio::sync::broadcast::Receiver<MonarrEvent>,
) -> Vec<(String, String, Option<String>)> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let MonarrEvent::ReleaseAnnounced {
            tracker,
            title,
            filter_id,
            ..
        } = ev
        {
            out.push((tracker, title, filter_id));
        }
    }
    out
}

#[test]
fn admission_accepts_dedups_rejects_and_avoids_poisoned_rate_limit_duplicate() {
    let filter = AutobrrFilterConfig {
        id: Some("f-ptp-1080p".to_string()),
        name: "PTP-1080p".to_string(),
        enabled: true,
        trackers: vec!["ptp".to_string()],
        resolutions: vec!["1080p".to_string()],
        dedup_window_hours: Some(12),
        max_downloads_per_hour: Some(1),
        ..Default::default()
    };
    let (eng, mut rx) = make_engine(vec![filter]);

    // 1) Accepted release creates one intent and one ReleaseAnnounced event.
    let first = make_announce(
        "ptp",
        "Movie.One.2025.1080p.BluRay",
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
    );
    let m1 = eng
        .process_announce(first.clone())
        .expect("first release should match");
    assert_eq!(m1.filter_name, "PTP-1080p");
    let emitted = drain_release_announced(&mut rx);
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].0, "ptp");
    assert_eq!(emitted[0].1, "Movie.One.2025.1080p.BluRay");
    assert_eq!(emitted[0].2.as_deref(), Some("f-ptp-1080p"));

    // Leave room so a rate limit cannot mask broken duplicate/tracker checks.
    *eng.rate_limiter.lock().unwrap() = FilterRateLimiter::new();
    // 2) Duplicate by title (different hash) is suppressed.
    let dup_title = make_announce(
        "ptp",
        "Movie.One.2025.1080p.BluRay",
        Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
    );
    assert!(eng.process_announce(dup_title).is_none());
    assert!(drain_release_announced(&mut rx).is_empty());

    // 3) Duplicate by info_hash (different title) is suppressed.
    let dup_hash = make_announce(
        "ptp",
        "Movie.One.REPACK.2025.1080p.BluRay",
        Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
    );
    assert!(eng.process_announce(dup_hash).is_none());
    assert!(drain_release_announced(&mut rx).is_empty());

    // 4) Rejected tracker is suppressed.
    let wrong_tracker = make_announce(
        "btn",
        "Movie.Two.2025.1080p.BluRay",
        Some("cccccccccccccccccccccccccccccccccccccccc"),
    );
    assert!(eng.process_announce(wrong_tracker).is_none());
    assert!(drain_release_announced(&mut rx).is_empty());

    let allowed = make_announce("ptp", "Movie.Four.2025.1080p.BluRay", None);
    assert!(eng.process_announce(allowed).is_some());
    assert_eq!(drain_release_announced(&mut rx).len(), 1);
    // 5) Another distinct release is denied by the hourly rate limit.
    let second = make_announce(
        "ptp",
        "Movie.Three.2025.1080p.BluRay",
        Some("dddddddddddddddddddddddddddddddddddddddd"),
    );
    assert!(
        eng.process_announce(second.clone()).is_none(),
        "second distinct release should be rate-limited"
    );
    assert!(drain_release_announced(&mut rx).is_empty());

    // 6) Resetting only rate_limiter allows replaying `second` (proves no poisoned duplicate).
    *eng.rate_limiter.lock().unwrap_or_else(|e| e.into_inner()) = FilterRateLimiter::new();
    let replayed = eng.process_announce(second);
    assert!(
        replayed.is_some(),
        "rate-limited release must not poison duplicate cache"
    );
    let emitted_after_reset = drain_release_announced(&mut rx);
    assert_eq!(emitted_after_reset.len(), 1);
    assert_eq!(emitted_after_reset[0].1, "Movie.Three.2025.1080p.BluRay");
    assert_eq!(eng.status_snapshot()["outbound_messages_sent"], 0);
}

#[test]
fn admission_simultaneous_duplicate_arrivals_race_one_matched_intent() {
    let filter = AutobrrFilterConfig {
        id: Some("f-race".to_string()),
        name: "Race-Dedup".to_string(),
        enabled: true,
        trackers: vec!["ptp".to_string()],
        dedup_window_hours: Some(12),
        ..Default::default()
    };
    let (eng, mut rx) = make_engine(vec![filter]);
    let eng = Arc::new(eng);

    let workers = 8usize;
    let barrier = Arc::new(Barrier::new(workers));
    let ann = make_announce(
        "ptp",
        "Simultaneous.Release.2025.1080p.BluRay",
        Some("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"),
    );

    let handles: Vec<_> = (0..workers)
        .map(|_| {
            let eng = Arc::clone(&eng);
            let barrier = Arc::clone(&barrier);
            let ann = ann.clone();
            std::thread::spawn(move || {
                barrier.wait();
                eng.process_announce(ann).is_some()
            })
        })
        .collect();

    let matched_count = handles
        .into_iter()
        .map(|h| h.join().expect("worker thread panicked"))
        .filter(|accepted| *accepted)
        .count();
    assert_eq!(matched_count, 1, "exactly one concurrent arrival may match");

    let emitted = drain_release_announced(&mut rx);
    assert_eq!(
        emitted.len(),
        1,
        "exactly one ReleaseAnnounced event may be published"
    );
    assert_eq!(eng.status_snapshot()["outbound_messages_sent"], 0);
}

#[tokio::test(flavor = "current_thread")]
async fn saturated_action_queue_spends_neither_rate_slot_nor_dedup_window() {
    let filter = AutobrrFilterConfig {
        id: Some("bounded".into()),
        name: "Bounded".into(),
        enabled: true,
        trackers: vec!["ptp".into()],
        dedup_window_hours: Some(12),
        max_downloads_per_hour: Some(1),
        ..Default::default()
    };
    let (engine, mut events) = make_engine(vec![filter]);
    let action = RacerActionRow {
        id: "catalog".into(),
        filter_id: "bounded".into(),
        name: "Catalog".into(),
        action_type: "internal_catalog".into(),
        enabled: true,
        priority: 0,
        continue_on_error: false,
        delay_secs: 0,
        max_grabs_per_hour: None,
        retry_max: 0,
        retry_backoff_secs: 0,
        config_json: serde_json::json!({}),
        updated_at: chrono::Utc::now(),
    };
    engine.set_filter_actions(HashMap::from([("bounded".into(), vec![action])]));
    let (pipe, worker) =
        ActionPipeline::spawn_supervised(ActionExecutionDeps::default(), CancellationToken::new());
    engine.attach_action_pipeline(pipe.clone());
    // Reserve every slot synchronously. The worker cannot run until we yield.
    let mut slots = (0..ACTION_QUEUE_CAP)
        .map(|_| pipe.try_reserve().unwrap())
        .collect::<Vec<_>>();
    let release = make_announce("ptp", "Full.Queue.2025.1080p.BluRay", None);
    assert!(engine.process_announce(release.clone()).is_none());
    drop(slots.pop().unwrap());
    assert!(engine.process_announce(release.clone()).is_some());
    assert!(
        pipe.try_reserve().is_err(),
        "winner must take the free slot"
    );
    drop(slots);
    assert!(engine.process_announce(release).is_none());
    assert!(drain_release_announced(&mut events).is_empty());
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
}

#[tokio::test(flavor = "current_thread")]
async fn restart_restores_accepted_matched_dedup_history_with_actual_times_and_aged_negative_control(
) {
    use monarr_db::{Database, RacerFilterRow};

    struct TempDbCleanup(std::path::PathBuf);
    impl Drop for TempDbCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(self.0.with_extension("db-wal"));
            let _ = std::fs::remove_file(self.0.with_extension("db-shm"));
        }
    }

    let db_path = std::env::temp_dir().join(format!(
        "monarr_racer_restart_dedup_{}_{}.db",
        std::process::id(),
        generate_announce_id()
    ));
    let _cleanup = TempDbCleanup(db_path.clone());
    let db = Arc::new(Database::open(&db_path).expect("file-backed db"));
    let store = Arc::new(RacerStore::new(db));
    let now = Utc::now();

    let filter_cfg = AutobrrFilterConfig {
        id: Some("f-restart".to_string()),
        name: "PTP-Restart".to_string(),
        enabled: true,
        trackers: vec!["ptp".to_string()],
        resolutions: vec!["1080p".to_string()],
        dedup_window_hours: Some(12),
        ..Default::default()
    };
    store
        .upsert_filter(&RacerFilterRow {
            id: "f-restart".to_string(),
            name: "PTP-Restart".to_string(),
            enabled: true,
            priority: 0,
            filter_json: serde_json::to_value(&filter_cfg).unwrap(),
            updated_at: now,
        })
        .await
        .unwrap();

    let make_row = |id: &str,
                    title: &str,
                    info_hash: Option<&str>,
                    decision: &str,
                    action_summary: Vec<ActionExecutionSummary>,
                    created_at: DateTime<Utc>| RacerAnnounceRow {
        id: id.to_string(),
        network_id: Some("ptp".to_string()),
        tracker_key: "ptp".to_string(),
        channel: "#announce".to_string(),
        sender: "bot".to_string(),
        title: title.to_string(),
        category: None,
        size_bytes: 2_000_000_000,
        is_freeleech: true,
        is_fasttorrent: false,
        uploader: None,
        info_hash: info_hash.map(ToString::to_string),
        download_locator: "irc://ptp/torrent/1".to_string(),
        matched_filter_id: Some("f-restart".to_string()),
        matched_filter_name: Some("PTP-Restart".to_string()),
        decision: decision.to_string(),
        rejection_reason: None,
        action_summary,
        created_at,
    };

    // 1) Recent accepted matched announce (implicit/empty action_summary) within 12h TTL.
    store
        .insert_announce_and_prune(
            &make_row(
                "ann-fresh-empty",
                "Fresh.Accepted.2025.1080p.BluRay",
                Some("1111111111111111111111111111111111111111"),
                "matched",
                vec![],
                now - ChronoDuration::hours(2),
            ),
            MAX_RACER_ANNOUNCES_ROWS,
        )
        .await
        .unwrap();

    // 2) Recent accepted matched announce with explicit succeeded action within 12h TTL.
    store
        .insert_announce_and_prune(
            &make_row(
                "ann-fresh-ok",
                "Fresh.Succeeded.2025.1080p.BluRay",
                Some("2222222222222222222222222222222222222222"),
                "matched",
                vec![ActionExecutionSummary {
                    action_id: "act-1".to_string(),
                    action_type: "transfer_client".to_string(),
                    status: "succeeded".to_string(),
                    latency_ms: 12,
                    detail: None,
                }],
                now - ChronoDuration::hours(1),
            ),
            MAX_RACER_ANNOUNCES_ROWS,
        )
        .await
        .unwrap();

    // 2b) Recent matched announce with explicit pending action (simulated crash after intent before result known).
    store
        .insert_announce_and_prune(
            &make_row(
                "ann-fresh-pending",
                "Fresh.Pending.2025.1080p.BluRay",
                Some("2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a"),
                "matched",
                vec![ActionExecutionSummary {
                    action_id: "act-1".to_string(),
                    action_type: "transfer_client".to_string(),
                    status: "pending".to_string(),
                    latency_ms: 0,
                    detail: None,
                }],
                now - ChronoDuration::hours(1),
            ),
            MAX_RACER_ANNOUNCES_ROWS,
        )
        .await
        .unwrap();

    // 3) Aged negative control: matched 13h ago (> 12h dedup_window_hours).
    store
        .insert_announce_and_prune(
            &make_row(
                "ann-aged",
                "Aged.Control.2025.1080p.BluRay",
                Some("3333333333333333333333333333333333333333"),
                "matched",
                vec![],
                now - ChronoDuration::hours(13),
            ),
            MAX_RACER_ANNOUNCES_ROWS,
        )
        .await
        .unwrap();

    // 4) Failed action negative control: matched decision, but action failed.
    store
        .insert_announce_and_prune(
            &make_row(
                "ann-failed-act",
                "Failed.Action.2025.1080p.BluRay",
                Some("4444444444444444444444444444444444444444"),
                "matched",
                vec![ActionExecutionSummary {
                    action_id: "act-1".to_string(),
                    action_type: "transfer_client".to_string(),
                    status: "failed".to_string(),
                    latency_ms: 5,
                    detail: Some("backend error".to_string()),
                }],
                now - ChronoDuration::hours(1),
            ),
            MAX_RACER_ANNOUNCES_ROWS,
        )
        .await
        .unwrap();

    // 5) Non-matched decision negative control.
    store
        .insert_announce_and_prune(
            &make_row(
                "ann-rejected",
                "Rejected.Decision.2025.1080p.BluRay",
                Some("5555555555555555555555555555555555555555"),
                "rejected",
                vec![],
                now - ChronoDuration::hours(1),
            ),
            MAX_RACER_ANNOUNCES_ROWS,
        )
        .await
        .unwrap();

    // Close and reopen the file-backed database to exercise a real restart boundary.
    drop(store);
    let db = Arc::new(Database::open(&db_path).expect("reopen file-backed db"));
    let store = Arc::new(RacerStore::new(db));

    // Fresh boot engine loads filters and restores dedup history from real store.
    let events = EventBus::default();
    let mut rx = events.subscribe();
    let engine = RacerEngine::new(
        RacerConfig {
            listen_only: false,
            ..Default::default()
        },
        events,
    );
    engine.attach_store(Arc::clone(&store));
    engine.reload_from_store().await.unwrap();

    // Restored title duplicate is suppressed.
    assert!(engine
        .process_announce(make_announce(
            "ptp",
            "Fresh.Accepted.2025.1080p.BluRay",
            Some("9999999999999999999999999999999999999999"),
        ))
        .is_none());
    // Restored info_hash duplicate (case-insensitive) is suppressed.
    assert!(engine
        .process_announce(make_announce(
            "ptp",
            "Fresh.Accepted.REPACK.2025.1080p.BluRay",
            Some("1111111111111111111111111111111111111111"),
        ))
        .is_none());
    // Restored succeeded-action announce is suppressed.
    assert!(engine
        .process_announce(make_announce(
            "ptp",
            "Fresh.Succeeded.2025.1080p.BluRay",
            None,
        ))
        .is_none());
    // Restored pending-action announce (simulated crash after intent before result known)
    // holds identity on restart: duplicate arrival is suppressed with no event.
    assert!(engine
        .process_announce(make_announce(
            "ptp",
            "Fresh.Pending.2025.1080p.BluRay",
            Some("2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a"),
        ))
        .is_none());
    assert!(engine
        .process_announce(make_announce(
            "ptp",
            "Fresh.Pending.REPACK.2025.1080p.BluRay",
            Some("2A2A2A2A2A2A2A2A2A2A2A2A2A2A2A2A2A2A2A2A"),
        ))
        .is_none());
    assert!(drain_release_announced(&mut rx).is_empty());

    // Pending row remains pending in the store and is never counted as succeeded.
    let pending_row = store
        .get_announce("ann-fresh-pending")
        .await
        .unwrap()
        .expect("pending announce row must remain in store");
    assert_eq!(pending_row.decision, "matched");
    assert_eq!(pending_row.action_summary.len(), 1);
    assert_eq!(pending_row.action_summary[0].status, "pending");
    assert!(pending_row
        .action_summary
        .iter()
        .all(|s| s.status != "succeeded"));

    // Aged negative control (> 12h) is NOT suppressed.
    assert!(engine
        .process_announce(make_announce(
            "ptp",
            "Aged.Control.2025.1080p.BluRay",
            Some("3333333333333333333333333333333333333333"),
        ))
        .is_some());

    // Failed-action announce is NOT suppressed.
    assert!(engine
        .process_announce(make_announce(
            "ptp",
            "Failed.Action.2025.1080p.BluRay",
            Some("4444444444444444444444444444444444444444"),
        ))
        .is_some());

    // Rejected-decision announce is NOT suppressed.
    assert!(engine
        .process_announce(make_announce(
            "ptp",
            "Rejected.Decision.2025.1080p.BluRay",
            Some("5555555555555555555555555555555555555555"),
        ))
        .is_some());

    // Live announce is recorded, and subsequent reload_from_store does not clear live cache.
    let live = make_announce(
        "ptp",
        "Live.After.Boot.2025.1080p.BluRay",
        Some("6666666666666666666666666666666666666666"),
    );
    assert!(engine.process_announce(live.clone()).is_some());
    engine.reload_from_store().await.unwrap();
    assert!(engine.process_announce(live).is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn restore_dedup_preserves_newer_live_timestamp_avoids_double_restore_and_live_replay() {
    use monarr_db::{Database, RacerFilterRow};

    let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
    let store = Arc::new(RacerStore::new(db));
    let now = Utc::now();

    let filter_cfg = AutobrrFilterConfig {
        id: Some("f-live-ts".to_string()),
        name: "PTP-Live-TS".to_string(),
        enabled: true,
        trackers: vec!["ptp".to_string()],
        resolutions: vec!["1080p".to_string()],
        dedup_window_hours: Some(12),
        ..Default::default()
    };
    store
        .upsert_filter(&RacerFilterRow {
            id: "f-live-ts".to_string(),
            name: "PTP-Live-TS".to_string(),
            enabled: true,
            priority: 0,
            filter_json: serde_json::to_value(&filter_cfg).unwrap(),
            updated_at: now,
        })
        .await
        .unwrap();

    let older_row =
        |id: &str, title: &str, hash: &str, created_at: DateTime<Utc>| RacerAnnounceRow {
            id: id.to_string(),
            network_id: Some("ptp".to_string()),
            tracker_key: "ptp".to_string(),
            channel: "#announce".to_string(),
            sender: "bot".to_string(),
            title: title.to_string(),
            category: None,
            size_bytes: 2_000_000_000,
            is_freeleech: true,
            is_fasttorrent: false,
            uploader: None,
            info_hash: Some(hash.to_string()),
            download_locator: "irc://ptp/torrent/1".to_string(),
            matched_filter_id: Some("f-live-ts".to_string()),
            matched_filter_name: Some("PTP-Live-TS".to_string()),
            decision: "matched".to_string(),
            rejection_reason: None,
            action_summary: Vec::new(),
            created_at,
        };

    // Older DB row (10h ago) for the same release that will be admitted live first.
    store
        .insert_announce_and_prune(
            &older_row(
                "ann-older-live",
                "Live.Before.Restore.2025.1080p.BluRay",
                "7777777777777777777777777777777777777777",
                now - ChronoDuration::hours(10),
            ),
            MAX_RACER_ANNOUNCES_ROWS,
        )
        .await
        .unwrap();
    store
        .insert_announce_and_prune(
            &older_row(
                "ann-db-only",
                "Db.Only.2025.1080p.BluRay",
                "8888888888888888888888888888888888888888",
                now - ChronoDuration::hours(3),
            ),
            MAX_RACER_ANNOUNCES_ROWS,
        )
        .await
        .unwrap();

    let (engine, _rx) = make_engine(vec![filter_cfg]);
    // Explicit error when restore is called without store attached.
    assert!(engine.restore_dedup_history().await.is_err());

    // Live announce admitted before store restore records Utc::now().
    assert!(engine
        .process_announce(make_announce(
            "ptp",
            "Live.Before.Restore.2025.1080p.BluRay",
            Some("7777777777777777777777777777777777777777"),
        ))
        .is_some());

    engine.attach_store(Arc::clone(&store));
    // Concurrent restore calls must not double-restore.
    let (r1, r2) = tokio::join!(
        engine.restore_dedup_history(),
        engine.restore_dedup_history()
    );
    assert_eq!(r1.unwrap() + r2.unwrap(), 2);

    // Newer live timestamp must not be overwritten by the 10h-old DB row (still seen within 1h).
    {
        let cache = engine.dup_cache.lock().unwrap();
        assert!(
            cache
                .unseen(
                    "ptp",
                    "Live.Before.Restore.2025.1080p.BluRay",
                    Some("7777777777777777777777777777777777777777"),
                    1,
                )
                .is_none(),
            "newer live timestamp must not be overwritten by older restored timestamp"
        );
    }

    // Live reload must not replay newly inserted DB rows into dup_cache.
    store
        .insert_announce_and_prune(
            &older_row(
                "ann-post-restore",
                "Post.Restore.2025.1080p.BluRay",
                "abababababababababababababababababababab",
                now - ChronoDuration::hours(2),
            ),
            MAX_RACER_ANNOUNCES_ROWS,
        )
        .await
        .unwrap();
    engine.reload_from_store().await.unwrap();
    assert_eq!(engine.restore_dedup_history().await.unwrap(), 0);
    assert!(engine
        .process_announce(make_announce(
            "ptp",
            "Post.Restore.2025.1080p.BluRay",
            Some("abababababababababababababababababababab"),
        ))
        .is_some());
}

#[tokio::test(flavor = "current_thread")]
async fn dedup_u32_max_hours_avoids_overflow_and_startup_without_store_works() {
    use monarr_db::{Database, RacerFilterRow};

    let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
    let store = Arc::new(RacerStore::new(db));
    let filter_cfg = AutobrrFilterConfig {
        id: Some("f-max-h".to_string()),
        name: "PTP-Max-Hours".to_string(),
        enabled: true,
        trackers: vec!["ptp".to_string()],
        dedup_window_hours: Some(u32::MAX),
        ..Default::default()
    };
    store
        .upsert_filter(&RacerFilterRow {
            id: "f-max-h".to_string(),
            name: "PTP-Max-Hours".to_string(),
            enabled: true,
            priority: 0,
            filter_json: serde_json::to_value(&filter_cfg).unwrap(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();

    let (engine, _rx) = make_engine(vec![]);
    engine.attach_store(store);
    engine.reload_from_store().await.unwrap();

    let ann = make_announce(
        "ptp",
        "Max.Hours.2025.1080p.BluRay",
        Some("cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd"),
    );
    assert!(engine.process_announce(ann.clone()).is_some());
    assert!(engine.process_announce(ann).is_none());

    // Startup without store must preserve normal lifecycle.
    let (no_store_engine, _rx2) = make_engine(vec![filter_cfg]);
    let cancel = CancellationToken::new();
    cancel.cancel();
    no_store_engine.run(cancel).await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn action_executor_persists_hourly_budget_and_dedup_receipts_across_restart() {
    use monarr_db::Database;

    struct TempDbCleanup(std::path::PathBuf);
    impl Drop for TempDbCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(self.0.with_extension("db-wal"));
            let _ = std::fs::remove_file(self.0.with_extension("db-shm"));
        }
    }

    let db_path = std::env::temp_dir().join(format!(
        "monarr_racer_action_durability_{}_{}.db",
        std::process::id(),
        generate_announce_id()
    ));
    let _cleanup = TempDbCleanup(db_path.clone());

    let make_action = || RacerActionRow {
        id: "act-durable-cat".to_string(),
        filter_id: "f-dur".to_string(),
        name: "Durable Catalog".to_string(),
        action_type: "internal_catalog".to_string(),
        enabled: true,
        priority: 0,
        continue_on_error: true,
        delay_secs: 0,
        max_grabs_per_hour: Some(2),
        retry_max: 0,
        retry_backoff_secs: 1,
        config_json: serde_json::json!({
            "target_catalog": "movies",
            "max_grabs_per_hour_per_tracker": 1,
        }),
        updated_at: Utc::now(),
    };
    let make_job =
        |ann_id: &str, tracker: &str, title: &str, hash: &str, dry_run: bool| ActionJob {
            announce_id: ann_id.to_string(),
            tracker_key: tracker.to_string(),
            filter_id: "f-dur".to_string(),
            filter_name: "DurableFilter".to_string(),
            announce: make_announce(tracker, title, Some(hash)),
            actions: vec![make_action()],
            dry_run,
        };

    // Boot 1: push 1 live announce on `ptp`, plus a dry-run preview that must NOT mutate accounting.
    {
        let db = Arc::new(Database::open(&db_path).expect("open file db 1"));
        let store = Arc::new(RacerStore::new(db));
        let exec = ActionExecutor::new(ActionExecutionDeps {
            store: Some(Arc::clone(&store)),
            events: EventBus::default(),
            ..Default::default()
        });

        let r1 = exec
            .execute_job(make_job(
                "ann-dur-1",
                "ptp",
                "Movie.Alpha.2026.1080p.BluRay",
                "1010101010101010101010101010101010101010",
                false,
            ))
            .await;
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].status, "succeeded");

        // Dry-run preview on another tracker must succeed as preview without burning budget or dedup.
        let dry = exec
            .execute_job(make_job(
                "ann-dur-dry",
                "btn",
                "Show.Preview.2026.1080p.WEB-DL",
                "2020202020202020202020202020202020202020",
                true,
            ))
            .await;
        assert_eq!(dry.len(), 1);
        assert_eq!(dry[0].status, "dry_run_ok");
        assert_eq!(
            store
                .list_action_hourly_hits("act-durable-cat", Utc::now())
                .await
                .unwrap()
                .len(),
            1,
            "dry-run preview must not burn persisted hourly budget"
        );
        assert_eq!(
            store
                .list_action_dedup_receipts("act-durable-cat")
                .await
                .unwrap()
                .len(),
            1,
            "dry-run preview must not record a dedup receipt"
        );
    }

    // Boot 2: fresh ActionExecutor after real SQLite reopen.
    {
        let db = Arc::new(Database::open(&db_path).expect("reopen file db 2"));
        let store = Arc::new(RacerStore::new(db));
        let exec = ActionExecutor::new(ActionExecutionDeps {
            store: Some(Arc::clone(&store)),
            events: EventBus::default(),
            ..Default::default()
        });

        // Replaying the same release with a new announce_id is suppressed by durable dedup receipt.
        let dup = exec
            .execute_job(make_job(
                "ann-dur-1-replay",
                "ptp",
                "Movie.Alpha.2026.1080p.BluRay",
                "9090909090909090909090909090909090909090",
                false,
            ))
            .await;
        assert_eq!(dup[0].status, "duplicate");

        // A second distinct `ptp` release hits the persisted per-tracker hourly cap (1/hr).
        let ptp_limited = exec
            .execute_job(make_job(
                "ann-dur-2",
                "ptp",
                "Movie.Beta.2026.1080p.BluRay",
                "3030303030303030303030303030303030303030",
                false,
            ))
            .await;
        assert_eq!(ptp_limited[0].status, "rate_limited");

        // The previously dry-run `btn` release succeeds live because dry-run did not poison dedup/budget.
        let btn_ok = exec
            .execute_job(make_job(
                "ann-dur-3",
                "btn",
                "Show.Preview.2026.1080p.WEB-DL",
                "2020202020202020202020202020202020202020",
                false,
            ))
            .await;
        assert_eq!(btn_ok[0].status, "succeeded");
    }

    // Boot 3: second restart verifies action-wide hourly cap (2/hr) still holds across restarts.
    {
        let db = Arc::new(Database::open(&db_path).expect("reopen file db 3"));
        let store = Arc::new(RacerStore::new(db));
        let exec = ActionExecutor::new(ActionExecutionDeps {
            store: Some(store),
            events: EventBus::default(),
            ..Default::default()
        });

        let cap_hit = exec
            .execute_job(make_job(
                "ann-dur-4",
                "hdb",
                "Movie.Gamma.2026.1080p.BluRay",
                "4040404040404040404040404040404040404040",
                false,
            ))
            .await;
        assert_eq!(cap_hit[0].status, "rate_limited");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn action_executor_transfer_client_reconciles_reservation_gate_and_torrent_attempts() {
    use monarr_core::irc_locator::{
        AnnounceDownloadResolver, ResolvedDownloadSpec, ResolvedTorrentBytes,
    };
    use monarr_core::{
        AddTransferRequest, DeletePolicy, TransferAction, TransferBackend, TransferBackendKind,
        TransferInfo, TransferState, TransferTuningPatch,
    };
    use monarr_db::Database;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct StubResolver;
    #[async_trait::async_trait]
    impl AnnounceDownloadResolver for StubResolver {
        async fn resolve_announced_download_url(
            &self,
            _announce_url: &str,
        ) -> Result<ResolvedDownloadSpec> {
            Ok(ResolvedDownloadSpec {
                indexer_id: None,
                tracker_key: "ptp".into(),
                download_url: SecretString::from("https://tracker.test/dl/1"),
                extra_headers: vec![],
                no_proxy: true,
            })
        }

        async fn fetch_announced_torrent_bytes(
            &self,
            _announce_url: &str,
            _max_bytes: usize,
        ) -> Result<ResolvedTorrentBytes> {
            Ok(ResolvedTorrentBytes {
                bytes: b"d4:infod4:name4:testee".to_vec(),
                indexer_id: None,
                tracker_key: "ptp".into(),
                filename: Some("test.torrent".into()),
            })
        }
    }

    struct StubTransferBackend {
        adds: Arc<AtomicUsize>,
        fail_next: Arc<AtomicBool>,
        return_hash: String,
    }
    #[async_trait::async_trait]
    impl TransferBackend for StubTransferBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "qbit-main"
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(Vec::new())
        }
        async fn get_transfer(&self, _info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(None)
        }
        async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(MonarrError::Network("simulated backend failure".into()));
            }
            self.adds.fetch_add(1, Ordering::SeqCst);
            Ok(TransferInfo {
                id: self.return_hash.clone(),
                info_hash: self.return_hash.clone(),
                name: "Reserved.Test".into(),
                backend: TransferBackendKind::Qbittorrent,
                state: TransferState::Downloading,
                is_private: true,
                tracker_domain: Some("passthepopcorn.me".into()),
                category: Some("movies".into()),
                tags: vec![],
                save_path: "/downloads".into(),
                total_bytes: 1024,
                added_at: Utc::now(),
                ..TransferInfo::default()
            })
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
        async fn tune_transfer(
            &self,
            _info_hash: &str,
            _patch: &TransferTuningPatch,
        ) -> Result<()> {
            Ok(())
        }
    }

    struct RecordingGate {
        reject_all: bool,
        releases: Arc<AtomicUsize>,
        commits: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl RacerReservationGate for RecordingGate {
        async fn reserve(&self, req: &RacerReservationRequest) -> Result<RacerReservationDecision> {
            if self.reject_all {
                return Ok(RacerReservationDecision::Rejected {
                    reason: "policy hold active".into(),
                });
            }
            Ok(RacerReservationDecision::Allowed {
                reservation_id: Some(format!("custom:{}", req.announce_id)),
            })
        }
        async fn commit(&self, _reservation_id: &str, _info_hash: &str) -> Result<()> {
            self.commits.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn release(&self, _reservation_id: &str, _reason: &str) -> Result<()> {
            self.releases.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
    let store = Arc::new(RacerStore::new(Arc::clone(&db)));
    let adds = Arc::new(AtomicUsize::new(0));
    let fail_next = Arc::new(AtomicBool::new(false));
    let hash_rss = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let hash_irc = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    // Simulate an active P03/RSS or manual reservation in `torrent_attempts`.
    db.reserve_manual_torrent(
        TransferBackendKind::Qbittorrent,
        "qbit-main",
        Some("movies".into()),
        hash_rss,
    )
    .await
    .unwrap();

    let backend: Arc<dyn TransferBackend> = Arc::new(StubTransferBackend {
        adds: Arc::clone(&adds),
        fail_next: Arc::clone(&fail_next),
        return_hash: hash_irc.to_string(),
    });
    let exec = ActionExecutor::new(ActionExecutionDeps {
        resolver: Some(Arc::new(StubResolver)),
        transfer_backend: Some(Arc::clone(&backend)),
        store: Some(Arc::clone(&store)),
        events: EventBus::default(),
        ..Default::default()
    })
    .with_reservation_gate(Arc::new(StoreReservationGate::new(Arc::clone(&store))));

    let make_tc_action = |id: &str| RacerActionRow {
        id: id.to_string(),
        filter_id: "f-res".to_string(),
        name: "Push qBit".to_string(),
        action_type: "transfer_client".to_string(),
        enabled: true,
        priority: 0,
        continue_on_error: true,
        delay_secs: 0,
        max_grabs_per_hour: Some(1),
        retry_max: 0,
        retry_backoff_secs: 1,
        config_json: serde_json::json!({ "category": "movies" }),
        updated_at: Utc::now(),
    };

    // 1) IRC announce matching an active `torrent_attempts` hash is blocked as duplicate
    //    without touching the download client or wasting the 1/hr budget.
    let dup_rss = exec
        .execute_job(ActionJob {
            announce_id: "ann-res-rss".into(),
            tracker_key: "ptp".into(),
            filter_id: "f-res".into(),
            filter_name: "Movies".into(),
            announce: make_announce("ptp", "Already.Reserved.By.RSS.2026", Some(hash_rss)),
            actions: vec![make_tc_action("act-tc-1")],
            dry_run: false,
        })
        .await;
    assert_eq!(dup_rss[0].status, "duplicate");
    assert_eq!(adds.load(Ordering::SeqCst), 0);
    assert!(
        store
            .list_action_hourly_hits("act-tc-1", Utc::now())
            .await
            .unwrap()
            .is_empty(),
        "duplicate reservation must refund hourly budget hit"
    );

    // 2) Distinct release succeeds once and commits the shared reservation.
    let ok_irc = exec
        .execute_job(ActionJob {
            announce_id: "ann-res-irc-1".into(),
            tracker_key: "ptp".into(),
            filter_id: "f-res".into(),
            filter_name: "Movies".into(),
            announce: make_announce("ptp", "Fresh.IRC.Release.2026", Some(hash_irc)),
            actions: vec![make_tc_action("act-tc-1")],
            dry_run: false,
        })
        .await;
    assert_eq!(ok_irc[0].status, "succeeded");
    assert_eq!(adds.load(Ordering::SeqCst), 1);

    // 3) A different action (`act-tc-2`) racing the same hash/release is blocked by StoreReservationGate.
    let dup_other_action = exec
        .execute_job(ActionJob {
            announce_id: "ann-res-irc-2".into(),
            tracker_key: "ptp".into(),
            filter_id: "f-res".into(),
            filter_name: "Movies".into(),
            announce: make_announce("ptp", "Fresh.IRC.Release.REPACK.2026", Some(hash_irc)),
            actions: vec![make_tc_action("act-tc-2")],
            dry_run: false,
        })
        .await;
    assert_eq!(dup_other_action[0].status, "duplicate");
    assert_eq!(adds.load(Ordering::SeqCst), 1);

    // 4) Custom reservation gate rejection blocks submission, and failed add releases reservation.
    let releases = Arc::new(AtomicUsize::new(0));
    let commits = Arc::new(AtomicUsize::new(0));
    exec.set_reservation_gate(Some(Arc::new(RecordingGate {
        reject_all: true,
        releases: Arc::clone(&releases),
        commits: Arc::clone(&commits),
    })));
    let rejected = exec
        .execute_job(ActionJob {
            announce_id: "ann-res-rej".into(),
            tracker_key: "ptp".into(),
            filter_id: "f-res".into(),
            filter_name: "Movies".into(),
            announce: make_announce(
                "ptp",
                "Held.Release.2026",
                Some("cccccccccccccccccccccccccccccccccccccccc"),
            ),
            actions: vec![make_tc_action("act-tc-3")],
            dry_run: false,
        })
        .await;
    assert_eq!(rejected[0].status, "rejected");
    assert_eq!(adds.load(Ordering::SeqCst), 1);

    exec.set_reservation_gate(Some(Arc::new(RecordingGate {
        reject_all: false,
        releases: Arc::clone(&releases),
        commits: Arc::clone(&commits),
    })));
    fail_next.store(true, Ordering::SeqCst);
    let failed_add = exec
        .execute_job(ActionJob {
            announce_id: "ann-res-fail".into(),
            tracker_key: "ptp".into(),
            filter_id: "f-res".into(),
            filter_name: "Movies".into(),
            announce: make_announce(
                "ptp",
                "Transient.Fail.2026",
                Some("dddddddddddddddddddddddddddddddddddddddd"),
            ),
            actions: vec![make_tc_action("act-tc-4")],
            dry_run: false,
        })
        .await;
    assert_eq!(failed_add[0].status, "failed");
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    assert_eq!(commits.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn passkey_redaction_enforced_across_action_previews_irc_transcripts_and_observations() {
    use monarr_core::config::IrcNetworkConfig;

    let secret_passkey = "SUPER_SECRET_PASSKEY_9999";
    let secret_authkey = "AUTHKEY_SECRET_8888";
    let secret_path_token = "0123456789abcdef0123456789abcdef";
    let secret_irc_pw = "NICKSERV_PW_7777";

    let raw_query_url = format!(
        "https://tracker.example/torrents.php?action=download&id=42&authkey={secret_authkey}&torrent_pass={secret_passkey}"
    );
    let raw_path_url = format!("https://animebytes.tv/torrent/99/download/{secret_path_token}");

    // 1) Action dry-run previews (TransferClient + CrossSeed webhook) + RacerActionExecuted events.
    let events = EventBus::default();
    let mut rx = events.subscribe();
    let exec = ActionExecutor::new(ActionExecutionDeps {
        events: events.clone(),
        ..Default::default()
    });
    let tc_action = RacerActionRow {
        id: "act-preview-tc".into(),
        filter_id: "f-prev".into(),
        name: "Preview TC".into(),
        action_type: "transfer_client".into(),
        enabled: true,
        priority: 0,
        continue_on_error: true,
        delay_secs: 0,
        max_grabs_per_hour: None,
        retry_max: 0,
        retry_backoff_secs: 1,
        config_json: serde_json::json!({ "category": "tv" }),
        updated_at: Utc::now(),
    };
    let cs_action = RacerActionRow {
        id: "act-preview-cs".into(),
        filter_id: "f-prev".into(),
        name: "Preview CS".into(),
        action_type: "cross_seed".into(),
        enabled: true,
        priority: 1,
        continue_on_error: true,
        delay_secs: 0,
        max_grabs_per_hour: None,
        retry_max: 0,
        retry_backoff_secs: 1,
        config_json: serde_json::json!({
            "mode": "webhook",
            "webhook_url": format!("http://127.0.0.1:2468/api/webhook?apikey={secret_passkey}"),
            "allow_private_url": true,
        }),
        updated_at: Utc::now(),
    };
    let job = ActionJob {
        announce_id: "ann-prev-1".into(),
        tracker_key: "ptp".into(),
        filter_id: "f-prev".into(),
        filter_name: "PreviewFilter".into(),
        announce: IrcAnnounce {
            tracker: "ptp".into(),
            title: format!("Movie.2026 passkey={secret_passkey}"),
            download_url: raw_query_url.clone(),
            size_bytes: 1_000_000,
            is_freeleech: true,
            metadata: None,
        },
        actions: vec![tc_action, cs_action],
        dry_run: true,
    };

    let template_out = render_allowlisted_template("{\"title\":\"{{.TorrentName}}\"}", &job);
    assert!(
        !template_out.contains(secret_passkey),
        "webhook template leaked passkey: {template_out}"
    );

    let summaries = exec.execute_job(job).await;
    assert_eq!(summaries.len(), 2);
    for s in &summaries {
        assert_eq!(s.status, "dry_run_ok");
        let detail = s.detail.as_deref().unwrap_or("");
        assert!(
            !detail.contains(secret_passkey) && !detail.contains(secret_authkey),
            "action preview leaked secret: {detail}"
        );
    }
    while let Ok(ev) = rx.try_recv() {
        let serialized = serde_json::to_string(&ev).unwrap();
        assert!(
            !serialized.contains(secret_passkey) && !serialized.contains(secret_authkey),
            "event leaked secret: {serialized}"
        );
    }

    // 2) IRC line/preview redaction catches IRC passwords, embedded URLs, and raw passkey tokens.
    let spec = SupervisedNetworkSpec::from_config(IrcNetworkConfig {
        name: "PTP".into(),
        server: "irc.passthepopcorn.me".into(),
        port: 6697,
        use_tls: true,
        nick: "bot".into(),
        nickserv_password: Some(SecretString::from(secret_irc_pw)),
        announce_bot: Some("Hummingbird".into()),
        tracker_preset: Some("ptp".into()),
        ..IrcNetworkConfig::default()
    });
    let raw_irc = format!(
        "NEW: Movie - {raw_query_url} | mirror {raw_path_url} | torrent_pass={secret_passkey} | IDENTIFY {secret_irc_pw}"
    );
    let clean_irc = irc::redact_irc_line(&raw_irc, &spec);
    assert!(
        !clean_irc.contains(secret_passkey),
        "IRC leaked passkey: {clean_irc}"
    );
    assert!(
        !clean_irc.contains(secret_authkey),
        "IRC leaked authkey: {clean_irc}"
    );
    assert!(
        !clean_irc.contains(secret_path_token),
        "IRC leaked path token: {clean_irc}"
    );
    assert!(
        !clean_irc.contains(secret_irc_pw),
        "IRC leaked nickserv password: {clean_irc}"
    );

    // 3) RacerEngine observations & EventBus stage and redact both query-param and path-token passkeys.
    let (eng, mut eng_rx) = make_engine(vec![]);
    let _ = eng.process_announce(IrcAnnounce {
        tracker: "ab".into(),
        title: format!("Anime.Ep01.1080p passkey={secret_passkey}"),
        download_url: raw_path_url,
        size_bytes: 500_000_000,
        is_freeleech: true,
        metadata: None,
    });
    let snap = serde_json::to_string(&eng.status_snapshot()).unwrap();
    assert!(
        !snap.contains(secret_passkey),
        "status_snapshot leaked passkey: {snap}"
    );
    assert!(
        !snap.contains(secret_path_token),
        "status_snapshot leaked path token: {snap}"
    );
    assert_eq!(eng.status_snapshot()["staged_secrets_count"], 1);
    while let Ok(ev) = eng_rx.try_recv() {
        let serialized = serde_json::to_string(&ev).unwrap();
        assert!(
            !serialized.contains(secret_path_token),
            "EventBus leaked path token: {serialized}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn restart_restores_filter_hourly_rate_limits_from_store() {
    use monarr_db::{Database, RacerFilterRow};

    struct TempDbCleanup(std::path::PathBuf);
    impl Drop for TempDbCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(self.0.with_extension("db-wal"));
            let _ = std::fs::remove_file(self.0.with_extension("db-shm"));
        }
    }

    let db_path = std::env::temp_dir().join(format!(
        "monarr_racer_restart_rl_{}_{}.db",
        std::process::id(),
        generate_announce_id()
    ));
    let _cleanup = TempDbCleanup(db_path.clone());
    let now = Utc::now();

    let filter_cfg = AutobrrFilterConfig {
        id: Some("f-rl-restart".to_string()),
        name: "PTP-Hourly-1".to_string(),
        enabled: true,
        trackers: vec!["ptp".to_string()],
        max_downloads_per_hour: Some(1),
        ..Default::default()
    };

    {
        let db = Arc::new(Database::open(&db_path).expect("open db"));
        let store = Arc::new(RacerStore::new(db));
        store
            .upsert_filter(&RacerFilterRow {
                id: "f-rl-restart".to_string(),
                name: "PTP-Hourly-1".to_string(),
                enabled: true,
                priority: 0,
                filter_json: serde_json::to_value(&filter_cfg).unwrap(),
                updated_at: now,
            })
            .await
            .unwrap();
        store
            .insert_announce_and_prune(
                &RacerAnnounceRow {
                    id: "ann-rl-prior".to_string(),
                    network_id: Some("ptp".to_string()),
                    tracker_key: "ptp".to_string(),
                    channel: "#announce".to_string(),
                    sender: "bot".to_string(),
                    title: "Prior.Movie.2026.1080p.BluRay".to_string(),
                    category: None,
                    size_bytes: 2_000_000_000,
                    is_freeleech: true,
                    is_fasttorrent: false,
                    uploader: None,
                    info_hash: Some("1212121212121212121212121212121212121212".to_string()),
                    download_locator: "irc://ptp/torrent/1".to_string(),
                    matched_filter_id: Some("f-rl-restart".to_string()),
                    matched_filter_name: Some("PTP-Hourly-1".to_string()),
                    decision: "matched".to_string(),
                    rejection_reason: None,
                    action_summary: vec![],
                    created_at: now - ChronoDuration::minutes(10),
                },
                MAX_RACER_ANNOUNCES_ROWS,
            )
            .await
            .unwrap();
    }

    let db = Arc::new(Database::open(&db_path).expect("reopen db"));
    let store = Arc::new(RacerStore::new(db));
    let events = EventBus::default();
    let mut rx = events.subscribe();
    let eng = RacerEngine::new(
        RacerConfig {
            listen_only: false,
            ..Default::default()
        },
        events,
    );
    eng.attach_store(store);
    eng.reload_from_store().await.unwrap();

    // A distinct release within the same hour must be suppressed by the restored hourly filter cap.
    assert!(
        eng.process_announce(make_announce(
            "ptp",
            "Second.Movie.After.Restart.2026.1080p.BluRay",
            Some("3434343434343434343434343434343434343434"),
        ))
        .is_none(),
        "restored filter hourly cap must suppress second grab after restart"
    );
    assert!(drain_release_announced(&mut rx).is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn w06_racer_executor_holds_missing_gate_rechecks_wait_and_withholds_unknown_retry() {
    use crate::store::RacerActionRow;
    use monarr_core::irc_locator::{
        AnnounceDownloadResolver, ResolvedDownloadSpec, ResolvedTorrentBytes,
    };
    use monarr_core::traits::TransferSubmissionError;
    use monarr_core::{
        AddTransferRequest, DeletePolicy, TransferAction, TransferBackend, TransferBackendKind,
        TransferInfo, TransferSource, TransferState,
    };
    use monarr_db::Database;
    use monarr_metainfo::metainfo::TorrentMetainfo;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let mut torrent_bytes =
        b"d8:announce4:test4:infod6:lengthi1024e4:name12:Test.Release12:piece lengthi16384e6:pieces20:"
            .to_vec();
    torrent_bytes.extend_from_slice(&[0x22u8; 20]);
    torrent_bytes.extend_from_slice(b"ee");
    let expected_hash = TorrentMetainfo::from_bytes(&torrent_bytes)
        .expect("valid test torrent")
        .info_hash_v1_hex
        .to_ascii_lowercase();

    struct MetainfoResolver {
        bytes: Vec<u8>,
        fetches: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl AnnounceDownloadResolver for MetainfoResolver {
        async fn resolve_announced_download_url(
            &self,
            _announce_url: &str,
        ) -> Result<ResolvedDownloadSpec> {
            Ok(ResolvedDownloadSpec {
                indexer_id: None,
                tracker_key: "btn".into(),
                download_url: SecretString::from(
                    "https://broadcasthe.net/torrents.php?action=download&id=8801",
                ),
                extra_headers: vec![],
                no_proxy: true,
            })
        }
        async fn fetch_announced_torrent_bytes(
            &self,
            _announce_url: &str,
            _max_bytes: usize,
        ) -> Result<ResolvedTorrentBytes> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            Ok(ResolvedTorrentBytes {
                bytes: self.bytes.clone(),
                indexer_id: None,
                tracker_key: "btn".into(),
                filename: Some("test.torrent".into()),
            })
        }
    }

    struct UnknownControlBackend {
        adds: Arc<AtomicUsize>,
        drop_reply_mode: Arc<Mutex<String>>, // "none" | "absent" | "present"
        inventory: Arc<Mutex<Vec<TransferInfo>>>,
    }
    #[async_trait::async_trait]
    impl TransferBackend for UnknownControlBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "qbit-w06"
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.inventory.lock().unwrap().clone())
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .inventory
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }
        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            self.adds.fetch_add(1, Ordering::SeqCst);
            let hash = match &req.source {
                TransferSource::TorrentBytes(b) => TorrentMetainfo::from_bytes(b)
                    .map(|m| m.info_hash_v1_hex.to_ascii_lowercase())
                    .unwrap_or_default(),
                _ => String::new(),
            };
            let info = TransferInfo {
                id: "rem-w06-1".into(),
                info_hash: hash,
                name: "Test.Release".into(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "qbit-w06".into(),
                state: TransferState::Downloading,
                tags: req.tags.clone(),
                ..Default::default()
            };
            match self.drop_reply_mode.lock().unwrap().as_str() {
                "absent" => return Err(MonarrError::Network("lost reply before add".into())),
                "present" => {
                    self.inventory.lock().unwrap().push(info);
                    return Err(MonarrError::Network("lost reply after add".into()));
                }
                _ => {}
            }
            self.inventory.lock().unwrap().push(info.clone());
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

    struct AmbiguousGate;
    #[async_trait::async_trait]
    impl RacerReservationGate for AmbiguousGate {
        async fn reserve(
            &self,
            _req: &RacerReservationRequest,
        ) -> Result<RacerReservationDecision> {
            Ok(RacerReservationDecision::Allowed {
                reservation_id: Some("ambig".into()),
            })
        }
        fn is_ambiguous(&self) -> bool {
            true
        }
    }

    struct QuotaPolicy {
        quota_blocked: Arc<AtomicBool>,
        inventory_backend: Arc<UnknownControlBackend>,
    }
    #[async_trait::async_trait]
    impl RacerRuntimePolicy for QuotaPolicy {
        async fn check_dispatch_allowed(&self, _req: &RacerPolicyCheckRequest) -> Result<()> {
            Ok(())
        }
        async fn resolve_route(
            &self,
            _req: &RacerPolicyCheckRequest,
        ) -> Result<(TransferBackendKind, String)> {
            Ok((TransferBackendKind::Qbittorrent, "qbit-w06".into()))
        }
        async fn check_metadata_fetch_quota(&self, _req: &RacerPolicyCheckRequest) -> Result<()> {
            if self.quota_blocked.load(Ordering::SeqCst) {
                return Err(MonarrError::Policy("quota exhausted".into()));
            }
            Ok(())
        }
        async fn inspect_instance_transfers(
            &self,
            _driver: TransferBackendKind,
            _instance_id: &str,
        ) -> Result<Vec<TransferInfo>> {
            self.inventory_backend.list_transfers().await
        }
    }

    let db = Arc::new(Database::open_in_memory().unwrap());
    let store = Arc::new(RacerStore::new(Arc::clone(&db)));
    let fetches = Arc::new(AtomicUsize::new(0));
    let adds = Arc::new(AtomicUsize::new(0));
    let drop_reply_mode = Arc::new(Mutex::new("none".to_string()));
    let inventory = Arc::new(Mutex::new(Vec::new()));
    let quota_blocked = Arc::new(AtomicBool::new(false));
    let resolver: Arc<dyn AnnounceDownloadResolver> = Arc::new(MetainfoResolver {
        bytes: torrent_bytes.clone(),
        fetches: Arc::clone(&fetches),
    });
    let backend_concrete = Arc::new(UnknownControlBackend {
        adds: Arc::clone(&adds),
        drop_reply_mode: Arc::clone(&drop_reply_mode),
        inventory: Arc::clone(&inventory),
    });
    let backend: Arc<dyn TransferBackend> = backend_concrete.clone();
    let policy: Arc<dyn RacerRuntimePolicy> = Arc::new(QuotaPolicy {
        quota_blocked: Arc::clone(&quota_blocked),
        inventory_backend: backend_concrete,
    });

    let make_job = |ann_id: &str, tid: &str, delay_secs: u64, retry_max: u32| ActionJob {
        announce_id: ann_id.into(),
        tracker_key: "btn".into(),
        filter_id: "f-w06".into(),
        filter_name: "w06".into(),
        announce: IrcAnnounce {
            tracker: "btn".into(),
            title: "Test.Release".into(),
            download_url: format!("irc://btn/torrent/{tid}"),
            size_bytes: 1024,
            is_freeleech: true,
            metadata: None, // hashless announce!
        },
        actions: vec![RacerActionRow {
            id: "act-tc-w06".into(),
            filter_id: "f-w06".into(),
            name: "tc".into(),
            action_type: "transfer_client".into(),
            enabled: true,
            priority: 0,
            continue_on_error: true,
            delay_secs,
            max_grabs_per_hour: None,
            retry_max,
            retry_backoff_secs: 0,
            config_json: serde_json::json!({"category": "tv"}),
            updated_at: Utc::now(),
        }],
        dry_run: false,
    };

    // 1. Missing gate & ambiguous gate fail closed without fetching metadata or touching client.
    let no_gate_exec = ActionExecutor::new(ActionExecutionDeps {
        resolver: Some(Arc::clone(&resolver)),
        transfer_backend: Some(Arc::clone(&backend)),
        store: Some(Arc::clone(&store)),
        runtime_policy: Some(Arc::clone(&policy)),
        events: EventBus::default(),
        ..Default::default()
    });
    assert_eq!(
        no_gate_exec
            .execute_job(make_job("ann-ng", "8801", 0, 0))
            .await[0]
            .status,
        "rejected"
    );
    no_gate_exec.set_reservation_gate(Some(Arc::new(AmbiguousGate)));
    assert_eq!(
        no_gate_exec
            .execute_job(make_job("ann-ag", "8802", 0, 0))
            .await[0]
            .status,
        "rejected"
    );
    assert_eq!(fetches.load(Ordering::SeqCst), 0);
    assert_eq!(adds.load(Ordering::SeqCst), 0);

    // 2. Quota refusal holds before fetch and releases reservation so later retry can proceed.
    let exec = ActionExecutor::new(ActionExecutionDeps {
        resolver: Some(Arc::clone(&resolver)),
        transfer_backend: Some(Arc::clone(&backend)),
        store: Some(Arc::clone(&store)),
        reservation_gate: Some(Arc::new(StoreReservationGate::new(Arc::clone(&store)))),
        runtime_policy: Some(Arc::clone(&policy)),
        events: EventBus::default(),
        ..Default::default()
    });
    quota_blocked.store(true, Ordering::SeqCst);
    assert_eq!(
        exec.execute_job(make_job("ann-qb", "8803", 0, 0)).await[0].status,
        "rejected"
    );
    assert_eq!(fetches.load(Ordering::SeqCst), 0);
    quota_blocked.store(false, Ordering::SeqCst);

    // 3. Delayed wait: if listen-only flips while waiting, reservation releases and 0 fetches/adds occur.
    let store_flip = Arc::clone(&store);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = store_flip.set_listen_only(true).await;
    });
    let delayed = exec.execute_job(make_job("ann-delay", "8804", 1, 0)).await;
    assert_eq!(delayed[0].status, "rejected");
    assert_eq!(fetches.load(Ordering::SeqCst), 0);
    assert_eq!(adds.load(Ordering::SeqCst), 0);
    store.set_listen_only(false).await.unwrap();

    // 4. Dropped reply when client did NOT receive torrent -> Unknown state, retry_max=2 MUST NOT blind retry!
    *drop_reply_mode.lock().unwrap() = "absent".to_string();
    let lost_absent = exec
        .execute_job(make_job("ann-lost-abs", "8805", 0, 2))
        .await;
    assert_eq!(lost_absent[0].status, "failed");
    assert_eq!(
        adds.load(Ordering::SeqCst),
        1,
        "Unknown acceptance must withhold blind retry"
    );
    let att_abs = db.torrent_attempt(&expected_hash).await.unwrap().unwrap();
    assert!(att_abs.remote_id.is_none());
    let (rev_abs, sub_state) = db
        .attempt_claim_revision(&att_abs.job_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sub_state, "unknown");
    assert!(db
        .find_transfer_bindings_by_hash(&expected_hash)
        .await
        .unwrap()
        .is_empty());

    // After verifying client absence, fenced reconciliation rejects the unknown attempt so generation 2 can proceed.
    assert!(db
        .reject_torrent_fenced(&att_abs.reference().unwrap(), Some(rev_abs))
        .await
        .unwrap());

    // 5. Dropped reply when client DID accept with matching marker -> queries same instance & adopts once, unbound!
    *drop_reply_mode.lock().unwrap() = "present".to_string();
    let lost_present = exec
        .execute_job(make_job("ann-lost-pres", "8806", 0, 2))
        .await;
    assert_eq!(lost_present[0].status, "succeeded");
    assert_eq!(adds.load(Ordering::SeqCst), 2);
    let att_pres = db.torrent_attempt(&expected_hash).await.unwrap().unwrap();
    assert_eq!(att_pres.remote_id.as_deref(), Some("rem-w06-1"));
    assert!(
        db.find_transfer_bindings_by_hash(&expected_hash)
            .await
            .unwrap()
            .is_empty(),
        "manual/Racer grab without verified catalog target must remain unbound"
    );
    let _ = TransferSubmissionError::Rejected(MonarrError::Policy("ok".into()));
}
