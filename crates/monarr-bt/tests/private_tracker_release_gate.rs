#[cfg(not(feature = "bt-public-discovery"))]
use std::collections::BTreeMap;
#[cfg(not(feature = "bt-public-discovery"))]
use std::collections::HashMap;
#[cfg(not(feature = "bt-public-discovery"))]
use std::net::SocketAddr;
#[cfg(not(feature = "bt-public-discovery"))]
use std::sync::{Arc, Mutex};
#[cfg(not(feature = "bt-public-discovery"))]
use std::time::{Duration, Instant};

#[cfg(not(feature = "bt-public-discovery"))]
use axum::extract::RawQuery;
#[cfg(not(feature = "bt-public-discovery"))]
use axum::routing::get;
#[cfg(not(feature = "bt-public-discovery"))]
use axum::Router;
#[cfg(not(feature = "bt-public-discovery"))]
use monarr_bt::bencode::BencodeValue;
#[cfg(not(feature = "bt-public-discovery"))]
use monarr_bt::config::BtNativeConfig;
#[cfg(not(feature = "bt-public-discovery"))]
use monarr_bt::metainfo::TorrentMetainfo;
#[cfg(not(feature = "bt-public-discovery"))]
use monarr_bt::policy::SwarmPolicy;
#[cfg(not(feature = "bt-public-discovery"))]
use monarr_bt::tracker::{announce_with_guard, AnnounceParams};
#[cfg(not(feature = "bt-public-discovery"))]
use monarr_bt::wire::Handshake;
#[cfg(not(feature = "bt-public-discovery"))]
use monarr_bt::NativeBtEngine;
#[cfg(not(feature = "bt-public-discovery"))]
use monarr_core::{
    AddTransferRequest, DeletePolicy, EventBus, MonarrError, MonarrEvent, TransferAction,
    TransferBackend, TransferFilePriority, TransferSource, TransferState,
};
#[cfg(not(feature = "bt-public-discovery"))]
use monarr_db::Database;
#[cfg(not(feature = "bt-public-discovery"))]
use monarr_storage::StorageEngine;
#[cfg(not(feature = "bt-public-discovery"))]
use sha1::{Digest, Sha1};
#[cfg(not(feature = "bt-public-discovery"))]
use tempfile::tempdir;
#[cfg(not(feature = "bt-public-discovery"))]
use tokio::net::TcpListener;
#[cfg(not(feature = "bt-public-discovery"))]
use tokio_util::sync::CancellationToken;

#[cfg(not(feature = "bt-public-discovery"))]
const PASSKEY_SENTINEL: &str = "SUPERSECRET999888777";

#[cfg(not(feature = "bt-public-discovery"))]
fn build_singlefile_private_torrent(
    announce_url: &str,
    name: &str,
    data: &[u8],
    piece_len: usize,
) -> (Vec<u8>, TorrentMetainfo) {
    let mut pieces = Vec::new();
    for chunk in data.chunks(piece_len) {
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
    info.insert(b"private".to_vec(), BencodeValue::Int(1));

    let mut root = BTreeMap::new();
    root.insert(
        b"announce".to_vec(),
        BencodeValue::Bytes(announce_url.as_bytes().to_vec()),
    );
    root.insert(b"info".to_vec(), BencodeValue::Dict(info));

    let raw = BencodeValue::Dict(root).encode();
    let meta = TorrentMetainfo::from_bytes(&raw).expect("valid single-file private torrent");
    (raw, meta)
}

#[cfg(not(feature = "bt-public-discovery"))]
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
    let meta = TorrentMetainfo::from_bytes(&raw).expect("valid multi-file private torrent");
    (raw, meta)
}

#[cfg(not(feature = "bt-public-discovery"))]
#[derive(Debug, Clone)]
struct RecordedAnnounce {
    raw_query: String,
    params: HashMap<String, String>,
    info_hash_hex: String,
}

#[cfg(not(feature = "bt-public-discovery"))]
#[derive(Debug, Default)]
struct SessionTrackerState {
    started_seen: bool,
    completed_count: u32,
    key: Option<String>,
    peer_id: Option<String>,
    last_uploaded: u64,
    last_downloaded: u64,
}

