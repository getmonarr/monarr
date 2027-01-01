//! Exercise broker startup ordering across real MonarrBT process restarts.
use super::*;

#[path = "peer_capacity.rs"]
mod peer_capacity;
#[path = "slow_boot.rs"]
mod slow_boot;

async fn offline(pool: &mut Pool) {
    pool.broker.abort();
    let _ = (&mut pool.broker).await;
}

async fn serve_pool(pool: &mut Pool, directory: &str, state: &str) {
    let socket = pool.root.join("store.sock");
    let directory = pool.root.join(directory);
    let state = pool.root.join(state);
    // Aborting the listener alone leaves the blocking SQLite worker
    // draining its last request. Wait for the worker to drop its last
    // field before starting a replacement in the same process. Never
    // unlink a lock or let two brokers open the same pool.
    let lock = state.join("owner.lock");
    if lock.exists() {
        let handle = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock)
            .unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                match handle.try_lock() {
                    Ok(()) => break,
                    Err(std::fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(5)).await,
                    Err(e) => panic!("checking prior storage owner: {e}"),
                }
            }
        })
        .await
        .expect("prior storage worker did not release its journal");
    }
    pool.broker = tokio::spawn(async move {
        serve(&socket, &state, &directory, false).await.unwrap();
    });
    ready(&pool.root.join("store.sock")).await;
}

async fn verify_shared(pool: &Pool, bindings: u64) -> String {
    pool.verify();
    let files = fs::read_dir(pool.root.join("pool"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != ".monarr-storage-pool")
        .collect::<Vec<_>>();
    assert_eq!(files, [std::ffi::OsString::from("sample")]);
    let health = Client::new(pool.root.join("store.sock"))
        .health()
        .await
        .unwrap();
    assert_eq!(
        (health.objects, health.bindings, health.writers),
        (1, bindings, 0)
    );
    health.pool_id
}

async fn save_grants(pool: &mut Pool, jobs: &[(&str, &Tracker)]) -> ([u8; 20], String) {
    let origins: Vec<_> = jobs.iter().map(|(_, t)| t.origin.as_str()).collect();
    let mut child = bt_with_policy(&pool.root, &origins, true).await;
    let hash = TorrentMetainfo::from_bytes(&torrent("test", &pool.data, None))
        .unwrap()
        .info_hash_v1;
    for &(name, tracker) in jobs {
        assert_eq!(tracker.add(&pool.root, name, &pool.data, "").await, hash);
        let grant = start(&pool.root, name, tracker).await;
        assert_eq!(grant["session"]["resume_on_restart"], true, "{grant}");
    }
    let id = verify_shared(pool, jobs.len() as u64).await;
    child.kill().await.unwrap();
    offline(pool).await;
    for (_, tracker) in jobs {
        tracker.events.lock().unwrap().clear();
    }
    (hash, id)
}

async fn route(tracker: &Tracker) -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    tracker.set(Reply::Peers(vec![listener.local_addr().unwrap().port()]));
    listener
}

