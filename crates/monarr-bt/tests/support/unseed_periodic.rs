//! Stop an established, durable session after its periodic GET reached
//! the tracker but before the tracker has answered.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Late {
    RateLimit,
    Denial,
    Success,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn unseed_during_periodic_429_preserves_route_backoff_across_restart() {
    exercise(Late::RateLimit).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn unseed_during_periodic_denial_never_reuses_credentials() {
    exercise(Late::Denial).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn unseed_during_periodic_success_only_stops_with_updated_tracker_id() {
    exercise(Late::Success).await;
}

async fn exercise(late: Late) {
    timeout(Duration::from_secs(40), race(late))
        .await
        .expect("periodic tracker cancellation did not finish");
}

async fn race(late: Late) {
    let tmp = tempfile::tempdir_in(fs::canonicalize("/tmp").unwrap()).unwrap();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let pool = root.join("pool");
    fs::create_dir(&pool).unwrap();
    let media = pool.join("sample");
    let data = vec![71; PIECE + 173];
    fs::write(&media, &data).unwrap();
    let before = media.metadata().unwrap();
    let socket = root.join("store.sock");
    let state = root.join("storage");
    let broker = tokio::spawn(async move { serve(&socket, &state, &pool, false).await.unwrap() });
    ready(&root.join("store.sock")).await;

    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let forbidden = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let reply = match late {
        Late::RateLimit => Reply::RetryLater,
        Late::Denial => Reply::Denied,
        Late::Success => Reply::Peers(vec![forbidden.local_addr().unwrap().port()]),
    };
    let gate = Arc::new(UpdateGate::default());
    let tracker = Tracker::with_update(
        Reply::Peers(vec![first.local_addr().unwrap().port()]),
        Some((gate.clone(), reply)),
    )
    .await;
    let origins = [tracker.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    let hash = tracker.add(root, "a", &data, "").await;
    assert_eq!(tracker.add(root, "other", &data, "").await, hash);
    let session = durable_seed(root, &tracker).await;
    assert_eq!(session["session"]["resume_on_restart"], true);
    let mut peer = accepted(&first, hash, &tracker).await;
    gate.received.notified().await;
    let requests = tracker.events();
    assert_eq!(requests.len(), 2);
    assert!(!requests[1].contains_key("event"));
    assert_eq!(requests[1]["trackerid"], b"session");
    // The transfer is still live while the tracker is deciding. The final
    // counters must include even these bytes sent after the periodic GET.
    block(&mut peer, &data, 137).await;
    let stop = call(root, json!({"action":"unseed","job":"a"}));
    tokio::pin!(stop);
    let withdrawn = async {
        closed(&mut peer).await;
        let held = until_status(root, |s| {
            s["resume_jobs"] == json!([])
                && s["sessions"][0]["serving"] == false
                && s["sessions"][0]["authorized_endpoints"] == 0
        })
        .await;
        assert_eq!(held["sessions"][0]["resume_on_restart"], false);
        assert_eq!(held["sessions"][0]["uploaded"], 137);
        assert_eq!(
            tracker.activate(root, "other").await["error"],
            "session_conflict"
        );
        assert_eq!(tracker.events(), requests);
    };
    // Less than the six-second tracker deadline. A client waiting for the
    // response before revoking access must fail here, even if it times out.
    tokio::select! {
        biased;
        _ = &mut stop => panic!("released the route before draining the periodic response"),
        result = timeout(Duration::from_secs(4), withdrawn) => {
            result.expect("peer or restart permission survived unseed during a blocked GET");
        }
    }
    let released = chrono::Utc::now().timestamp();
    gate.release.notify_one();
    let stopped = stop.await;
    assert_eq!(stopped["stopped"], true);
    assert_eq!(stopped["resume_revoked"], true);
    assert_eq!(stopped["tracker_acknowledged"], late == Late::Success);
    assert_eq!(stopped["uploaded"], 137);
    let status = call(root, json!({"action":"status"})).await;
    for key in ["sessions", "pending_jobs", "resume_jobs"] {
        assert_eq!(status[key], json!([]));
    }
    assert_eq!(status["network_announces"], false);
    let events = tracker.events();
    match late {
        Late::RateLimit => {
            assert_eq!(events, requests);
            let retry = status["tracker_retry_at"]["a"].as_i64().unwrap();
            assert!(retry >= released + 120);
            assert!(retry <= chrono::Utc::now().timestamp() + 122);
            assert_eq!(
                tracker.activate(root, "a").await["error"],
                "tracker_backoff"
            );
            child.kill().await.unwrap();
            child = bt_with_policy(root, &origins, true).await;
            let restarted = call(root, json!({"action":"status"})).await;
            assert_eq!(restarted["resume_jobs"], json!([]));
            assert_eq!(restarted["sessions"], json!([]));
            assert_eq!(restarted["tracker_retry_at"], status["tracker_retry_at"]);
            for name in ["a", "other"] {
                assert_eq!(
                    tracker.activate(root, name).await["error"],
                    "tracker_backoff"
                );
            }
            assert_eq!(tracker.events(), requests);
        }
        Late::Denial => assert_eq!(events, requests),
        Late::Success => {
            assert_eq!(events.len(), 3);
            let final_get = &events[2];
            assert_eq!(final_get["event"], b"stopped");
            assert_eq!(final_get["trackerid"], b"renewed/1=");
            assert_eq!(final_get["uploaded"], b"137");
            assert_eq!(final_get["numwant"], b"0");
            for key in ["key", "peer_id", "info_hash", "passkey", "port"] {
                assert_eq!(final_get[key], requests[0][key]);
            }
            // A transient dial would still be queued on the listener even
            // if the session had been dropped before status was requested.
            assert!(timeout(Duration::from_millis(150), forbidden.accept())
                .await
                .is_err());
        }
    }
    child.kill().await.unwrap();
    let after = media.metadata().unwrap();
    assert_eq!(
        (after.dev(), after.ino(), after.nlink()),
        (before.dev(), before.ino(), before.nlink())
    );
    assert_eq!(fs::read(media).unwrap(), data);
    broker.abort();
}