#[cfg(not(feature = "bt-public-discovery"))]
#[derive(Debug, Default)]
struct OracleState {
    announces: Vec<RecordedAnnounce>,
    swarms: HashMap<String, Vec<u16>>,
    sessions: HashMap<(String, u16), SessionTrackerState>,
    violations: Vec<String>,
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

#[cfg(not(feature = "bt-public-discovery"))]
fn percent_decode_bytes(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("truncated percent escape".into());
            }
            let hi = (bytes[i + 1] as char)
                .to_digit(16)
                .ok_or_else(|| "invalid hex in percent escape".to_string())?;
            let lo = (bytes[i + 2] as char)
                .to_digit(16)
                .ok_or_else(|| "invalid hex in percent escape".to_string())?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

#[cfg(not(feature = "bt-public-discovery"))]
fn is_valid_mn_peer_id(raw_peer_id: &str) -> bool {
    let bytes = raw_peer_id.as_bytes();
    if bytes.len() < 8
        || !bytes.starts_with(b"-MN")
        || !bytes[3..7].iter().all(u8::is_ascii_digit)
        || bytes[7] != b'-'
    {
        return false;
    }
    percent_decode_bytes(raw_peer_id).is_ok_and(|decoded| decoded.len() == 20)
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
fn validate_oracle_announce(
    state: &mut OracleState,
    raw_query: &str,
    params: &HashMap<String, String>,
    registered_sizes: &HashMap<String, u64>,
) -> String {
    let info_hash_hex = match params.get("info_hash") {
        Some(raw_ih) => match percent_decode_bytes(raw_ih) {
            Ok(decoded) if decoded.len() == 20 => {
                let hex_ih = hex::encode(decoded);
                if !registered_sizes.contains_key(&hex_ih) {
                    state
                        .violations
                        .push(format!("unregistered info_hash in announce: {hex_ih}"));
                }
                hex_ih
            }
            Ok(decoded) => {
                state.violations.push(format!(
                    "info_hash decoded to {} bytes (expected 20)",
                    decoded.len()
                ));
                String::new()
            }
            Err(e) => {
                state
                    .violations
                    .push(format!("invalid info_hash encoding: {e}"));
                String::new()
            }
        },
        None => {
            state
                .violations
                .push(format!("missing info_hash in query: {raw_query}"));
            String::new()
        }
    };

    let peer_id = params.get("peer_id").cloned().unwrap_or_default();
    if !is_valid_mn_peer_id(&peer_id) {
        state.violations.push(format!(
            "peer_id '{peer_id}' does not match literal -MN[0-9]{{4}}- + 20 bytes"
        ));
    }

    if params.get("compact").map(String::as_str) != Some("1") {
        state
            .violations
            .push(format!("missing/invalid compact=1 in {raw_query}"));
    }
    if params.get("no_peer_id").map(String::as_str) != Some("1") {
        state
            .violations
            .push(format!("missing/invalid no_peer_id=1 in {raw_query}"));
    }

    let key = params.get("key").cloned().unwrap_or_default();
    if key.len() != 8 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        state
            .violations
            .push(format!("invalid or missing 8-hex key '{key}'"));
    }

    let port: u16 = params
        .get("port")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            state
                .violations
                .push(format!("missing/invalid port in {raw_query}"));
            0
        });
    let left: u64 = params
        .get("left")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            state
                .violations
                .push(format!("missing/invalid left in {raw_query}"));
            0
        });
    let uploaded: u64 = params
        .get("uploaded")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            state
                .violations
                .push(format!("missing/invalid uploaded in {raw_query}"));
            0
        });
    let downloaded: u64 = params
        .get("downloaded")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            state
                .violations
                .push(format!("missing/invalid downloaded in {raw_query}"));
            0
        });

    let event = params.get("event").map(String::as_str);
    let session = state
        .sessions
        .entry((info_hash_hex.clone(), port))
        .or_default();

    if let Some(ref expected_key) = session.key {
        if expected_key != &key {
            state.violations.push(format!(
                "key changed mid-session for ({info_hash_hex}, {port}): {expected_key} -> {key}"
            ));
        }
    } else {
        session.key = Some(key);
    }

    if let Some(ref expected_pid) = session.peer_id {
        if expected_pid != &peer_id {
            state.violations.push(format!(
                "peer_id changed mid-session for ({info_hash_hex}, {port}): {expected_pid} -> {peer_id}"
            ));
        }
    } else {
        session.peer_id = Some(peer_id);
    }

    if uploaded < session.last_uploaded {
        state.violations.push(format!(
            "non-monotonic uploaded for ({info_hash_hex}, {port}): {} -> {uploaded}",
            session.last_uploaded
        ));
    }
    if downloaded < session.last_downloaded {
        state.violations.push(format!(
            "non-monotonic downloaded for ({info_hash_hex}, {port}): {} -> {downloaded}",
            session.last_downloaded
        ));
    }
    session.last_uploaded = uploaded;
    session.last_downloaded = downloaded;

    if !session.started_seen && event != Some("started") {
        state.violations.push(format!(
            "first announce for ({info_hash_hex}, {port}) was {event:?}, expected started"
        ));
    }
    match event {
        Some("started") => {
            session.started_seen = true;
        }
        Some("completed") => {
            if left != 0 {
                state.violations.push(format!(
                    "event=completed sent with left={left} > 0 for ({info_hash_hex}, {port})"
                ));
            }
            session.completed_count += 1;
            if session.completed_count > 1 {
                state.violations.push(format!(
                    "duplicate event=completed ({}) for ({info_hash_hex}, {port})",
                    session.completed_count
                ));
            }
        }
        Some("stopped") => {
            if params.get("numwant").map(String::as_str) != Some("0") {
                state.violations.push(format!(
                    "event=stopped missing numwant=0 for ({info_hash_hex}, {port}): {raw_query}"
                ));
            }
        }
        Some(other) if !other.is_empty() => {
            state
                .violations
                .push(format!("unexpected event='{other}' in {raw_query}"));
        }
        _ => {}
    }

    info_hash_hex
}

