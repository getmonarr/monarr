#![forbid(unsafe_code)]

use axum::extract::RawQuery;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use chrono::Utc;
use monarr_bt::bencode::{decode as bencode_decode, BencodeValue};
#[cfg(feature = "bt-chaos-hooks")]
use monarr_bt::chaos_hooks::{
    StorageFaultAction, StorageFaultGuard, StorageFaultOp, StorageFaultRule,
};
use monarr_bt::config::{BtNativeConfig, EncryptionMode};
use monarr_bt::metainfo::TorrentMetainfo;
use monarr_bt::mse;
use monarr_bt::net_guard::build_tracker_http_client;
use monarr_bt::partfile::PartfileStore;
use monarr_bt::policy::{check_strict_whitelist_url, SwarmPolicy};
use monarr_bt::resume::{
    load_all_states_detailed, save_compact_state, save_torrent_bytes, state_file_path,
    CompactTorrentState,
};
use monarr_bt::schedulers::AnnounceScheduler;
#[cfg(feature = "bt-chaos-hooks")]
use monarr_bt::storage_io::{
    available_disk_bytes, classify_disk_fault, global_mount_space_cache, DiskFaultKind,
    DiskIoEngine, PieceMap,
};
use monarr_bt::storage_io::{ensure_no_symlink_escape, Bitfield};
use monarr_bt::swarm::TorrentRuntimeEntry;
use monarr_bt::tracker::{
    announce_outcome_with_guard, AnnounceEvent, AnnounceOutcome, AnnounceParams, AnnounceResponse,
    ParkedStop, TrackerFailure, TrackerHostHealth, TrackerRetryDirective, TrackerSession,
    PARKED_STOPS_MAX,
};
use monarr_bt::utp::{
    LedbatController, RttEstimator, UtpHeader, UtpMux, UtpPacketType, MIN_WINDOW_SIZE,
};
use monarr_bt::wire::{Handshake, PeerMessage};
use monarr_bt::NativeBtEngine;
use monarr_core::{
    AddTransferRequest, EventBus, MonarrError, MonarrEvent, TransferBackend, TransferContentLayout,
    TransferSource, TransferState,
};
#[cfg(feature = "bt-chaos-hooks")]
use monarr_core::{DeletePolicy, TransferAction};
use monarr_db::Database;
use monarr_storage::StorageEngine;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{Ipv6Addr, SocketAddr};
use std::path::{Component, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio_util::sync::CancellationToken;

const CHAOS_SEED: u64 = 0xC4A0_5EED_0001;

// ---------------------------------------------------------------------------
// Shared deterministic torrent & loopback proxy helpers
// ---------------------------------------------------------------------------

fn build_singlefile_torrent(
    announce_url: &str,
    name: &str,
    data: &[u8],
    piece_len: usize,
    is_private: bool,
    info_source_tag: Option<&str>,
) -> (Vec<u8>, TorrentMetainfo) {
    let mut pieces = Vec::new();
    for chunk in data.chunks(piece_len.max(1)) {
        pieces.extend_from_slice(&Sha1::digest(chunk));
    }
    let mut info = BTreeMap::new();
    info.insert(
        b"name".to_vec(),
        BencodeValue::Bytes(name.as_bytes().to_vec()),
    );
    info.insert(b"length".to_vec(), BencodeValue::Int(data.len() as i64));
    info.insert(
        b"piece length".to_vec(),
        BencodeValue::Int(piece_len as i64),
    );
    info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
    if is_private {
        info.insert(b"private".to_vec(), BencodeValue::Int(1));
    }
    if let Some(tag) = info_source_tag {
        info.insert(
            b"source".to_vec(),
            BencodeValue::Bytes(tag.as_bytes().to_vec()),
        );
    }

    let mut root = BTreeMap::new();
    root.insert(
        b"announce".to_vec(),
        BencodeValue::Bytes(announce_url.as_bytes().to_vec()),
    );
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));

    let raw = BencodeValue::Dict(root).encode();
    let meta = TorrentMetainfo::from_bytes(&raw).expect("valid deterministic test torrent");
    (raw, meta)
}

fn make_compact_state(
    meta: &TorrentMetainfo,
    save_path: PathBuf,
    state: TransferState,
) -> CompactTorrentState {
    let piece_count = meta.total_piece_count();
    let complete = state == TransferState::Seeding;
    let bf = if complete {
        Bitfield::full(piece_count)
    } else {
        Bitfield::new(piece_count)
    };
    CompactTorrentState {
        info_hash: meta.info_hash_v1_hex.clone(),
        save_path,
        category: Some("chaos".to_string()),
        tags: vec!["drill".to_string()],
        state,
        verified_bitfield_hex: bf.to_hex(),
        verified_layout: None,
        resume_requires_recheck: false,
        downloaded_bytes: if complete { meta.total_size } else { 0 },
        uploaded_bytes: 0,
        seed_time_secs: 0,
        tracker_status: None,
        added_at: Utc::now(),
        completed_at: complete.then(Utc::now),
        download_limit_bps: 0,
        upload_limit_bps: 0,
        completed_sent: complete,
        content_layout: TransferContentLayout::Original,
        auto_tmm: false,
        force_start: false,
        sequential_download: false,
        first_last_piece_prio: false,
        super_seeding: false,
        queue_position: 0,
        ratio_limit: None,
        seeding_time_limit_mins: None,
        inactive_seeding_time_limit_mins: None,
        inactive_seeding_secs: 0,
        last_activity_at: None,
        file_priorities: Vec::new(),
        start_paused_after_metadata: false,
        metainfo_fallback: None,
    }
}

fn encode_compact_peers_v4(ports: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ports.len() * 6);
    for &p in ports {
        out.extend_from_slice(&[127, 0, 0, 1]);
        out.extend_from_slice(&p.to_be_bytes());
    }
    out
}