async fn stop_peer(root: &Path, job: &str, tracker: &Tracker, stream: &mut TcpStream) {
    let stop = call(root, json!({"action":"unseed","job":job})).await;
    assert_eq!(stop["resume_revoked"], true, "{stop}");
    assert_eq!(stop["tracker_acknowledged"], true, "{stop}");
    closed(stream).await;
    let events = tracker.events();
    let last = events.last().unwrap();
    assert_eq!(last["event"], b"stopped");
    assert_eq!(last["peer_id"], events[0]["peer_id"]);
    assert_eq!(
        events
            .iter()
            .filter(|q| q.get("event").is_some_and(|e| e == b"started"))
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn late_broker_automatically_restores_two_grants_on_one_inode() {
    timeout(Duration::from_secs(45), exercise_return(false))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn unseed_while_broker_is_offline_survives_its_return_and_restart() {
    timeout(Duration::from_secs(45), exercise_return(true))
        .await
        .unwrap();
}

async fn exercise_return(withdraw_a: bool) {
    let mut pool = Pool::new().await;
    let root = pool.root.clone();
    let a = Tracker::new(Reply::Peers(vec![])).await;
    let b = Tracker::new(Reply::Peers(vec![])).await;
    let origins = [a.origin.as_str(), b.origin.as_str()];
    let (hash, original) = save_grants(&mut pool, &[("a", &a), ("b", &b)]).await;
    let listener_a = route(&a).await;
    let listener_b = route(&b).await;
    let mut child = bt_with_policy(&root, &origins, true).await;
    let held = until_status(&root, |s| {
        s["waiting_for_storage"] == json!(["a", "b"])
            && s["resume_failures"] == json!({"a":"storage_unavailable","b":"storage_unavailable"})
    })
    .await;
    assert_eq!(held["resume_jobs"], json!(["a", "b"]));
    assert_eq!(held["storage_ready"], false);
    assert_eq!(held["sessions"], json!([]));
    assert_eq!(held["network_announces"], false);
    assert!(a.events().is_empty() && b.events().is_empty());
    if withdraw_a {
        let stop = call(&root, json!({"action":"unseed","job":"a"})).await;
        assert_eq!(stop["resume_revoked"], true, "{stop}");
        assert_eq!(stop["cancelled_pending"], true, "{stop}");
        let held = until_status(&root, |s| s["waiting_for_storage"] == json!(["b"])).await;
        assert_eq!(held["resume_jobs"], json!(["b"]));
        assert_eq!(held["resume_failures"], json!({"b":"storage_unavailable"}));
    }

    // Only the broker starts here. No recheck, new seed request or BT restart.
    serve_pool(&mut pool, "pool", "storage").await;
    let mut peer_b = accepted(&listener_b, hash, &b).await;
    block(&mut peer_b, &pool.data, 211).await;
    let expected = if withdraw_a {
        json!(["b"])
    } else {
        json!(["a", "b"])
    };
    let active = until_status(&root, |s| {
        s["waiting_for_storage"] == json!([])
            && s["pending_jobs"] == json!([])
            && s["resume_failures"] == json!({})
            && s["sessions"].as_array().unwrap().len() == expected.as_array().unwrap().len()
    })
    .await;
    assert_eq!(active["storage_ready"], true);
    assert_eq!(active["storage_pool_id"], original);
    assert_eq!(active["resume_jobs"], expected);
    let sessions = active["sessions"].as_array().unwrap();
    let jobs = Value::Array(sessions.iter().map(|s| s["job"].clone()).collect());
    assert_eq!(jobs, expected);
    assert!(sessions
        .iter()
        .all(|s| s["serving"] == true && s["resume_on_restart"] == true));
    assert_eq!(verify_shared(&pool, 2).await, original);
    if !withdraw_a {
        let mut peer_a = accepted(&listener_a, hash, &a).await;
        assert_ne!(a.events()[0]["peer_id"], b.events()[0]["peer_id"]);
        block(&mut peer_a, &pool.data, 107).await;
        stop_peer(&root, "a", &a, &mut peer_a).await;
    } else {
        assert!(a.events().is_empty());
    }
    // B remains operational even when the same-hash sibling is withdrawn.
    block(&mut peer_b, &pool.data, 139).await;
    stop_peer(&root, "b", &b, &mut peer_b).await;
    child.kill().await.unwrap();
    let mut child = bt_with_policy(&root, &origins, true).await;
    let stopped = call(&root, json!({"action":"status"})).await;
    for key in [
        "resume_jobs",
        "waiting_for_storage",
        "pending_jobs",
        "sessions",
    ] {
        assert_eq!(stopped[key], json!([]), "{stopped}");
    }
    if withdraw_a {
        assert!(a.events().is_empty());
    }
    child.kill().await.unwrap();
    assert_eq!(verify_shared(&pool, 2).await, original);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn wrong_pool_is_terminal_even_when_original_returns_on_same_socket() {
    let mut pool = Pool::new().await;
    let root = pool.root.clone();
    let a = Tracker::new(Reply::Peers(vec![])).await;
    let origins = [a.origin.as_str()];
    let (_, original) = save_grants(&mut pool, &[("a", &a)]).await;
    fs::create_dir(root.join("other")).unwrap();
    serve_pool(&mut pool, "other", "other-state").await;
    let mut child = bt_with_policy(&root, &origins, true).await;
    let held = until_status(&root, |s| s["resume_failures"]["a"] == "wrong_storage_pool").await;
    assert_eq!(held["waiting_for_storage"], json!([]));
    assert_eq!(held["storage_ready"], false);
    assert_eq!(held["sessions"], json!([]));
    let other = Client::new(root.join("store.sock")).health().await.unwrap();
    assert_ne!(other.pool_id, original);
    assert_eq!((other.objects, other.bindings, other.writers), (0, 0, 0));

    offline(&mut pool).await;
    serve_pool(&mut pool, "pool", "storage").await;
    assert_eq!(verify_shared(&pool, 1).await, original);
    // Even a successful local recheck is not consent to contact a tracker.
    let checked = call(&root, json!({"action":"recheck","job":"a"})).await;
    assert_eq!(checked["verified"], true, "{checked}");
    let idle = call(&root, json!({"action":"status"})).await;
    assert_eq!(idle["storage_ready"], true);
    assert_eq!(idle["resume_failures"]["a"], "wrong_storage_pool");
    assert_eq!(idle["waiting_for_storage"], json!([]));
    assert_eq!(idle["pending_jobs"], json!([]));
    assert_eq!(idle["sessions"], json!([]));
    assert!(a.events().is_empty());
    assert_eq!(start(&root, "a", &a).await["ok"], true);
    let active = call(&root, json!({"action":"status"})).await;
    assert_eq!(active["resume_failures"], json!({}));
    assert_eq!(a.events()[0]["event"], b"started");
    let stop = call(&root, json!({"action":"unseed","job":"a"})).await;
    assert_eq!(stop["tracker_acknowledged"], true);
    child.kill().await.unwrap();
    pool.verify();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn returning_broker_must_verify_the_last_byte_before_announcing() {
    held_at_start(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cold_start_with_wrong_last_byte_withdraws_consent_before_repair() {
    held_at_start(false).await;
}

async fn held_at_start(late: bool) {
    use std::os::unix::fs::FileExt;
    let mut pool = Pool::new().await;
    let root = pool.root.clone();
    let a = Tracker::new(Reply::Peers(vec![])).await;
    let (_, original) = save_grants(&mut pool, &[("a", &a)]).await;
    let launch = || async {
        let child = bt_with_policy(&root, &[a.origin.as_str()], true).await;
        if late {
            until_status(&root, |s| {
                s["waiting_for_storage"] == json!(["a"])
                    && s["resume_failures"]["a"] == "storage_unavailable"
            })
            .await;
        }
        child
    };
    let pending = if late { Some(launch().await) } else { None };
    let file = fs::OpenOptions::new()
        .write(true)
        .open(root.join("pool/sample"))
        .unwrap();
    let offset = (pool.data.len() - 1) as u64;
    let last = *pool.data.last().unwrap();
    file.write_all_at(&[last ^ 1], offset).unwrap();
    let changed = file.metadata().unwrap();
    assert_eq!(changed.len(), pool.data.len() as u64);
    assert_eq!(
        (changed.dev(), changed.ino(), changed.nlink()),
        pool.original
    );

    serve_pool(&mut pool, "pool", "storage").await;
    let mut child = match pending {
        Some(c) => c,
        None => launch().await,
    };
    let held = until_status(&root, |s| {
        s["waiting_for_storage"] == json!([])
            && s["jobs"][0]["state"] == "held"
            && s["resume_jobs"] == json!([])
            && (!late || s["resume_failures"]["a"] == "object_changed")
    })
    .await;
    assert_eq!(held["storage_pool_id"], original);
    assert_eq!(held["jobs"][0]["state"], "held");
    assert_eq!(held["pending_jobs"], json!([]));
    assert_eq!(held["sessions"], json!([]));
    assert!(a.events().is_empty());
    child.kill().await.unwrap();
    file.write_all_at(&[last], offset).unwrap();
    assert_eq!(verify_shared(&pool, 1).await, original);
    let mut repaired = bt_with_policy(&root, &[a.origin.as_str()], true).await;
    let idle = until_status(&root, |s| s["jobs"][0]["state"] == "verified").await;
    assert_eq!(idle["resume_jobs"], json!([]));
    assert_eq!(idle["sessions"], json!([]));
    assert!(a.events().is_empty());
    repaired.kill().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn unapproved_origin_never_waits_for_storage_or_resumes_on_return() {
    let mut pool = Pool::new().await;
    let root = pool.root.clone();
    let a = Tracker::new(Reply::Peers(vec![])).await;
    let b = Tracker::new(Reply::Peers(vec![])).await;
    let (hash, original) = save_grants(&mut pool, &[("a", &a), ("b", &b)]).await;
    let listener = route(&b).await;
    let mut child = bt_with_policy(&root, &[b.origin.as_str()], true).await;
    let held = until_status(&root, |s| {
        s["resume_failures"]["a"] == "tracker_not_authorized"
            && s["resume_failures"]["b"] == "storage_unavailable"
    })
    .await;
    assert_eq!(held["storage_ready"], false);
    assert_eq!(held["waiting_for_storage"], json!(["b"]));
    assert!(a.events().is_empty() && b.events().is_empty());

    // The successful sibling proves the retry actually ran.
    serve_pool(&mut pool, "pool", "storage").await;
    let mut peer = timeout(Duration::from_secs(12), accepted(&listener, hash, &b))
        .await
        .unwrap();
    block(&mut peer, &pool.data, 113).await;
    stop_peer(&root, "b", &b, &mut peer).await;
    let status = call(&root, json!({"action":"status"})).await;
    assert_eq!(status["waiting_for_storage"], json!([]));
    assert_eq!(
        status["resume_failures"],
        json!({"a":"tracker_not_authorized"})
    );
    assert_eq!(status["sessions"], json!([]));
    assert!(a.events().is_empty());
    child.kill().await.unwrap();
    assert_eq!(verify_shared(&pool, 2).await, original);
}
