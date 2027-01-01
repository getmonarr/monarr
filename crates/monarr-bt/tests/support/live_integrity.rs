//! No damaged piece is requested in these exercises. A tracker refresh or
//! a new bitfield has to notice damage on its own, using the original pins.
use super::*;
use std::os::unix::fs::FileExt;

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn ordinary_refresh_detects_a_changed_unrequested_tail_with_restored_mtime() {
    changed_after_refresh(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn ordinary_refresh_detects_growth_beyond_the_last_piece() {
    changed_after_refresh(true).await;
}

async fn changed_after_refresh(append: bool) {
    let pool = Pool::new().await;
    let root = &pool.root;
    let gate = Arc::new(UpdateGate::default());
    let tracker = Tracker::with_update(
        Reply::Peers(vec![]),
        Some((gate.clone(), Reply::Peers(vec![]))),
    )
    .await;
    let origins = [tracker.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    tracker.add(root, "a", &pool.data, "").await;
    assert_eq!(start(root, "a", &tracker).await["ok"], true);
    timeout(Duration::from_secs(8), gate.received.notified())
        .await
        .unwrap();
    // The first regular update was legitimate and is still in flight.
    // Every response is successful. There is no tracker delay to trigger
    // the separate post-backoff verification path.
    let file = fs::OpenOptions::new()
        .write(true)
        .open(root.join("pool/sample"))
        .unwrap();
    let previous = file.metadata().unwrap();
    let offset = if append {
        previous.len()
    } else {
        previous.len() - 1
    };
    file.write_all_at(&[0], offset).unwrap();
    file.set_modified(previous.modified().unwrap()).unwrap();
    gate.release.notify_one();
    let held = until_status(root, |s| {
        s["jobs"][0]["state"] == "held" && s["network_announces"] == false
    })
    .await;
    assert_eq!(held["resume_jobs"], json!([]));
    assert_eq!(held["sessions"][0]["serving"], false);
    let events = tracker.events();
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[0]["event"], b"started");
    assert!(!events[1].contains_key("event"));
    assert_eq!(events[2]["event"], b"stopped");
    assert_eq!(events[2]["uploaded"], b"0");
    child.kill().await.unwrap();
    if append {
        file.set_len(previous.len()).unwrap();
    } else {
        file.write_all_at(&[pool.data[offset as usize]], offset)
            .unwrap();
    }
    let mut child = bt_with_policy(root, &origins, true).await;
    let status = until_status(root, |s| s["jobs"][0]["state"] == "verified").await;
    assert_eq!(status["resume_jobs"], json!([]));
    assert_eq!(status["sessions"], json!([]));
    assert_eq!(tracker.events().len(), 3);
    child.kill().await.unwrap();
    pool.verify();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn hardlink_change_and_broker_loss_preserve_healthy_refresh_and_peer_admission() {
    let mut pool = Pool::new().await;
    let root = &pool.root;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tracker = Tracker::new(Reply::Peers(vec![])).await;
    let mut child = bt_with_policy(root, &[tracker.origin.as_str()], true).await;
    let hash = tracker.add(root, "a", &pool.data, "").await;
    assert_eq!(start(root, "a", &tracker).await["ok"], true);
    let store = Client::new(root.join("store.sock"));
    let media = root.join("pool/sample");
    let obj = store.adopt("library-source", &media).await.unwrap();
    let linked = store
        .link("library", &obj.object_id, "library")
        .await
        .unwrap();
    assert_eq!(linked.object_id, obj.object_id);
    pool.broker.abort();
    let _ = (&mut pool.broker).await;
    // This address first becomes available after the new library alias
    // changed ctime and the broker stopped accepting connections.
    tracker.set(Reply::Peers(vec![listener.local_addr().unwrap().port()]));
    let mut peer = timeout(Duration::from_secs(8), accepted(&listener, hash, &tracker))
        .await
        .unwrap();
    block(&mut peer, &pool.data, 117).await;
    let status = call(root, json!({"action":"status"})).await;
    assert_eq!(status["storage_ready"], false);
    assert_eq!(status["resume_jobs"], json!(["a"]));
    assert_eq!(status["jobs"][0]["state"], "verified");
    assert!(tracker.events().iter().any(|e| !e.contains_key("event")));
    let stopped = call(root, json!({"action":"unseed","job":"a"})).await;
    assert_eq!(stopped["tracker_acknowledged"], true);
    child.kill().await.unwrap();
    for path in [media, root.join("pool/library")] {
        let m = path.metadata().unwrap();
        assert_eq!(
            (m.dev(), m.ino(), m.nlink()),
            (pool.original.0, pool.original.1, 2)
        );
        assert_eq!(fs::read(path).unwrap(), pool.data);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn new_peer_never_gets_full_bitfield_for_pack_with_changed_second_file() {
    let mut pool = Pool::new().await;
    let root = &pool.root;
    let pack_peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let single_peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let single = Tracker::new(Reply::Peers(vec![single_peer.local_addr().unwrap().port()])).await;
    // The peer handshake must discover the problem without help from a
    // periodic announce. Only the single episode gets a short interval.
    let mut endpoint = vec![127, 0, 0, 1];
    endpoint.extend(pack_peer.local_addr().unwrap().port().to_be_bytes());
    let pack = Tracker::new(Reply::Body(
        Dict(BTreeMap::from([
            (b"interval".to_vec(), Int(120)),
            (b"peers".to_vec(), Bytes(endpoint)),
        ]))
        .encode(),
    ))
    .await;
    let mut child =
        bt_with_policy(root, &[single.origin.as_str(), pack.origin.as_str()], true).await;
    let hash = single.add(root, "single", &pool.data, "").await;
    let tail = b"second file in an unaligned v1 pack";
    let path = root.join("pool/tail");
    fs::write(&path, tail).unwrap();
    let joined = [pool.data.as_slice(), tail].concat();
    let Dict(mut meta) = decode(&torrent("pack", &joined, Some(pool.data.len()))).unwrap() else {
        panic!()
    };
    meta.insert(b"announce".to_vec(), Bytes(pack.announce().into_bytes()));
    let raw = Dict(meta).encode();
    let info = TorrentMetainfo::from_bytes(&raw).unwrap().info_hash_v1;
    let torrent_path = root.join("pack.torrent");
    fs::write(&torrent_path, raw).unwrap();
    let added = call(
        root,
        json!({"action":"add","job":"pack","metainfo":torrent_path,
        "files":["sample","tail"]}),
    )
    .await;
    assert_eq!(added["verified"], true, "{added}");
    assert_eq!(start(root, "single", &single).await["ok"], true);
    let mut steady = timeout(
        Duration::from_secs(8),
        accepted(&single_peer, hash, &single),
    )
    .await
    .unwrap();
    block(&mut steady, &pool.data, 61).await;
    assert_eq!(start(root, "pack", &pack).await["ok"], true);
    let mut pending = timeout(Duration::from_secs(8), async {
        let (mut stream, _) = pack_peer.accept().await.unwrap();
        assert_eq!(
            Handshake::read_from(&mut stream).await.unwrap().info_hash,
            info
        );
        stream
    })
    .await
    .unwrap();
    pool.broker.abort();
    let _ = (&mut pool.broker).await;
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.write_all_at(&[0], 1).unwrap();
    pending
        .write_all(&Handshake::new(info, [7; 20], false).encode())
        .await
        .unwrap();
    closed(&mut pending).await;
    let status = until_status(root, |s| {
        s["jobs"][0]["state"] == "held"
            && s["resume_jobs"] == json!(["single"])
            && pack.events().len() >= 2
    })
    .await;
    assert_eq!(status["storage_ready"], false);
    assert_eq!(status["jobs"][1]["state"], "verified");
    assert_eq!(pack.events().len(), 2);
    assert_eq!(pack.events()[1]["event"], b"stopped");
    block(&mut steady, &pool.data, 87).await;
    let stopped = call(root, json!({"action":"unseed","job":"single"})).await;
    assert_eq!(stopped["tracker_acknowledged"], true);
    child.kill().await.unwrap();
    file.write_all_at(&tail[1..2], 1).unwrap();
    assert_eq!(fs::read(path).unwrap(), tail);
    pool.verify();
}