#[cfg(not(feature = "bt-public-discovery"))]
async fn spawn_gazelle_ocelot_unit3d_oracle(
    registered_sizes: HashMap<String, u64>,
) -> (SocketAddr, Arc<Mutex<OracleState>>) {
    let oracle = Arc::new(Mutex::new(OracleState::default()));
    let oracle_c = Arc::clone(&oracle);
    let sizes_c = Arc::new(registered_sizes);

    let app = Router::new().route(
        "/announce",
        get(move |RawQuery(raw_q): RawQuery| {
            let oracle = Arc::clone(&oracle_c);
            let sizes = Arc::clone(&sizes_c);
            async move {
                let raw_query = raw_q.unwrap_or_default();
                let params = parse_raw_query(&raw_query);
                let req_port: u16 = params.get("port").and_then(|s| s.parse().ok()).unwrap_or(0);
                let ev = params.get("event").map(String::as_str);

                let peer_list: Vec<u16> = {
                    let mut st = oracle.lock().unwrap();
                    let info_hash_hex =
                        validate_oracle_announce(&mut st, &raw_query, &params, &sizes);
                    let peers = st.swarms.entry(info_hash_hex.clone()).or_default();
                    if ev == Some("stopped") {
                        peers.retain(|&p| p != req_port);
                    } else if req_port > 0 && !peers.contains(&req_port) {
                        peers.push(req_port);
                    }
                    let returned: Vec<u16> =
                        peers.iter().copied().filter(|&p| p != req_port).collect();
                    st.announces.push(RecordedAnnounce {
                        raw_query,
                        params,
                        info_hash_hex,
                    });
                    returned
                };

                let mut resp = BTreeMap::new();
                resp.insert(b"interval".to_vec(), BencodeValue::Int(1800));
                resp.insert(b"min interval".to_vec(), BencodeValue::Int(60));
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
    (addr, oracle)
}

#[cfg(not(feature = "bt-public-discovery"))]
fn default_add_req(
    source: TransferSource,
    save_path: std::path::PathBuf,
    paused: bool,
    initial_file_priorities: Option<BTreeMap<usize, TransferFilePriority>>,
) -> AddTransferRequest {
    AddTransferRequest {
        source,
        save_path: Some(save_path),
        category: None,
        tags: Vec::new(),
        paused,
        skip_hash_check: false,
        preferred_backend: None,
        tracker_hint: None,
        auto_tmm: None,
        content_layout: None,
        preferred_backend_name: None,
        initial_file_priorities,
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

#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn gate1_compile_time_zero_leak_and_magnet_rejection() {
    #[allow(clippy::assertions_on_constants)]
    {
        assert!(
            !monarr_bt::PUBLIC_DISCOVERY_COMPILED,
            "default release build must compile out bt-public-discovery"
        );
    }

    let info_hash = [0x42u8; 20];
    let peer_id = *b"-MN0100-releasegate1";

    let priv_hs = Handshake::new(info_hash, peer_id, false);
    assert_eq!(
        priv_hs.reserved[5] & 0x10,
        0,
        "private Handshake::new(..., false) must keep BEP-10 bit cleared"
    );
    assert!(!priv_hs.supports_extensions());

    let priv_fast_hs = Handshake::new_with_caps(info_hash, peer_id, false, true);
    assert_eq!(priv_fast_hs.reserved[5] & 0x10, 0);
    assert!(priv_fast_hs.supports_fast());

    let (_, priv_meta) = build_singlefile_private_torrent(
        "https://tracker.example.org/announce",
        "Gate1.Private.bin",
        &vec![0x11u8; 16_384],
        16_384,
    );
    let policy = SwarmPolicy::derive(&priv_meta, &BtNativeConfig::default());
    assert!(policy.is_private);
    assert!(!policy.dht_enabled);
    assert!(!policy.pex_enabled);
    assert!(!policy.lsd_enabled);
    assert!(!policy.bep10_enabled);
    assert!(!policy.metadata_exchange_enabled);
    assert!(!policy.webseed_enabled);
    assert!(!policy.allow_fallback_trackers);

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
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();

    for magnet in [
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=BlockedMagnet&tr=https%3A%2F%2Ftracker.example.org%2Fannounce",
        "magnet:?xt=urn:btmh:12200123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&dn=BlockedV2Magnet",
    ] {
        let err = engine
            .add_transfer(default_add_req(
                TransferSource::Magnet(magnet.to_string()),
                dl_dir.clone(),
                false,
                None,
            ))
            .await
            .unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "magnet URI must be rejected with MonarrError::Policy when bt-public-discovery is not compiled in, got {err:?}"
        );
    }

    let snap = engine.telemetry_snapshot().await;
    assert!(!snap.public_discovery_compiled);
    assert!(!snap.dht_socket_running);
    assert!(snap.compliance_audit.overall_compliant);
}

#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn gate2_gazelle_ocelot_unit3d_announce_accounting_oracle() {
    let partial_f1: Vec<u8> = (0..32_768usize)
        .map(|i| ((i * 19 + 3) % 251) as u8)
        .collect();
    let partial_f2: Vec<u8> = (0..32_768usize)
        .map(|i| ((i * 37 + 7) % 251) as u8)
        .collect();
    let partial_total = (partial_f1.len() + partial_f2.len()) as u64;

    let full_f1: Vec<u8> = (0..40_000usize)
        .map(|i| ((i * 29 + 5) % 251) as u8)
        .collect();
    let full_f2: Vec<u8> = (0..30_000usize)
        .map(|i| ((i * 41 + 11) % 251) as u8)
        .collect();
    let full_total = (full_f1.len() + full_f2.len()) as u64;

    let (partial_raw_tmp, partial_meta_tmp) = build_multifile_private_torrent(
        "http://127.0.0.1:1/announce",
        "Gate2.Partial.Release",
        ("partial_main.mkv", &partial_f1),
        ("partial_extra.srt", &partial_f2),
        16_384,
    );
    let (full_raw_tmp, full_meta_tmp) = build_multifile_private_torrent(
        "http://127.0.0.1:1/announce",
        "Gate2.Full.Release",
        ("full_main.mkv", &full_f1),
        ("full_extra.srt", &full_f2),
        16_384,
    );
    drop(partial_raw_tmp);
    drop(full_raw_tmp);

    let mut registered = HashMap::new();
    registered.insert(partial_meta_tmp.info_hash_v1_hex.clone(), partial_total);
    registered.insert(full_meta_tmp.info_hash_v1_hex.clone(), full_total);
    let (tracker_addr, oracle) = spawn_gazelle_ocelot_unit3d_oracle(registered).await;
    let announce_url = format!("http://{tracker_addr}/announce");

    let (partial_raw, partial_meta) = build_multifile_private_torrent(
        &announce_url,
        "Gate2.Partial.Release",
        ("partial_main.mkv", &partial_f1),
        ("partial_extra.srt", &partial_f2),
        16_384,
    );
    let (full_raw, full_meta) = build_multifile_private_torrent(
        &announce_url,
        "Gate2.Full.Release",
        ("full_main.mkv", &full_f1),
        ("full_extra.srt", &full_f2),
        16_384,
    );
    let partial_hash = partial_meta.info_hash_v1_hex.clone();
    let full_hash = full_meta.info_hash_v1_hex.clone();

    let dir = tempdir().unwrap();
    let seeder_dl = dir.path().join("seeder_dl");
    std::fs::create_dir_all(seeder_dl.join("Gate2.Partial.Release/Extras")).unwrap();
    std::fs::write(
        seeder_dl.join("Gate2.Partial.Release/partial_main.mkv"),
        &partial_f1,
    )
    .unwrap();
    std::fs::write(
        seeder_dl.join("Gate2.Partial.Release/Extras/partial_extra.srt"),
        &partial_f2,
    )
    .unwrap();
    std::fs::create_dir_all(seeder_dl.join("Gate2.Full.Release/Extras")).unwrap();
    std::fs::write(seeder_dl.join("Gate2.Full.Release/full_main.mkv"), &full_f1).unwrap();
    std::fs::write(
        seeder_dl.join("Gate2.Full.Release/Extras/full_extra.srt"),
        &full_f2,
    )
    .unwrap();

    let seeder_db = Database::open_in_memory().unwrap();
    let seeder_engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: seeder_dl.clone(),
            resume_dir: dir.path().join("seeder_resume"),
            ssrf_mitigation: false,
            announce_dual_stack_ip: false,
            ..Default::default()
        },
        seeder_db.clone(),
        StorageEngine::new(seeder_db),
        EventBus::default(),
    )
    .unwrap();
    let seeder_cancel = CancellationToken::new();
    let _seeder_addr = seeder_engine
        .start_listener(seeder_cancel.child_token())
        .await
        .unwrap();

    let s_partial = seeder_engine
        .add_transfer(default_add_req(
            TransferSource::TorrentBytes(partial_raw.clone()),
            seeder_dl.clone(),
            false,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(s_partial.state, TransferState::Seeding);
    let s_full = seeder_engine
        .add_transfer(default_add_req(
            TransferSource::TorrentBytes(full_raw.clone()),
            seeder_dl.clone(),
            false,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(s_full.state, TransferState::Seeding);

    let leecher_dl = dir.path().join("leecher_dl");
    std::fs::create_dir_all(&leecher_dl).unwrap();
    let leecher_events = EventBus::default();
    let mut leecher_rx = leecher_events.subscribe();
    let leecher_db = Database::open_in_memory().unwrap();
    let leecher_engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: leecher_dl.clone(),
            resume_dir: dir.path().join("leecher_resume"),
            ssrf_mitigation: false,
            announce_dual_stack_ip: false,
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

    // 1. Partial-file download: skip file 2 of 2 via initial_file_priorities.
    let mut init_prios = BTreeMap::new();
    init_prios.insert(1usize, TransferFilePriority::DoNotDownload);
    leecher_engine
        .add_transfer(default_add_req(
            TransferSource::TorrentBytes(partial_raw),
            leecher_dl.clone(),
            false,
            Some(init_prios),
        ))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(MonarrEvent::TransferCompleted { info_hash, .. }) = leecher_rx.recv().await {
                if info_hash == partial_hash {
                    return;
                }
            }
        }
    })
    .await
    .expect("partial torrent did not complete wanted file within 15s");

    assert_eq!(
        std::fs::read(leecher_dl.join("Gate2.Partial.Release/partial_main.mkv")).unwrap(),
        partial_f1
    );
    assert!(
        !leecher_dl
            .join("Gate2.Partial.Release/Extras/partial_extra.srt")
            .exists(),
        "skipped file 2 must not exist on disk"
    );
    let partial_info = leecher_engine
        .get_transfer(&partial_hash)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(partial_info.downloaded_bytes, partial_f1.len() as u64);
    assert!(partial_info.downloaded_bytes < partial_total);

    // 2. Full download: downloads all files, verifies byte-exact SHA-1, fires event=completed ONCE with left=0.
    leecher_engine
        .add_transfer(default_add_req(
            TransferSource::TorrentBytes(full_raw),
            leecher_dl.clone(),
            false,
            None,
        ))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(MonarrEvent::TransferCompleted { info_hash, .. }) = leecher_rx.recv().await {
                if info_hash == full_hash {
                    return;
                }
            }
        }
    })
    .await
    .expect("full torrent did not complete within 15s");

    let disk_full_1 = std::fs::read(leecher_dl.join("Gate2.Full.Release/full_main.mkv")).unwrap();
    let disk_full_2 =
        std::fs::read(leecher_dl.join("Gate2.Full.Release/Extras/full_extra.srt")).unwrap();
    assert_eq!(disk_full_1, full_f1);
    assert_eq!(disk_full_2, full_f2);

    // Verify piece-by-piece SHA-1 directly on disk against metainfo.pieces_v1.
    let mut disk_combined = Vec::with_capacity(full_total as usize);
    disk_combined.extend_from_slice(&disk_full_1);
    disk_combined.extend_from_slice(&disk_full_2);
    let disk_piece_hashes: Vec<[u8; 20]> = disk_combined
        .chunks(full_meta.piece_length as usize)
        .map(|chunk| Sha1::digest(chunk).into())
        .collect();
    assert_eq!(disk_piece_hashes, full_meta.pieces_v1);

    let l_telem = leecher_engine.telemetry_snapshot().await;
    assert!(
        l_telem.compliance_audit.overall_compliant,
        "compliance audit violations: {:?}",
        l_telem.compliance_audit.violations
    );

    // 3. Graceful shutdown completes in < 5s and fires event=stopped with numwant=0.
    let shutdown_t0 = Instant::now();
    leecher_engine.flush_stopped_announces().await;
    seeder_engine.flush_stopped_announces().await;
    leecher_cancel.cancel();
    seeder_cancel.cancel();
    assert!(
        shutdown_t0.elapsed() < Duration::from_secs(5),
        "graceful shutdown exceeded 5s budget: {:?}",
        shutdown_t0.elapsed()
    );

    let st = oracle.lock().unwrap();
    assert!(
        st.violations.is_empty(),
        "tracker oracle detected accounting violations: {:?}",
        st.violations
    );

    let leecher_port_s = leecher_addr.port().to_string();

    let partial_announces: Vec<&RecordedAnnounce> = st
        .announces
        .iter()
        .filter(|a| {
            a.info_hash_hex == partial_hash && a.params.get("port") == Some(&leecher_port_s)
        })
        .collect();
    assert!(
        partial_announces.len() >= 2,
        "expected started + stopped on partial torrent, got {partial_announces:?}"
    );
    assert_eq!(
        partial_announces[0].params.get("event").map(String::as_str),
        Some("started")
    );
    assert_eq!(
        partial_announces[0]
            .params
            .get("left")
            .and_then(|s| s.parse::<u64>().ok()),
        Some(partial_total)
    );
    assert!(
        !partial_announces
            .iter()
            .any(|a| a.params.get("event").map(String::as_str) == Some("completed")),
        "partial-file download must NEVER fire event=completed"
    );
    let partial_stopped = partial_announces.last().unwrap();
    assert_eq!(
        partial_stopped.params.get("event").map(String::as_str),
        Some("stopped")
    );
    assert_eq!(
        partial_stopped.params.get("numwant").map(String::as_str),
        Some("0")
    );
    assert!(
        partial_stopped
            .params
            .get("left")
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|l| l > 0),
        "partial torrent stopped announce must report left > 0"
    );

    let full_announces: Vec<&RecordedAnnounce> = st
        .announces
        .iter()
        .filter(|a| a.info_hash_hex == full_hash && a.params.get("port") == Some(&leecher_port_s))
        .collect();
    let full_events: Vec<Option<&str>> = full_announces
        .iter()
        .map(|a| a.params.get("event").map(String::as_str))
        .collect();
    assert_eq!(
        full_events,
        vec![Some("started"), Some("completed"), Some("stopped")]
    );
    assert_eq!(
        full_announces[0]
            .params
            .get("left")
            .and_then(|s| s.parse::<u64>().ok()),
        Some(full_total)
    );
    assert_eq!(
        full_announces[1]
            .params
            .get("left")
            .and_then(|s| s.parse::<u64>().ok()),
        Some(0)
    );
    assert_eq!(
        full_announces[2].params.get("numwant").map(String::as_str),
        Some("0")
    );
    let expected_prefix = monarr_bt::policy::compiled_peer_id_prefix().unwrap();
    for a in partial_announces.iter().chain(full_announces.iter()) {
        assert!(
            a.raw_query.contains(&format!("peer_id={expected_prefix}")),
            "peer_id must remain literal per RFC-3986: {}",
            a.raw_query
        );
        assert!(a.raw_query.contains("compact=1"));
        assert!(a.raw_query.contains("no_peer_id=1"));
    }
    assert_eq!(
        full_announces[2]
            .params
            .get("left")
            .and_then(|s| s.parse::<u64>().ok()),
        Some(0)
    );
}

