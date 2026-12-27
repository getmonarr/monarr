#[cfg(not(feature = "bt-public-discovery"))]
use axum::extract::RawQuery;
use axum::routing::get;
use axum::Router;
use monarr_bt::bencode::BencodeValue;
use monarr_bt::config::BtNativeConfig;
use monarr_bt::metainfo::TorrentMetainfo;
use monarr_bt::tracker::{AnnounceEvent, AnnounceParams, TrackerSession};
use monarr_bt::wire::{Handshake, PeerMessage};
use monarr_bt::NativeBtEngine;
use monarr_core::{
    AddTransferRequest, EventBus, MonarrEvent, TransferBackend, TransferSource, TransferState,
};
#[cfg(not(feature = "bt-public-discovery"))]
use monarr_core::{DeletePolicy, MonarrError, TransferAction};
use monarr_db::Database;
use monarr_storage::StorageEngine;
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
#[cfg(not(feature = "bt-public-discovery"))]
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
#[cfg(not(feature = "bt-public-discovery"))]
use std::sync::Mutex;
use std::time::Duration;
use tempfile::tempdir;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[path = "support/costs.rs"]
mod costs;
#[cfg(not(feature = "bt-public-discovery"))]
#[path = "support/throughput.rs"]
mod throughput;

#[cfg(not(feature = "bt-public-discovery"))]
#[derive(Debug, Clone)]
struct RecordedAnnounce {
    raw_query: String,
    params: HashMap<String, String>,
}

#[cfg(not(feature = "bt-public-discovery"))]
fn parse_raw_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

fn build_multifile_private_torrent(
    announce_url: &str,
    name: &str,
    file1: (&str, &[u8]),
    file2: (&str, &[u8]),
    piece_len: usize,
) -> (Vec<u8>, TorrentMetainfo) {
    let mut combined = Vec::with_capacity(file1.1.len() + file2.1.len());
    combined.extend_from_slice(file1.1);
    combined.extend_from_slice(file2.1);

    let mut pieces = Vec::new();
    for chunk in combined.chunks(piece_len) {
        pieces.extend_from_slice(&Sha1::digest(chunk));
    }

    let mut f1 = BTreeMap::new();
    f1.insert(b"length".to_vec(), BencodeValue::Int(file1.1.len() as i64));
    f1.insert(
        b"path".to_vec(),
        BencodeValue::List(vec![BencodeValue::Bytes(file1.0.as_bytes().to_vec())]),
    );

    let mut f2 = BTreeMap::new();
    f2.insert(b"length".to_vec(), BencodeValue::Int(file2.1.len() as i64));
    f2.insert(
        b"path".to_vec(),
        BencodeValue::List(vec![
            BencodeValue::Bytes(b"Extras".to_vec()),
            BencodeValue::Bytes(file2.0.as_bytes().to_vec()),
        ]),
    );

    let mut info = BTreeMap::new();
    info.insert(
        b"name".to_vec(),
        BencodeValue::Bytes(name.as_bytes().to_vec()),
    );
    info.insert(
        b"piece length".to_vec(),
        BencodeValue::Int(piece_len as i64),
    );
    info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
    info.insert(
        b"files".to_vec(),
        BencodeValue::List(vec![BencodeValue::Dict(f1), BencodeValue::Dict(f2)]),
    );
    info.insert(b"private".to_vec(), BencodeValue::Int(1));

    let mut root = BTreeMap::new();
    root.insert(
        b"announce".to_vec(),
        BencodeValue::Bytes(announce_url.as_bytes().to_vec()),
    );
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));

    let raw = BencodeValue::Dict(root).encode();
    let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
    (raw, meta)
}

#[cfg(not(feature = "bt-public-discovery"))]
fn encode_compact_peers(ports: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ports.len() * 6);
    for &p in ports {
        out.extend_from_slice(&[127, 0, 0, 1]);
        out.extend_from_slice(&p.to_be_bytes());
    }
    out
}

#[cfg(not(feature = "bt-public-discovery"))]
async fn spawn_gazelle_tracker(
    min_interval: i64,
) -> (
    SocketAddr,
    Arc<Mutex<Vec<RecordedAnnounce>>>,
    Arc<Mutex<Vec<u16>>>,
) {
    let log = Arc::new(Mutex::new(Vec::<RecordedAnnounce>::new()));
    let swarm_ports = Arc::new(Mutex::new(Vec::<u16>::new()));
    let log_c = Arc::clone(&log);
    let ports_c = Arc::clone(&swarm_ports);

    let app = Router::new().route(
        "/announce",
        get(move |RawQuery(raw_q): RawQuery| {
            let log = Arc::clone(&log_c);
            let ports = Arc::clone(&ports_c);
            async move {
                let raw_query = raw_q.unwrap_or_default();
                let params = parse_raw_query(&raw_query);
                let req_port: u16 = params.get("port").and_then(|s| s.parse().ok()).unwrap_or(0);
                let ev = params.get("event").map(String::as_str);

                {
                    let mut pg = ports.lock().unwrap();
                    if ev == Some("stopped") {
                        pg.retain(|&p| p != req_port);
                    } else if req_port > 0 && !pg.contains(&req_port) {
                        pg.push(req_port);
                    }
                }

                let peer_list: Vec<u16> = ports
                    .lock()
                    .unwrap()
                    .iter()
                    .copied()
                    .filter(|&p| p != req_port)
                    .collect();

                log.lock()
                    .unwrap()
                    .push(RecordedAnnounce { raw_query, params });

                let mut resp = BTreeMap::new();
                resp.insert(b"interval".to_vec(), BencodeValue::Int(1800));
                resp.insert(b"min interval".to_vec(), BencodeValue::Int(min_interval));
                resp.insert(b"complete".to_vec(), BencodeValue::Int(1));
                resp.insert(b"incomplete".to_vec(), BencodeValue::Int(1));
                resp.insert(
                    b"peers".to_vec(),
                    BencodeValue::Bytes(encode_compact_peers(&peer_list)),
                );
                BencodeValue::Dict(resp).encode()
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, log, swarm_ports)
}

#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn end_to_end_private_multifile_swarm_transfers_verifies_and_complies_with_gazelle() {
    let (tracker_addr, announces, _) = spawn_gazelle_tracker(120).await;
    let announce_url = format!("http://{tracker_addr}/announce");

    let file1_data: Vec<u8> = (0..70_000usize).map(|i| ((i * 31) % 251) as u8).collect();
    let file2_data: Vec<u8> = (0..45_000usize)
        .map(|i| ((i * 17 + 9) % 251) as u8)
        .collect();
    let total_size = (file1_data.len() + file2_data.len()) as u64;

    let (raw_torrent, meta) = build_multifile_private_torrent(
        &announce_url,
        "Conform.Release.2026",
        ("Conform.Release.2026.mkv", &file1_data),
        ("Conform.Release.2026.srt", &file2_data),
        32_768,
    );
    let hash = meta.info_hash_v1_hex.clone();

    let dir = tempdir().unwrap();
    let seeder_dl = dir.path().join("seeder_dl");
    let seeder_release_dir = seeder_dl.join("Conform.Release.2026");
    std::fs::create_dir_all(seeder_release_dir.join("Extras")).unwrap();
    std::fs::write(
        seeder_release_dir.join("Conform.Release.2026.mkv"),
        &file1_data,
    )
    .unwrap();
    std::fs::write(
        seeder_release_dir.join("Extras/Conform.Release.2026.srt"),
        &file2_data,
    )
    .unwrap();

    let seeder_db = Database::open_in_memory().unwrap();
    let seeder_engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: seeder_dl.clone(),
            resume_dir: dir.path().join("seeder_resume"),
            ssrf_mitigation: false,
            ..Default::default()
        },
        seeder_db.clone(),
        StorageEngine::new(seeder_db),
        EventBus::default(),
    )
    .unwrap();
    let seeder_cancel = CancellationToken::new();
    let seeder_addr = seeder_engine
        .start_listener(seeder_cancel.child_token())
        .await
        .unwrap();
    assert!(seeder_addr.port() > 0);

    let seeder_info = seeder_engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_torrent.clone()),
            save_path: Some(seeder_dl.clone()),
            category: Some("movies".into()),
            tags: vec!["ptp".into()],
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
    assert_eq!(seeder_info.state, TransferState::Seeding);
    assert_eq!(seeder_info.downloaded_bytes, total_size);

    let leecher_dl = dir.path().join("leecher_dl");
    let leecher_resume = dir.path().join("leecher_resume");
    let leecher_events = EventBus::default();
    let mut leecher_rx = leecher_events.subscribe();

    let leecher_db = Database::open_in_memory().unwrap();
    let leecher_engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: leecher_dl.clone(),
            resume_dir: leecher_resume.clone(),
            ssrf_mitigation: false,
            ..Default::default()
        },
        leecher_db.clone(),
        StorageEngine::new(leecher_db),
        leecher_events,
    )
    .unwrap();
    let leecher_cancel = CancellationToken::new();
    let leecher_addr = leecher_engine
        .start_listener(leecher_cancel.child_token())
        .await
        .unwrap();

    let added = leecher_engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_torrent.clone()),
            save_path: Some(leecher_dl.clone()),
            category: Some("movies".into()),
            tags: vec!["ptp".into()],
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
    assert!(
        matches!(
            added.state,
            TransferState::Downloading | TransferState::Seeding
        ),
        "unexpected initial leecher state: {:?}",
        added.state
    );

    // Wait for TransferCompleted event on leecher.
    let completed_ev = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(MonarrEvent::TransferCompleted { info_hash, .. }) = leecher_rx.recv().await {
                if info_hash == hash {
                    return;
                }
            }
        }
    })
    .await;
    assert!(
        completed_ev.is_ok(),
        "leecher did not complete swarm download within 15s"
    );

    // Verify byte-exact multi-file contents written on leecher disk.
    let l_rel = leecher_dl.join("Conform.Release.2026");
    assert_eq!(
        std::fs::read(l_rel.join("Conform.Release.2026.mkv")).unwrap(),
        file1_data
    );
    assert_eq!(
        std::fs::read(l_rel.join("Extras/Conform.Release.2026.srt")).unwrap(),
        file2_data
    );

    let l_info = leecher_engine.get_transfer(&hash).await.unwrap().unwrap();
    assert_eq!(l_info.state, TransferState::Seeding);
    assert_eq!(l_info.downloaded_bytes, total_size);
    assert!((l_info.progress - 1.0).abs() < f64::EPSILON);

    let s_info = seeder_engine.get_transfer(&hash).await.unwrap().unwrap();
    assert!(
        s_info.uploaded_bytes >= total_size,
        "expected seeder uploaded_bytes >= {total_size}, got {}",
        s_info.uploaded_bytes
    );

    // min_interval=120 must suppress immediate manual reannounce hammer.
    let count_before = announces.lock().unwrap().len();
    leecher_engine.reannounce_transfer(&hash).await.unwrap();
    let count_after = announces.lock().unwrap().len();
    assert_eq!(
        count_before, count_after,
        "reannounce_transfer violated tracker min_interval"
    );

    // Graceful shutdown flushes event=stopped with numwant=0.
    leecher_engine.flush_stopped_announces().await;
    seeder_engine.flush_stopped_announces().await;
    leecher_cancel.cancel();
    seeder_cancel.cancel();

    let recorded = announces.lock().unwrap().clone();
    let seeder_port_s = seeder_addr.port().to_string();
    let leecher_port_s = leecher_addr.port().to_string();

    let seeder_announces: Vec<&RecordedAnnounce> = recorded
        .iter()
        .filter(|a| a.params.get("port") == Some(&seeder_port_s))
        .collect();
    let leecher_announces: Vec<&RecordedAnnounce> = recorded
        .iter()
        .filter(|a| a.params.get("port") == Some(&leecher_port_s))
        .collect();

    // Seeder started at 100% -> must send started & stopped, NEVER completed.
    assert!(seeder_announces
        .iter()
        .any(|a| a.params.get("event").map(String::as_str) == Some("started")));
    assert!(seeder_announces
        .iter()
        .any(|a| a.params.get("event").map(String::as_str) == Some("stopped")));
    assert!(!seeder_announces
        .iter()
        .any(|a| a.params.get("event").map(String::as_str) == Some("completed")));

    // Leecher must send started -> completed (once!) -> stopped, with identical session key & RFC-3986 peer_id.
    let l_events: Vec<Option<&str>> = leecher_announces
        .iter()
        .map(|a| a.params.get("event").map(String::as_str))
        .collect();
    assert_eq!(
        l_events,
        vec![Some("started"), Some("completed"), Some("stopped")]
    );

    let l_keys: Vec<&str> = leecher_announces
        .iter()
        .map(|a| a.params.get("key").unwrap().as_str())
        .collect();
    assert!(l_keys.windows(2).all(|w| w[0] == w[1]));

    let expected_prefix = monarr_bt::policy::compiled_peer_id_prefix().unwrap();
    for a in &leecher_announces {
        assert!(
            a.raw_query.contains(&format!("peer_id={expected_prefix}")),
            "peer_id must preserve unencoded hyphens per RFC-3986: {}",
            a.raw_query
        );
        assert_eq!(a.params.get("compact").map(String::as_str), Some("1"));
    }
    let stopped = leecher_announces.last().unwrap();
    assert_eq!(stopped.params.get("numwant").map(String::as_str), Some("0"));
    assert_eq!(stopped.params.get("left").map(String::as_str), Some("0"));
    assert!(
        stopped
            .params
            .get("downloaded")
            .unwrap()
            .parse::<u64>()
            .unwrap()
            >= total_size
    );

    // Compact fastresume reload: recreating engine preserves Seeding state, downloaded_bytes,
    // and completed_sent without re-firing completed.
    let reloaded_db = Database::open_in_memory().unwrap();
    let reloaded = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: leecher_dl,
            resume_dir: leecher_resume,
            ssrf_mitigation: false,
            ..Default::default()
        },
        reloaded_db.clone(),
        StorageEngine::new(reloaded_db),
        EventBus::default(),
    )
    .unwrap();
    let rel_info = reloaded.get_transfer(&hash).await.unwrap().unwrap();
    assert_eq!(rel_info.state, TransferState::Seeding);
    assert_eq!(rel_info.downloaded_bytes, total_size);
    reloaded
        .control_transfer(&hash, TransferAction::Pause, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    let no_extra_completed = announces
        .lock()
        .unwrap()
        .iter()
        .filter(|a| {
            a.params.get("port") == Some(&leecher_port_s)
                && a.params.get("event").map(String::as_str) == Some("completed")
        })
        .count();
    assert_eq!(no_extra_completed, 1);
}

