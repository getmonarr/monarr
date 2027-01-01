use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn pinned_pack_replays_a_running_path_job_without_rebinding() {
    timeout(Duration::from_secs(60), exercise()).await.unwrap();
}

async fn exercise() {
    let tmp = tempfile::tempdir_in(fs::canonicalize("/tmp").unwrap()).unwrap();
    let root = tmp.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let pool = root.join("pool");
    fs::create_dir(&pool).unwrap();
    let data: Vec<_> = (0..PIECE + 173).map(|i| (i % 251) as u8).collect();
    let files = [pool.join("four"), pool.join("nine")];
    let split = PIECE / 2;
    let parts = [&data[..split], &data[split..]];
    for (file, bytes) in files.iter().zip(parts) {
        fs::write(file, bytes).unwrap();
    }
    let inodes = || files.each_ref().map(|p| p.metadata().unwrap().ino());
    let before = inodes();
    let socket = root.join("store.sock");
    let storage = Client::new(&socket);
    let endpoint = socket.clone();
    let state = root.join("storage");
    let broker = tokio::spawn(async move { serve(&endpoint, &state, &pool, false).await.unwrap() });
    ready(&socket).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tracker = Tracker::new(Reply::Peers(vec![listener.local_addr().unwrap().port()])).await;
    let origins = [tracker.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    let Dict(mut meta) = decode(&torrent("test", &data, Some(split))).unwrap() else {
        panic!()
    };
    meta.insert(b"announce".to_vec(), Bytes(tracker.announce().into_bytes()));
    let raw = Dict(meta.clone()).encode();
    let hash = TorrentMetainfo::from_bytes(&raw).unwrap().info_hash_v1;
    let path = root.join("season.torrent");
    fs::write(&path, &raw).unwrap();
    let by_path = json!({"action":"add","job":"a","metainfo":path,"files":files});
    let original = call(root, by_path.clone()).await;
    assert_eq!(original["verified"], true, "{original}");
    let health = storage.health().await.unwrap();
    assert_eq!(health.bindings, 2);
    let proof = call(root, json!({"action":"pack_proof","job":"a"})).await;
    let preview = call(
        root,
        json!({"action":"check_pack","job":"a","metainfo":path,
        "source_proof":proof["source_proof"],"expected_pool":health.pool_id,
        "sha256s":parts.map(|p| hex::encode(Sha256::digest(p)))}),
    )
    .await;
    assert_eq!(preview["proof_match"], true, "{preview}");
    let replay = json!({"action":"add_pack","job":"a","metainfo":path,
        "expected_pool":health.pool_id,"torrent_sha256":preview["torrent_sha256"],
        "objects":original["objects"]});
    assert_eq!(durable_seed(root, &tracker).await["ok"], true);
    let mut peer = accepted(&listener, hash, &tracker).await;
    let starts = || {
        tracker
            .events()
            .iter()
            .filter(|q| q.get("event").is_some_and(|v| v == b"started"))
            .count()
    };
    let mut wrong = replay.clone();
    wrong["objects"].as_array_mut().unwrap().reverse();
    assert_eq!(call(root, wrong).await["error"], "job_conflict");
    // Even a freshly pinned credential change cannot reuse this grant.
    meta.insert(
        b"announce".to_vec(),
        Bytes(format!("{}&changed=1", tracker.announce()).into_bytes()),
    );
    let changed = Dict(meta).encode();
    fs::write(&path, &changed).unwrap();
    let mut new_route = replay.clone();
    new_route["torrent_sha256"] = json!(hex::encode(Sha256::digest(&changed)));
    assert_eq!(call(root, new_route).await["error"], "job_conflict");
    fs::write(&path, raw).unwrap();
    let generic =
        json!({"action":"add_objects","job":"a","metainfo":path,"objects":original["objects"]});
    assert_eq!(call(root, generic.clone()).await["error"], "job_conflict");

    let offline = root.join("offline");
    fs::rename(&socket, &offline).unwrap();
    assert_eq!(
        call(root, replay.clone()).await["error"],
        "storage_unavailable"
    );
    block(&mut peer, &data, 111).await;
    fs::rename(&offline, &socket).unwrap();
    let mut expected = original.clone();
    expected["replayed"] = json!(true);
    assert_eq!(call(root, replay.clone()).await, expected);
    block(&mut peer, &data, PIECE as u32 - 17).await;
    assert_eq!(call(root, by_path.clone()).await, expected);
    assert_eq!(starts(), 1);
    assert_eq!(storage.health().await.unwrap().bindings, 2);
    child.kill().await.unwrap();

    // Cold restart uses the original registration and its opt-in.
    tracker.set(Reply::Peers(vec![]));
    let mut child = bt_with_policy(root, &origins, true).await;
    until_status(root, |s| s["sessions"][0]["resume_on_restart"] == true).await;
    assert_eq!(call(root, replay.clone()).await, expected);
    assert_eq!(call(root, by_path).await, expected);
    assert_eq!(call(root, generic).await["error"], "job_conflict");
    assert_eq!(starts(), 2);
    assert_eq!(storage.health().await.unwrap().bindings, 2);
    assert_eq!(inodes(), before);
    assert_eq!(
        call(root, json!({"action":"unseed","job":"a"})).await["tracker_acknowledged"],
        true
    );
    // Matching IDs alone cannot prove the bytes survived a restart.
    let mut damaged = parts[0].to_vec();
    damaged[0] ^= 1;
    fs::write(&files[0], damaged).unwrap();
    assert_eq!(call(root, replay).await["error"], "v1_piece_mismatch");
    let held = call(root, json!({"action":"status"})).await;
    assert_eq!(held["jobs"][0]["state"], "held");
    assert_eq!(held["sessions"], json!([]));
    assert_eq!(starts(), 2);
    assert_eq!(inodes(), before);
    child.kill().await.unwrap();
    broker.abort();
}
