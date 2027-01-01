//! A local-only boot still holds saved permissions from previous sessions.
use super::*;
use std::os::unix::fs::FileExt;

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn dormant_piece_failure_revokes_only_the_damaged_registration() {
    damaged(json!({"action":"piece","job":"a","index":0})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn dormant_proof_failure_revokes_only_the_damaged_registration() {
    damaged(json!({"action":"pack_proof","job":"a"})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn dormant_peer_failure_revokes_only_the_damaged_registration() {
    damaged(json!({"action":"peer","job":"a"})).await;
}

async fn damaged(request: Value) {
    let pool = Pool::new().await;
    let root = &pool.root;
    let tracker = Tracker::new(Reply::Peers(vec![])).await;
    let origins = [tracker.origin.as_str()];
    let mut child = bt_with_policy(root, &origins, true).await;
    let hash = tracker.add(root, "a", &pool.data, "").await;
    let other = b"unrelated, undamaged file";
    let path = root.join("pool/other");
    fs::write(&path, other).unwrap();
    let (meta, _) = tracker.write_torrent(root, "b", other, "");
    let added = call(
        root,
        json!({"action":"add","job":"b","metainfo":meta,"files":[path]}),
    )
    .await;
    assert_eq!(added["verified"], true, "{added}");
    for name in ["a", "b"] {
        assert_eq!(start(root, name, &tracker).await["ok"], true);
    }
    child.kill().await.unwrap();
    tracker.events.lock().unwrap().clear();
    let mut child = bt_with_policy(root, &origins, false).await;
    let ready = until_status(root, |s| {
        s["jobs"][0]["state"] == "verified" && s["jobs"][1]["state"] == "verified"
    })
    .await;
    assert_eq!(ready["resume_jobs"], json!(["a", "b"]));
    assert_eq!(ready["sessions"], json!([]));

    // A bad local request is not evidence of payload damage.
    let invalid = call(root, json!({"action":"piece","job":"a","index":99})).await;
    assert_eq!(invalid["error"], "piece_out_of_range");
    let status = call(root, json!({"action":"status"})).await;
    assert_eq!(status["resume_jobs"], json!(["a", "b"]));

    // No network worker is running to notice or retire a corrupt job.
    let file = fs::OpenOptions::new()
        .write(true)
        .open(root.join("pool/sample"))
        .unwrap();
    file.write_all_at(&[0], 0).unwrap();
    if request["action"] == "peer" {
        let (reply, mut stream) = connect(root, request).await;
        assert_eq!(reply["protocol"], "bittorrent");
        let handshake = Handshake::new(hash, [7; 20], false);
        stream.write_all(&handshake.encode()).await.unwrap();
        // The failed pin check closes the stream before the full bitfield.
        let bytes = timeout(Duration::from_secs(3), stream.read(&mut [0; 1]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, 0);
    } else {
        let failed = call(root, request).await;
        assert_eq!(failed["error"], "v1_piece_mismatch", "{failed}");
    }
    child.kill().await.unwrap();
    // The repair occurs after the process is gone and cannot authorize a seed.
    file.write_all_at(&pool.data[..1], 0).unwrap();
    let mut child = bt_with_policy(root, &origins, true).await;
    let status = until_status(root, |s| {
        s["jobs"][0]["state"] == "verified"
            && s["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["job"] == "b")
    })
    .await;
    assert_eq!(status["resume_jobs"], json!(["b"]));
    assert_eq!(status["sessions"].as_array().unwrap().len(), 1);
    assert!(tracker.events().iter().all(|q| q["info_hash"] != hash));
    assert_eq!(start(root, "a", &tracker).await["ok"], true);
    child.kill().await.unwrap();
    pool.verify();
}