#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn leecher_rejects_corrupt_peer_blocks_and_recovers_from_honest_seeder() {
    let file1: Vec<u8> = vec![0x33u8; 20_000];
    let file2: Vec<u8> = vec![0x77u8; 12_768];
    let (tracker_addr, _, swarm_ports) = spawn_gazelle_tracker(60).await;
    let announce_url = format!("http://{tracker_addr}/announce");

    let (raw_torrent, meta) = build_multifile_private_torrent(
        &announce_url,
        "Corrupt.Test.2026",
        ("part1.bin", &file1),
        ("part2.bin", &file2),
        16_384,
    );
    let hash = meta.info_hash_v1_hex.clone();

    // Spawn malicious peer first in tracker's peer list: serves 0xFF garbage on piece 0 and closes.
    let bad_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_port = bad_listener.local_addr().unwrap().port();
    swarm_ports.lock().unwrap().push(bad_port);
    let info_hash = meta.info_hash_v1;
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = bad_listener.accept().await {
            let Ok(hs) = Handshake::read_from(&mut sock).await else {
                // Plaintext-only mock rejects MSE-first attempt so client falls back cleanly.
                continue;
            };
            // Verify BEP-27: private torrent handshake must NOT set BEP-10 bit.
            assert_eq!(hs.reserved[5] & 0x10, 0);
            let mut bad_id = *b"-XX0001-000000000000";
            bad_id[19] = b'9';
            let _ = sock
                .write_all(&Handshake::new_with_caps(info_hash, bad_id, false, true).encode())
                .await;
            let _ = PeerMessage::HaveAll.write_to(&mut sock).await;
            let _ = PeerMessage::Unchoke.write_to(&mut sock).await;
            let mut sent = 0;
            while let Ok(msg) = PeerMessage::read_from(&mut sock).await {
                if let PeerMessage::Request {
                    index,
                    begin,
                    length,
                } = msg
                {
                    let _ = PeerMessage::Piece {
                        index,
                        begin,
                        block: bytes::Bytes::from(vec![0xFFu8; length as usize]),
                    }
                    .write_to(&mut sock)
                    .await;
                    sent += 1;
                    if sent >= 2 {
                        break;
                    }
                }
            }
            break;
        }
    });

    // Spawn honest seeder second in tracker's peer list.
    let dir = tempdir().unwrap();
    let seeder_dl = dir.path().join("seeder_dl");
    let rel_dir = seeder_dl.join("Corrupt.Test.2026");
    std::fs::create_dir_all(rel_dir.join("Extras")).unwrap();
    std::fs::write(rel_dir.join("part1.bin"), &file1).unwrap();
    std::fs::write(rel_dir.join("Extras/part2.bin"), &file2).unwrap();

    let seeder_db = Database::open_in_memory().unwrap();
    let seeder = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: seeder_dl.clone(),
            resume_dir: dir.path().join("seeder_resume"),
            ssrf_mitigation: false,
            ..Default::default()
        },
        seeder_db.clone(),
        StorageEngine::new(seeder_db),
        EventBus::default(),
    )
    .unwrap();
    let seeder_cancel = CancellationToken::new();
    let _ = seeder
        .start_listener(seeder_cancel.child_token())
        .await
        .unwrap();
    seeder
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_torrent.clone()),
            save_path: Some(seeder_dl),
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

    // Start leecher and verify it rejects the corrupt piece and finishes cleanly from the honest seeder.
    let leecher_dl = dir.path().join("leecher_dl");
    let leecher_events = EventBus::default();
    let mut rx = leecher_events.subscribe();
    let leecher_db = Database::open_in_memory().unwrap();
    let leecher = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: leecher_dl.clone(),
            resume_dir: dir.path().join("leecher_resume"),
            ssrf_mitigation: false,
            ..Default::default()
        },
        leecher_db.clone(),
        StorageEngine::new(leecher_db),
        leecher_events,
    )
    .unwrap();
    let leecher_cancel = CancellationToken::new();
    let _ = leecher
        .start_listener(leecher_cancel.child_token())
        .await
        .unwrap();
    leecher
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_torrent),
            save_path: Some(leecher_dl.clone()),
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

    let done = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(MonarrEvent::TransferCompleted { info_hash: h, .. }) = rx.recv().await {
                if h == hash {
                    return;
                }
            }
        }
    })
    .await;
    assert!(done.is_ok(), "leecher failed to recover from corrupt peer");
    assert_eq!(
        std::fs::read(leecher_dl.join("Corrupt.Test.2026/part1.bin")).unwrap(),
        file1
    );
    assert_eq!(
        std::fs::read(leecher_dl.join("Corrupt.Test.2026/Extras/part2.bin")).unwrap(),
        file2
    );

    // Corrupt piece must never inflate verified download accounting or break compliance audit.
    let l_telem = leecher.telemetry_snapshot().await;
    assert!(
        l_telem.compliance_audit.overall_compliant,
        "expected compliant telemetry after corrupt piece recovery, violations={:?}",
        l_telem.compliance_audit.violations
    );
    assert!(l_telem.compliance_audit.downloaded_matches_verified_only);
    assert!(l_telem.counters.total_corrupt_pieces >= 1);
    assert_eq!(l_telem.torrents.len(), 1);
    assert_eq!(
        l_telem.torrents[0].downloaded_bytes,
        l_telem.torrents[0].verified_bytes
    );
    assert_eq!(
        l_telem.torrents[0].session_downloaded,
        l_telem.torrents[0].verified_bytes
    );

    // Explicit ban_peers API test
    leecher
        .ban_peers(&["198.51.100.42:51413".into()])
        .await
        .unwrap();

    leecher.flush_stopped_announces().await;
    seeder.flush_stopped_announces().await;
    leecher_cancel.cancel();
    seeder_cancel.cancel();
}

