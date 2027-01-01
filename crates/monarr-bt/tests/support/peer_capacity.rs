//! Long-lived local readers must never consume the last opt-out connection.
use super::*;

async fn reader(root: &Path, hash: [u8; 20]) -> BufReader<UnixStream> {
    let (reply, mut stream) = connect(root, json!({"action":"peer","job":"b"})).await;
    assert_eq!(reply["protocol"], "bittorrent", "{reply}");
    stream
        .write_all(&Handshake::new(hash, [7; 20], false).encode())
        .await
        .unwrap();
    assert_eq!(
        Handshake::read_from(&mut stream).await.unwrap().info_hash,
        hash
    );
    assert_eq!(
        PeerMessage::read_from(&mut stream).await.unwrap(),
        PeerMessage::Bitfield(vec![0b11000000])
    );
    PeerMessage::Interested.write_to(&mut stream).await.unwrap();
    assert_eq!(
        PeerMessage::read_from(&mut stream).await.unwrap(),
        PeerMessage::Unchoke
    );
    stream
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn full_local_peer_capacity_keeps_status_unseed_and_other_tracker_available() {
    let pool = Pool::new().await;
    let root = &pool.root;
    let a = Tracker::new(Reply::Peers(vec![])).await;
    let b = Tracker::new(Reply::Peers(vec![])).await;
    let origins = [a.origin.as_str(), b.origin.as_str()];
    let listener_a = route(&a).await;
    let listener_b = route(&b).await;
    let mut child = bt_with_policy(root, &origins, true).await;
    let hash = a.add(root, "a", &pool.data, "").await;
    assert_eq!(b.add(root, "b", &pool.data, "").await, hash);
    assert_eq!(start(root, "a", &a).await["ok"], true);
    assert_eq!(start(root, "b", &b).await["ok"], true);
    let original = verify_shared(&pool, 2).await;
    let (mut peer_a, mut peer_b) = timeout(Duration::from_secs(8), async {
        tokio::join!(
            accepted(&listener_a, hash, &a),
            accepted(&listener_b, hash, &b)
        )
    })
    .await
    .unwrap();
    // This deadline is shorter than the idle timeout. Success cannot rely
    // on expiring a quiet reader to let a control connection through.
    timeout(Duration::from_secs(8), async {
        let mut readers = Vec::new();
        for _ in 0..32 {
            readers.push(reader(root, hash).await);
        }
        let excess = call(root, json!({"action":"peer","job":"b"})).await;
        assert_eq!(excess["ok"], false, "{excess}");
        assert_eq!(excess["error"], "peer_capacity");
        let status = call(root, json!({"action":"status"})).await;
        assert_eq!(status["resume_jobs"], json!(["a", "b"]));
        block(&mut peer_a, &pool.data, 91).await;
        block(&mut peer_b, &pool.data, 129).await;
        stop_peer(root, "a", &a, &mut peer_a).await;
        block(&mut peer_b, &pool.data, 131).await;
        // All 32 local peers still serve bytes. None contributes to B's
        // private tracker counter, and A's withdrawal has not displaced B.
        for stream in &mut readers {
            PeerMessage::Request {
                index: 1,
                begin: 0,
                length: 121,
            }
            .write_to(stream)
            .await
            .unwrap();
            assert_eq!(
                PeerMessage::read_from(stream).await.unwrap(),
                PeerMessage::Piece {
                    index: 1,
                    begin: 0,
                    block: bytes::Bytes::copy_from_slice(&pool.data[PIECE..])
                }
            );
        }
        let status = call(root, json!({"action":"status"})).await;
        assert_eq!(status["resume_jobs"], json!(["b"]));
        assert_eq!(status["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(status["sessions"][0]["job"], "b");
        assert_eq!(status["sessions"][0]["serving"], true);
        assert_eq!(status["sessions"][0]["uploaded"], 260);
        drop(readers);
        // Freed slots become usable again without a daemon restart.
        loop {
            let reply = call(root, json!({"action":"peer","job":"b"})).await;
            if reply["protocol"] == "bittorrent" {
                break;
            }
            assert_eq!(reply["error"], "peer_capacity", "{reply}");
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("control or peer access blocked at local capacity");
    child.kill().await.unwrap();
    let stopped = a.events();
    b.events.lock().unwrap().clear();
    let listener_b = route(&b).await;
    let mut child = bt_with_policy(root, &origins, true).await;
    let mut resumed = timeout(Duration::from_secs(8), accepted(&listener_b, hash, &b))
        .await
        .unwrap();
    block(&mut resumed, &pool.data, 99).await;
    let status = call(root, json!({"action":"status"})).await;
    assert_eq!(status["resume_jobs"], json!(["b"]));
    assert_eq!(a.events(), stopped);
    stop_peer(root, "b", &b, &mut resumed).await;
    child.kill().await.unwrap();
    assert_eq!(verify_shared(&pool, 2).await, original);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn stalled_local_raw_reads_do_not_block_tracker_activation_or_upload() {
    // Exceed the socket buffers. Keep the two-piece shape that the tracker
    // fixture asserts, with a large first piece and a short tail.
    const LARGE: usize = 4 * 1024 * 1024;
    let pool = Pool::with_len(LARGE + 121).await;
    let root = &pool.root;
    let tracker = Tracker::new(Reply::Peers(vec![])).await;
    let listener = route(&tracker).await;
    let mut child = bt_with_policy(root, &[tracker.origin.as_str()], true).await;
    let info = Dict(BTreeMap::from([
        (b"name".to_vec(), Bytes(b"sample".to_vec())),
        (b"length".to_vec(), Int(pool.data.len() as i64)),
        (b"piece length".to_vec(), Int(LARGE as i64)),
        (
            b"pieces".to_vec(),
            Bytes(pool.data.chunks(LARGE).flat_map(sha1_bytes).collect()),
        ),
        (b"private".to_vec(), Int(1)),
    ]));
    let raw = Dict(BTreeMap::from([
        (b"announce".to_vec(), Bytes(tracker.announce().into_bytes())),
        (b"info".to_vec(), info),
    ]))
    .encode();
    let hash = TorrentMetainfo::from_bytes(&raw).unwrap().info_hash_v1;
    let path = root.join("large.torrent");
    fs::write(&path, raw).unwrap();
    let added = call(
        root,
        json!({"action":"add","job":"large","metainfo":path,"files":[root.join("pool/sample")]}),
    )
    .await;
    assert_eq!(added["verified"], true, "{added}");
    let original = verify_shared(&pool, 1).await;

    // The local write timeout is ten seconds. Require the network job to
    // start, serve uncached bytes and stop while both responses are stalled.
    timeout(Duration::from_secs(8), async {
        let mut stalled = Vec::new();
        let request = json!({"action":"read","job":"large","index":0});
        for _ in 0..2 {
            let (header, stream) = connect(root, request.clone()).await;
            assert_eq!(header["bytes"], LARGE, "{header}");
            stalled.push(stream);
        }
        let full = call(root, request).await;
        assert_eq!(full["error"], "read_capacity", "{full}");
        let seeded = start(root, "large", &tracker).await;
        assert_eq!(seeded["ok"], true, "{seeded}");
        let mut peer = accepted(&listener, hash, &tracker).await;
        block(&mut peer, &pool.data, 137).await;
        stop_peer(root, "large", &tracker, &mut peer).await;
        assert_eq!(tracker.events().last().unwrap()["uploaded"], b"137");
        let mut bytes = vec![0; LARGE];
        for mut stream in stalled {
            stream.read_exact(&mut bytes).await.unwrap();
            assert!(bytes == pool.data[..LARGE], "wrong local raw piece");
        }
    })
    .await
    .expect("stalled raw responses blocked private tracker service");
    child.kill().await.unwrap();
    assert_eq!(verify_shared(&pool, 1).await, original);
}