#[cfg(all(unix, not(feature = "bt-public-discovery")))]
#[tokio::test]
async fn gate3_hardlink_cow_and_corrupt_resume_isolation() {
    use std::os::unix::fs::MetadataExt;

    let dir = tempdir().unwrap();

    // Part A: Hardlink (nlink == 2) cross-seed safety across recheck AND verified piece overwrite.
    let old_data = vec![0x22u8; 32_768];
    let new_data = vec![0x7Au8; 32_768];
    let (raw_recheck, meta_recheck) = build_singlefile_private_torrent(
        "http://127.0.0.1:9/announce",
        "Gate3.Recheck.bin",
        &old_data,
        16_384,
    );
    let (_raw_new, meta_new) = build_singlefile_private_torrent(
        "http://127.0.0.1:9/announce",
        "Gate3.Overwrite.bin",
        &new_data,
        16_384,
    );

    // Sub-test A1: Read-only recheck leaves hardlinked sibling inode, nlink==2, and bytes untouched.
    let recheck_dl = dir.path().join("recheck_dl");
    std::fs::create_dir_all(&recheck_dl).unwrap();
    let recheck_file = recheck_dl.join("Gate3.Recheck.bin");
    let recheck_sibling = dir.path().join("recheck_sibling.bin");
    std::fs::write(&recheck_file, &old_data).unwrap();
    std::fs::hard_link(&recheck_file, &recheck_sibling).unwrap();
    let recheck_orig_ino = std::fs::metadata(&recheck_sibling).unwrap().ino();
    assert_eq!(std::fs::metadata(&recheck_file).unwrap().nlink(), 2);
    assert_eq!(std::fs::metadata(&recheck_sibling).unwrap().nlink(), 2);

    let db_r = Database::open_in_memory().unwrap();
    let eng_r = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: recheck_dl.clone(),
            resume_dir: dir.path().join("recheck_resume"),
            ssrf_mitigation: false,
            ..Default::default()
        },
        db_r.clone(),
        StorageEngine::new(db_r),
        EventBus::default(),
    )
    .unwrap();
    let recheck_added = eng_r
        .add_transfer(default_add_req(
            TransferSource::TorrentBytes(raw_recheck),
            recheck_dl.clone(),
            true,
            None,
        ))
        .await
        .unwrap();
    eng_r
        .control_transfer(
            &recheck_added.info_hash,
            TransferAction::Recheck,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(info) = eng_r
                .get_transfer(&meta_recheck.info_hash_v1_hex)
                .await
                .unwrap()
            {
                if info.state == TransferState::Paused && (info.progress - 1.0).abs() < f64::EPSILON
                {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("recheck did not finish in 5s");
    assert_eq!(
        std::fs::metadata(&recheck_sibling).unwrap().ino(),
        recheck_orig_ino
    );
    assert_eq!(std::fs::metadata(&recheck_sibling).unwrap().nlink(), 2);
    assert_eq!(std::fs::read(&recheck_sibling).unwrap(), old_data);

    // Sub-test A2: Real swarm piece write over an nlink==2 hardlinked file triggers CoW
    // and leaves the sibling inode & original bytes untouched.
    let mut reg = HashMap::new();
    reg.insert(meta_new.info_hash_v1_hex.clone(), new_data.len() as u64);
    let (tracker_addr, _) = spawn_gazelle_ocelot_unit3d_oracle(reg).await;
    let (raw_cow, meta_cow) = build_singlefile_private_torrent(
        &format!("http://{tracker_addr}/announce"),
        "Gate3.Overwrite.bin",
        &new_data,
        16_384,
    );
    assert_eq!(meta_cow.info_hash_v1_hex, meta_new.info_hash_v1_hex);

    let seeder_dl = dir.path().join("cow_seeder_dl");
    std::fs::create_dir_all(&seeder_dl).unwrap();
    std::fs::write(seeder_dl.join("Gate3.Overwrite.bin"), &new_data).unwrap();
    let s_db = Database::open_in_memory().unwrap();
    let seeder = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: seeder_dl.clone(),
            resume_dir: dir.path().join("cow_seeder_resume"),
            ssrf_mitigation: false,
            announce_dual_stack_ip: false,
            ..Default::default()
        },
        s_db.clone(),
        StorageEngine::new(s_db),
        EventBus::default(),
    )
    .unwrap();
    let s_cancel = CancellationToken::new();
    let _ = seeder.start_listener(s_cancel.child_token()).await.unwrap();
    seeder
        .add_transfer(default_add_req(
            TransferSource::TorrentBytes(raw_cow.clone()),
            seeder_dl,
            false,
            None,
        ))
        .await
        .unwrap();

    let leecher_dl = dir.path().join("cow_leecher_dl");
    std::fs::create_dir_all(&leecher_dl).unwrap();
    let target_file = leecher_dl.join("Gate3.Overwrite.bin");
    let sibling_file = dir.path().join("crossseed_sibling.bin");
    std::fs::write(&target_file, &old_data).unwrap();
    std::fs::hard_link(&target_file, &sibling_file).unwrap();
    let sibling_orig_ino = std::fs::metadata(&sibling_file).unwrap().ino();
    assert_eq!(std::fs::metadata(&target_file).unwrap().nlink(), 2);
    assert_eq!(std::fs::metadata(&sibling_file).unwrap().nlink(), 2);

    let l_events = EventBus::default();
    let mut l_rx = l_events.subscribe();
    let l_db = Database::open_in_memory().unwrap();
    let leecher = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: leecher_dl.clone(),
            resume_dir: dir.path().join("cow_leecher_resume"),
            ssrf_mitigation: false,
            announce_dual_stack_ip: false,
            ..Default::default()
        },
        l_db.clone(),
        StorageEngine::new(l_db),
        l_events,
    )
    .unwrap();
    let l_cancel = CancellationToken::new();
    let _ = leecher
        .start_listener(l_cancel.child_token())
        .await
        .unwrap();
    leecher
        .add_transfer(default_add_req(
            TransferSource::TorrentBytes(raw_cow),
            leecher_dl,
            false,
            None,
        ))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(MonarrEvent::TransferCompleted { info_hash, .. }) = l_rx.recv().await {
                if info_hash == meta_cow.info_hash_v1_hex {
                    return;
                }
            }
        }
    })
    .await
    .expect("CoW overwrite transfer did not complete in 15s");

    let sib_after = std::fs::metadata(&sibling_file).unwrap();
    let target_after = std::fs::metadata(&target_file).unwrap();
    assert_eq!(sib_after.ino(), sibling_orig_ino, "sibling inode changed");
    assert_eq!(sib_after.nlink(), 1, "sibling link count should drop to 1");
    assert_eq!(target_after.nlink(), 1);
    assert_ne!(
        target_after.ino(),
        sibling_orig_ino,
        "torrent file must occupy a fresh CoW inode"
    );
    assert_eq!(
        std::fs::read(&sibling_file).unwrap(),
        old_data,
        "sibling bytes must remain completely untouched"
    );
    assert_eq!(
        std::fs::read(&target_file).unwrap(),
        new_data,
        "torrent file must hold new verified bytes"
    );

    leecher.flush_stopped_announces().await;
    seeder.flush_stopped_announces().await;
    l_cancel.cancel();
    s_cancel.cancel();

    // Part B: 1 corrupt resume JSON among 5 torrents quarantines only the corrupt file and loads the other 4.
    let res_dl = dir.path().join("res5_dl");
    let res_dir = dir.path().join("res5_resume");
    std::fs::create_dir_all(&res_dl).unwrap();

    let db1 = Database::open_in_memory().unwrap();
    let eng1 = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: res_dl.clone(),
            resume_dir: res_dir.clone(),
            ssrf_mitigation: false,
            ..Default::default()
        },
        db1.clone(),
        StorageEngine::new(db1),
        EventBus::default(),
    )
    .unwrap();

    let mut hashes = Vec::new();
    for idx in 0..5u8 {
        let payload = vec![idx + 0x10; 16_384];
        let (raw, meta) = build_singlefile_private_torrent(
            "http://127.0.0.1:9/announce",
            &format!("Gate3.Resume.{idx}.bin"),
            &payload,
            16_384,
        );
        eng1.add_transfer(default_add_req(
            TransferSource::TorrentBytes(raw),
            res_dl.clone(),
            true,
            None,
        ))
        .await
        .unwrap();
        hashes.push(meta.info_hash_v1_hex);
    }
    eng1.flush_stopped_announces().await;

    let corrupt_hash = hashes[2].clone();
    let corrupt_json_path = res_dir.join("state").join(format!("{corrupt_hash}.json"));
    std::fs::write(&corrupt_json_path, b"{\"truncated\": true").unwrap();

    let db2 = Database::open_in_memory().unwrap();
    let eng2 = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: res_dl,
            resume_dir: res_dir.clone(),
            ssrf_mitigation: false,
            ..Default::default()
        },
        db2.clone(),
        StorageEngine::new(db2),
        EventBus::default(),
    )
    .unwrap();

    let loaded = eng2.list_transfers().await.unwrap();
    assert_eq!(loaded.len(), 4, "expected 4 healthy torrents to load");
    let loaded_hashes: Vec<String> = loaded.into_iter().map(|t| t.info_hash).collect();
    for (idx, h) in hashes.iter().enumerate() {
        if idx == 2 {
            assert!(!loaded_hashes.contains(h));
        } else {
            assert!(loaded_hashes.contains(h), "missing healthy torrent {h}");
        }
    }
    assert!(
        res_dir
            .join("state")
            .join(format!("{corrupt_hash}.json.corrupt"))
            .exists(),
        "corrupt resume JSON must be quarantined to .corrupt"
    );
}