#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn strict_whitelist_duplicate_redaction_and_resume_permissions() {
    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    let resume_dir = dir.path().join("resume");
    std::fs::create_dir_all(&dl_dir).unwrap();

    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir: resume_dir.clone(),
            ssrf_mitigation: false,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();

    // 1. Strict-whitelist interlock blocks landof.tv and passthepopcorn.me by default.
    for url in [
        "https://landof.tv/passkey999/announce",
        "https://please.passthepopcorn.me/passkey999/announce",
    ] {
        let (raw, _) = build_multifile_private_torrent(
            url,
            "Blocked.Release",
            ("a.bin", b"aaaa"),
            ("b.bin", b"bbbb"),
            16_384,
        );
        let err = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw),
                save_path: Some(dl_dir.clone()),
                category: None,
                tags: vec![],
                paused: true,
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
            .unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "expected MonarrError::Policy for {url}, got {err:?}"
        );
    }

    // 2. Normal private torrent succeeds, rejects duplicate infohash, redacts tracker passkey, and uses 0600 perms.
    let secret_passkey = "supersecretpasskey0123456789abcd";
    let (raw_ok, meta_ok) = build_multifile_private_torrent(
        &format!("https://tracker.example.org/{secret_passkey}/announce?passkey={secret_passkey}"),
        "Allowed.Private.Release",
        ("main.mkv", b"hello world"),
        ("sub.srt", b"subtitles"),
        16_384,
    );
    let added = engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_ok.clone()),
            save_path: Some(dl_dir.clone()),
            category: None,
            tags: vec![],
            paused: true,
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

    let dup_err = engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_ok),
            save_path: Some(dl_dir.clone()),
            category: None,
            tags: vec![],
            paused: true,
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
        .unwrap_err();
    assert!(
        matches!(dup_err, MonarrError::Policy(_)),
        "expected duplicate info_hash to return Policy error, got {dup_err:?}"
    );

    let detail = engine
        .inspect_transfer(&meta_ok.info_hash_v1_hex)
        .await
        .unwrap();
    assert!(!detail.trackers.is_empty());
    for tr in &detail.trackers {
        assert!(
            !tr.url.contains(secret_passkey),
            "tracker URL leaked secret passkey: {}",
            tr.url
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let state_file = resume_dir
            .join("state")
            .join(format!("{}.json", added.info_hash));
        let torrent_file = resume_dir
            .join("torrents")
            .join(format!("{}.torrent", added.info_hash));
        assert_eq!(
            std::fs::metadata(&state_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&torrent_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(resume_dir.join("state"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    let snap = engine.telemetry_snapshot().await;
    assert_eq!(snap.counters.strict_whitelist_blocks, 2);
    assert_eq!(snap.counters.infohash_collision_blocks, 1);
    assert!(snap.compliance_audit.overall_compliant);
    assert!(snap.compliance_audit.file_permissions_0600);
}

#[tokio::test]
async fn tracker_session_http_503_does_not_mutate_before_ack_and_retries_cleanly() {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    let app = Router::new().route(
        "/announce",
        get(move || {
            let hits = Arc::clone(&hits_c);
            async move {
                let n = hits.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    (StatusCode::SERVICE_UNAVAILABLE, "temporary outage").into_response()
                } else {
                    let mut resp = BTreeMap::new();
                    resp.insert(b"interval".to_vec(), BencodeValue::Int(1800));
                    resp.insert(b"min interval".to_vec(), BencodeValue::Int(60));
                    resp.insert(b"complete".to_vec(), BencodeValue::Int(2));
                    resp.insert(b"incomplete".to_vec(), BencodeValue::Int(1));
                    resp.insert(b"peers".to_vec(), BencodeValue::Bytes(Vec::new()));
                    BencodeValue::Dict(resp).encode().into_response()
                }
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let announce_url = format!("http://{addr}/announce");
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut session = TrackerSession::new(false);
    let initial_key = session.session_key.clone();

    let now = std::time::Instant::now();
    let planned = session
        .plan_announce(AnnounceEvent::Started, 4096, false, now, false)
        .expect("started announce should be planned");
    let first = monarr_bt::tracker::announce_with_guard(
        &http,
        &AnnounceParams {
            announce_url: announce_url.clone(),
            info_hash: [0x22; 20],
            peer_id: *b"-MN0100-abcdefghijkl",
            port: 16881,
            uploaded: planned.uploaded,
            downloaded: planned.downloaded,
            left: planned.left,
            event: planned.event,
            numwant: planned.numwant,
            key: Some(planned.key.clone()),
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
        None,
        None,
        "Monarr/0.1.0",
    )
    .await;
    assert!(first.is_err(), "first announce should fail with HTTP 503");

    session.commit_announce_failure(&announce_url, &planned, "http 503", 2, now);
    assert!(
        !session.session_started,
        "HTTP 503 must NOT mark session_started = true before tracker ack"
    );
    assert!(session.pending_started);
    assert_eq!(session.consecutive_failures, 1);
    assert_eq!(session.session_key, initial_key);

    // Before backoff expires (now + 5s < now + 30s), next_due_event is None; after 31s it returns Started.
    assert_eq!(session.next_due_event(now + Duration::from_secs(5)), None);
    let retry_now = now + Duration::from_secs(31);
    let retry_event = session
        .next_due_event(retry_now)
        .expect("expected Started retry after backoff");
    assert_eq!(retry_event, AnnounceEvent::Started);
    let planned2 = session
        .plan_announce(retry_event, 4096, false, retry_now, false)
        .expect("retry started announce should be planned");
    let second = monarr_bt::tracker::announce_with_guard(
        &http,
        &AnnounceParams {
            announce_url: announce_url.clone(),
            info_hash: [0x22; 20],
            peer_id: *b"-MN0100-abcdefghijkl",
            port: 16881,
            uploaded: planned2.uploaded,
            downloaded: planned2.downloaded,
            left: planned2.left,
            event: planned2.event,
            numwant: planned2.numwant,
            key: Some(planned2.key.clone()),
            ..Default::default()
        },
        Duration::from_secs(5),
        false,
        None,
        None,
        "Monarr/0.1.0",
    )
    .await
    .expect("retry announce should succeed");

    session.commit_announce_success(&announce_url, &planned2, &second, 5, retry_now);
    assert!(session.session_started);
    assert!(!session.pending_started);
    assert_eq!(session.consecutive_failures, 0);
    assert_eq!(session.session_key, initial_key);
}

#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn slow_tracker_does_not_block_add_transfer_and_completes_started_in_background() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_c = Arc::clone(&seen);
    let app = Router::new().route(
        "/announce",
        get(move |RawQuery(raw_q): RawQuery| {
            let seen = Arc::clone(&seen_c);
            async move {
                tokio::time::sleep(Duration::from_millis(1200)).await;
                let params = parse_raw_query(&raw_q.unwrap_or_default());
                if let Some(ev) = params.get("event") {
                    seen.lock().unwrap().push(ev.clone());
                }
                let mut resp = BTreeMap::new();
                resp.insert(b"interval".to_vec(), BencodeValue::Int(1800));
                resp.insert(b"min interval".to_vec(), BencodeValue::Int(60));
                resp.insert(b"complete".to_vec(), BencodeValue::Int(1));
                resp.insert(b"incomplete".to_vec(), BencodeValue::Int(0));
                resp.insert(b"peers".to_vec(), BencodeValue::Bytes(Vec::new()));
                BencodeValue::Dict(resp).encode()
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    let resume_dir = dir.path().join("resume");
    std::fs::create_dir_all(&dl_dir).unwrap();

    let (raw, meta) = build_multifile_private_torrent(
        &format!("http://{addr}/announce"),
        "Slow.Tracker.Test",
        ("file1.bin", b"12345678"),
        ("file2.bin", b"87654321"),
        16_384,
    );

    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir: resume_dir.clone(),
            announce_timeout_secs: 5,
            ssrf_mitigation: false,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();

    let t0 = std::time::Instant::now();
    let added = engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw),
            save_path: Some(dl_dir),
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
    assert!(
        t0.elapsed() < Duration::from_millis(1000),
        "add_transfer blocked for {:?} on slow tracker",
        t0.elapsed()
    );
    assert_eq!(added.info_hash, meta.info_hash_v1_hex);
    assert!(
        resume_dir
            .join("state")
            .join(format!("{}.json", added.info_hash))
            .exists(),
        "compact state must be persisted immediately even while tracker is slow"
    );

    // Wait for background task to finish the 1200ms Started announce cleanly.
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let snap = engine.telemetry_snapshot().await;
            if snap.counters.announces_ok >= 1
                && snap.torrents.first().is_some_and(|t| t.session_started)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("background swarm task did not complete slow Started announce");

    assert!(seen.lock().unwrap().contains(&"started".to_string()));
    engine.flush_stopped_announces().await;
}

#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn trickled_piece_frame_across_pump_tick_does_not_corrupt_framing() {
    let file1 = vec![0x33u8; 16_384];
    let file2 = vec![0x77u8; 16_384];
    let (raw_torrent, meta) = build_multifile_private_torrent(
        "http://127.0.0.1:1/announce",
        "Trickle.Frame.2026",
        ("a.bin", &file1),
        ("b.bin", &file2),
        16_384,
    );
    let hash = meta.info_hash_v1;
    let hash_hex = meta.info_hash_v1_hex.clone();

    let peer_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = peer_listener.local_addr().unwrap();
    let f1_clone = file1.clone();
    let f2_clone = file2.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = peer_listener.accept().await {
            if Handshake::read_from(&mut sock).await.is_err() {
                // Plaintext-only mock rejects MSE-first attempt so client falls back cleanly.
                continue;
            }
            let reply_hs = Handshake::new(hash, *b"-UT3550-tricklepeer1", false).encode();
            let _ = sock.write_all(&reply_hs).await;
            let _ = PeerMessage::Bitfield(vec![0xC0]).write_to(&mut sock).await;
            let _ = PeerMessage::Unchoke.write_to(&mut sock).await;

            for _ in 0..8 {
                match PeerMessage::read_from(&mut sock).await {
                    Ok(PeerMessage::Request {
                        index,
                        begin,
                        length,
                    }) => {
                        let block = if index == 0 {
                            &f1_clone[begin as usize..(begin + length) as usize]
                        } else {
                            &f2_clone[begin as usize..(begin + length) as usize]
                        };
                        let mut frame = Vec::with_capacity(13 + block.len());
                        frame.extend_from_slice(&((9 + block.len()) as u32).to_be_bytes());
                        frame.push(7);
                        frame.extend_from_slice(&index.to_be_bytes());
                        frame.extend_from_slice(&begin.to_be_bytes());
                        frame.extend_from_slice(block);

                        // Send first half, sleep 1250ms (crossing swarm's 1s pump_tick), then send remainder!
                        let split = frame.len() / 2;
                        let _ = sock.write_all(&frame[..split]).await;
                        let _ = sock.flush().await;
                        tokio::time::sleep(Duration::from_millis(1250)).await;
                        let _ = sock.write_all(&frame[split..]).await;
                        let _ = sock.flush().await;
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            break;
        }
    });

    let tracker_app = Router::new().route(
        "/announce",
        get(move || async move {
            let mut resp = BTreeMap::new();
            resp.insert(b"interval".to_vec(), BencodeValue::Int(1800));
            resp.insert(b"min interval".to_vec(), BencodeValue::Int(60));
            resp.insert(b"complete".to_vec(), BencodeValue::Int(1));
            resp.insert(b"incomplete".to_vec(), BencodeValue::Int(0));
            resp.insert(
                b"peers".to_vec(),
                BencodeValue::Bytes(encode_compact_peers(&[peer_addr.port()])),
            );
            BencodeValue::Dict(resp).encode()
        }),
    );
    let t_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tracker_addr = t_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(t_listener, tracker_app).await;
    });
    let mut torrent_val = monarr_bt::bencode::decode(&raw_torrent).unwrap();
    if let BencodeValue::Dict(ref mut map) = torrent_val {
        map.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(format!("http://{tracker_addr}/announce").into_bytes()),
        );
    }
    let patched_raw = torrent_val.encode();

    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    let resume_dir = dir.path().join("resume");
    std::fs::create_dir_all(&dl_dir).unwrap();

    let events = EventBus::default();
    let mut rx = events.subscribe();
    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir,
            ssrf_mitigation: false,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        events,
    )
    .unwrap();

    engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(patched_raw),
            save_path: Some(dl_dir.clone()),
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

    let done = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(MonarrEvent::TransferCompleted { info_hash: h, .. }) = rx.recv().await {
                if h == hash_hex {
                    return;
                }
            }
        }
    })
    .await;
    assert!(done.is_ok(), "trickled peer transfer failed to complete");
    let snap = engine.telemetry_snapshot().await;
    assert_eq!(snap.counters.protocol_errors, 0);
    assert_eq!(
        std::fs::read(dl_dir.join("Trickle.Frame.2026/a.bin")).unwrap(),
        file1
    );
    engine.flush_stopped_announces().await;
}

#[test]
fn merge_peer_candidates_evicts_rotated_port_on_same_ip() {
    use monarr_bt::policy::SwarmPolicy;
    use monarr_bt::storage_io::Bitfield;
    use monarr_bt::swarm::TorrentRuntimeEntry;
    use std::net::SocketAddr;

    let (_, meta) = build_multifile_private_torrent(
        "https://tracker.example/announce",
        "Rotate.Port.Test",
        ("a.bin", b"1234"),
        ("b.bin", b"5678"),
        16_384,
    );
    let policy = SwarmPolicy::derive(&meta, &BtNativeConfig::default());
    let entry = TorrentRuntimeEntry::new(
        meta,
        policy,
        std::path::PathBuf::from("/tmp"),
        None,
        vec![],
        TransferState::Downloading,
        Bitfield::new(1),
        0,
        0,
        0,
        None,
        chrono::Utc::now(),
        None,
        0,
        0,
        false,
    );

    let old_addr: SocketAddr = "185.125.190.59:6915".parse().unwrap();
    let new_addr: SocketAddr = "185.125.190.59:6897".parse().unwrap();
    entry.merge_peer_candidates(&[old_addr], 16881);
    // Healthy/untried port on same IP stays intact (shared seedboxes / loopback).
    entry.merge_peer_candidates(&[new_addr], 16881);
    assert!(entry.known_peers.lock().unwrap().contains_key(&old_addr));
    assert!(entry.known_peers.lock().unwrap().contains_key(&new_addr));

    // Once old_addr records a dial failure, a fresh announce for new_addr evicts old_addr.
    if let Some(slot) = entry.known_peers.lock().unwrap().get_mut(&old_addr) {
        slot.1 = 1;
    }
    entry.merge_peer_candidates(&[new_addr], 16881);
    let known = entry.known_peers.lock().unwrap();
    assert!(
        !known.contains_key(&old_addr),
        "stale failing port should be evicted"
    );
    assert!(
        known.contains_key(&new_addr),
        "new rotated port must be retained"
    );
    let q = entry.peer_candidates.lock().unwrap();
    assert!(!q.contains(&old_addr));
    assert!(q.contains(&new_addr));
}

fn build_singlefile_torrent(
    announce_url: &str,
    name: &str,
    payload: &[u8],
    piece_len: usize,
    is_private: bool,
) -> (Vec<u8>, TorrentMetainfo) {
    let mut pieces = Vec::new();
    for chunk in payload.chunks(piece_len) {
        pieces.extend_from_slice(&Sha1::digest(chunk));
    }
    singlefile_from_hashes(
        announce_url,
        name,
        payload.len(),
        piece_len,
        pieces,
        is_private,
    )
}

fn singlefile_from_hashes(
    announce_url: &str,
    name: &str,
    length: usize,
    piece_len: usize,
    pieces: Vec<u8>,
    is_private: bool,
) -> (Vec<u8>, TorrentMetainfo) {
    let mut info = BTreeMap::new();
    info.insert(
        b"name".to_vec(),
        BencodeValue::Bytes(name.as_bytes().to_vec()),
    );
    info.insert(b"length".to_vec(), BencodeValue::Int(length as i64));
    info.insert(
        b"piece length".to_vec(),
        BencodeValue::Int(piece_len as i64),
    );
    info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
    if is_private {
        info.insert(b"private".to_vec(), BencodeValue::Int(1));
    }
    let mut root = BTreeMap::new();
    root.insert(
        b"announce".to_vec(),
        BencodeValue::Bytes(announce_url.as_bytes().to_vec()),
    );
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));
    let raw = BencodeValue::Dict(root).encode();
    let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
    (raw, meta)
}

#[cfg(feature = "bt-public-discovery")]
#[tokio::test]
async fn btn_kill_switch_drops_dht_socket_and_bep10_immediately() {
    use monarr_bt::config::PrivateTrackerMode;
    use monarr_core::Module;

    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let db = Database::open_in_memory().unwrap();
    let storage = StorageEngine::new(db.clone());
    let cfg = BtNativeConfig {
        listen_addr: "127.0.0.1:0".into(),
        download_dir: dl_dir.clone(),
        resume_dir: dir.path().join("resume"),
        enable_dht_public: true,
        enable_pex_public: true,
        private_tracker_mode: PrivateTrackerMode::Auto,
        ..Default::default()
    };
    let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();
    let cancel = CancellationToken::new();
    let eng_run = engine.clone();
    let run_tok = cancel.clone();
    tokio::spawn(async move {
        let _ = eng_run.run(run_tok).await;
    });

    tokio::time::sleep(Duration::from_millis(120)).await;
    let t0 = engine.telemetry_snapshot().await;
    assert!(t0.public_discovery_compiled);
    assert!(
        t0.dht_socket_running,
        "DHT should start in Auto public mode"
    );
    assert!(!t0.strict_private_mode_active);
    assert!(t0.compliance_audit.overall_compliant);

    // Flip live kill-switch and verify UDP socket drops immediately.
    let t1 = engine.set_strict_private_mode(true).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(t1.strict_private_mode_active);
    assert!(!t1.dht_socket_running);
    assert!(t1.compliance_audit.dht_socket_closed_when_strict);
    assert!(t1.compliance_audit.overall_compliant);

    // Re-enable public discovery, then verify a private=1 torrent is hard-blocked by quarantine.
    let t2 = engine.set_strict_private_mode(false).await;
    assert!(!t2.strict_private_mode_active);
    assert!(t2.dht_socket_running);

    let payload = vec![0x5Au8; 16_384];
    std::fs::write(dl_dir.join("Private.Kill.mkv"), &payload).unwrap();
    let (raw_priv, _) = build_singlefile_torrent(
        "http://127.0.0.1:0/announce",
        "Private.Kill.mkv",
        &payload,
        16_384,
        true,
    );
    let err = engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_priv),
            save_path: Some(dl_dir),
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
        .unwrap_err();
    assert!(matches!(err, monarr_core::MonarrError::Policy(_)));
    cancel.cancel();
}

#[cfg(feature = "bt-public-discovery")]
#[tokio::test]
async fn public_ut_pex_discovers_second_seeder_and_completes() {
    use monarr_bt::config::PrivateTrackerMode;
    use monarr_bt::pex::{encode_ext_handshake, encode_ut_pex};

    let payload = vec![0x3Cu8; 65_536];
    let (raw_torrent, meta) = build_singlefile_torrent(
        "http://127.0.0.1:0/announce",
        "Pex.Discovery.bin",
        &payload,
        32_768,
        false,
    );
    let info_hash = meta.info_hash_v1;
    let hash_hex = meta.info_hash_v1_hex.clone();

    // Seeder #2 holds the actual bytes, NOT listed in initial tracker response.
    let s2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s2_addr = s2_listener.local_addr().unwrap();
    let s2_payload = payload.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = s2_listener.accept().await {
            let Ok(hs) = Handshake::read_from(&mut sock).await else {
                continue;
            };
            assert_eq!(hs.info_hash, info_hash);
            let sid = monarr_bt::policy::generate_honest_peer_id("-MN0100-").unwrap();
            let _ = sock
                .write_all(&Handshake::new_with_caps(info_hash, sid, true, true).encode())
                .await;
            let _ = PeerMessage::HaveAll.write_to(&mut sock).await;
            let _ = PeerMessage::Unchoke.write_to(&mut sock).await;
            while let Ok(msg) = PeerMessage::read_from(&mut sock).await {
                if let PeerMessage::Request {
                    index,
                    begin,
                    length,
                } = msg
                {
                    let off = (index as usize) * 32_768 + (begin as usize);
                    let end = (off + length as usize).min(s2_payload.len());
                    let _ = PeerMessage::Piece {
                        index,
                        begin,
                        block: bytes::Bytes::copy_from_slice(&s2_payload[off..end]),
                    }
                    .write_to(&mut sock)
                    .await;
                }
            }
            break;
        }
    });

    // Peer #1 has NO pieces, advertises BEP-10 and sends ut_pex pointing to s2_addr.
    let p1_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p1_addr = p1_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = p1_listener.accept().await {
            let Ok(hs) = Handshake::read_from(&mut sock).await else {
                continue;
            };
            assert!(
                hs.supports_extensions(),
                "public swarm must advertise BEP-10"
            );
            let pid = monarr_bt::policy::generate_honest_peer_id("-MN0100-").unwrap();
            let _ = sock
                .write_all(&Handshake::new_with_caps(info_hash, pid, true, true).encode())
                .await;
            let _ = PeerMessage::Extended {
                ext_id: 0,
                payload: encode_ext_handshake(true, 100),
            }
            .write_to(&mut sock)
            .await;
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = PeerMessage::Extended {
                ext_id: 1,
                payload: encode_ut_pex(&[s2_addr]),
            }
            .write_to(&mut sock)
            .await;
            while PeerMessage::read_from(&mut sock).await.is_ok() {}
            break;
        }
    });

    let p1_compact = match p1_addr {
        SocketAddr::V4(v4) => {
            let mut b = v4.ip().octets().to_vec();
            b.extend_from_slice(&v4.port().to_be_bytes());
            b
        }
        SocketAddr::V6(_) => unreachable!(),
    };
    let trk_app = Router::new().route(
        "/announce",
        get(move || {
            let peers = p1_compact.clone();
            async move {
                let mut d = BTreeMap::new();
                d.insert(b"interval".to_vec(), BencodeValue::Int(120));
                d.insert(b"min interval".to_vec(), BencodeValue::Int(60));
                d.insert(b"peers".to_vec(), BencodeValue::Bytes(peers));
                BencodeValue::Dict(d).encode()
            }
        }),
    );
    let trk = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trk_addr = trk.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(trk, trk_app).await;
    });

    // Rebuild torrent pointing to live tracker returning only p1_addr.
    let _ = raw_torrent;
    let (live_torrent, _) = build_singlefile_torrent(
        &format!("http://{trk_addr}/announce"),
        "Pex.Discovery.bin",
        &payload,
        32_768,
        false,
    );

    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let db = Database::open_in_memory().unwrap();
    let storage = StorageEngine::new(db.clone());
    let events = EventBus::default();
    let mut rx = events.subscribe();
    let cfg = BtNativeConfig {
        listen_addr: "127.0.0.1:0".into(),
        download_dir: dl_dir.clone(),
        resume_dir: dir.path().join("resume"),
        enable_dht_public: false,
        enable_pex_public: true,
        private_tracker_mode: PrivateTrackerMode::PublicAllowed,
        ssrf_mitigation: false,
        ..Default::default()
    };
    let engine = NativeBtEngine::new(cfg, db, storage, events).unwrap();
    engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(live_torrent),
            save_path: Some(dl_dir.clone()),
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

    let done = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(MonarrEvent::TransferCompleted { info_hash: h, .. }) = rx.recv().await {
                if h == hash_hex {
                    return;
                }
            }
        }
    })
    .await;
    assert!(
        done.is_ok(),
        "PEX-discovered seeder download should complete"
    );
    let snap = engine.telemetry_snapshot().await;
    assert!(snap.counters.pex_messages_rx >= 1);
    assert!(snap.counters.pex_peers_discovered >= 1);
    assert!(snap.compliance_audit.overall_compliant);
    assert_eq!(
        std::fs::read(dl_dir.join("Pex.Discovery.bin")).unwrap(),
        payload
    );
    engine.flush_stopped_announces().await;
}