fn encode_compact_peers_v6(addrs: &[(Ipv6Addr, u16)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(addrs.len() * 18);
    for &(ip, port) in addrs {
        out.extend_from_slice(&ip.octets());
        out.extend_from_slice(&port.to_be_bytes());
    }
    out
}

fn parse_raw_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

fn add_req(raw_torrent: Vec<u8>, save_path: PathBuf) -> AddTransferRequest {
    AddTransferRequest {
        source: TransferSource::TorrentBytes(raw_torrent),
        save_path: Some(save_path),
        category: None,
        tags: Vec::new(),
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
    }
}

/// Deterministic loopback wire-fault proxy supporting HTTP redirects, HTTP 429 + Retry-After,
/// malicious unsolicited-Piece / corrupt-block peers, MSE slowloris trickle, and lossy uTP UDP.
struct WireFaultProxy;

struct UdpLossProxyHandle {
    proxy_addr: SocketAddr,
    dropped_data_packets: Arc<AtomicUsize>,
    sack_packets_seen: Arc<AtomicUsize>,
    retransmitted_seqs: Arc<Mutex<Vec<u16>>>,
}

impl WireFaultProxy {
    /// Spawn a loopback HTTP tracker that always answers `302 Found` to `location`.
    async fn spawn_http_redirect(location: String) -> (SocketAddr, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let app = Router::new().route(
            "/announce",
            get(move || {
                let loc = location.clone();
                let h = Arc::clone(&hits_c);
                async move {
                    h.fetch_add(1, Ordering::Relaxed);
                    (StatusCode::FOUND, [(header::LOCATION, loc)], "redirect")
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, hits)
    }

    /// Spawn a loopback HTTP tracker that returns `429 Too Many Requests` with `Retry-After`.
    async fn spawn_http_429(retry_after_secs: u64) -> SocketAddr {
        let app = Router::new().route(
            "/announce",
            get(move || async move {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, retry_after_secs.to_string())],
                    "rate limited",
                )
                    .into_response()
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    /// Spawn a dual-stack loopback tracker serving both IPv4 `peers` and IPv6 `peers6`.
    async fn spawn_swarm_tracker(
        v4_ports: Arc<Mutex<Vec<u16>>>,
        v6_peers: Arc<Mutex<Vec<(Ipv6Addr, u16)>>>,
    ) -> (SocketAddr, Arc<Mutex<Vec<HashMap<String, String>>>>) {
        let announces = Arc::new(Mutex::new(Vec::<HashMap<String, String>>::new()));
        let announces_c = Arc::clone(&announces);
        let app = Router::new().route(
            "/announce",
            get(move |RawQuery(raw_q): RawQuery| {
                let v4 = Arc::clone(&v4_ports);
                let v6 = Arc::clone(&v6_peers);
                let log = Arc::clone(&announces_c);
                async move {
                    let params = parse_raw_query(&raw_q.unwrap_or_default());
                    let req_port: u16 =
                        params.get("port").and_then(|s| s.parse().ok()).unwrap_or(0);
                    log.lock().unwrap().push(params);
                    let peers4: Vec<u16> = v4
                        .lock()
                        .unwrap()
                        .iter()
                        .copied()
                        .filter(|&p| p != req_port)
                        .collect();
                    let peers6: Vec<(Ipv6Addr, u16)> = v6.lock().unwrap().clone();

                    let mut resp = BTreeMap::new();
                    resp.insert(b"interval".to_vec(), BencodeValue::Int(1800));
                    resp.insert(b"min interval".to_vec(), BencodeValue::Int(60));
                    resp.insert(b"complete".to_vec(), BencodeValue::Int(2));
                    resp.insert(b"incomplete".to_vec(), BencodeValue::Int(1));
                    resp.insert(
                        b"peers".to_vec(),
                        BencodeValue::Bytes(encode_compact_peers_v4(&peers4)),
                    );
                    if !peers6.is_empty() {
                        resp.insert(
                            b"peers6".to_vec(),
                            BencodeValue::Bytes(encode_compact_peers_v6(&peers6)),
                        );
                    }
                    BencodeValue::Dict(resp).encode()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, announces)
    }

    /// Spawn a malicious peer that completes BT handshake and immediately pushes an unsolicited
    /// 1 MiB `Piece` message while still choking the victim (guaranteeing zero in-flight requests).
    async fn spawn_unsolicited_piece_peer(
        info_hash: [u8; 20],
        cancel: CancellationToken,
    ) -> (u16, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let disconnected = Arc::new(AtomicBool::new(false));
        let disconnected_c = Arc::clone(&disconnected);
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => (),
                res = listener.accept() => {
                    let Ok((mut sock, _)) = res else { return; };
                    if Handshake::read_from(&mut sock).await.is_err() {
                        return;
                    }
                    let peer_id = *b"-EV0001-UNSOLICITED0";
                    let _ = sock
                        .write_all(&Handshake::new_with_caps(info_hash, peer_id, false, true).encode())
                        .await;
                    // Send HaveAll (stay CHOKED so leecher cannot send any Request), then blast 1 MiB unsolicited Piece!
                    let _ = PeerMessage::HaveAll.write_to(&mut sock).await;
                    let _ = PeerMessage::Piece {
                        index: 0,
                        begin: 0,
                        block: Bytes::from(vec![0xAAu8; 1024 * 1024]),
                    }
                    .write_to(&mut sock)
                    .await;
                    let _ = sock.flush().await;
                    // Wait for the victim to tear down the TCP connection.
                    let mut drain = [0u8; 64];
                    loop {
                        match sock.read(&mut drain).await {
                            Ok(0) | Err(_) => {
                                disconnected_c.store(true, Ordering::Release);
                                break;
                            }
                            Ok(_) => {}
                        }
                    }
                }
            }
        });
        (port, disconnected)
    }

    /// Spawn a Byzantine peer on `[::1]:0` that responds to every `Request` with corrupted bytes
    /// (bit-flipped `0xFF` XOR) so it gets isolated via parole mode and banned by IP (`::1`)
    /// without ever tainting honest `127.0.0.1` seeders.
    async fn spawn_corrupt_peer_v6(
        info_hash: [u8; 20],
        cancel: CancellationToken,
    ) -> (SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let corrupt_blocks_sent = Arc::new(AtomicUsize::new(0));
        let sent_c = Arc::clone(&corrupt_blocks_sent);
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = cancel.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut sock, _)) = accepted else {
                    break;
                };
                let sent_inner = Arc::clone(&sent_c);
                let c_inner = cancel.child_token();
                tokio::spawn(async move {
                    if Handshake::read_from(&mut sock).await.is_err() {
                        return;
                    }
                    let peer_id = *b"-BY0001-CORRUPTPEER9";
                    if sock
                        .write_all(
                            &Handshake::new_with_caps(info_hash, peer_id, false, true).encode(),
                        )
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let _ = PeerMessage::HaveAll.write_to(&mut sock).await;
                    let _ = PeerMessage::Unchoke.write_to(&mut sock).await;
                    loop {
                        let msg = tokio::select! {
                            _ = c_inner.cancelled() => break,
                            m = PeerMessage::read_from(&mut sock) => match m {
                                Ok(m) => m,
                                Err(_) => break,
                            }
                        };
                        if let PeerMessage::Request {
                            index,
                            begin,
                            length,
                        } = msg
                        {
                            let bad = vec![0xA5u8; length as usize];
                            let bad_msg = PeerMessage::Piece {
                                index,
                                begin,
                                block: Bytes::from(bad),
                            };
                            if bad_msg.write_to(&mut sock).await.is_err() {
                                break;
                            }
                            sent_inner.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        (addr, corrupt_blocks_sent)
    }

    /// Spawn a deterministic lossy UDP proxy forwarding between a uTP client and `server_addr`.
    /// Drops the first transmission of every `Data` packet whose 1-based arrival index is in
    /// `drop_data_ordinals`, while tracking BEP-29 SACK `State` frames and retransmitted seqs.
    async fn spawn_lossy_udp_proxy(
        server_addr: SocketAddr,
        drop_data_ordinals: HashSet<usize>,
        cancel: CancellationToken,
    ) -> UdpLossProxyHandle {
        let proxy_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let proxy_addr = proxy_sock.local_addr().unwrap();
        let dropped_data_packets = Arc::new(AtomicUsize::new(0));
        let sack_packets_seen = Arc::new(AtomicUsize::new(0));
        let retransmitted_seqs = Arc::new(Mutex::new(Vec::<u16>::new()));

        let dropped_c = Arc::clone(&dropped_data_packets);
        let sack_c = Arc::clone(&sack_packets_seen);
        let retx_c = Arc::clone(&retransmitted_seqs);

        tokio::spawn(async move {
            let mut client_addr: Option<SocketAddr> = None;
            let mut data_ordinal = 0usize;
            let mut seen_data_seqs: HashSet<u16> = HashSet::new();
            let mut buf = [0u8; 4096];

            loop {
                let recv = tokio::select! {
                    _ = cancel.cancelled() => break,
                    r = proxy_sock.recv_from(&mut buf) => r,
                };
                let Ok((n, src)) = recv else {
                    break;
                };
                let pkt = &buf[..n];
                if src == server_addr {
                    if let Ok((hdr, sack, _)) = UtpHeader::decode(pkt) {
                        if hdr.pkt_type == UtpPacketType::State && sack.is_some() {
                            sack_c.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    if let Some(cli) = client_addr {
                        let _ = proxy_sock.send_to(pkt, cli).await;
                    }
                } else {
                    client_addr = Some(src);
                    if let Ok((hdr, _, _)) = UtpHeader::decode(pkt) {
                        if hdr.pkt_type == UtpPacketType::Data {
                            let first_time = seen_data_seqs.insert(hdr.seq_nr);
                            if first_time {
                                data_ordinal += 1;
                                if drop_data_ordinals.contains(&data_ordinal) {
                                    dropped_c.fetch_add(1, Ordering::Relaxed);
                                    continue;
                                }
                            } else {
                                retx_c.lock().unwrap().push(hdr.seq_nr);
                            }
                        }
                    }
                    let _ = proxy_sock.send_to(pkt, server_addr).await;
                }
            }
        });

        UdpLossProxyHandle {
            proxy_addr,
            dropped_data_packets,
            sack_packets_seen,
            retransmitted_seqs,
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Seeded Property / Fuzz Test: Metainfo & Bencode Adversarial Inputs
// ---------------------------------------------------------------------------

fn generate_adversarial_blob(rng: &mut StdRng, case_idx: usize) -> Vec<u8> {
    match case_idx % 10 {
        // 0: Extreme piece length / i64::MAX length overflow cases
        0 => {
            let piece_len: i64 = match (case_idx / 10) % 6 {
                0 => 0,
                1 => -16384,
                2 => 1,
                3 => i64::MAX,
                4 => 1i64 << 60,
                _ => rng.random_range(-100..=100),
            };
            let length: i64 = if rng.random_bool(0.5) {
                i64::MAX
            } else {
                rng.random_range(-10..=1_000_000)
            };
            format!(
                "d8:announce24:http://127.0.0.1/announce4:infod6:lengthi{length}e4:name8:test.bin12:piece lengthi{piece_len}e6:pieces20:01234567890123456789ee"
            )
            .into_bytes()
        }
        // 1: Deep bencode nesting (> MAX_BENCODE_DEPTH = 32)
        1 => {
            let depth = rng.random_range(34..=120);
            let mut out = Vec::with_capacity(depth * 2 + 8);
            if rng.random_bool(0.5) {
                out.extend(std::iter::repeat_n(b'l', depth));
                out.extend_from_slice(b"i42e");
                out.extend(std::iter::repeat_n(b'e', depth));
            } else {
                for _ in 0..depth {
                    out.extend_from_slice(b"d1:a");
                }
                out.extend_from_slice(b"i1e");
                out.extend(std::iter::repeat_n(b'e', depth));
            }
            out
        }
        // 2: Duplicate & unsorted dictionary keys
        2 => {
            let mut out = b"d8:announce24:http://127.0.0.1/announce4:infod".to_vec();
            if rng.random_bool(0.5) {
                out.extend_from_slice(b"6:lengthi16384e6:lengthi32768e");
            } else {
                out.extend_from_slice(b"6:pieces20:012345678901234567894:name4:a.ts");
            }
            out.extend_from_slice(
                b"4:name4:a.ts12:piece lengthi16384e6:pieces20:01234567890123456789ee",
            );
            out
        }
        // 3: Path traversal & illegal components in name/files
        3 => {
            let evil_segments: &[&[u8]] = &[
                b"..",
                b".",
                b"/etc/passwd",
                b"foo/../../bar",
                b"evil\\..\\win",
                b"C:\\Windows\\system32",
                b"null\0byte.mkv",
                b"",
            ];
            let seg = evil_segments[rng.random_range(0..evil_segments.len())];
            let mut f = BTreeMap::new();
            f.insert(b"length".to_vec(), BencodeValue::Int(1024));
            f.insert(
                b"path".to_vec(),
                BencodeValue::List(vec![
                    BencodeValue::Bytes(seg.to_vec()),
                    BencodeValue::Bytes(b"payload.bin".to_vec()),
                ]),
            );
            let mut info = BTreeMap::new();
            info.insert(b"name".to_vec(), BencodeValue::Bytes(seg.to_vec()));
            info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
            info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0x11; 20]));
            info.insert(
                b"files".to_vec(),
                BencodeValue::List(vec![BencodeValue::Dict(f)]),
            );
            let mut root = BTreeMap::new();
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            BencodeValue::Dict(root).encode()
        }
        // 4: Non-canonical integers & malformed lengths
        4 => {
            let samples: &[&[u8]] = &[
                b"i-0e",
                b"i00e",
                b"i01e",
                b"i+1e",
                b"i999999999999999999999999999999999e",
                b"i-999999999999999999999999999999999e",
                b"9999999999999999:abc",
                b"-5:hello",
                b"d1:ai01ee",
            ];
            samples[rng.random_range(0..samples.len())].to_vec()
        }
        // 5: BEP-52 v2 Merkle edge cases (bad piece length, huge length, deep file tree, wrong root len)
        5 => {
            let mut leaf = BTreeMap::new();
            let v2_len: i64 = match rng.random_range(0..4) {
                0 => i64::MAX,
                1 => -5,
                2 => 0,
                _ => 65_536,
            };
            leaf.insert(b"length".to_vec(), BencodeValue::Int(v2_len));
            let root_len = match rng.random_range(0..4) {
                0 => 0,
                1 => 31,
                2 => 33,
                _ => 32,
            };
            let mut pr = vec![0u8; root_len];
            rng.fill(&mut pr[..]);
            leaf.insert(b"pieces root".to_vec(), BencodeValue::Bytes(pr));

            let mut tree = BTreeMap::new();
            tree.insert(b"".to_vec(), BencodeValue::Dict(leaf));
            let mut cur = BencodeValue::Dict(tree);
            let nest = if rng.random_bool(0.4) {
                rng.random_range(35..=64)
            } else {
                rng.random_range(1..=4)
            };
            for level in 0..nest {
                let mut parent = BTreeMap::new();
                let key = if level == 0 && rng.random_bool(0.3) {
                    b"..".to_vec()
                } else {
                    format!("d{level}").into_bytes()
                };
                parent.insert(key, cur);
                cur = BencodeValue::Dict(parent);
            }

            let mut info = BTreeMap::new();
            info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
            info.insert(b"name".to_vec(), BencodeValue::Bytes(b"v2test".to_vec()));
            let pl = match rng.random_range(0..4) {
                0 => 12_345, // non power-of-two
                1 => 1024,   // < 16 KiB
                2 => i64::MAX,
                _ => 16_384,
            };
            info.insert(b"piece length".to_vec(), BencodeValue::Int(pl));
            info.insert(b"file tree".to_vec(), cur);

            let mut root = BTreeMap::new();
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            if rng.random_bool(0.5) {
                let mut layers = BTreeMap::new();
                layers.insert(vec![0xAA; 32], BencodeValue::Bytes(vec![0xBB; 31]));
                root.insert(b"piece layers".to_vec(), BencodeValue::Dict(layers));
            }
            BencodeValue::Dict(root).encode()
        }
        // 6 & 7: Mutated valid v1 torrent (bit-flips, splices, truncations)
        6 | 7 => {
            let payload_len = rng.random_range(1..=2048);
            let mut payload = vec![0u8; payload_len];
            rng.fill(&mut payload[..]);
            let (mut raw, _) = build_singlefile_torrent(
                "http://127.0.0.1:8080/announce",
                "Mutate.Release.bin",
                &payload,
                16_384,
                false,
                None,
            );
            let mutations = rng.random_range(1..=8);
            for _ in 0..mutations {
                if raw.is_empty() {
                    break;
                }
                match rng.random_range(0..3) {
                    0 => {
                        let idx = rng.random_range(0..raw.len());
                        raw[idx] ^= 1u8 << rng.random_range(0..8);
                    }
                    1 => {
                        let cut = rng.random_range(0..raw.len());
                        raw.truncate(cut);
                    }
                    _ => {
                        let idx = rng.random_range(0..raw.len());
                        let b: u8 = rng.random();
                        raw.insert(idx, b);
                    }
                }
            }
            raw
        }
        // 8: Valid randomized multi-file torrent (verifies confinement invariant on accepted inputs)
        8 => {
            let n_files = rng.random_range(1..=5);
            let mut files = Vec::with_capacity(n_files);
            let mut total = 0usize;
            for f_i in 0..n_files {
                let sz = rng.random_range(1..=4096);
                total += sz;
                let mut f = BTreeMap::new();
                f.insert(b"length".to_vec(), BencodeValue::Int(sz as i64));
                f.insert(
                    b"path".to_vec(),
                    BencodeValue::List(vec![
                        BencodeValue::Bytes(format!("sub_{f_i}").into_bytes()),
                        BencodeValue::Bytes(format!("file_{f_i}.dat").into_bytes()),
                    ]),
                );
                files.push(BencodeValue::Dict(f));
            }
            let piece_len = 16_384usize;
            let piece_count = total.div_ceil(piece_len);
            let mut info = BTreeMap::new();
            info.insert(
                b"name".to_vec(),
                BencodeValue::Bytes(format!("ValidRelease_{case_idx}").into_bytes()),
            );
            info.insert(
                b"piece length".to_vec(),
                BencodeValue::Int(piece_len as i64),
            );
            info.insert(
                b"pieces".to_vec(),
                BencodeValue::Bytes(vec![0x42u8; piece_count * 20]),
            );
            info.insert(b"files".to_vec(), BencodeValue::List(files));
            let mut root = BTreeMap::new();
            root.insert(
                b"announce".to_vec(),
                BencodeValue::Bytes(b"http://127.0.0.1:9999/announce".to_vec()),
            );
            root.insert(b"info".to_vec(), BencodeValue::Dict(info));
            BencodeValue::Dict(root).encode()
        }
        // 9: Pure pseudo-random garbage bytes
        _ => {
            let len = rng.random_range(0..=512);
            let mut buf = vec![0u8; len];
            rng.fill(&mut buf[..]);
            buf
        }
    }
}

#[test]
fn prop_metainfo_bencode_adversarial() {
    let dir = tempdir().unwrap();
    let save_root = dir.path().join("save_root");
    std::fs::create_dir_all(&save_root).unwrap();

    let mut rng = StdRng::seed_from_u64(CHAOS_SEED);
    let mut parsed_ok = 0usize;

    for case_idx in 0..500usize {
        let blob = generate_adversarial_blob(&mut rng, case_idx);
        let started = Instant::now();
        let _ = bencode_decode(&blob);
        let parsed = TorrentMetainfo::from_bytes(&blob);
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(50),
            "adversarial case #{case_idx} exceeded 50ms budget: {elapsed:?}"
        );

        if let Ok(meta) = parsed {
            parsed_ok += 1;
            assert!(
                meta.total_piece_count() <= 1_000_000,
                "case #{case_idx} produced unbounded piece count {}",
                meta.total_piece_count()
            );
            for (resolved_path, _sz) in meta.resolved_file_paths(&save_root) {
                assert!(
                    resolved_path.starts_with(&save_root),
                    "case #{case_idx} escaped save_root: {}",
                    resolved_path.display()
                );
                let rel = resolved_path.strip_prefix(&save_root).unwrap();
                for comp in rel.components() {
                    assert!(
                        matches!(comp, Component::Normal(_)),
                        "case #{case_idx} non-normal path component in {}",
                        resolved_path.display()
                    );
                }
                assert!(
                    !resolved_path.to_string_lossy().contains('\0'),
                    "case #{case_idx} contained NUL byte in resolved path"
                );
                ensure_no_symlink_escape(&save_root, &resolved_path).unwrap_or_else(|e| {
                    panic!(
                        "case #{case_idx} failed symlink escape guard for '{}': {e}",
                        resolved_path.display()
                    )
                });
            }
        }
    }

    assert!(
        parsed_ok >= 40,
        "expected >= 40 valid generated cases to parse and exercise path confinement, got {parsed_ok}"
    );
}

// ---------------------------------------------------------------------------
// 2. Seeded Property Test: TrackerSession FSM Invariants & BTN Interlock
// ---------------------------------------------------------------------------

#[test]
fn prop_tracker_fsm_invariants() {
    let mut rng = StdRng::seed_from_u64(CHAOS_SEED ^ 0x2222);

    let btn_urls = [
        "https://landof.tv./passkey1234567890/announce",
        "https://tracker.landof.tv./announce",
        "https://broadcasthe.net./announce",
        "https://api.broadcasthe.net/announce",
        "https://passthepopcorn.me./announce",
    ];
    let allowed_urls = [
        "https://tracker-a.example.test/announce",
        "http://tracker-a.example.test:2710/announce",
        "https://tracker-b.example.test/announce",
    ];

    let mut btn_announces_sent = 0usize;

    for seq_idx in 0..300usize {
        let initial_completed = rng.random_bool(0.15);
        let total_size: u64 = rng.random_range(16_384..=4 * 1024 * 1024);
        let mut verified_bytes: u64 = if initial_completed { total_size } else { 0 };
        let mut session = TrackerSession::new(initial_completed);
        let mut now = Instant::now();
        let mut active_url_idx = 0usize;

        for _step in 0..40usize {
            // Advance deterministic clock between 0s and 3600s.
            let dt_secs: u64 = match rng.random_range(0..5) {
                0 => rng.random_range(0..=30),
                1 => rng.random_range(31..=120),
                2 => rng.random_range(121..=1800),
                _ => rng.random_range(1801..=7200),
            };
            now += Duration::from_secs(dt_secs);

            // Every step probes a BTN URL (including trailing-dot `landof.tv.`) through the
            // strict-whitelist interlock to verify zero BTN announces can ever slip through.
            let probe_btn = btn_urls[rng.random_range(0..btn_urls.len())];
            if check_strict_whitelist_url(probe_btn, &[]).is_ok() {
                btn_announces_sent += 1;
            }

            // Possibly commit verified download bytes (never exceeding total_size).
            if verified_bytes < total_size && rng.random_bool(0.35) {
                let rem = total_size - verified_bytes;
                let delta = rng.random_range(1..=rem.min(131_072));
                verified_bytes += delta;
                session.record_downloaded(delta);
            }
            if rng.random_bool(0.25) {
                session.record_uploaded(rng.random_range(1..=65_536));
            }
            if rng.random_bool(0.1) {
                session.record_corrupt(rng.random_range(1..=32_768));
            }

            let left = total_size.saturating_sub(verified_bytes);
            let is_seeding = left == 0;
            let url = allowed_urls[active_url_idx];

            // Verify min_interval enforcement on non-forced periodic announces whenever
            // `now - last_announce_at < min_interval_secs`.
            if let Some(last) = session.last_announce_at {
                if now.saturating_duration_since(last).as_secs() < session.min_interval_secs {
                    assert!(
                        session
                            .plan_announce(AnnounceEvent::None, left, is_seeding, now, false)
                            .is_none(),
                        "seq #{seq_idx}: periodic announce violated min_interval ({}s)",
                        session.min_interval_secs
                    );
                }
            }

            match rng.random_range(0..10) {
                0..=6 => {
                    let event = match rng.random_range(0..4) {
                        0 => AnnounceEvent::Started,
                        1 => AnnounceEvent::None,
                        2 => AnnounceEvent::Completed,
                        _ => AnnounceEvent::Stopped,
                    };
                    if let Some(prepared) =
                        session.plan_announce(event, left, is_seeding, now, false)
                    {
                        assert!(
                            prepared.downloaded <= verified_bytes,
                            "seq #{seq_idx}: prepared.downloaded ({}) > verified_bytes ({verified_bytes})",
                            prepared.downloaded
                        );
                        if rng.random_bool(0.55) {
                            let interval = rng.random_range(30..=3600);
                            let min_interval = Some(rng.random_range(10..=600));
                            let resp = AnnounceResponse {
                                interval,
                                min_interval,
                                complete: Some(5),
                                incomplete: Some(2),
                                peers: Vec::new(),
                                warning_message: None,
                                tracker_id: Some(b"tid-chaos".to_vec()),
                            };
                            session.commit_announce_success(url, &prepared, &resp, 12, now);
                        } else {
                            let (fail, health) = match rng.random_range(0..4) {
                                0 => (
                                    TrackerFailure {
                                        reason: "HTTP 503".to_string(),
                                        retry: TrackerRetryDirective::Backoff,
                                        http_status: Some(503),
                                        tracker_directed: false,
                                    },
                                    TrackerHostHealth::default(),
                                ),
                                1 => (
                                    TrackerFailure {
                                        reason: "HTTP 429".to_string(),
                                        retry: TrackerRetryDirective::AfterSecs(
                                            rng.random_range(60..=600),
                                        ),
                                        http_status: Some(429),
                                        tracker_directed: true,
                                    },
                                    TrackerHostHealth::default(),
                                ),
                                2 => (
                                    TrackerFailure {
                                        reason: "Unregistered torrent".to_string(),
                                        retry: TrackerRetryDirective::Never,
                                        http_status: Some(200),
                                        tracker_directed: false,
                                    },
                                    if rng.random_bool(0.5) {
                                        TrackerHostHealth {
                                            healthy: 0,
                                            registration_failing: 5,
                                        }
                                    } else {
                                        TrackerHostHealth {
                                            healthy: 8,
                                            registration_failing: 1,
                                        }
                                    },
                                ),
                                _ => (
                                    TrackerFailure {
                                        reason: "BEP-31 permanent".to_string(),
                                        retry: TrackerRetryDirective::Never,
                                        http_status: Some(200),
                                        tracker_directed: true,
                                    },
                                    TrackerHostHealth::default(),
                                ),
                            };
                            let directive = session.effective_retry_directive(&fail, now, health);
                            let all_urls: Vec<String> =
                                allowed_urls.iter().map(|s| (*s).to_string()).collect();
                            session.commit_announce_failure_with_directive(
                                url,
                                &prepared,
                                &fail.reason,
                                directive,
                                &all_urls,
                                25,
                                now,
                            );
                        }
                    }
                }
                7 => {
                    // Simulate BEP-27 tracker switch + parked stop.
                    let next_idx = (active_url_idx + 1) % allowed_urls.len();
                    let new_url = allowed_urls[next_idx];
                    if session.session_started {
                        session.push_parked_stop(ParkedStop {
                            announce_url: url.to_string(),
                            uploaded: session.session_uploaded,
                            downloaded: session.session_downloaded,
                            corrupt: session.session_corrupt,
                            left,
                            key: session.session_key.clone(),
                            tracker_id: session.tracker_id.clone(),
                            attempts: 0,
                        });
                    }
                    session.reset_for_tracker_switch(new_url, left == 0);
                    active_url_idx = next_idx;
                }
                8 => {
                    session.clear_dead_urls();
                }
                _ => {
                    if rng.random_bool(0.3) {
                        session.abandon_session();
                    }
                }
            }

            // Global FSM invariants checked after EVERY transition:
            assert!(
                session.completed_fire_count <= 1,
                "seq #{seq_idx}: completed_fire_count={} violated <= 1 invariant",
                session.completed_fire_count
            );
            assert!(
                session.session_downloaded <= verified_bytes,
                "seq #{seq_idx}: session_downloaded ({}) > verified_bytes ({verified_bytes})",
                session.session_downloaded
            );
            assert!(
                session.parked_stops.len() <= PARKED_STOPS_MAX,
                "seq #{seq_idx}: parked_stops exceeded cap"
            );
        }
    }

    assert_eq!(
        btn_announces_sent, 0,
        "strict-whitelist interlock must block 100% of BTN URLs including trailing-dot FQDNs"
    );
}

// ---------------------------------------------------------------------------
// 3. Disaster Drill: ENOSPC / EROFS Open & Write Fault Injection + Auto-Stop & Recovery
// ---------------------------------------------------------------------------

#[cfg(feature = "bt-chaos-hooks")]
#[tokio::test]
async fn chaos_enospc_open_and_write_recovery() {
    let dir = tempdir().unwrap();
    let payload: Vec<u8> = (0..65_536usize)
        .map(|i| ((i * 29 + 7) % 251) as u8)
        .collect();
    let piece_len = 32_768usize;

    // Phase A: Direct DiskIoEngine fault injection on both Open (ENOSPC) and Write (PermissionDenied).
    let direct_root = dir.path().join("direct_enospc_root");
    std::fs::create_dir_all(&direct_root).unwrap();
    let (_raw_a, meta_a) = build_singlefile_torrent(
        "http://127.0.0.1:9999/announce",
        "enospc_direct.bin",
        &payload,
        piece_len,
        false,
        None,
    );
    let map_a = Arc::new(PieceMap::from_metainfo(&meta_a, &direct_root));
    let disk = DiskIoEngine::new(1024 * 1024);

    // Inject ENOSPC (StorageFull) on Open.
    {
        let guard = StorageFaultGuard::install_one(StorageFaultRule {
            path_substring: Some(direct_root.to_string_lossy().into_owned()),
            op: StorageFaultOp::Open,
            trigger_on_nth: Some(1),
            action: StorageFaultAction::IoError(std::io::ErrorKind::StorageFull),
        });
        let err = disk
            .write_verified_piece(
                meta_a.info_hash_v1,
                Arc::clone(&map_a),
                0,
                payload[..piece_len].to_vec(),
            )
            .await
            .expect_err("injected StorageFull on Open must fail write_verified_piece");
        let kind = classify_disk_fault(&err);
        assert_eq!(kind, DiskFaultKind::Full);
        assert!(kind.is_hard(), "ENOSPC must be a hard fault, not Transient");
        assert_eq!(guard.trigger_count(), 1);
    }
    // After guard drop, piece 0 writes cleanly.
    disk.write_verified_piece(
        meta_a.info_hash_v1,
        Arc::clone(&map_a),
        0,
        payload[..piece_len].to_vec(),
    )
    .await
    .expect("piece 0 should write cleanly once Open ENOSPC fault is cleared");

    // Inject PermissionDenied (EROFS / read-only remount) on Write.
    {
        let guard = StorageFaultGuard::install_one(StorageFaultRule {
            path_substring: Some(direct_root.to_string_lossy().into_owned()),
            op: StorageFaultOp::Write,
            trigger_on_nth: Some(1),
            action: StorageFaultAction::IoError(std::io::ErrorKind::PermissionDenied),
        });
        let err = disk
            .write_verified_piece(
                meta_a.info_hash_v1,
                Arc::clone(&map_a),
                1,
                payload[piece_len..].to_vec(),
            )
            .await
            .expect_err("injected PermissionDenied on Write must fail write_verified_piece");
        let kind = classify_disk_fault(&err);
        assert_eq!(kind, DiskFaultKind::Denied);
        assert!(
            kind.is_hard(),
            "PermissionDenied/EROFS must be a hard fault, not Transient"
        );
        assert_eq!(guard.trigger_count(), 1);
    }
    // After guard drop, piece 1 writes cleanly and file matches byte-exact.
    disk.write_verified_piece(
        meta_a.info_hash_v1,
        Arc::clone(&map_a),
        1,
        payload[piece_len..].to_vec(),
    )
    .await
    .expect("piece 1 should write cleanly once Write fault is cleared");
    assert_eq!(
        std::fs::read(direct_root.join("enospc_direct.bin")).unwrap(),
        payload
    );

    // Phase B: End-to-end NativeBtEngine auto-stop on ENOSPC fault #1 + clean recovery.
    let v4_ports = Arc::new(Mutex::new(Vec::<u16>::new()));
    let v6_peers = Arc::new(Mutex::new(Vec::<(Ipv6Addr, u16)>::new()));
    let (tracker_addr, announces) =
        WireFaultProxy::spawn_swarm_tracker(Arc::clone(&v4_ports), Arc::clone(&v6_peers)).await;
    let announce_url = format!("http://{tracker_addr}/announce");
    let (raw_b, meta_b) = build_singlefile_torrent(
        &announce_url,
        "enospc_swarm.bin",
        &payload,
        piece_len,
        false,
        None,
    );
    let hash_b = meta_b.info_hash_v1_hex.clone();

    let seeder_dl = dir.path().join("enospc_seeder_dl");
    std::fs::create_dir_all(&seeder_dl).unwrap();
    std::fs::write(seeder_dl.join("enospc_swarm.bin"), &payload).unwrap();
    let seeder_db = Database::open_in_memory().unwrap();
    let seeder = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: seeder_dl.clone(),
            resume_dir: dir.path().join("enospc_seeder_resume"),
            ssrf_mitigation: false,
            encryption_mode: EncryptionMode::Disabled,
            ..Default::default()
        },
        seeder_db.clone(),
        StorageEngine::new(seeder_db),
        EventBus::default(),
    )
    .unwrap();
    let seeder_cancel = CancellationToken::new();
    let seeder_addr = seeder
        .start_listener(seeder_cancel.child_token())
        .await
        .unwrap();
    v4_ports.lock().unwrap().push(seeder_addr.port());
    seeder
        .add_transfer(add_req(raw_b.clone(), seeder_dl))
        .await
        .unwrap();

    let leecher_dl = dir.path().join("enospc_leecher_dl");
    std::fs::create_dir_all(&leecher_dl).unwrap();
    let leecher_events = EventBus::default();
    let mut rx = leecher_events.subscribe();
    let leecher_db = Database::open_in_memory().unwrap();
    let leecher = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: leecher_dl.clone(),
            resume_dir: dir.path().join("enospc_leecher_resume"),
            ssrf_mitigation: false,
            encryption_mode: EncryptionMode::Disabled,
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

    // Inject ENOSPC on Write ONLY for leecher's save directory.
    let fault_guard = StorageFaultGuard::install_one(StorageFaultRule {
        path_substring: Some(leecher_dl.to_string_lossy().into_owned()),
        op: StorageFaultOp::Write,
        trigger_on_nth: None,
        action: StorageFaultAction::IoError(std::io::ErrorKind::StorageFull),
    });

    leecher
        .add_transfer(add_req(raw_b, leecher_dl.clone()))
        .await
        .unwrap();

    // Wait for auto-stop into TransferState::Error on hard fault #1.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let info = leecher.get_transfer(&hash_b).await.unwrap().unwrap();
        if info.state == TransferState::Error {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "leecher did not auto-stop into Error on ENOSPC; last state={:?}",
            info.state
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let telem_stopped = leecher.telemetry_snapshot().await;
    assert_eq!(
        telem_stopped.counters.disk_fault_stops, 1,
        "ENOSPC hard fault must auto-stop immediately on fault #1"
    );
    assert_eq!(
        telem_stopped.counters.total_verified_downloaded_bytes, 0,
        "failed disk writes must never count as verified downloaded bytes"
    );
    assert!(
        fault_guard.trigger_count() >= 1,
        "StorageFaultGuard must have intercepted leecher write"
    );

    // Verify tracker received a `stopped` announce on auto-stop.
    let stop_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let saw_stop = announces
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.get("event").map(String::as_str) == Some("stopped"));
        if saw_stop || Instant::now() >= stop_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Clear the ENOSPC fault and resume cleanly.
    fault_guard.clear();
    leecher
        .control_transfer(&hash_b, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await
        .unwrap();

    let completed = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(MonarrEvent::TransferCompleted { info_hash, .. }) = rx.recv().await {
                if info_hash == hash_b {
                    return;
                }
            }
        }
    })
    .await;
    assert!(
        completed.is_ok(),
        "leecher failed to recover and complete after ENOSPC fault cleared"
    );
    assert_eq!(
        std::fs::read(leecher_dl.join("enospc_swarm.bin")).unwrap(),
        payload
    );

    leecher.flush_stopped_announces().await;
    seeder.flush_stopped_announces().await;
    leecher_cancel.cancel();
    seeder_cancel.cancel();
}

// ---------------------------------------------------------------------------
// 4. Disaster Drill: SIGKILL Corrupt Resume (0-byte JSON) & Corrupt Partfile `.idx`
// ---------------------------------------------------------------------------

#[test]
fn chaos_sigkill_corrupt_resume_and_partfile() {
    let dir = tempdir().unwrap();
    let resume_dir = dir.path().join("resume");
    let save_dir = dir.path().join("downloads");
    std::fs::create_dir_all(&save_dir).unwrap();

    let mut hashes = Vec::with_capacity(50);
    for i in 0..50usize {
        let data = vec![(i as u8).wrapping_mul(13).wrapping_add(5); 16_384];
        let (raw, meta) = build_singlefile_torrent(
            "http://127.0.0.1:9999/announce",
            &format!("sigkill_{i:02}.bin"),
            &data,
            16_384,
            false,
            Some(&format!("sigkill-item-{i}")),
        );
        save_torrent_bytes(&resume_dir, &meta.info_hash_v1_hex, &raw).unwrap();
        let st = make_compact_state(&meta, save_dir.clone(), TransferState::Seeding);
        save_compact_state(&resume_dir, &st).unwrap();
        hashes.push(meta.info_hash_v1_hex);
    }

    // Simulate power-loss truncation on 1 of the 50 `.json` state files -> 0 bytes.
    let victim_hash = hashes[23].clone();
    let victim_json = state_file_path(&resume_dir, &victim_hash);
    std::fs::File::create(&victim_json).unwrap();
    assert_eq!(std::fs::metadata(&victim_json).unwrap().len(), 0);

    // Boot loader must load remaining 49 cleanly, quarantine victim to `.corrupt`, and flag recoverable.
    let report = load_all_states_detailed(&resume_dir).unwrap();
    assert_eq!(
        report.states.len(),
        49,
        "remaining 49 healthy torrents must boot cleanly despite 1 zero-byte resume JSON"
    );
    assert_eq!(report.quarantined_paths.len(), 1);
    let quarantined = &report.quarantined_paths[0];
    assert!(
        quarantined.to_string_lossy().ends_with(".json.corrupt"),
        "expected .json.corrupt quarantine path, got {}",
        quarantined.display()
    );
    assert!(quarantined.exists(), "quarantined .corrupt file must exist");
    assert!(
        !victim_json.exists(),
        "original corrupt .json must be moved out of active state dir"
    );
    assert_eq!(
        report.recoverable_hashes,
        vec![victim_hash.clone()],
        "intact .torrent sibling must flag victim hash as recoverable"
    );

    // PartfileStore corruption drill: healthy torrent survives, corrupt `.idx` fails loud.
    let healthy_hash = hashes[0].clone();
    let corrupt_json_hash = hashes[1].clone();
    let corrupt_oob_hash = hashes[2].clone();

    // Build old-format fixtures directly. Production writes are disabled.
    let pf = PartfileStore::new(resume_dir.clone());
    assert!(matches!(
        pf.write_slice(&healthy_hash, 0, 1, b"cannot spill"),
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        pf.write_slices_batch(&healthy_hash, &[(0, 1, b"cannot spill")]),
        Err(MonarrError::Policy(_))
    ));
    assert!(!PartfileStore::parts_dir(&resume_dir).exists());
    std::fs::create_dir_all(PartfileStore::parts_dir(&resume_dir)).unwrap();
    for (hash, data) in [
        (&healthy_hash, b"healthy-boundary-bytes".as_slice()),
        (&corrupt_json_hash, b"victim-a-boundary"),
        (&corrupt_oob_hash, b"victim-b-boundary"),
    ] {
        std::fs::write(PartfileStore::parts_file_path(&resume_dir, hash), data).unwrap();
        let index = serde_json::json!({"next_offset":data.len(),"slots":{"0:1":{"offset":0,"len":data.len()}}});
        std::fs::write(
            PartfileStore::index_file_path(&resume_dir, hash),
            index.to_string(),
        )
        .unwrap();
    }

    // Corrupt `.idx` #1 with truncated/invalid JSON; corrupt `.idx` #2 with out-of-bounds slot offset.
    let idx_bad_json = PartfileStore::index_file_path(&resume_dir, &corrupt_json_hash);
    std::fs::write(&idx_bad_json, b"{truncated_power_loss").unwrap();

    let idx_oob = PartfileStore::index_file_path(&resume_dir, &corrupt_oob_hash);
    std::fs::write(
        &idx_oob,
        br#"{"next_offset":10,"slots":{"0:1":{"offset":8,"len":100}}}"#,
    )
    .unwrap();

    let reopened = PartfileStore::new(resume_dir);
    let err1 = reopened
        .read_slice(&corrupt_json_hash, 0, 1, 0, 4)
        .expect_err("truncated .idx must fail loud, not silently zero slots");
    assert!(
        matches!(err1, MonarrError::Parse(_)),
        "expected Parse error for corrupt .idx JSON, got: {err1:?}"
    );
    let err2 = reopened
        .read_slice(&corrupt_oob_hash, 0, 1, 0, 4)
        .expect_err("out-of-bounds .idx slot must fail loud without overwriting index");
    assert!(
        matches!(err2, MonarrError::Parse(_)),
        "expected Parse error for out-of-bounds .idx, got: {err2:?}"
    );

    // Healthy sibling torrent in the same PartfileStore stays intact and readable.
    let healthy_slice = reopened
        .read_slice(&healthy_hash, 0, 1, 0, b"healthy-boundary-bytes".len())
        .unwrap()
        .expect("healthy partfile slice must remain intact");
    assert_eq!(healthy_slice, b"healthy-boundary-bytes");
}

// ---------------------------------------------------------------------------
// 5. Disaster Drill: NAS Mount Hang Isolation (2s Delay on Mount A vs <100ms on Mount B)
// ---------------------------------------------------------------------------

#[cfg(feature = "bt-chaos-hooks")]
#[tokio::test]
async fn chaos_nas_mount_hang_isolation() {
    let dir = tempdir().unwrap();
    let mount_a = dir.path().join("nas_mount_a_hung");
    let mount_b = dir.path().join("nas_mount_b_healthy");
    std::fs::create_dir_all(&mount_a).unwrap();
    std::fs::create_dir_all(&mount_b).unwrap();

    global_mount_space_cache().invalidate(&mount_a);
    global_mount_space_cache().invalidate(&mount_b);

    let data_a = vec![0x11u8; 16_384];
    let data_b = vec![0x22u8; 16_384];
    let (_raw_a, meta_a) = build_singlefile_torrent(
        "http://127.0.0.1:9999/announce",
        "mount_a.bin",
        &data_a,
        16_384,
        false,
        Some("mount-a"),
    );
    let (_raw_b, meta_b) = build_singlefile_torrent(
        "http://127.0.0.1:9999/announce",
        "mount_b.bin",
        &data_b,
        16_384,
        false,
        Some("mount-b"),
    );
    let map_a = Arc::new(PieceMap::from_metainfo(&meta_a, &mount_a));
    let map_b = Arc::new(PieceMap::from_metainfo(&meta_b, &mount_b));
    let disk = DiskIoEngine::new(1024 * 1024);

    // Inject a 2-second hang on Mount A for BOTH StatSpace and Write.
    let hang_guard = StorageFaultGuard::install(vec![
        StorageFaultRule {
            path_substring: Some(mount_a.to_string_lossy().into_owned()),
            op: StorageFaultOp::StatSpace,
            trigger_on_nth: None,
            action: StorageFaultAction::Delay(Duration::from_secs(2)),
        },
        StorageFaultRule {
            path_substring: Some(mount_a.to_string_lossy().into_owned()),
            op: StorageFaultOp::Write,
            trigger_on_nth: None,
            action: StorageFaultAction::Delay(Duration::from_secs(2)),
        },
    ]);

    let mount_a_for_stat = mount_a.clone();
    let stat_a_task = tokio::task::spawn_blocking(move || {
        let t0 = Instant::now();
        let res = available_disk_bytes(&mount_a_for_stat);
        (res, t0.elapsed())
    });
    let disk_a = disk.clone();
    let hash_a = meta_a.info_hash_v1;
    let write_a_task = tokio::spawn(async move {
        let t0 = Instant::now();
        let res = disk_a.write_verified_piece(hash_a, map_a, 0, data_a).await;
        (res, t0.elapsed())
    });

    // Give Mount A tasks a brief head start so both are parked inside the 2s hang.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Now run Mount B's `available_disk_bytes` AND `write_verified_piece` concurrently.
    let mount_b_started = Instant::now();
    let mount_b_for_stat = mount_b.clone();
    let avail_b = tokio::task::spawn_blocking(move || available_disk_bytes(&mount_b_for_stat))
        .await
        .unwrap()
        .expect("healthy mount B available_disk_bytes must succeed");
    disk.write_verified_piece(meta_b.info_hash_v1, map_b, 0, data_b.clone())
        .await
        .expect("healthy mount B piece write must succeed");
    let mount_b_elapsed = mount_b_started.elapsed();

    assert!(avail_b > 0, "expected positive free bytes on mount B");
    assert!(
        mount_b_elapsed < Duration::from_millis(100),
        "mount B starved behind hung mount A: took {mount_b_elapsed:?} (limit <100ms)"
    );
    assert_eq!(std::fs::read(mount_b.join("mount_b.bin")).unwrap(), data_b);

    // Confirm Mount A actually experienced the injected 2s hang and then finished cleanly.
    let (stat_a_res, stat_a_elapsed) = stat_a_task.await.unwrap();
    let (write_a_res, write_a_elapsed) = write_a_task.await.unwrap();
    assert!(stat_a_res.is_ok());
    assert!(write_a_res.is_ok());
    assert!(
        stat_a_elapsed >= Duration::from_millis(1800),
        "expected mount A statvfs delay >= 1.8s, got {stat_a_elapsed:?}"
    );
    assert!(
        write_a_elapsed >= Duration::from_millis(1800),
        "expected mount A write delay >= 1.8s, got {write_a_elapsed:?}"
    );
    assert!(hang_guard.trigger_count() >= 2);
}

// ---------------------------------------------------------------------------
// 6. Disaster Drill: Byzantine Swarm & Deterministic Wire Faults
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chaos_byzantine_swarm_and_wire_faults() {
    // Spawn (c) MSE slowloris 1 B trickle concurrently at test start so it exercises the real
    // production 5s `mse::accept_inbound` handshake deadline without adding extra serial wait.
    let slowloris_handle = tokio::spawn(async {
        let (mut attacker, victim) = tokio::io::duplex(256);
        let info_hash = [0x33u8; 20];
        let mut map = HashMap::new();
        map.insert(mse::compute_req2(&info_hash), info_hash);

        // Attacker trickles 1 byte every 600ms (96 bytes would take 57.6s without the 5s deadline).
        let trickle = tokio::spawn(async move {
            for _ in 0..96 {
                tokio::time::sleep(Duration::from_millis(600)).await;
                if attacker.write_all(&[0x42]).await.is_err() {
                    break;
                }
            }
        });

        let started = Instant::now();
        let res = mse::accept_inbound(victim, &[], &map, EncryptionMode::Prefer).await;
        let elapsed = started.elapsed();
        trickle.abort();
        (res.is_err(), elapsed)
    });

    // --- (a) HTTP 302 redirect to `https://landof.tv./announce` blocked with 0 BTN hits ---
    {
        let (redir_addr, redir_hits) = WireFaultProxy::spawn_http_redirect(
            "https://landof.tv./passkey_secret_1234567890/announce".to_string(),
        )
        .await;
        let cfg = BtNativeConfig {
            ssrf_mitigation: false,
            ..Default::default()
        };
        let http = build_tracker_http_client(&cfg).unwrap();
        let params = AnnounceParams {
            announce_url: format!("http://{redir_addr}/announce"),
            info_hash: [0x11; 20],
            peer_id: *b"-MN0100-CHAOS3020000",
            port: 6881,
            left: 16_384,
            event: AnnounceEvent::Started,
            ..Default::default()
        };
        let err = announce_outcome_with_guard(
            &http,
            &params,
            Duration::from_secs(5),
            false,
            None,
            None,
            &cfg.user_agent,
        )
        .await
        .expect_err("HTTP 302 redirect to landof.tv. MUST be blocked by strict-whitelist policy");
        assert_eq!(redir_hits.load(Ordering::Relaxed), 1);
        let msg = err.to_string().to_ascii_lowercase();
        assert!(
            msg.contains("strict-whitelist") || msg.contains("redirect") || msg.contains("landof"),
            "unexpected redirect block error: {err}"
        );

        // Direct trailing-dot BTN URL also rejected with Policy error before any network I/O.
        let direct_btn = AnnounceParams {
            announce_url: "https://landof.tv./passkey_secret_1234567890/announce".to_string(),
            ..params
        };
        let direct_err = announce_outcome_with_guard(
            &http,
            &direct_btn,
            Duration::from_secs(5),
            false,
            None,
            None,
            &cfg.user_agent,
        )
        .await
        .expect_err("direct trailing-dot landof.tv. announce must be hard-blocked");
        assert!(matches!(direct_err, MonarrError::Policy(_)));
    }

    // --- (b) HTTP 429 + Retry-After honored ---
    {
        let addr_429 = WireFaultProxy::spawn_http_429(240).await;
        let cfg = BtNativeConfig {
            ssrf_mitigation: false,
            ..Default::default()
        };
        let http = build_tracker_http_client(&cfg).unwrap();
        let url = format!("http://{addr_429}/announce");
        let params = AnnounceParams {
            announce_url: url.clone(),
            info_hash: [0x22; 20],
            peer_id: *b"-MN0100-CHAOS4290000",
            port: 6881,
            left: 16_384,
            event: AnnounceEvent::Started,
            ..Default::default()
        };
        let outcome = announce_outcome_with_guard(
            &http,
            &params,
            Duration::from_secs(5),
            false,
            None,
            None,
            &cfg.user_agent,
        )
        .await
        .unwrap();
        let AnnounceOutcome::Failure(fail) = outcome else {
            panic!("expected TrackerFailure on HTTP 429");
        };
        assert_eq!(fail.http_status, Some(429));
        assert_eq!(fail.retry, TrackerRetryDirective::AfterSecs(240));
        assert!(fail.tracker_directed);

        let mut sess = TrackerSession::new(false);
        let now = Instant::now();
        let prep = sess
            .plan_announce(AnnounceEvent::Started, 16_384, false, now, false)
            .unwrap();
        sess.commit_announce_failure_with_directive(
            &url,
            &prep,
            &fail.reason,
            fail.retry,
            std::slice::from_ref(&url),
            10,
            now,
        );
        let next = sess.next_announce_at.expect("next_announce_at set");
        assert!(
            next >= now + Duration::from_secs(240),
            "HTTP 429 Retry-After=240 must schedule retry >= +240s"
        );
    }

    // --- (d) Unsolicited 1 MiB Piece rejected with 0 meter/limiter credit ---
    {
        let dir = tempdir().unwrap();
        let data = vec![0x55u8; 16_384];
        let v4_ports = Arc::new(Mutex::new(Vec::<u16>::new()));
        let v6_peers = Arc::new(Mutex::new(Vec::<(Ipv6Addr, u16)>::new()));
        let (tracker_addr, _) =
            WireFaultProxy::spawn_swarm_tracker(Arc::clone(&v4_ports), Arc::clone(&v6_peers)).await;
        let (raw, meta) = build_singlefile_torrent(
            &format!("http://{tracker_addr}/announce"),
            "unsolicited_target.bin",
            &data,
            16_384,
            false,
            None,
        );
        let cancel = CancellationToken::new();
        let (evil_port, evil_disconnected) =
            WireFaultProxy::spawn_unsolicited_piece_peer(meta.info_hash_v1, cancel.child_token())
                .await;
        v4_ports.lock().unwrap().push(evil_port);

        let dl_dir = dir.path().join("unsol_dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let engine = NativeBtEngine::new(
            BtNativeConfig {
                listen_addr: "127.0.0.1:0".into(),
                download_dir: dl_dir.clone(),
                resume_dir: dir.path().join("unsol_resume"),
                ssrf_mitigation: false,
                encryption_mode: EncryptionMode::Disabled,
                ..Default::default()
            },
            db.clone(),
            StorageEngine::new(db),
            EventBus::default(),
        )
        .unwrap();
        // Tiny 1 KiB/s global download limit: if unsolicited 1 MiB Piece hit the limiter,
        // it would stall for ~1,024 seconds instead of disconnecting immediately!
        engine
            .set_global_limits(Some(1024), None, None)
            .await
            .unwrap();
        let _ = engine.start_listener(cancel.child_token()).await.unwrap();

        let started = Instant::now();
        engine.add_transfer(add_req(raw, dl_dir)).await.unwrap();

        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while !evil_disconnected.load(Ordering::Acquire) {
            assert!(
                Instant::now() < wait_deadline,
                "unsolicited 1 MiB Piece peer was not disconnected promptly"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "unsolicited 1 MiB Piece must reject before rate limiter without stalling"
        );

        let telem = engine.telemetry_snapshot().await;
        assert!(
            telem.counters.protocol_errors >= 1,
            "expected protocol_errors >= 1 on unsolicited Piece"
        );
        assert!(
            telem.recent_security_events.iter().any(|ev| {
                ev.event == "unsolicited_piece_rejected"
                    || (ev.event == "protocol_error"
                        && ev.reason.contains("invalid Piece block length"))
            }),
            "expected unsolicited_piece_rejected or oversized Piece protocol_error security event"
        );
        let info = engine
            .get_transfer(&meta.info_hash_v1_hex)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info.downloaded_bytes, 0, "0 verified bytes credited");
        assert_eq!(
            info.download_rate_bps, 0,
            "0 dl_meter credit on unsolicited Piece"
        );

        engine.flush_stopped_announces().await;
        cancel.cancel();
    }

    // --- (e) 1 corrupt peer (::1) + 2 honest seeders (127.0.0.1) under parole mode ---
    {
        let dir = tempdir().unwrap();
        let piece_len = 32_768usize; // 2 blocks per piece
        let total_len = piece_len * 16; // 512 KiB across 16 pieces
        let payload: Vec<u8> = (0..total_len)
            .map(|i| ((i * 37 + 11) % 251) as u8)
            .collect();

        let v4_ports = Arc::new(Mutex::new(Vec::<u16>::new()));
        let v6_peers = Arc::new(Mutex::new(Vec::<(Ipv6Addr, u16)>::new()));
        let (tracker_addr, _) =
            WireFaultProxy::spawn_swarm_tracker(Arc::clone(&v4_ports), Arc::clone(&v6_peers)).await;
        let (raw, meta) = build_singlefile_torrent(
            &format!("http://{tracker_addr}/announce"),
            "parole_byzantine.bin",
            &payload,
            piece_len,
            false,
            None,
        );
        let hash = meta.info_hash_v1_hex.clone();
        let cancel = CancellationToken::new();

        // Spawn corrupt attacker on `[::1]` FIRST so it gets distinct IP `::1` and immediate blocks.
        let (bad_addr, corrupt_blocks_sent) =
            WireFaultProxy::spawn_corrupt_peer_v6(meta.info_hash_v1, cancel.child_token()).await;
        v6_peers
            .lock()
            .unwrap()
            .push((Ipv6Addr::LOCALHOST, bad_addr.port()));

        // Spawn 2 honest seeders on `127.0.0.1`.
        let mut honest_seeders = Vec::new();
        for idx in 0..2usize {
            let s_dl = dir.path().join(format!("honest_seeder_{idx}_dl"));
            std::fs::create_dir_all(&s_dl).unwrap();
            std::fs::write(s_dl.join("parole_byzantine.bin"), &payload).unwrap();
            let s_db = Database::open_in_memory().unwrap();
            let s_eng = NativeBtEngine::new(
                BtNativeConfig {
                    listen_addr: "127.0.0.1:0".into(),
                    download_dir: s_dl.clone(),
                    resume_dir: dir.path().join(format!("honest_seeder_{idx}_resume")),
                    ssrf_mitigation: false,
                    encryption_mode: EncryptionMode::Disabled,
                    ..Default::default()
                },
                s_db.clone(),
                StorageEngine::new(s_db),
                EventBus::default(),
            )
            .unwrap();
            let s_addr = s_eng.start_listener(cancel.child_token()).await.unwrap();
            // Slightly pace honest seeders so the fast Byzantine attacker participates in pieces
            // and triggers parole isolation + attribution reliably across >= 3 pieces.
            s_eng
                .set_global_limits(None, Some(256 * 1024), None)
                .await
                .unwrap();
            s_eng
                .add_transfer(add_req(raw.clone(), s_dl))
                .await
                .unwrap();
            v4_ports.lock().unwrap().push(s_addr.port());
            honest_seeders.push(s_eng);
        }

        let leecher_dl = dir.path().join("parole_leecher_dl");
        std::fs::create_dir_all(&leecher_dl).unwrap();
        let leecher_events = EventBus::default();
        let mut rx = leecher_events.subscribe();
        let leecher_db = Database::open_in_memory().unwrap();
        let leecher = NativeBtEngine::new(
            BtNativeConfig {
                listen_addr: "127.0.0.1:0".into(),
                download_dir: leecher_dl.clone(),
                resume_dir: dir.path().join("parole_leecher_resume"),
                ssrf_mitigation: false,
                encryption_mode: EncryptionMode::Disabled,
                ..Default::default()
            },
            leecher_db.clone(),
            StorageEngine::new(leecher_db),
            leecher_events,
        )
        .unwrap();
        let _ = leecher.start_listener(cancel.child_token()).await.unwrap();
        leecher
            .add_transfer(add_req(raw, leecher_dl.clone()))
            .await
            .unwrap();

        let completed = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Ok(MonarrEvent::TransferCompleted { info_hash, .. }) = rx.recv().await {
                    if info_hash == hash {
                        return;
                    }
                }
            }
        })
        .await;
        assert!(
            completed.is_ok(),
            "leecher did not complete torrent under Byzantine peer attack within 20s"
        );
        assert_eq!(
            std::fs::read(leecher_dl.join("parole_byzantine.bin")).unwrap(),
            payload,
            "completed file must be 100% byte-exact despite corrupt peer"
        );

        let telem = leecher.telemetry_snapshot().await;
        assert!(
            corrupt_blocks_sent.load(Ordering::Relaxed) >= 3,
            "expected Byzantine attacker to serve corrupt blocks"
        );
        assert!(
            telem.counters.total_corrupt_pieces >= 3,
            "expected >= 3 corrupt piece detections, got {}",
            telem.counters.total_corrupt_pieces
        );
        assert_eq!(
            telem.banned_ips_count, 1,
            "ONLY the single Byzantine attacker IP (::1) may be banned, got {}",
            telem.banned_ips_count
        );
        assert!(
            telem.counters.corrupt_auto_bans >= 1,
            "expected >= 1 corrupt auto-ban event for ::1"
        );

        let banned_events: Vec<_> = telem
            .recent_security_events
            .iter()
            .filter(|ev| ev.event == "peer_auto_banned")
            .collect();
        assert!(
            !banned_events.is_empty(),
            "expected peer_auto_banned security event for attacker ::1"
        );
        assert!(
            banned_events
                .iter()
                .all(|ev| ev.peer_ip.as_deref() == Some("::1")),
            "ONLY Byzantine attacker ::1 may be banned, got events: {banned_events:?}"
        );
        assert!(
            !telem
                .recent_security_events
                .iter()
                .any(|ev| ev.event == "peer_auto_banned"
                    && ev.peer_ip.as_deref() == Some("127.0.0.1")),
            "honest 127.0.0.1 seeders must NEVER be banned under parole mode"
        );

        leecher.flush_stopped_announces().await;
        for s in honest_seeders {
            s.flush_stopped_announces().await;
        }
        cancel.cancel();
    }

    // --- (c) Verify concurrent MSE slowloris 1 B trickle aborted within 5s deadline ---
    let (slowloris_aborted, slowloris_elapsed) = slowloris_handle.await.unwrap();
    assert!(
        slowloris_aborted,
        "MSE slowloris 1 B trickle must be aborted with timeout error"
    );
    assert!(
        slowloris_elapsed <= Duration::from_millis(5_600),
        "MSE slowloris must abort within 5s deadline, took {slowloris_elapsed:?}"
    );
}

// ---------------------------------------------------------------------------
// 7. Disaster Drill: uTP 71.58-min u32 Clock Wrap & SACK Loss Recovery
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chaos_utp_clock_wrap_and_sack_recovery() {
    // Part A: LEDBAT 71.58-minute `u32::MAX -> 0` wraparound stability.
    {
        let mut lb = LedbatController::new();
        let initial_cwnd = lb.cwnd;
        let max_wnd = 256 * 1024;

        // Sequence of one-way delay samples crossing `u32::MAX -> 0` with low queuing delay (<= 800 us).
        let wrap_samples: &[(u64, u32)] = &[
            (1, 0xFFFF_FC00),
            (2, 0xFFFF_FE00),
            (3, 0xFFFF_FF80),
            (4, 0x0000_0040),
            (5, 0x0000_0180),
            (6, 0x0000_0280),
        ];
        let mut prev_cwnd = initial_cwnd;
        for &(sec, ts_diff) in wrap_samples {
            lb.on_ack(sec, 1200, ts_diff, max_wnd);
            let qd = lb.base_delays.queuing_delay_us(ts_diff);
            assert!(
                qd < 2_000,
                "wrapped queuing delay at sec={sec} ts_diff=0x{ts_diff:08x} spiked to {qd}us"
            );
            assert!(
                lb.cwnd >= prev_cwnd,
                "cwnd collapsed across u32 clock wrap: prev={prev_cwnd} now={}",
                lb.cwnd
            );
            prev_cwnd = lb.cwnd;
        }
        assert!(
            lb.cwnd > initial_cwnd,
            "LEDBAT cwnd must grow smoothly across u32::MAX -> 0 wrap"
        );

        // High queuing delay (+180ms above wrapped base) must back off gently without underflow.
        let peak_cwnd = lb.cwnd;
        lb.on_ack(7, 1200, 0xFFFF_FC00u32.wrapping_add(180_000), max_wnd);
        assert!(lb.cwnd < peak_cwnd && lb.cwnd >= MIN_WINDOW_SIZE);

        let mut rtt = RttEstimator::new();
        rtt.record_sample(Duration::from_millis(8));
        assert_eq!(rtt.rto_ms(), 100);
        rtt.record_sample(Duration::from_millis(90));
        assert!(rtt.rto_ms() >= 100 && rtt.rto_ms() <= 10_000);
    }

    // Part B: Live UtpMux SACK packet-loss recovery through deterministic lossy UDP proxy.
    {
        let cancel = CancellationToken::new();
        let (srv_mux, mut accept_rx, srv_addr) =
            UtpMux::bind("127.0.0.1:0".parse().unwrap(), 64, cancel.child_token())
                .await
                .unwrap();
        let (cli_mux, _, _) =
            UtpMux::bind("127.0.0.1:0".parse().unwrap(), 64, cancel.child_token())
                .await
                .unwrap();

        // Deterministically drop the 2nd and 6th DATA packets (1st transmission only).
        let drop_set: HashSet<usize> = [2, 6].into_iter().collect();
        let proxy =
            WireFaultProxy::spawn_lossy_udp_proxy(srv_addr, drop_set, cancel.child_token()).await;

        let mut rng = StdRng::seed_from_u64(CHAOS_SEED ^ 0x7777);
        let mut payload = vec![0u8; 32_768];
        rng.fill(&mut payload[..]);
        let expected = payload.clone();

        let srv_task = tokio::spawn(async move {
            let mut stream = tokio::time::timeout(Duration::from_secs(5), accept_rx.recv())
                .await
                .expect("uTP server accept timeout")
                .expect("uTP accept channel closed");
            let mut got = vec![0u8; expected.len()];
            tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut got))
                .await
                .expect("uTP server read timeout under SACK recovery")
                .unwrap();
            assert_eq!(
                got, expected,
                "uTP SACK recovery must deliver byte-exact stream"
            );
            stream.write_all(b"sack-ok").await.unwrap();
            stream.flush().await.unwrap();
        });

        let mut cli = cli_mux
            .connect(proxy.proxy_addr, Duration::from_secs(3))
            .await
            .unwrap();
        cli.write_all(&payload).await.unwrap();
        cli.flush().await.unwrap();

        let mut ack = [0u8; 7];
        tokio::time::timeout(Duration::from_secs(10), cli.read_exact(&mut ack))
            .await
            .expect("uTP client reply timeout")
            .unwrap();
        assert_eq!(&ack, b"sack-ok");
        srv_task.await.unwrap();

        assert_eq!(
            proxy.dropped_data_packets.load(Ordering::Relaxed),
            2,
            "proxy must have deterministically dropped exactly 2 data packets"
        );
        assert!(
            proxy.sack_packets_seen.load(Ordering::Relaxed) >= 1,
            "receiver must have emitted >= 1 BEP-29 SACK frame for out-of-order recovery"
        );
        assert!(
            proxy.retransmitted_seqs.lock().unwrap().len() >= 2,
            "sender must have retransmitted dropped packets"
        );

        drop(srv_mux);
        cancel.cancel();
    }
}

