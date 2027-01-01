//! Use full, real piece records, a changed episode of the same size, and
//! two independent tracker sessions on the other episode.
use super::*;
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;

const N: usize = 16_384;

fn boot(config: &BtNativeConfig) -> Arc<NativeBtEngine> {
    let db = Database::open_in_memory().unwrap();
    Arc::new(
        NativeBtEngine::new(
            config.clone(),
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap(),
    )
}

fn overwrite_byte(path: &Path) {
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    let old = file.metadata().unwrap();
    file.seek(SeekFrom::Start(91)).unwrap();
    file.write_all(&[67]).unwrap();
    file.sync_all().unwrap();
    file.set_modified(old.modified().unwrap()).unwrap();
    let new = file.metadata().unwrap();
    assert_eq!(old.ino(), new.ino());
    assert_eq!(old.len(), new.len());
    assert_eq!(old.modified().unwrap(), new.modified().unwrap());
}

#[tokio::test]
async fn offline_edit_with_restored_mtime_holds_only_the_changed_pack() {
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().fallback(get(move |uri: axum::http::Uri| {
        let tx = tx.clone();
        async move {
            tx.send((
                uri.path().to_string(),
                uri.query().unwrap_or_default().to_owned(),
            ))
            .unwrap();
            b"d8:intervali1800e5:peers0:e".to_vec()
        }
    }));
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    let tracker = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    let root = tempdir().unwrap();
    let cfg = BtNativeConfig {
        download_dir: root.path().join("dl"),
        resume_dir: root.path().join("resume"),
        ssrf_mitigation: false,
        listen_addr: "127.0.0.1:0".into(),
        ..Default::default()
    };
    let dir = cfg.download_dir.join("s");
    fs::create_dir_all(&dir).unwrap();
    let first = vec![4; N];
    let last = vec![9; N];
    fs::write(dir.join("04.bin"), &first).unwrap();
    fs::write(dir.join("09.bin"), &last).unwrap();
    let ids = || ["04.bin", "09.bin"].map(|name| fs::metadata(dir.join(name)).unwrap().ino());
    let originals = ids();
    let initial = boot(&cfg);
    let mut jobs = Vec::new();
    for (path, raw) in [
        (
            dir.clone(),
            build_test_torrent(&format!("http://{addr}/episode"), "04.bin", &first, true),
        ),
        (
            cfg.download_dir.clone(),
            build_multi_file_test_torrent(
                &format!("http://{addr}/alternate"),
                "s",
                &[("04.bin", first.clone())],
                N,
                true,
            ),
        ),
        (
            cfg.download_dir.clone(),
            build_multi_file_test_torrent(
                &format!("http://{addr}/season"),
                "s",
                &[("04.bin", first.clone()), ("09.bin", last)],
                N,
                true,
            ),
        ),
    ] {
        let added = initial
            .add_transfer(make_req(
                TransferSource::TorrentBytes(raw),
                Some(path),
                true,
            ))
            .await
            .unwrap();
        let mut state = initial.entries.read().await[&added.info_hash].to_compact_state();
        state.state = TransferState::Seeding;
        state.uploaded_bytes = 8700;
        state.seed_time_secs = 166;
        assert_eq!(
            state.downloaded_bytes,
            if jobs.len() == 2 { 2 * N } else { N } as u64
        );
        save_compact_state(&cfg.resume_dir, &state).unwrap();
        jobs.push(added.info_hash);
    }
    drop(initial);
    // Allow a verified warm boot to write its normal fast-resume records.
    let warm = boot(&cfg);
    for job in &jobs {
        let entry = warm.entries.read().await[job].clone();
        assert!(!entry.is_dirty(), "a cache alone cannot force a save");
        let state = entry.to_compact_state();
        assert_eq!(state.state, TransferState::Seeding);
        save_compact_state(&cfg.resume_dir, &state).unwrap();
    }
    drop(warm);
    overwrite_byte(&dir.join("09.bin"));
    let engine = boot(&cfg);
    let pack = engine.entries.read().await[&jobs[2]].clone();
    assert_eq!(pack.tracker_bytes_left((2 * N) as u64), N as u64);
    assert_eq!(pack.current_state(), TransferState::Error);
    assert_eq!(pack.to_compact_state().verified_bitfield_hex, "80");
    assert!(pack.is_dirty(), "lost pieces must still be saved");
    let cancel = CancellationToken::new();
    let running = engine.clone();
    let token = cancel.clone();
    let worker = tokio::spawn(async move { running.run(token).await });
    let mut starts = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while starts.len() < 2 {
            let (path, q) = events.recv().await.unwrap();
            assert_ne!(path, "/season");
            assert!(q.split('&').any(|v| v == "left=0"));
            if q.split('&').any(|v| v == "event=started") {
                starts.push(path);
            }
        }
    })
    .await
    .unwrap();
    starts.sort();
    assert_eq!(starts, ["/alternate", "/episode"]);
    for job in &jobs[..2] {
        let entry = engine.entries.read().await[job].clone();
        assert_eq!(entry.tracker_bytes_left(N as u64), 0);
        let id = entry.metainfo_arc().info_hash_v1;
        let port = engine.coordinator.bound_port.load(Ordering::Acquire);
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let bytes = tokio::time::timeout(
            Duration::from_secs(8),
            fetch_verified_piece(
                &mut stream,
                id,
                generate_honest_peer_id("-MN0100-").unwrap(),
                0,
                N,
                &Sha1::digest(&first).into(),
                true,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(bytes, first);
    }
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tracker.abort();
    while let Ok((path, q)) = events.try_recv() {
        assert_ne!(path, "/season");
        assert!(!q.contains("event=completed"));
    }
    let state = pack.to_compact_state();
    assert_eq!(state.uploaded_bytes, 8700);
    assert_eq!(state.seed_time_secs, 166);
    save_compact_state(&cfg.resume_dir, &state).unwrap();
    drop(engine);
    let next = boot(&cfg);
    assert_eq!(
        next.entries.read().await[&jobs[2]].current_state(),
        TransferState::Error
    );
    assert_eq!(ids(), originals);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    assert_eq!(fs::read(dir.join("09.bin")).unwrap()[91], 67);
}

#[tokio::test]
async fn paused_pack_must_still_match_before_resuming_even_after_a_periodic_save() {
    let root = tempdir().unwrap();
    let cfg = BtNativeConfig {
        download_dir: root.path().join("dl"),
        resume_dir: root.path().join("resume"),
        listen_addr: "127.0.0.1:0".into(),
        ..Default::default()
    };
    let dir = cfg.download_dir.join("s");
    fs::create_dir_all(&dir).unwrap();
    let files = [("04.bin", vec![4; N]), ("09.bin", vec![9; N])];
    for (name, data) in &files {
        fs::write(dir.join(name), data).unwrap();
    }
    let raw = build_multi_file_test_torrent("http://127.0.0.1:9999/announce", "s", &files, N, true);
    let key = {
        let initial = boot(&cfg);
        let added = initial
            .add_transfer(make_req(TransferSource::TorrentBytes(raw), None, true))
            .await
            .unwrap();
        let mut saved = initial.entries.read().await[&added.info_hash].to_compact_state();
        saved.state = TransferState::Seeding;
        saved.uploaded_bytes = 42;
        save_compact_state(&cfg.resume_dir, &saved).unwrap();
        added.info_hash
    };
    let engine = boot(&cfg);
    let pack = engine.entries.read().await[&key].clone();
    assert!(pack.compact_for_cold_seeding(&cfg.resume_dir));
    engine
        .control_transfer(&key, TransferAction::Pause, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    assert_eq!(pack.current_state(), TransferState::Paused);
    let before = pack.to_compact_state();
    let path = dir.join("09.bin");
    overwrite_byte(&path);
    let after = pack.to_compact_state();
    assert_eq!(after.verified_layout, before.verified_layout);
    save_compact_state(&cfg.resume_dir, &after).unwrap();
    let attempt = engine
        .control_transfer(&key, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await;
    assert!(attempt.is_err(), "resume accepted a changed pack");
    assert_eq!(pack.current_state(), TransferState::Error);
    assert_eq!(pack.tracker_bytes_left((2 * N) as u64), N as u64);
    assert_eq!(pack.to_compact_state().verified_bitfield_hex, "80");
    assert_eq!(pack.to_compact_state().uploaded_bytes, 42);
    drop(pack);
    drop(engine);
    let next = boot(&cfg);
    assert!(next
        .control_transfer(&key, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await
        .is_err());
    // A deliberate recheck after the original bytes are restored can clear the hold.
    let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(91)).unwrap();
    file.write_all(&[9]).unwrap();
    file.sync_all().unwrap();
    drop(file);
    next.control_transfer(&key, TransferAction::Recheck, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    let entry = next.entries.read().await[&key].clone();
    tokio::time::timeout(Duration::from_secs(8), async {
        while entry.current_state() == TransferState::Checking {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(entry.current_state(), TransferState::Paused);
    assert_eq!(entry.tracker_bytes_left((2 * N) as u64), 0);
    next.control_transfer(&key, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    assert_eq!(entry.current_state(), TransferState::Seeding);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
}
