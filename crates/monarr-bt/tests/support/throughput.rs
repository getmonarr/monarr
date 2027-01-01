//! Run with cargo test --locked --release -p monarr-bt --test swarm_conformance loopback_throughput -- --ignored --nocapture
//! Set MONARR_BT_BENCH_MIB to 1..=4096. Results are for one plaintext TCP peer on loopback.
use super::*;
use bytes::{Bytes, BytesMut};
use monarr_bt::config::EncryptionMode;
use monarr_bt::storage_io::{DiskIoEngine, PieceMap};
use monarr_bt::wire::BLOCK_SIZE;
use rand::{Rng, SeedableRng};
use serde_json::json;
use std::collections::HashSet;
use std::time::Instant;
use tokio::io::BufStream;
use tokio::net::TcpStream;
use tokio::time::timeout;

const MIB: usize = 1024 * 1024;
const BLOCK: usize = BLOCK_SIZE as usize;
const DEADLINE: Duration = Duration::from_secs(120);

async fn connect(engine: &NativeBtEngine, hash: [u8; 20]) -> BufStream<TcpStream> {
    let sock = TcpStream::connect(("127.0.0.1", engine.listen_port()))
        .await
        .unwrap();
    sock.set_nodelay(true).unwrap();
    let mut peer = BufStream::with_capacity(64 * 1024, 32 * 1024, sock);
    let id = monarr_bt::policy::generate_honest_peer_id(engine.wire_peer_id_prefix()).unwrap();
    let hs = Handshake::new_with_caps(hash, id, false, true);
    peer.write_all(&hs.encode()).await.unwrap();
    peer.flush().await.unwrap();
    assert_eq!(
        Handshake::read_from(&mut peer).await.unwrap().info_hash,
        hash
    );
    peer
}

