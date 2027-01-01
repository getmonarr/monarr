//! Exercise the real tracker owner and one managed file in a throwaway pool.
use super::*;

#[path = "dormant_integrity.rs"]
mod dormant_integrity;
#[path = "late_storage.rs"]
mod late_storage;
#[path = "live_integrity.rs"]
mod live_integrity;

struct Pool {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    data: Vec<u8>,
    broker: JoinHandle<()>,
    original: (u64, u64, u64),
}

impl Pool {
    async fn new() -> Self {
        Self::with_len(PIECE + 121).await
    }

    async fn with_len(len: usize) -> Self {
        let tmp = tempfile::tempdir_in(fs::canonicalize("/tmp").unwrap()).unwrap();
        let root = tmp.path().to_owned();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let pool = root.join("pool");
        fs::create_dir(&pool).unwrap();
        let data = vec![47; len];
        let media = pool.join("sample");
        fs::write(&media, &data).unwrap();
        let before = media.metadata().unwrap();
        let socket = root.join("store.sock");
        let state = root.join("storage");
        let broker =
            tokio::spawn(async move { serve(&socket, &state, &pool, false).await.unwrap() });
        ready(&root.join("store.sock")).await;
        Self {
            _tmp: tmp,
            root,
            data,
            broker,
            original: (before.dev(), before.ino(), before.nlink()),
        }
    }

    fn verify(&self) {
        let media = self.root.join("pool/sample");
        let meta = media.metadata().unwrap();
        assert_eq!((meta.dev(), meta.ino(), meta.nlink()), self.original);
        assert_eq!(fs::read(media).unwrap(), self.data);
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.broker.abort();
    }
}