#[tokio::test]
async fn high_latency_loopback_bdp_completes_cleanly() {
    use monarr_bt::config::PrivateTrackerMode;

    // 32 pieces * 32 KiB = 1 MiB across an 80 ms RTT simulated link.
    let payload: Vec<u8> = (0..(32 * 32_768)).map(|i| (i % 251) as u8).collect();
    let trk_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trk_addr = trk_listener.local_addr().unwrap();

    let seeder = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seed_addr = seeder.local_addr().unwrap();

    let (raw_torrent, meta) = build_singlefile_torrent(
        &format!("http://{trk_addr}/announce"),
        "High.Rtt.bin",
        &payload,
        32_768,
        false,
    );
    let info_hash = meta.info_hash_v1;
    let hash_hex = meta.info_hash_v1_hex.clone();

    let seed_compact = match seed_addr {
        SocketAddr::V4(v4) => {
            let mut b = v4.ip().octets().to_vec();
            b.extend_from_slice(&v4.port().to_be_bytes());
            b
        }
        SocketAddr::V6(_) => unreachable!(),
    };
    let trk_app = Router::new().route(
        "/announce",
        get(move || {
            let peers = seed_compact.clone();
            async move {
                let mut d = BTreeMap::new();
                d.insert(b"interval".to_vec(), BencodeValue::Int(120));
                d.insert(b"min interval".to_vec(), BencodeValue::Int(60));
                d.insert(b"peers".to_vec(), BencodeValue::Bytes(peers));
                BencodeValue::Dict(d).encode()
            }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(trk_listener, trk_app).await;
    });

    let s_payload = payload.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = seeder.accept().await {
            if Handshake::read_from(&mut sock).await.is_err() {
                continue;
            }
            let sid = monarr_bt::policy::generate_honest_peer_id("-MN0100-").unwrap();
            let _ = sock
                .write_all(&Handshake::new_with_caps(info_hash, sid, true, true).encode())
                .await;
            let _ = PeerMessage::HaveAll.write_to(&mut sock).await;
            let _ = PeerMessage::Unchoke.write_to(&mut sock).await;
            let mut first = true;
            while let Ok(msg) = PeerMessage::read_from(&mut sock).await {
                if let PeerMessage::Request {
                    index,
                    begin,
                    length,
                } = msg
                {
                    if first {
                        // One RTT latency penalty per burst instead of serial blocking.
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        first = false;
                    }
                    let off = (index as usize) * 32_768 + (begin as usize);
                    let end = (off + length as usize).min(s_payload.len());
                    let _ = PeerMessage::Piece {
                        index,
                        begin,
                        block: bytes::Bytes::copy_from_slice(&s_payload[off..end]),
                    }
                    .write_to(&mut sock)
                    .await;
                }
            }
            break;
        }
    });

    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let db = Database::open_in_memory().unwrap();
    let storage = StorageEngine::new(db.clone());
    let events = EventBus::default();
    let mut rx = events.subscribe();
    let cfg = BtNativeConfig {
        listen_addr: "127.0.0.1:0".into(),
        download_dir: dl_dir.clone(),
        resume_dir: dir.path().join("resume"),
        enable_dht_public: false,
        enable_pex_public: true,
        private_tracker_mode: PrivateTrackerMode::PublicAllowed,
        ssrf_mitigation: false,
        ..Default::default()
    };
    let engine = NativeBtEngine::new(cfg, db, storage, events).unwrap();
    engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_torrent),
            save_path: Some(dl_dir.clone()),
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

    let done = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(MonarrEvent::TransferCompleted { info_hash: h, .. }) = rx.recv().await {
                if h == hash_hex {
                    return;
                }
            }
        }
    })
    .await;
    assert!(done.is_ok(), "high-RTT pipelined transfer timed out");
    let snap = engine.telemetry_snapshot().await;
    assert_eq!(snap.counters.protocol_errors, 0);
    assert_eq!(snap.counters.total_corrupt_pieces, 0);
    assert_eq!(snap.counters.write_queue_pending_bytes, 0);
    assert!(snap.compliance_audit.overall_compliant);
    assert_eq!(std::fs::read(dl_dir.join("High.Rtt.bin")).unwrap(), payload);
    engine.flush_stopped_announces().await;
}

