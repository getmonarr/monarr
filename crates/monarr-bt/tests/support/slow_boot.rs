//! A healthy broker can still take time checking an individual saved job.
use super::*;
use tokio::{net::UnixListener, sync::oneshot, task::JoinSet};

// Both jobs were admitted with absolute paths. MonarrBT pins the file itself
// and only exchanges Health and Inspect metadata on the broker connection.
// Delay the first Inspect reply from the real broker, regardless of job order.
// Keep forwarding its sibling and all health checks with no synthetic replies.
async fn relay(
    socket: UnixListener,
    broker: &Path,
    hold: oneshot::Sender<(UnixStream, UnixStream)>,
) {
    let mut hold = Some(hold);
    loop {
        let (mut client, _) = socket.accept().await.unwrap();
        let len = client.read_u32().await.unwrap();
        assert!(len <= 16 * 1024);
        assert_eq!(client.read_u32().await.unwrap(), 0);
        let mut frame = vec![0; len as usize];
        client.read_exact(&mut frame).await.unwrap();
        let request: Value = serde_json::from_slice(&frame).unwrap();
        let op = request["request"]["op"].as_str().unwrap();
        assert!(matches!(op, "health" | "inspect"));
        let mut upstream = UnixStream::connect(broker).await.unwrap();
        upstream.write_u32(len).await.unwrap();
        upstream.write_u32(0).await.unwrap();
        upstream.write_all(&frame).await.unwrap();
        if op == "inspect" {
            if let Some(first) = hold.take() {
                first.send((upstream, client)).unwrap();
                continue;
            }
        }
        tokio::io::copy(&mut upstream, &mut client).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn slow_boot_check_does_not_block_control_or_the_other_tracker() {
    let mut pool = Pool::new().await;
    let root = pool.root.clone();
    let a = Tracker::new(Reply::Peers(vec![])).await;
    let b = Tracker::new(Reply::Peers(vec![])).await;
    let origins = [a.origin.as_str(), b.origin.as_str()];
    let (hash, original) = save_grants(&mut pool, &[("a", &a), ("b", &b)]).await;
    serve_pool(&mut pool, "pool", "storage").await;
    let socket = root.join("store.sock");
    let broker = root.join("real.sock");
    fs::rename(&socket, &broker).unwrap();
    let relay_socket = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let (hold, blocked) = oneshot::channel();
    let listener_a = route(&a).await;
    let listener_b = route(&b).await;
    let exercise = async {
        let mut child = bt_with_policy(&root, &origins, true).await;
        let (mut upstream, mut client) = blocked.await.unwrap();
        let (active, live, delayed, held, mut peer) = tokio::select! {
            peer = accepted(&listener_a, hash, &a) => ("a", &a, "b", &b, peer),
            peer = accepted(&listener_b, hash, &b) => ("b", &b, "a", &a, peer),
        };
        block(&mut peer, &pool.data, 91).await;

        // Fill all ordinary command slots with manual starts. A refusal
        // proves they reached the owner before unseed, without a sleep.
        // None may silently issue fresh consent after the broker replies.
        const COMMAND_SLOTS: usize = 30;
        let mut starts = JoinSet::new();
        let request = json!({"action":"seed","job":delayed,"tracker":held.origin,
            "listen":"127.0.0.1:0","resume_on_restart":true});
        for _ in 0..=COMMAND_SLOTS {
            let root = root.clone();
            let request = request.clone();
            starts.spawn(async move { call(&root, request).await });
        }
        let refused = starts.join_next().await.unwrap().unwrap();
        assert_eq!(refused["error"], "command_capacity", "{refused}");
        assert_eq!(starts.len(), COMMAND_SLOTS);
        let status = call(&root, json!({"action":"status"})).await;
        assert_eq!(status["storage_ready"], true);
        assert_eq!(status["storage_pool_id"], original);
        assert!(status["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["job"] == delayed && j["state"] == "checking"));
        assert_eq!(status["resume_jobs"], json!(["a", "b"]));
        assert_eq!(status["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(status["sessions"][0]["job"], active);
        assert!(held.events().is_empty());

        // The slow job cannot complete until the opt-out is durable.
        let stop = call(&root, json!({"action":"unseed","job":delayed})).await;
        assert_eq!(stop["resume_revoked"], true, "{stop}");
        timeout(Duration::from_secs(4), async {
            while let Some(result) = starts.join_next().await {
                let cancelled = result.unwrap();
                assert_eq!(cancelled["error"], "activation_cancelled", "{cancelled}");
            }
            let local = call(&root, json!({"action":"piece","job":active,"index":0})).await;
            assert_eq!(
                local["sha256"],
                hex::encode(Sha256::digest(&pool.data[..PIECE])),
                "{local}"
            );
        })
        .await
        .expect("cancelled manual starts kept command slots until broker release");
        block(&mut peer, &pool.data, 109).await;
        assert!(tokio::io::copy(&mut upstream, &mut client).await.unwrap() > 0);
        drop(client);
        let ready = until_status(&root, |s| {
            let jobs = s["jobs"].as_array().unwrap();
            jobs.len() == 2
                && jobs
                    .iter()
                    .all(|j| j["pinned"] == true && j["state"] == "verified")
                && s["pending_jobs"] == json!([])
        })
        .await;
        assert_eq!(ready["resume_jobs"], json!([active]));
        assert_eq!(ready["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(ready["sessions"][0]["job"], active);
        assert_eq!(ready["sessions"][0]["serving"], true);
        let local = call(&root, json!({"action":"piece","job":delayed,"index":1})).await;
        assert_eq!(
            local["sha256"],
            hex::encode(Sha256::digest(&pool.data[PIECE..]))
        );
        assert!(held.events().is_empty());
        assert_eq!(verify_shared(&pool, 2).await, original);
        block(&mut peer, &pool.data, 123).await;
        stop_peer(&root, active, live, &mut peer).await;
        child.kill().await.unwrap();

        // Neither the late reply nor a new boot may restore withdrawn consent.
        let mut child = bt_with_policy(&root, &origins, true).await;
        let stopped = until_status(&root, |s| {
            let jobs = s["jobs"].as_array().unwrap();
            jobs.len() == 2 && jobs.iter().all(|j| j["pinned"] == true)
        })
        .await;
        assert_eq!(stopped["resume_jobs"], json!([]));
        assert_eq!(stopped["sessions"], json!([]));
        assert!(held.events().is_empty());
        child.kill().await.unwrap();
        assert_eq!(verify_shared(&pool, 2).await, original);
    };
    tokio::select! {
        _ = relay(relay_socket, &broker, hold) => panic!("broker relay stopped"),
        result = timeout(Duration::from_secs(30), exercise) =>
            result.expect("verification of one saved job blocked unrelated service or opt-out"),
    }
}