// The remote leecher accepts out-of-order replies, keeping at most 64 requests outstanding.
async fn receive_upload(peer: &mut BufStream<TcpStream>, data: &Bytes, size: usize) -> Duration {
    let mut buf = BytesMut::new();
    PeerMessage::HaveNone.write_to(peer).await.unwrap();
    PeerMessage::Interested.write_to(peer).await.unwrap();
    while PeerMessage::read_from_buf(peer, &mut buf).await.unwrap() != PeerMessage::Unchoke {}
    let mut pending = HashSet::new();
    let mut next = 0;
    let start = Instant::now();
    while next < size || !pending.is_empty() {
        while next < size && pending.len() < 64 {
            let index = (next / MIB) as u32;
            let begin = (next % MIB) as u32;
            PeerMessage::Request {
                index,
                begin,
                length: BLOCK_SIZE,
            }
            .write_no_flush(peer)
            .await
            .unwrap();
            pending.insert((index, begin));
            next += BLOCK;
        }
        peer.flush().await.unwrap();
        match PeerMessage::read_from_buf(peer, &mut buf).await.unwrap() {
            PeerMessage::Piece {
                index,
                begin,
                block,
            } => {
                assert!(
                    pending.remove(&(index, begin)),
                    "unsolicited or duplicate block"
                );
                let offset = index as usize + begin as usize;
                assert!(
                    block[..] == data[offset..offset + BLOCK],
                    "incorrect block {index}:{begin}"
                );
            }
            PeerMessage::RejectRequest { .. } | PeerMessage::Choke => panic!("upload interrupted"),
            _ => {}
        }
    }
    start.elapsed()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in TCP and disk benchmark"]
async fn loopback_throughput() {
    let mib = std::env::var("MONARR_BT_BENCH_MIB")
        .map_or(256, |s| s.parse::<usize>().expect("integer MiB"));
    assert!((1..=4096).contains(&mib));
    let size = mib.checked_mul(MIB).expect("fixture exceeds address space");
    // Each 1 MiB piece is a different sliding window over the same deterministic
    // buffer. The fixture therefore consumes ~1 MiB regardless of the file size.
    let mut source = vec![0; MIB + mib];
    rand::rngs::StdRng::seed_from_u64(42).fill_bytes(&mut source);
    let data = Bytes::from(source);
    let mut hashes = Vec::with_capacity(mib * 20);
    for index in 0..mib {
        hashes.extend_from_slice(&Sha1::digest(&data[index..index + MIB]));
    }
    let (tracker, _, _) = spawn_gazelle_tracker(120).await;
    let (raw, meta) = singlefile_from_hashes(
        &format!("http://{tracker}/announce"),
        "bench.bin",
        size,
        MIB,
        hashes,
        true,
    );
    let dir = tempdir().unwrap();
    let dl = dir.path().join("data");
    let db = Database::open_in_memory().unwrap();
    let events = EventBus::default();
    let mut rx = events.subscribe();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl.clone(),
            resume_dir: dir.path().join("resume"),
            ssrf_mitigation: false, // only our loopback tracker
            enable_utp: false,
            encryption_mode: EncryptionMode::Disabled,
            announce_dual_stack_ip: false,
            require_private_torrents: true,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        events,
    )
    .unwrap();
    let cancel = CancellationToken::new();
    engine.start_listener(cancel.child_token()).await.unwrap();
    engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw),
            save_path: Some(dl.clone()),
            category: None,
            tags: vec![],
            paused: false,
            skip_hash_check: false,
            preferred_backend: None,
            tracker_hint: None,
            auto_tmm: None,
            content_layout: None,
            preferred_backend_name: None,
            initial_file_priorities: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,

            download_path: None,
            use_download_path: None,
            stop_condition: None,
            sequential_download: None,
            first_last_piece_prio: None,
            inactive_seeding_time_limit_mins: None,
            share_limit_action: None,
            dl_limit_bps: None,
            up_limit_bps: None,
            rename: None,
            add_to_top_of_queue: None,
            usenet_binding_id: None,
            instance_id: None,
        })
        .await
        .unwrap();

    let (download, sent_in, intervals_ms) = timeout(DEADLINE, async {
        let mut peer = connect(&engine, meta.info_hash_v1).await;
        let mut buf = BytesMut::new();
        PeerMessage::HaveAll.write_to(&mut peer).await.unwrap();
        let start = Instant::now();
        PeerMessage::Unchoke.write_to(&mut peer).await.unwrap();
        let mut sent = 0;
        let mut last = start;
        let mut intervals_ms = Vec::new();
        while sent < size {
            if let PeerMessage::Request {
                index,
                begin,
                length,
            } = PeerMessage::read_from_buf(&mut peer, &mut buf)
                .await
                .unwrap()
            {
                assert_eq!(length, BLOCK_SIZE);
                assert!((index as usize) < mib && (begin as usize) <= MIB - BLOCK);
                let offset = index as usize + begin as usize;
                PeerMessage::Piece {
                    index,
                    begin,
                    block: data.slice(offset..offset + BLOCK),
                }
                .write_to(&mut peer)
                .await
                .unwrap();
                sent += BLOCK;
                if sent.is_multiple_of(128 * MIB) {
                    let now = Instant::now();
                    intervals_ms.push(now.duration_since(last).as_millis());
                    last = now;
                }
            }
        }
        let sent_in = start.elapsed();
        // Completion follows verified writes, sync_data, and the loopback completed announce.
        loop {
            if let MonarrEvent::TransferCompleted { info_hash, .. } = rx.recv().await.unwrap() {
                assert_eq!(info_hash, meta.info_hash_v1_hex);
                break (start.elapsed(), sent_in, intervals_ms);
            }
        }
    })
    .await
    .expect("download timed out");

    let upload = timeout(DEADLINE, async {
        let mut peer = connect(&engine, meta.info_hash_v1).await;
        receive_upload(&mut peer, &data, size).await
    })
    .await
    .expect("upload timed out");

    let disk = DiskIoEngine::default();
    let map = Arc::new(PieceMap::from_metainfo(&meta, &dl));
    let start = Instant::now();
    let bits = timeout(DEADLINE, disk.verify_bitfield(map.clone()))
        .await
        .expect("recheck timed out")
        .unwrap();
    let recheck = start.elapsed();
    assert!(bits.is_complete());
    assert_eq!(map.verified_bytes(&bits), size as u64);
    let summary = engine.engine_summary_metrics().await;
    let c = summary.counters;
    assert_eq!(c.total_verified_downloaded_bytes, size as u64);
    assert_eq!(c.total_flushed_uploaded_bytes, size as u64);
    assert_eq!(c.total_corrupt_pieces, 0);
    assert_eq!(c.protocol_errors, 0);
    assert_eq!(c.total_disk_read_errors + c.total_disk_write_errors, 0);
    cancel.cancel();
    engine.flush_stopped_announces().await;
    let rate = |elapsed: Duration| mib as f64 / elapsed.as_secs_f64();
    println!(
        "MONARR_BT_BENCH {}",
        json!({
            "mib": mib,
            "download_mib_s": rate(download),
            "sender_mib_s": rate(sent_in),
            "sender_128mib_intervals_ms": intervals_ms,
            "after_last_send_ms": (download - sent_in).as_millis(),
            "upload_mib_s": rate(upload),
            "warm_recheck_mib_s": rate(recheck),
            "verified_bytes": c.total_verified_downloaded_bytes,
            "flushed_bytes": c.total_flushed_uploaded_bytes,
            "pipeline_empty_stalls": c.pipeline_empty_stalls,
            "slow_peer_gate_hits": c.eft_slow_peer_gated_hits,
            "write_budget_wait_us": c.write_budget_wait_us_total,
            "picker_scan_iters": c.picker_scan_iters_total,
            "disk_cache": summary.disk_cache,
            "disk_io": summary.disk_io,
        })
    );
}