#[tokio::test]
async fn ssrf_defaults_redirect_block_and_free_space_guard() {
    assert!(BtNativeConfig::default().ssrf_mitigation);

    // HTTP redirect targeting loopback 127.0.0.1 must be blocked when ssrf_mitigation=true.
    let target_app = axum::Router::new().route(
        "/secret",
        axum::routing::get(|| async { "should-never-reach-loopback" }),
    );
    let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(target_listener, target_app).await;
    });

    let cfg_default = BtNativeConfig::default();
    let http = monarr_bt::net_guard::build_tracker_http_client(&cfg_default).unwrap();
    let redirect_app = axum::Router::new().route(
        "/announce",
        axum::routing::get(move || async move {
            axum::response::Redirect::temporary(&format!("http://{target_addr}/secret"))
        }),
    );
    let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redir_addr = redir_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(redir_listener, redirect_app).await;
    });
    assert!(http
        .get(format!("http://{redir_addr}/announce"))
        .send()
        .await
        .is_err());

    // Free-space pre-flight guard rejects transfer if min_free_disk_gib exceeds available space.
    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let db = Database::open_in_memory().unwrap();
    let cfg = BtNativeConfig {
        listen_addr: "127.0.0.1:0".into(),
        download_dir: dl_dir.clone(),
        resume_dir: dir.path().join("resume"),
        min_free_disk_gib: 1_000_000_000.0,
        ssrf_mitigation: false,
        ..Default::default()
    };
    let engine =
        NativeBtEngine::new(cfg, db.clone(), StorageEngine::new(db), EventBus::default()).unwrap();
    let (raw, _) = build_singlefile_torrent(
        "http://tracker.invalid/announce",
        "SpaceTest.bin",
        b"0123456789abcdef",
        16_384,
        false,
    );
    let err = engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw),
            save_path: Some(dl_dir),
            category: None,
            tags: vec![],
            paused: true,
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
        .unwrap_err();
    assert!(
        err.to_string().contains("insufficient free disk space"),
        "expected free-space error, got: {err}"
    );
}

#[tokio::test]
async fn bep19_webseed_completes_public_torrent_and_refuses_private_torrent() {
    use monarr_bt::bencode::BencodeValue;
    use sha1::{Digest, Sha1};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let payload: Vec<u8> = (0..48 * 1024usize).map(|i| (i % 199) as u8).collect();
    let payload_srv = payload.clone();
    let webseed_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&webseed_hits);

    let app = axum::Router::new().route(
        "/pub.bin",
        axum::routing::get(move |headers: axum::http::HeaderMap| {
            let data = payload_srv.clone();
            let hits = Arc::clone(&hits_srv);
            async move {
                hits.fetch_add(1, Ordering::Relaxed);
                if let Some(range_val) = headers.get(axum::http::header::RANGE) {
                    let s = range_val.to_str().unwrap_or("");
                    if let Some(spec) = s.strip_prefix("bytes=") {
                        let parts: Vec<&str> = spec.split('-').collect();
                        if parts.len() == 2 {
                            let start: usize = parts[0].parse().unwrap_or(0);
                            let end: usize = parts[1]
                                .parse()
                                .unwrap_or(data.len() - 1)
                                .min(data.len() - 1);
                            let body = data[start..=end].to_vec();
                            let cr = format!("bytes {start}-{end}/{}", data.len());
                            return (
                                axum::http::StatusCode::PARTIAL_CONTENT,
                                [(axum::http::header::CONTENT_RANGE, cr)],
                                body,
                            );
                        }
                    }
                }
                (
                    axum::http::StatusCode::OK,
                    [(
                        axum::http::header::CONTENT_RANGE,
                        format!("bytes 0-{}/{}", data.len() - 1, data.len()),
                    )],
                    data,
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let piece_len = 16_384i64;
    let mut pieces = Vec::new();
    for chunk in payload.chunks(piece_len as usize) {
        pieces.extend_from_slice(&Sha1::digest(chunk));
    }
    let build_with_url_list = |private_flag: i64, name: &str| {
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(piece_len));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces.clone()));
        info.insert(b"private".to_vec(), BencodeValue::Int(private_flag));
        let mut root = BTreeMap::new();
        root.insert(
            b"url-list".to_vec(),
            BencodeValue::Bytes(format!("http://{addr}/pub.bin").into_bytes()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        BencodeValue::Dict(root).encode()
    };

    // 1. Private torrent with url-list must NEVER enable or hit WebSeed (and is hard-blocked in benchmark builds).
    let dir_priv = tempdir().unwrap();
    let db_priv = Database::open_in_memory().unwrap();
    let eng_priv = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dir_priv.path().join("dl"),
            resume_dir: dir_priv.path().join("resume"),
            enable_webseeds_public: true,
            ssrf_mitigation: false,
            ..Default::default()
        },
        db_priv.clone(),
        StorageEngine::new(db_priv),
        EventBus::default(),
    )
    .unwrap();
    let priv_res = eng_priv
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(build_with_url_list(1, "priv.bin")),
            save_path: None,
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
        .await;
    if monarr_bt::PUBLIC_DISCOVERY_COMPILED {
        assert!(matches!(priv_res, Err(monarr_core::MonarrError::Policy(_))));
    } else {
        let priv_info = priv_res.unwrap();
        let priv_policy = eng_priv.swarm_policy(&priv_info.info_hash).await.unwrap();
        assert!(!priv_policy.webseed_enabled);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(webseed_hits.load(Ordering::Relaxed), 0);

    #[cfg(feature = "bt-public-discovery")]
    {
        // 2. Public torrent with enable_webseeds_public=true completes via BEP-19 WebSeed.
        let dir_pub = tempdir().unwrap();
        let db_pub = Database::open_in_memory().unwrap();
        let events_pub = EventBus::default();
        let mut rx_pub = events_pub.subscribe();
        let eng_pub = NativeBtEngine::new(
            BtNativeConfig {
                listen_addr: "127.0.0.1:0".into(),
                download_dir: dir_pub.path().join("dl"),
                resume_dir: dir_pub.path().join("resume"),
                enable_dht_public: false,
                enable_webseeds_public: true,
                private_tracker_mode: monarr_bt::config::PrivateTrackerMode::PublicAllowed,
                ssrf_mitigation: false,
                ..Default::default()
            },
            db_pub.clone(),
            StorageEngine::new(db_pub),
            events_pub,
        )
        .unwrap();
        let pub_info = eng_pub
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(build_with_url_list(0, "pub.bin")),
                save_path: None,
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
        let completed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(MonarrEvent::TransferCompleted { info_hash, .. }) = rx_pub.recv().await {
                    if info_hash == pub_info.info_hash {
                        return;
                    }
                }
            }
        })
        .await;
        assert!(
            completed.is_ok(),
            "public torrent should complete via WebSeed"
        );
        assert_eq!(
            std::fs::read(dir_pub.path().join("dl/pub.bin")).unwrap(),
            payload
        );
        let snap = eng_pub.telemetry_snapshot().await;
        assert_eq!(snap.counters.webseed_bytes_downloaded, payload.len() as u64);
    }
}