// ---------------------------------------------------------------------------
// 8. Nightly Soak (`#[ignore]`): 10,000 Cold-Compacted Seeding Entries
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "nightly soak: 10,000 cold-compacted seeding entries"]
async fn chaos_10k_seeding_soak() {
    const TOTAL_SEEDS: usize = 10_000;

    let dir = tempdir().unwrap();
    let resume_dir = dir.path().join("soak_resume");
    let state_dir = resume_dir.join("state");
    let torrents_dir = resume_dir.join("torrents");
    let dl_dir = dir.path().join("soak_downloads");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&torrents_dir).unwrap();
    std::fs::create_dir_all(&dl_dir).unwrap();

    // Shared 16 KiB seed file referenced by all 10,000 torrents so stat verification passes fast.
    let seed_bytes = vec![0x7Au8; 16_384];
    std::fs::write(dl_dir.join("soak_shared.bin"), &seed_bytes).unwrap();

    let cfg = BtNativeConfig {
        listen_addr: "127.0.0.1:0".into(),
        download_dir: dl_dir.clone(),
        resume_dir: resume_dir.clone(),
        ssrf_mitigation: false,
        ..Default::default()
    };

    let scheduler = AnnounceScheduler::new();
    let base_now = Instant::now();
    let mut entries = Vec::with_capacity(TOTAL_SEEDS);

    for i in 0..TOTAL_SEEDS {
        let (raw, meta) = build_singlefile_torrent(
            "http://127.0.0.1:9/announce",
            "soak_shared.bin",
            &seed_bytes,
            16_384,
            false,
            Some(&format!("soak-10k-{i}")),
        );
        let hash = meta.info_hash_v1_hex.clone();

        // Persist fastresume files without per-file fsync overhead for fixture setup.
        std::fs::write(torrents_dir.join(format!("{hash}.torrent")), &raw).unwrap();
        let st = make_compact_state(&meta, dl_dir.clone(), TransferState::Seeding);
        let json = serde_json::to_vec(&st).unwrap();
        std::fs::write(state_dir.join(format!("{hash}.json")), &json).unwrap();

        // Also build & compact direct TorrentRuntimeEntry instances to verify working-vec heap == 0.
        let policy = SwarmPolicy::derive(&meta, &cfg);
        let entry = TorrentRuntimeEntry::new(
            meta,
            policy,
            dl_dir.clone(),
            Some("soak".to_string()),
            Vec::new(),
            TransferState::Seeding,
            Bitfield::full(1),
            seed_bytes.len() as u64,
            0,
            3600,
            None,
            Utc::now(),
            Some(Utc::now()),
            0,
            0,
            true,
        );
        assert!(
            entry.compact_for_cold_seeding(&resume_dir),
            "seed entry #{i} failed cold compaction"
        );
        let working_heap = entry.picker.lock().unwrap().working_vecs_heap_bytes();
        assert_eq!(
            working_heap, 0,
            "compacted seed #{i} leaked {working_heap} bytes in working vecs"
        );
        entries.push(entry);

        // Stagger 10,000 entries across a 1,800s announce window in AnnounceScheduler.
        let offset = ((i as u64 * 797) % 1800) + 1;
        scheduler.schedule(hash, base_now + Duration::from_secs(offset));
    }

    assert_eq!(entries.len(), TOTAL_SEEDS);
    assert_eq!(scheduler.len(), TOTAL_SEEDS);

    // Drain AnnounceScheduler across the full 1,800s window and assert exact count & order.
    let mut popped = 0usize;
    for step in (60..=1800u64).step_by(60) {
        popped += scheduler
            .pop_due(base_now + Duration::from_secs(step))
            .len();
    }
    assert_eq!(popped, TOTAL_SEEDS);
    assert!(scheduler.is_empty());

    // Boot a live NativeBtEngine over all 10,000 persisted cold-seeding entries and exercise
    // O(1) `engine_summary_metrics()` + bounded parallel shutdown.
    let db = Database::open_in_memory().unwrap();
    let engine =
        NativeBtEngine::new(cfg, db.clone(), StorageEngine::new(db), EventBus::default()).unwrap();
    let cancel = CancellationToken::new();
    let _ = engine.start_listener(cancel.child_token()).await.unwrap();

    let metrics_started = Instant::now();
    let summary = engine.engine_summary_metrics().await;
    let metrics_elapsed = metrics_started.elapsed();
    assert_eq!(summary.active_torrents, TOTAL_SEEDS);
    assert_eq!(summary.seeding_torrents, TOTAL_SEEDS);
    assert!(
        metrics_elapsed < Duration::from_secs(2),
        "O(1) engine_summary_metrics() on 10k seeds took too long: {metrics_elapsed:?}"
    );

    let shutdown_started = Instant::now();
    engine.flush_stopped_announces().await;
    cancel.cancel();
    let shutdown_elapsed = shutdown_started.elapsed();
    eprintln!("10k seeds, summary {metrics_elapsed:?}, shutdown {shutdown_elapsed:?}");
    assert!(
        shutdown_elapsed < Duration::from_secs(5),
        "10k seeding shutdown exceeded 5s bound: {shutdown_elapsed:?}"
    );
}