#[cfg(not(feature = "bt-public-discovery"))]
#[tokio::test]
async fn gate4_zero_passkey_leakage_across_errors_telemetry_and_security_events() {
    // Bind and drop an ephemeral TCP port so connection is deterministically refused.
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    let secret_announce =
        format!("http://127.0.0.1:{dead_port}/announce?passkey={PASSKEY_SENTINEL}");

    // 1. Direct tracker announce failure must redact the passkey.
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let direct_err = announce_with_guard(
        &http,
        &AnnounceParams {
            announce_url: secret_announce.clone(),
            info_hash: [0x55; 20],
            peer_id: *b"-MN0100-passkeygate4",
            port: 16881,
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
    assert!(
        !direct_err.to_string().contains(PASSKEY_SENTINEL),
        "announce_with_guard error leaked passkey: {direct_err}"
    );

    // 2. Engine-level announce failure, strict-whitelist security event, telemetry snapshot,
    // transfer detail, and diagnosis must never contain the passkey.
    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("dl");
    let resume_dir = dir.path().join("resume");
    std::fs::create_dir_all(&dl_dir).unwrap();

    let (raw, meta) = build_singlefile_private_torrent(
        &secret_announce,
        "Gate4.Passkey.bin",
        &vec![0x99u8; 16_384],
        16_384,
    );
    let (blocked_raw, _) = build_singlefile_private_torrent(
        &format!("https://landof.tv/announce?passkey={PASSKEY_SENTINEL}"),
        "Gate4.Blocked.bin",
        &vec![0x88u8; 16_384],
        16_384,
    );

    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            listen_addr: "127.0.0.1:0".into(),
            download_dir: dl_dir.clone(),
            resume_dir: resume_dir.clone(),
            announce_timeout_secs: 2,
            ssrf_mitigation: false,
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();

    // Trigger strict-whitelist security event with passkey in URL.
    let blocked_err = engine
        .add_transfer(default_add_req(
            TransferSource::TorrentBytes(blocked_raw),
            dl_dir.clone(),
            true,
            None,
        ))
        .await
        .unwrap_err();
    assert!(
        !blocked_err.to_string().contains(PASSKEY_SENTINEL),
        "strict-whitelist policy error leaked passkey: {blocked_err}"
    );

    // Add unreachable-port torrent and wait for at least 1 failed announce.
    engine
        .add_transfer(default_add_req(
            TransferSource::TorrentBytes(raw),
            dl_dir,
            false,
            None,
        ))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snap = engine.telemetry_snapshot().await;
            if snap.counters.announces_failed >= 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("expected failed announce against unreachable port within 5s");

    let snap = engine.telemetry_snapshot().await;
    let snap_json = serde_json::to_string(&snap).unwrap();
    assert!(
        !snap_json.contains(PASSKEY_SENTINEL),
        "telemetry_snapshot leaked passkey: {snap_json}"
    );

    let sec_json = serde_json::to_string(&snap.recent_security_events).unwrap();
    assert!(
        !sec_json.contains(PASSKEY_SENTINEL),
        "security events leaked passkey: {sec_json}"
    );

    let detail = engine
        .inspect_transfer(&meta.info_hash_v1_hex)
        .await
        .unwrap();
    let detail_json = serde_json::to_string(&detail).unwrap();
    assert!(
        !detail_json.contains(PASSKEY_SENTINEL),
        "inspect_transfer leaked passkey: {detail_json}"
    );

    let diag = engine.diagnose_torrent(&meta.info_hash_v1_hex).unwrap();
    let diag_json = serde_json::to_string(&diag).unwrap();
    assert!(
        !diag_json.contains(PASSKEY_SENTINEL),
        "diagnose_torrent leaked passkey: {diag_json}"
    );

    let eng_diag_json = serde_json::to_string(&engine.diagnose().await).unwrap();
    assert!(
        !eng_diag_json.contains(PASSKEY_SENTINEL),
        "engine.diagnose leaked passkey: {eng_diag_json}"
    );

    if let Some(info) = engine.get_transfer(&meta.info_hash_v1_hex).await.unwrap() {
        let info_json = serde_json::to_string(&info).unwrap();
        assert!(
            !info_json.contains(PASSKEY_SENTINEL),
            "get_transfer leaked passkey: {info_json}"
        );
    }

    engine.flush_stopped_announces().await;
}