#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn default_build_locks_public_discovery_non_configurable_and_refuses_magnets() {
    use monarr_bt::config::PrivateTrackerMode;
    use monarr_core::Module;

    assert!(!std::hint::black_box(monarr_bt::PUBLIC_DISCOVERY_COMPILED));
    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            enable_dht_public: true,
            enable_pex_public: true,
            enable_lsd_public: true,
            enable_webseeds_public: true,
            private_tracker_mode: PrivateTrackerMode::PublicAllowed,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();

    let cancel = CancellationToken::new();
    let eng_run = engine.clone();
    let tok = cancel.clone();
    tokio::spawn(async move {
        let _ = eng_run.run(tok).await;
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let snap0 = engine.telemetry_snapshot().await;
    assert!(!snap0.public_discovery_compiled);
    assert!(snap0.strict_private_mode_active);
    assert!(!snap0.dht_socket_running);

    // Attempting to turn off strict private mode at runtime must remain locked true.
    let snap1 = engine.set_strict_private_mode(false).await;
    assert!(snap1.strict_private_mode_active);
    assert!(!snap1.dht_socket_running);

    let magnet_err = engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::Magnet(
                "magnet:?xt=urn:btih:0101010101010101010101010101010101010101&dn=Test".into(),
            ),
            save_path: Some(dl_dir),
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
        .unwrap_err();
    assert!(matches!(magnet_err, monarr_core::MonarrError::Policy(_)));
    cancel.cancel();
}

#[cfg(feature = "bt-public-discovery")]
#[tokio::test]
async fn benchmark_build_hard_blocks_private_torrents_and_passkeys_with_zero_packets() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    let app = Router::new().route(
        "/announce",
        get(move || {
            let h = Arc::clone(&hits_c);
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                b"d8:intervali120e5:peers0:e".to_vec()
            }
        }),
    );
    let trk = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trk_addr = trk.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(trk, app).await;
    });

    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ssrf_mitigation: false,
            private_tracker_mode: monarr_bt::config::PrivateTrackerMode::PublicAllowed,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();

    // 1. private=1 torrent blocked at admission with 0 tracker hits.
    let (raw_priv, _) = build_singlefile_torrent(
        &format!("http://{trk_addr}/announce"),
        "priv.bin",
        b"0123456789abcdef",
        16_384,
        true,
    );
    let err1 = engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_priv),
            save_path: Some(dl_dir.clone()),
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
        .unwrap_err();
    assert!(matches!(err1, monarr_core::MonarrError::Policy(_)));

    // 2. private=0 torrent carrying a passkey URL also blocked with 0 tracker hits.
    let (raw_passkey, _) = build_singlefile_torrent(
        &format!("http://{trk_addr}/announce?passkey=0123456789abcdef0123456789abcdef"),
        "pub_passkey.bin",
        b"0123456789abcdef",
        16_384,
        false,
    );
    let err2 = engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_passkey),
            save_path: Some(dl_dir),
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
        .unwrap_err();
    assert!(matches!(err2, monarr_core::MonarrError::Policy(_)));

    // 3. Direct tracker announce_with_guard also blocks passkey URLs and is_private=true.
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let err3 = monarr_bt::tracker::announce_with_guard(
        &http,
        &AnnounceParams {
            announce_url: format!("http://{trk_addr}/announce"),
            info_hash: [0x55; 20],
            peer_id: *b"-MN0100-123456789012",
            is_private: true,
            ..Default::default()
        },
        Duration::from_secs(2),
        false,
        None,
        None,
        "Monarr/0.1.0",
    )
    .await
    .unwrap_err();
    assert!(matches!(err3, monarr_core::MonarrError::Policy(_)));
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn bep27_strict_multitracker_switch_drops_peers_and_resets_counters() {
    use monarr_bt::bencode::BencodeValue;
    use sha1::{Digest, Sha1};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncReadExt;

    // Peer A listener that accepts connection and stays open until disconnected by BEP-27 switch.
    let peer_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer_a_addr = peer_a.local_addr().unwrap();
    let peer_a_disconnected = Arc::new(tokio::sync::Notify::new());
    let peer_a_disc_tx = Arc::clone(&peer_a_disconnected);
    let peer_a_connected = Arc::new(tokio::sync::Notify::new());
    let peer_a_conn_tx = Arc::clone(&peer_a_connected);

    let payload = vec![0x77u8; 32_768];
    let mut pieces = Vec::new();
    for ch in payload.chunks(16_384) {
        pieces.extend_from_slice(&Sha1::digest(ch));
    }

    // Tracker A: call 0 returns peer_a; call 1+ returns HTTP 503; tracks event=stopped.
    let a_hits = Arc::new(AtomicUsize::new(0));
    let a_events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let a_hits_c = Arc::clone(&a_hits);
    let a_events_c = Arc::clone(&a_events);
    let a_compact = match peer_a_addr {
        SocketAddr::V4(v4) => {
            let mut b = v4.ip().octets().to_vec();
            b.extend_from_slice(&v4.port().to_be_bytes());
            b
        }
        SocketAddr::V6(_) => unreachable!(),
    };
    let app_a = Router::new().route(
        "/announce",
        get(move |raw_q: axum::extract::RawQuery| {
            let hits = Arc::clone(&a_hits_c);
            let evs = Arc::clone(&a_events_c);
            let peers = a_compact.clone();
            async move {
                let q = parse_raw_query(&raw_q.0.unwrap_or_default());
                let ev = q.get("event").cloned().unwrap_or_else(|| "none".into());
                evs.lock().unwrap().push(ev.clone());
                if ev == "stopped" {
                    return (
                        axum::http::StatusCode::OK,
                        b"d8:intervali120e5:peers0:e".to_vec(),
                    );
                }
                let n = hits.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let mut d = BTreeMap::new();
                    d.insert(b"interval".to_vec(), BencodeValue::Int(120));
                    d.insert(b"min interval".to_vec(), BencodeValue::Int(1));
                    d.insert(
                        b"tracker id".to_vec(),
                        BencodeValue::Bytes(b"trkA".to_vec()),
                    );
                    d.insert(b"peers".to_vec(), BencodeValue::Bytes(peers));
                    (axum::http::StatusCode::OK, BencodeValue::Dict(d).encode())
                } else {
                    (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        b"busy".to_vec(),
                    )
                }
            }
        }),
    );
    let trk_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trk_a_addr = trk_a.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(trk_a, app_a).await;
    });

    // Tracker B: records all queries to verify event=started, uploaded=0, downloaded=0, corrupt=0, no trackerid=trkA.
    let b_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let b_queries_c = Arc::clone(&b_queries);
    let app_b = Router::new().route(
        "/announce",
        get(move |raw_q: axum::extract::RawQuery| {
            let qs = Arc::clone(&b_queries_c);
            async move {
                qs.lock().unwrap().push(raw_q.0.unwrap_or_default());
                let mut d = BTreeMap::new();
                d.insert(b"interval".to_vec(), BencodeValue::Int(120));
                d.insert(b"peers".to_vec(), BencodeValue::Bytes(vec![]));
                BencodeValue::Dict(d).encode()
            }
        }),
    );
    let trk_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trk_b_addr = trk_b.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(trk_b, app_b).await;
    });

    let mut info = BTreeMap::new();
    info.insert(
        b"name".to_vec(),
        BencodeValue::Bytes(b"MultiPriv.bin".to_vec()),
    );
    info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
    info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
    info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
    info.insert(b"private".to_vec(), BencodeValue::Int(1));
    let mut root = BTreeMap::new();
    root.insert(
        b"announce".to_vec(),
        BencodeValue::Bytes(format!("http://{trk_a_addr}/announce").into_bytes()),
    );
    root.insert(
        b"announce-list".to_vec(),
        BencodeValue::List(vec![
            BencodeValue::List(vec![BencodeValue::Bytes(
                format!("http://{trk_a_addr}/announce").into_bytes(),
            )]),
            BencodeValue::List(vec![BencodeValue::Bytes(
                format!("http://{trk_b_addr}/announce").into_bytes(),
            )]),
        ]),
    );
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));
    let raw_torrent = BencodeValue::Dict(root).encode();
    let meta = TorrentMetainfo::from_bytes(&raw_torrent).unwrap();
    let info_hash = meta.info_hash_v1;
    let hash_hex = meta.info_hash_v1_hex.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = peer_a.accept().await {
            if Handshake::read_from(&mut sock).await.is_err() {
                continue;
            }
            let pid = monarr_bt::policy::generate_honest_peer_id("-MN0100-").unwrap();
            let _ = sock
                .write_all(&Handshake::new_with_caps(info_hash, pid, false, true).encode())
                .await;
            let _ = PeerMessage::HaveNone.write_to(&mut sock).await;
            peer_a_conn_tx.notify_one();
            let mut buf = [0u8; 64];
            loop {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => {
                        peer_a_disc_tx.notify_one();
                        break;
                    }
                    Ok(_) => {}
                }
            }
            break;
        }
    });

    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ssrf_mitigation: false,
            announce_dual_stack_ip: false,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();

    engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_torrent),
            save_path: Some(dl_dir),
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

    tokio::time::timeout(Duration::from_secs(5), peer_a_connected.notified())
        .await
        .expect("Peer A should connect on initial Tracker A started announce");

    // Wait past min_interval=1s so reannounce_transfer sends a periodic announce to Tracker A.
    tokio::time::sleep(Duration::from_millis(1100)).await;

    // First failed round on Tracker A (503): one failure must NOT cost the swarm.
    engine.reannounce_transfer(&hash_hex).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(400), peer_a_disconnected.notified())
            .await
            .is_err(),
        "a single failed announce must not drop peers"
    );
    assert_eq!(b_queries.lock().unwrap().len(), 0);
    assert_eq!(
        engine
            .telemetry_snapshot()
            .await
            .counters
            .bep27_tracker_switches,
        0
    );

    // Second consecutive failed round -> BEP-27 switch to Tracker B.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    engine.reannounce_transfer(&hash_hex).await.unwrap();

    tokio::time::timeout(Duration::from_secs(5), peer_a_disconnected.notified())
        .await
        .expect("Peer A must be disconnected before switching to Tracker B");

    let snap = engine.telemetry_snapshot().await;
    assert_eq!(snap.counters.bep27_tracker_switches, 1);
    // Tracker A accepted the final `stopped`, so nothing is left owed to it.
    assert_eq!(snap.counters.parked_stops_delivered, 1);
    let a_evs = a_events.lock().unwrap().clone();
    assert!(a_evs.contains(&"started".to_string()));
    assert!(a_evs.contains(&"stopped".to_string()));

    let b_qs = b_queries.lock().unwrap().clone();
    assert_eq!(b_qs.len(), 1);
    let b_map = parse_raw_query(&b_qs[0]);
    assert_eq!(b_map.get("event").map(String::as_str), Some("started"));
    assert_eq!(b_map.get("uploaded").map(String::as_str), Some("0"));
    assert_eq!(b_map.get("downloaded").map(String::as_str), Some("0"));
    assert_eq!(b_map.get("corrupt").map(String::as_str), Some("0"));
    assert!(!b_map.contains_key("trackerid"));

    engine.flush_stopped_announces().await;
}