async fn start(root: &Path, name: &str, tracker: &Tracker) -> Value {
    call(
        root,
        json!({"action":"seed","job":name,"tracker":tracker.origin,
        "listen":"127.0.0.1:0","resume_on_restart":true}),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn malformed_reply_cannot_authorize_peers_or_keep_a_restart_grant() {
    let pool = Pool::new().await;
    let root = &pool.root;
    let forbidden = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut endpoint = vec![127, 0, 0, 1];
    endpoint.extend(forbidden.local_addr().unwrap().port().to_be_bytes());
    // An undecodable refusal used to be ignored, allowing the peer field
    // of a failure response to authorize a connection.
    let malformed = Reply::Body(
        Dict(BTreeMap::from([
            (b"failure reason".to_vec(), Bytes(vec![0xff])),
            (b"interval".to_vec(), Int(1)),
            (b"peers".to_vec(), Bytes(endpoint)),
        ]))
        .encode(),
    );
    let tracker = Tracker::new(malformed.clone()).await;
    let origins = [tracker.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    let hash = tracker.add(root, "a", &pool.data, "").await;
    assert_eq!(
        start(root, "a", &tracker).await["error"],
        "tracker_declined"
    );
    let status = call(root, json!({"action":"status"})).await;
    assert_eq!(status["resume_jobs"], json!([]));
    assert_eq!(status["sessions"], json!([]));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    tracker.events.lock().unwrap().clear();
    tracker.set(Reply::Peers(vec![listener.local_addr().unwrap().port()]));
    assert_eq!(start(root, "a", &tracker).await["ok"], true);
    let mut peer = accepted(&listener, hash, &tracker).await;
    tracker.set(malformed);
    closed(&mut peer).await;
    until_status(root, |s| {
        s["resume_jobs"] == json!([]) && s["network_announces"] == false
    })
    .await;
    assert!(timeout(Duration::from_millis(150), forbidden.accept())
        .await
        .is_err());
    assert!(tracker
        .events()
        .iter()
        .all(|q| q.get("event").is_none_or(|e| e != b"stopped")));
    child.kill().await.unwrap();
    let mut child = bt_with_policy(root, &origins, true).await;
    let status = call(root, json!({"action":"status"})).await;
    assert_eq!(status["resume_jobs"], json!([]));
    assert_eq!(status["sessions"], json!([]));
    child.kill().await.unwrap();
    pool.verify();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn periodic_retry_obeys_the_saved_deadline_while_the_other_seed_serves() {
    let pool = Pool::new().await;
    let root = &pool.root;
    let resumed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let steady = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gate = Arc::new(UpdateGate::default());
    let a = Tracker::with_update(Reply::Peers(vec![]), Some((gate.clone(), Reply::Busy))).await;
    let b = Tracker::new(Reply::Peers(vec![steady.local_addr().unwrap().port()])).await;
    let origins = [a.origin.as_str(), b.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    let hash = a.add(root, "a", &pool.data, "").await;
    assert_eq!(b.add(root, "b", &pool.data, "").await, hash);
    assert_eq!(start(root, "b", &b).await["ok"], true);
    let mut peer = timeout(Duration::from_secs(8), accepted(&steady, hash, &b))
        .await
        .unwrap();
    block(&mut peer, &pool.data, 91).await;
    assert_eq!(start(root, "a", &a).await["ok"], true);
    timeout(Duration::from_secs(8), gate.received.notified())
        .await
        .unwrap();
    // Measure the first retry at the tracker, before it sends its reply.
    // A later peer handshake or status poll can hide an early GET.
    let first = Arc::new(Mutex::new(None));
    a.set(Reply::TimedPeers(
        vec![resumed.local_addr().unwrap().port()],
        first.clone(),
    ));
    gate.release.notify_one();
    let paused = until_status(root, |s| s["tracker_retry_at"]["a"].is_number()).await;
    let deadline = paused["tracker_retry_at"]["a"].as_i64().unwrap();
    assert_eq!(paused["sessions"][0]["serving"], false);
    assert_eq!(paused["sessions"][1]["serving"], true);
    block(&mut peer, &pool.data, 92).await;
    let mut next = timeout(Duration::from_secs(8), accepted(&resumed, hash, &a))
        .await
        .unwrap();
    assert!(first.lock().unwrap().unwrap() >= deadline);
    let requests = a.events();
    assert!(!requests[2].contains_key("event"));
    assert_eq!(requests[2]["peer_id"], requests[0]["peer_id"]);
    assert_eq!(requests[2]["key"], requests[0]["key"]);
    block(&mut next, &pool.data, 93).await;
    block(&mut peer, &pool.data, 94).await;
    let active = call(root, json!({"action":"status"})).await;
    assert_eq!(active["tracker_retry_at"], json!({}));
    assert_eq!(active["resume_jobs"], json!(["a", "b"]));
    for name in ["a", "b"] {
        let stopped = call(root, json!({"action":"unseed","job":name})).await;
        assert_eq!(stopped["tracker_acknowledged"], true);
    }
    child.kill().await.unwrap();
    pool.verify();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn deferred_restart_honors_delay_without_holding_other_trackers() {
    let pool = Pool::new().await;
    let root = &pool.root;
    let initial = Reply::Body(b"d8:intervali5e5:peers0:e".to_vec());
    let a = Tracker::new(initial.clone()).await;
    let b = Tracker::new(Reply::Peers(Vec::new())).await;
    let c = Tracker::new(initial).await;
    let origins = [a.origin.as_str(), b.origin.as_str(), c.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    let hash = a.add(root, "a", &pool.data, "").await;
    assert_eq!(b.add(root, "b", &pool.data, "").await, hash);
    assert_eq!(c.add(root, "c", &pool.data, "").await, hash);
    for (job, tracker) in [("a", &a), ("b", &b), ("c", &c)] {
        assert_eq!(start(root, job, tracker).await["ok"], true);
    }
    // Both a plain-text 429 beginning with "de" and an empty 503 must
    // retain restart consent without interrupting the independent seed.
    a.set(Reply::Deferred);
    c.set(Reply::Busy);
    let paused = until_status(root, |s| {
        s["tracker_retry_at"]["a"].is_number() && s["tracker_retry_at"]["c"].is_number()
    })
    .await;
    let deadline = paused["tracker_retry_at"]["a"].as_i64().unwrap();
    let old = a.events()[0]["peer_id"].clone();
    child.kill().await.unwrap();
    let early = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let late = TcpListener::bind("127.0.0.1:0").await.unwrap();
    for tracker in [&a, &b, &c] {
        tracker.events.lock().unwrap().clear();
    }
    b.set(Reply::Peers(vec![early.local_addr().unwrap().port()]));
    a.set(Reply::Peers(vec![late.local_addr().unwrap().port()]));
    c.set(Reply::Peers(Vec::new()));
    let mut child = bt_with_policy(root, &origins, true).await;
    let held = until_status(root, |s| {
        s["resume_failures"]["a"] == "tracker_backoff"
            && s["resume_failures"]["c"] == "tracker_backoff"
    })
    .await;
    assert_eq!(held["pending_jobs"], json!(["a", "c"]));
    let mut peer = timeout(Duration::from_secs(4), accepted(&early, hash, &b))
        .await
        .unwrap();
    block(&mut peer, &pool.data, 111).await;
    assert!(a.events().is_empty() && c.events().is_empty());
    let stopped = call(root, json!({"action":"unseed","job":"c"})).await;
    assert_eq!(stopped["resume_revoked"], true);
    // Observe the actual first GET, not just status after verification.
    timeout(Duration::from_secs(9), async {
        while a.events().is_empty() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("authorized job never resumed");
    assert!(chrono::Utc::now().timestamp() >= deadline);
    let mut resumed = timeout(Duration::from_secs(4), accepted(&late, hash, &a))
        .await
        .unwrap();
    assert_ne!(a.events()[0]["peer_id"], old);
    block(&mut resumed, &pool.data, 312).await;
    block(&mut peer, &pool.data, 121).await;
    let active = call(root, json!({"action":"status"})).await;
    assert_eq!(active["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(active["resume_failures"], json!({}));
    assert_eq!(active["resume_jobs"], json!(["a", "b"]));
    assert_eq!(active["pending_jobs"], json!([]));
    for name in ["a", "b"] {
        let stopped = call(root, json!({"action":"unseed","job":name})).await;
        assert_eq!(stopped["tracker_acknowledged"], true);
    }
    assert!(c.events().is_empty());
    child.kill().await.unwrap();
    pool.verify();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn fresh_boot_backoff_keeps_the_route_and_retries_only_with_live_consent() {
    let pool = Pool::new().await;
    let root = &pool.root;
    let initial = Reply::Body(b"d8:intervali120e5:peers0:e".to_vec());
    let a = Tracker::new(initial.clone()).await;
    let b = Tracker::new(initial).await;
    let manual = Tracker::new(Reply::Busy).await;
    let origins = [a.origin.as_str(), b.origin.as_str(), manual.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    let hash = a.add(root, "a", &pool.data, "").await;
    assert_eq!(a.add(root, "other", &pool.data, "").await, hash);
    assert_eq!(b.add(root, "b", &pool.data, "").await, hash);
    assert_eq!(manual.add(root, "manual", &pool.data, "").await, hash);
    for (name, tracker) in [("a", &a), ("b", &b)] {
        assert_eq!(start(root, name, tracker).await["ok"], true);
    }
    let before = call(root, json!({"action":"status"})).await;
    assert_eq!(before["tracker_retry_at"], json!({}));
    child.kill().await.unwrap();

    // Both waits originate on this boot. A gets two consecutive short
    // fixture outages. B gets an explicit 429 and is withdrawn while asleep.
    for tracker in [&a, &b] {
        tracker.events.lock().unwrap().clear();
    }
    a.set(Reply::Busy);
    b.set(Reply::RetryLater);
    let mut child = bt_with_policy(root, &origins, true).await;
    let held = until_status(root, |s| {
        s["resume_failures"]["a"] == "tracker_backoff"
            && s["resume_failures"]["b"] == "tracker_backoff"
    })
    .await;
    let first = held["tracker_retry_at"]["a"].as_i64().unwrap();
    assert!(held["tracker_retry_at"]["b"].as_i64().unwrap() >= chrono::Utc::now().timestamp() + 90);
    assert_eq!(held["pending_jobs"], json!(["a", "b"]));
    assert_eq!(held["sessions"], json!([]));
    assert_eq!(held["resume_jobs"], json!(["a", "b"]));
    assert_eq!(a.events().len(), 1);
    assert_eq!(b.events().len(), 1);
    assert_eq!(a.activate(root, "other").await["error"], "session_conflict");
    let revoked = call(root, json!({"action":"unseed","job":"b"})).await;
    assert_eq!(revoked["cancelled_pending"], true);
    assert_eq!(revoked["resume_revoked"], true);
    b.set(Reply::Peers(vec![]));

    // A manually requested start cannot turn a temporary failure into
    // background network permission, even with --resume-on-restart.
    assert_eq!(
        start(root, "manual", &manual).await["error"],
        "tracker_backoff"
    );
    manual.set(Reply::Peers(vec![]));
    let pending = until_status(root, |s| s["pending_jobs"] == json!(["a"])).await;
    assert!(pending["tracker_retry_at"]["manual"].is_number());
    assert_eq!(pending["resume_jobs"], json!(["a"]));
    assert_eq!(pending["pending_jobs"], json!(["a"]));

    let second = until_status(root, |s| {
        s["tracker_retry_at"]["a"]
            .as_i64()
            .is_some_and(|t| t > first)
            && s["resume_failures"]["a"] == "tracker_backoff"
    })
    .await;
    assert!(chrono::Utc::now().timestamp() >= first);
    let deadline = second["tracker_retry_at"]["a"].as_i64().unwrap();
    assert_eq!(second["pending_jobs"], json!(["a"]));
    assert_eq!(a.activate(root, "other").await["error"], "session_conflict");
    let requests = std::mem::take(&mut *a.events.lock().unwrap());
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|q| q["event"] == b"started"));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    a.set(Reply::Peers(vec![listener.local_addr().unwrap().port()]));
    let mut peer = timeout(Duration::from_secs(8), accepted(&listener, hash, &a))
        .await
        .expect("opted-in start failed to resume after a second tracker wait");
    assert!(chrono::Utc::now().timestamp() >= deadline);
    block(&mut peer, &pool.data, 91).await;
    let active = until_status(root, |s| s["tracker_retry_at"]["manual"].is_null()).await;
    assert_eq!(active["resume_failures"], json!({}));
    assert_eq!(active["resume_jobs"], json!(["a"]));
    assert_eq!(active["pending_jobs"], json!([]));
    assert_eq!(active["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(active["sessions"][0]["job"], "a");
    assert_eq!(active["sessions"][0]["resume_on_restart"], true);
    assert_eq!(b.events().len(), 1);
    assert_eq!(manual.events().len(), 1);
    let stopped = call(root, json!({"action":"unseed","job":"a"})).await;
    assert_eq!(stopped["tracker_acknowledged"], true);
    child.kill().await.unwrap();
    pool.verify();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn periodic_backoff_rechecks_payload_before_refresh() {
    use std::os::unix::fs::FileExt;
    let pool = Pool::new().await;
    let root = &pool.root;
    let gate = Arc::new(UpdateGate::default());
    let tracker =
        Tracker::with_update(Reply::Peers(vec![]), Some((gate.clone(), Reply::Busy))).await;
    let origins = [tracker.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    tracker.add(root, "a", &pool.data, "").await;
    assert_eq!(start(root, "a", &tracker).await["ok"], true);
    timeout(Duration::from_secs(8), gate.received.notified())
        .await
        .unwrap();
    // No peer reads this final piece. The retry itself must detect the damage.
    let file = fs::OpenOptions::new()
        .write(true)
        .open(root.join("pool/sample"))
        .unwrap();
    file.write_all_at(&[0], PIECE as u64).unwrap();
    gate.release.notify_one();
    let held = until_status(root, |s| {
        s["jobs"][0]["state"] == "held" && s["network_announces"] == false
    })
    .await;
    assert_eq!(held["sessions"][0]["serving"], false);
    assert_eq!(held["resume_jobs"], json!([]));
    assert_eq!(tracker.events().len(), 2); // started and busy, no refresh or stop
    child.kill().await.unwrap();

    // Repair before restarting. Fresh local verification is not fresh consent.
    file.write_all_at(&[pool.data[PIECE]], PIECE as u64)
        .unwrap();
    let mut child = bt_with_policy(root, &origins, true).await;
    let local = until_status(root, |s| s["jobs"][0]["state"] == "verified").await;
    assert_eq!(local["resume_jobs"], json!([]));
    assert_eq!(local["sessions"], json!([]));
    assert_eq!(tracker.events().len(), 2);
    child.kill().await.unwrap();
    pool.verify();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn fresh_boot_backoff_rechecks_payload_before_another_started_request() {
    use std::os::unix::fs::FileExt;
    let pool = Pool::new().await;
    let root = &pool.root;
    let tracker = Tracker::new(Reply::Peers(vec![])).await;
    let origins = [tracker.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    tracker.add(root, "a", &pool.data, "").await;
    assert_eq!(start(root, "a", &tracker).await["ok"], true);
    child.kill().await.unwrap();
    tracker.events.lock().unwrap().clear();
    tracker.set(Reply::Busy);
    let mut child = bt_with_policy(root, &origins, true).await;
    until_status(root, |s| s["resume_failures"]["a"] == "tracker_backoff").await;
    // Simulate a changed final piece in the sole synthetic inode.
    let file = fs::OpenOptions::new()
        .write(true)
        .open(root.join("pool/sample"))
        .unwrap();
    file.write_all_at(&[0], PIECE as u64).unwrap();
    tracker.set(Reply::Peers(vec![]));
    let held = until_status(root, |s| s["resume_failures"]["a"] == "v1_piece_mismatch").await;
    assert_eq!(held["sessions"], json!([]));
    assert_eq!(held["pending_jobs"], json!([]));
    assert_eq!(held["jobs"][0]["state"], "held");
    assert_eq!(held["resume_jobs"], json!([]));
    assert_eq!(tracker.events().len(), 1);
    child.kill().await.unwrap();
    file.write_all_at(&[pool.data[PIECE]], PIECE as u64)
        .unwrap();
    // The failed activation never installed a session worker to revoke
    // consent on its behalf. Repair alone must not revive the old grant.
    let mut child = bt_with_policy(root, &origins, true).await;
    let local = until_status(root, |s| s["jobs"][0]["state"] == "verified").await;
    assert_eq!(local["resume_jobs"], json!([]));
    assert_eq!(local["sessions"], json!([]));
    assert_eq!(tracker.events().len(), 1);
    child.kill().await.unwrap();
    pool.verify();
}