#[tokio::test]
#[ignore = "opt-in existing boundary reuse benchmark"]
async fn boundary_commits() {
    use monarr_bt::partfile::PartfileStore;
    use monarr_core::TransferFilePriority::{DoNotDownload, Normal};
    use BencodeValue::{Bytes, Dict, Int, List};

    // Each 64 KiB piece crosses one selected and fifteen skipped 4 KiB files.
    const PIECES: usize = 32;
    let payload = vec![0x71u8; 65_536];
    let files = (0..PIECES * 16)
        .map(|i| {
            Dict(BTreeMap::from([
                (b"length".to_vec(), Int(4096)),
                (
                    b"path".to_vec(),
                    List(vec![Bytes(format!("part-{i}").into_bytes())]),
                ),
            ]))
        })
        .collect();
    let info = Dict(BTreeMap::from([
        (b"name".to_vec(), Bytes(b"boundary".to_vec())),
        (b"files".to_vec(), List(files)),
        (b"piece length".to_vec(), Int(payload.len() as i64)),
        (
            b"pieces".to_vec(),
            Bytes(Sha1::digest(&payload).repeat(PIECES)),
        ),
        (b"private".to_vec(), Int(1)),
    ]));
    let raw = Dict(BTreeMap::from([(b"info".to_vec(), info)])).encode();
    let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
    let dir = tempdir().unwrap();
    let map = Arc::new(PieceMap::from_metainfo(&meta, dir.path()));
    let priorities: Vec<_> = (0..map.files.len())
        .map(|i| if i % 16 == 0 { Normal } else { DoNotDownload })
        .collect();
    let resume = dir.path().join("resume");
    let store = Arc::new(PartfileStore::new(resume.clone()));
    let disk = DiskIoEngine::default();
    // Reuse skipped bytes already present on disk instead of spilling them.
    for (file, p) in map.files.iter().zip(&priorities) {
        if *p == DoNotDownload {
            std::fs::create_dir_all(file.path.parent().unwrap()).unwrap();
            std::fs::write(&file.path, &payload[..4096]).unwrap();
        }
    }
    let start = Instant::now();
    for index in 0..PIECES {
        disk.write_verified_piece_with_partfile(
            meta.info_hash_v1,
            map.clone(),
            index as u32,
            payload.clone(),
            None,
            None,
            Some(priorities.clone()),
            Some((store.clone(), meta.info_hash_v1_hex.clone())),
        )
        .await
        .unwrap();
    }
    let elapsed = start.elapsed();
    let fresh = Arc::new(PartfileStore::new(resume));
    let bits = disk
        .verify_bitfield_with_partfile(
            map.clone(),
            Some(priorities.clone()),
            Some((fresh, meta.info_hash_v1_hex)),
        )
        .await
        .unwrap();
    assert!(bits.is_complete());
    assert!(map.files.iter().all(|file| file.path.exists()));
    assert!(!PartfileStore::parts_dir(&dir.path().join("resume")).exists());
    println!(
        "MONARR_BT_BENCH {}",
        json!({
            "pieces": PIECES, "skipped_slices": PIECES * 15, "commit_ms": elapsed.as_secs_f64() * 1000.0,
        })
    );
}