#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn bep31_retry_in_never_stops_permanently_until_manual_reannounce() {
    use monarr_bt::bencode::BencodeValue;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    let app = Router::new().route(
        "/announce",
        get(move || {
            let h = Arc::clone(&hits_c);
            async move {
                let n = h.fetch_add(1, Ordering::SeqCst);
                let mut d = BTreeMap::new();
                if n == 0 {
                    d.insert(b"interval".to_vec(), BencodeValue::Int(120));
                    d.insert(b"min interval".to_vec(), BencodeValue::Int(1));
                    d.insert(b"peers".to_vec(), BencodeValue::Bytes(vec![]));
                } else if n == 1 {
                    d.insert(
                        b"failure reason".to_vec(),
                        BencodeValue::Bytes(b"Unregistered torrent".to_vec()),
                    );
                    d.insert(b"retry in".to_vec(), BencodeValue::Bytes(b"never".to_vec()));
                } else {
                    d.insert(b"interval".to_vec(), BencodeValue::Int(120));
                    d.insert(b"peers".to_vec(), BencodeValue::Bytes(vec![]));
                }
                BencodeValue::Dict(d).encode()
            }
        }),
    );
    let trk = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trk_addr = trk.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(trk, app).await;
    });

    let (raw, meta) = build_singlefile_torrent(
        &format!("http://{trk_addr}/announce"),
        "Unreg.mkv",
        b"0123456789abcdef",
        16_384,
        true,
    );
    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ssrf_mitigation: false,
            announce_dual_stack_ip: false,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();

    engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw),
            save_path: Some(dl_dir),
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

    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Reannounce receives an explicit BEP-31 `retry in: never` -> permanent stop.
    engine
        .reannounce_transfer(&meta.info_hash_v1_hex)
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let info = engine
        .get_transfer(&meta.info_hash_v1_hex)
        .await
        .unwrap()
        .unwrap();
    assert!(
        info.tracker_status
            .as_deref()
            .is_some_and(|s| s.starts_with("stopped (permanent):")),
        "unexpected tracker_status: {:?}",
        info.tracker_status
    );

    // Wait past min_interval and verify explicit manual reannounce clears dead_urls and recovers.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    engine
        .reannounce_transfer(&meta.info_hash_v1_hex)
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    engine.flush_stopped_announces().await;
}

/// BTN `kb 109 §1.2`: when the tracker is down every torrent reports "Unregistered Torrent" and
/// the client must keep running. Acknowledged sessions therefore go dormant (alive, counters
/// kept, no dead trackers) and recover on their own once the tracker answers again.
#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn tracker_outage_unregistered_keeps_acknowledged_sessions_alive_and_recovers() {
    use monarr_bt::bencode::BencodeValue;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let down = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let (down_c, hits_c) = (Arc::clone(&down), Arc::clone(&hits));
    let app = Router::new().route(
        "/announce",
        get(move || {
            let (down, hits) = (Arc::clone(&down_c), Arc::clone(&hits_c));
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let mut d = BTreeMap::new();
                if down.load(Ordering::SeqCst) {
                    d.insert(
                        b"failure reason".to_vec(),
                        BencodeValue::Bytes(b"Unregistered torrent".to_vec()),
                    );
                } else {
                    d.insert(b"interval".to_vec(), BencodeValue::Int(120));
                    d.insert(b"min interval".to_vec(), BencodeValue::Int(1));
                    d.insert(b"peers".to_vec(), BencodeValue::Bytes(vec![]));
                }
                BencodeValue::Dict(d).encode()
            }
        }),
    );
    let trk = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trk_addr = trk.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(trk, app).await;
    });

    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ssrf_mitigation: false,
            announce_dual_stack_ip: false,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();

    let mut hashes = Vec::new();
    for i in 0..3u8 {
        let payload = vec![b'a' + i; 16];
        let (raw, meta) = build_singlefile_torrent(
            &format!("http://{trk_addr}/announce"),
            &format!("Outage{i}.mkv"),
            &payload,
            16_384,
            true,
        );
        engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(raw),
                save_path: Some(dl_dir.clone()),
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
        hashes.push(meta.info_hash_v1_hex.clone());
    }

    // All three sessions are acknowledged (`started`) while the tracker is healthy.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    // Outage: every torrent now gets "Unregistered torrent".
    down.store(true, Ordering::SeqCst);
    let mut statuses = Vec::new();
    for h in &hashes {
        engine.reannounce_transfer(h).await.unwrap();
        let info = engine.get_transfer(h).await.unwrap().unwrap();
        statuses.push(info.tracker_status.unwrap_or_default());
    }
    assert_eq!(hits.load(Ordering::SeqCst), 6);
    for st in &statuses {
        assert!(
            st.starts_with("dormant ("),
            "unexpected tracker_status: {st}"
        );
        assert!(st.contains("Unregistered torrent"));
    }
    // Once three torrents on the host fail together it is recognised as an outage.
    assert!(
        statuses[2].contains("tracker outage suspected"),
        "unexpected tracker_status: {}",
        statuses[2]
    );
    let snap = engine.telemetry_snapshot().await;
    assert_eq!(snap.counters.announces_dormant, 3);
    assert_eq!(snap.counters.announces_suppressed_permanent, 0);

    // Dormant sessions do not hammer the tracker on their own.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 6);

    // Tracker recovers: a plain reannounce (no `started`, session never died) succeeds.
    down.store(false, Ordering::SeqCst);
    for h in &hashes {
        engine.reannounce_transfer(h).await.unwrap();
        let info = engine.get_transfer(h).await.unwrap().unwrap();
        let st = info.tracker_status.unwrap_or_default();
        assert!(
            !st.starts_with("dormant"),
            "still dormant after recovery: {st}"
        );
        assert!(!st.starts_with("stopped"), "died during outage: {st}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 9);
    engine.flush_stopped_announces().await;
}

/// `http`/`https`/port variants of one host are the same tracker. Falling back to such an alias
/// is a retry of the same announce: no `stopped`, no peer drop, no counter reset, same `key`.
#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn bep27_alias_urls_of_one_tracker_fail_over_without_a_switch() {
    use monarr_bt::bencode::BencodeValue;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ok_body = || {
        let mut d = BTreeMap::new();
        d.insert(b"interval".to_vec(), BencodeValue::Int(120));
        d.insert(b"min interval".to_vec(), BencodeValue::Int(1));
        d.insert(b"peers".to_vec(), BencodeValue::Bytes(vec![]));
        BencodeValue::Dict(d).encode()
    };

    // Endpoint A: first announce OK, then 503 forever.
    let a_hits = Arc::new(AtomicUsize::new(0));
    let a_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (a_hits_c, a_q_c) = (Arc::clone(&a_hits), Arc::clone(&a_queries));
    let app_a = Router::new().route(
        "/announce",
        get(move |raw_q: axum::extract::RawQuery| {
            let (hits, qs) = (Arc::clone(&a_hits_c), Arc::clone(&a_q_c));
            async move {
                qs.lock().unwrap().push(raw_q.0.unwrap_or_default());
                if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                    (axum::http::StatusCode::OK, ok_body())
                } else {
                    (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        b"busy".to_vec(),
                    )
                }
            }
        }),
    );
    let trk_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_a = trk_a.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(trk_a, app_a).await;
    });

    // Endpoint B: the same tracker on another port; always OK.
    let b_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let b_q_c = Arc::clone(&b_queries);
    let app_b = Router::new().route(
        "/announce",
        get(move |raw_q: axum::extract::RawQuery| {
            let qs = Arc::clone(&b_q_c);
            async move {
                qs.lock().unwrap().push(raw_q.0.unwrap_or_default());
                ok_body()
            }
        }),
    );
    let trk_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_b = trk_b.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(trk_b, app_b).await;
    });

    let url_a = format!("http://localhost:{port_a}/announce");
    let url_b = format!("http://localhost:{port_b}/announce");
    assert_eq!(
        monarr_bt::tracker::tracker_identity(&url_a),
        monarr_bt::tracker::tracker_identity(&url_b)
    );

    let payload = vec![0x42u8; 16_384];
    let mut info = BTreeMap::new();
    info.insert(b"name".to_vec(), BencodeValue::Bytes(b"Alias.bin".to_vec()));
    info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
    info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
    info.insert(
        b"pieces".to_vec(),
        BencodeValue::Bytes(sha1::Sha1::digest(&payload).to_vec()),
    );
    info.insert(b"private".to_vec(), BencodeValue::Int(1));
    let mut root = BTreeMap::new();
    root.insert(
        b"announce".to_vec(),
        BencodeValue::Bytes(url_a.clone().into_bytes()),
    );
    root.insert(
        b"announce-list".to_vec(),
        BencodeValue::List(vec![
            BencodeValue::List(vec![BencodeValue::Bytes(url_a.into_bytes())]),
            BencodeValue::List(vec![BencodeValue::Bytes(url_b.into_bytes())]),
        ]),
    );
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));
    let raw_torrent = BencodeValue::Dict(root).encode();
    let hash_hex = TorrentMetainfo::from_bytes(&raw_torrent)
        .unwrap()
        .info_hash_v1_hex;

    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ssrf_mitigation: false,
            announce_dual_stack_ip: false,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();
    engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_torrent),
            save_path: Some(dl_dir),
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

    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(a_hits.load(Ordering::SeqCst), 1);

    // A now fails; the alias answers in the same round.
    engine.reannounce_transfer(&hash_hex).await.unwrap();

    let a_qs = a_queries.lock().unwrap().clone();
    let b_qs = b_queries.lock().unwrap().clone();
    assert_eq!(a_qs.len(), 2, "A: started + one failed periodic");
    assert_eq!(b_qs.len(), 1, "alias must be tried in the same round");
    let a_started = parse_raw_query(&a_qs[0]);
    let b_periodic = parse_raw_query(&b_qs[0]);
    assert_eq!(a_started.get("event").map(String::as_str), Some("started"));
    assert!(
        !b_periodic.contains_key("event"),
        "alias retry must be the same periodic announce, not a new session"
    );
    assert_eq!(a_started.get("key"), b_periodic.get("key"));
    assert!(a_qs
        .iter()
        .all(|q| parse_raw_query(q).get("event").map(String::as_str) != Some("stopped")));

    let snap = engine.telemetry_snapshot().await;
    assert_eq!(snap.counters.bep27_tracker_switches, 0);
    let info = engine.get_transfer(&hash_hex).await.unwrap().unwrap();
    let st = info.tracker_status.unwrap_or_default();
    assert!(!st.starts_with("error"), "unexpected tracker_status: {st}");
    engine.flush_stopped_announces().await;
}

/// When Tracker A fails 2 rounds, switching to Tracker B parks `stopped(A)` if A is still down.
/// If B also fails and A later recovers, the next `started` to A must flush `stopped(A)` strictly
/// before sending `started` to A (and never re-queue/send `stopped` after `started`), while keeping
/// the same persistent session key across the switch and recovery.
#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn bep27_both_trackers_fail_then_primary_recovers_flushes_parked_stop_before_started() {
    use monarr_bt::bencode::BencodeValue;
    use sha1::{Digest, Sha1};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let a_down = Arc::new(AtomicBool::new(false));
    let a_accepted: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (a_down_c, a_acc_c) = (Arc::clone(&a_down), Arc::clone(&a_accepted));
    let app_a = Router::new().route(
        "/announce",
        get(move |raw_q: RawQuery| {
            let down = Arc::clone(&a_down_c);
            let accepted = Arc::clone(&a_acc_c);
            async move {
                if down.load(Ordering::SeqCst) {
                    return (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        b"busy".to_vec(),
                    );
                }
                let q_str = raw_q.0.unwrap_or_default();
                let q = parse_raw_query(&q_str);
                let ev = q.get("event").map(String::as_str).unwrap_or("none");
                accepted.lock().unwrap().push(q_str);
                let mut d = BTreeMap::new();
                d.insert(b"interval".to_vec(), BencodeValue::Int(120));
                d.insert(b"min interval".to_vec(), BencodeValue::Int(1));
                if ev == "started" {
                    d.insert(
                        b"tracker id".to_vec(),
                        BencodeValue::Bytes(b"trkA".to_vec()),
                    );
                }
                d.insert(b"peers".to_vec(), BencodeValue::Bytes(vec![]));
                (axum::http::StatusCode::OK, BencodeValue::Dict(d).encode())
            }
        }),
    );
    let trk_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trk_a_addr = trk_a.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(trk_a, app_a).await;
    });

    let b_hits = Arc::new(AtomicUsize::new(0));
    let b_hits_c = Arc::clone(&b_hits);
    let app_b = Router::new().route(
        "/announce",
        get(move || {
            let hits = Arc::clone(&b_hits_c);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    b"busy".to_vec(),
                )
            }
        }),
    );
    let trk_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trk_b_addr = trk_b.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(trk_b, app_b).await;
    });

    let payload = vec![0x5Au8; 16_384];
    let mut info = BTreeMap::new();
    info.insert(
        b"name".to_vec(),
        BencodeValue::Bytes(b"ParkedOrder.bin".to_vec()),
    );
    info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
    info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
    info.insert(
        b"pieces".to_vec(),
        BencodeValue::Bytes(Sha1::digest(&payload).to_vec()),
    );
    info.insert(b"private".to_vec(), BencodeValue::Int(1));
    let mut root = BTreeMap::new();
    root.insert(
        b"announce".to_vec(),
        BencodeValue::Bytes(format!("http://{trk_a_addr}/announce").into_bytes()),
    );
    root.insert(
        b"announce-list".to_vec(),
        BencodeValue::List(vec![
            BencodeValue::List(vec![BencodeValue::Bytes(
                format!("http://{trk_a_addr}/announce").into_bytes(),
            )]),
            BencodeValue::List(vec![BencodeValue::Bytes(
                format!("http://{trk_b_addr}/announce").into_bytes(),
            )]),
        ]),
    );
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));
    let raw_torrent = BencodeValue::Dict(root).encode();
    let hash_hex = TorrentMetainfo::from_bytes(&raw_torrent)
        .unwrap()
        .info_hash_v1_hex;

    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ssrf_mitigation: false,
            announce_dual_stack_ip: false,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();
    engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_torrent),
            save_path: Some(dl_dir),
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

    // Wait for initial `started` on Tracker A.
    let mut initial_ok = false;
    for _ in 0..100 {
        if !a_accepted.lock().unwrap().is_empty() {
            initial_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(initial_ok, "Tracker A did not receive initial started");

    // Both trackers go down; fail 2 consecutive rounds on A so BEP-27 switches to B,
    // parking `stopped(A)` when A rejects it, and then B also fails.
    a_down.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    engine.reannounce_transfer(&hash_hex).await.unwrap();
    assert_eq!(b_hits.load(Ordering::SeqCst), 0);

    tokio::time::sleep(Duration::from_millis(1100)).await;
    engine.reannounce_transfer(&hash_hex).await.unwrap();
    assert_eq!(b_hits.load(Ordering::SeqCst), 1);

    let mid_snap = engine.telemetry_snapshot().await;
    assert_eq!(mid_snap.counters.bep27_tracker_switches, 1);
    assert_eq!(mid_snap.counters.parked_stops_delivered, 0);

    // Primary Tracker A recovers while B remains down -> parked `stopped(A)` must flush
    // strictly before `started(A)` and never follow `started(A)`.
    a_down.store(false, Ordering::SeqCst);
    engine.reannounce_transfer(&hash_hex).await.unwrap();

    // Subsequent periodic announce proves the new session on A is alive (not killed by a late stop).
    tokio::time::sleep(Duration::from_millis(1100)).await;
    engine.reannounce_transfer(&hash_hex).await.unwrap();

    let accepted = a_accepted.lock().unwrap().clone();
    let parsed: Vec<HashMap<String, String>> =
        accepted.iter().map(|q| parse_raw_query(q)).collect();
    let events: Vec<&str> = parsed
        .iter()
        .map(|m| m.get("event").map(String::as_str).unwrap_or("none"))
        .collect();
    assert_eq!(events, vec!["started", "stopped", "started", "none"]);

    // Parked stop carries old tracker_id; new started has clean counters and no old tracker_id.
    assert_eq!(parsed[1].get("trackerid").map(String::as_str), Some("trkA"));
    assert!(!parsed[2].contains_key("trackerid"));
    assert_eq!(parsed[2].get("uploaded").map(String::as_str), Some("0"));
    assert_eq!(parsed[2].get("downloaded").map(String::as_str), Some("0"));
    assert_eq!(parsed[2].get("corrupt").map(String::as_str), Some("0"));
    let first_key = parsed[0].get("key").cloned().expect("session key");
    assert!(parsed.iter().all(|m| m.get("key") == Some(&first_key)));

    let snap = engine.telemetry_snapshot().await;
    assert!(snap.compliance_audit.persistent_session_key_verified);
    assert_eq!(snap.counters.bep27_tracker_switches, 1);
    assert_eq!(snap.counters.parked_stops_delivered, 1);
    assert_eq!(snap.counters.parked_stops_abandoned, 0);

    engine.flush_stopped_announces().await;
    let final_events: Vec<String> = a_accepted
        .lock()
        .unwrap()
        .iter()
        .map(|q| {
            parse_raw_query(q)
                .get("event")
                .cloned()
                .unwrap_or_else(|| "none".into())
        })
        .collect();
    assert_eq!(
        final_events,
        vec!["started", "stopped", "started", "none", "stopped"]
    );
}

#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn flush_stopped_announces_delivers_parked_stops_on_paused_torrents() {
    use monarr_bt::bencode::BencodeValue;
    use sha1::{Digest, Sha1};
    use std::sync::atomic::{AtomicBool, Ordering};

    let a_down = Arc::new(AtomicBool::new(false));
    let a_events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (a_down_c, a_ev_c) = (Arc::clone(&a_down), Arc::clone(&a_events));
    let app_a = Router::new().route(
        "/announce",
        get(move |raw_q: RawQuery| {
            let down = Arc::clone(&a_down_c);
            let evs = Arc::clone(&a_ev_c);
            async move {
                if down.load(Ordering::SeqCst) {
                    return (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        b"busy".to_vec(),
                    );
                }
                let q = parse_raw_query(&raw_q.0.unwrap_or_default());
                evs.lock()
                    .unwrap()
                    .push(q.get("event").cloned().unwrap_or_else(|| "none".into()));
                (
                    axum::http::StatusCode::OK,
                    b"d8:intervali120e12:min intervali1e5:peers0:e".to_vec(),
                )
            }
        }),
    );
    let trk_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trk_a_addr = trk_a.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(trk_a, app_a).await;
    });

    let b_events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let b_ev_c = Arc::clone(&b_events);
    let app_b = Router::new().route(
        "/announce",
        get(move |raw_q: RawQuery| {
            let evs = Arc::clone(&b_ev_c);
            async move {
                let q = parse_raw_query(&raw_q.0.unwrap_or_default());
                evs.lock()
                    .unwrap()
                    .push(q.get("event").cloned().unwrap_or_else(|| "none".into()));
                b"d8:intervali120e12:min intervali1e5:peers0:e".to_vec()
            }
        }),
    );
    let trk_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trk_b_addr = trk_b.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(trk_b, app_b).await;
    });

    let payload = vec![0x33u8; 16_384];
    let mut info = BTreeMap::new();
    info.insert(
        b"name".to_vec(),
        BencodeValue::Bytes(b"PausedParked.bin".to_vec()),
    );
    info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
    info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
    info.insert(
        b"pieces".to_vec(),
        BencodeValue::Bytes(Sha1::digest(&payload).to_vec()),
    );
    info.insert(b"private".to_vec(), BencodeValue::Int(1));
    let mut root = BTreeMap::new();
    root.insert(
        b"announce".to_vec(),
        BencodeValue::Bytes(format!("http://{trk_a_addr}/announce").into_bytes()),
    );
    root.insert(
        b"announce-list".to_vec(),
        BencodeValue::List(vec![
            BencodeValue::List(vec![BencodeValue::Bytes(
                format!("http://{trk_a_addr}/announce").into_bytes(),
            )]),
            BencodeValue::List(vec![BencodeValue::Bytes(
                format!("http://{trk_b_addr}/announce").into_bytes(),
            )]),
        ]),
    );
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));
    let raw_torrent = BencodeValue::Dict(root).encode();
    let hash_hex = TorrentMetainfo::from_bytes(&raw_torrent)
        .unwrap()
        .info_hash_v1_hex;

    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ssrf_mitigation: false,
            announce_dual_stack_ip: false,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();
    engine
        .add_transfer(AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_torrent),
            save_path: Some(dl_dir),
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

    for _ in 0..100 {
        if !a_events.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(a_events.lock().unwrap().as_slice(), ["started"]);

    // A fails 2 rounds -> switches to B while parking `stopped(A)`.
    a_down.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    engine.reannounce_transfer(&hash_hex).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    engine.reannounce_transfer(&hash_hex).await.unwrap();
    assert_eq!(b_events.lock().unwrap().as_slice(), ["started"]);

    // Pause while A is still down -> B gets `stopped`, `owed(A)` remains parked.
    engine
        .control_transfer(&hash_hex, TransferAction::Pause, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    for _ in 0..100 {
        if b_events.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(b_events.lock().unwrap().as_slice(), ["started", "stopped"]);
    assert_eq!(
        engine
            .telemetry_snapshot()
            .await
            .counters
            .parked_stops_delivered,
        0
    );

    // Tracker A recovers while the torrent is Paused; shutdown flush must still deliver `stopped(A)`.
    a_down.store(false, Ordering::SeqCst);
    engine.flush_stopped_announces().await;
    assert_eq!(a_events.lock().unwrap().as_slice(), ["started", "stopped"]);
    assert_eq!(
        engine
            .telemetry_snapshot()
            .await
            .counters
            .parked_stops_delivered,
        1
    );
}
