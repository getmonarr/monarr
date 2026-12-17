use super::*;
use monarr_core::{config::QbittorrentConfig, InodeRecord, Module};
use monarr_crossseed::TorrentMetainfo;
use monarr_storage::StorageEngine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct MockQbitRow {
    hash: String,
    name: String,
    save_path: String,
    tags: Vec<String>,
    category: String,
    state: String,
    total_size: u64,
    added_on: i64,
    is_private: bool,
    files: Vec<(usize, String, u64)>,
}

struct MockQbitServerState {
    rows: Mutex<HashMap<String, MockQbitRow>>,
    stay_checking: AtomicBool,
    adds: AtomicUsize,
    rechecks: AtomicUsize,
    resumes: AtomicUsize,
}

impl MockQbitServerState {
    fn new(stay_checking: bool) -> Self {
        Self {
            rows: Mutex::new(HashMap::new()),
            stay_checking: AtomicBool::new(stay_checking),
            adds: AtomicUsize::new(0),
            rechecks: AtomicUsize::new(0),
            resumes: AtomicUsize::new(0),
        }
    }
}

fn query_param(target: &str, key: &str) -> Option<String> {
    let query = target.split_once('?')?.1;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(v.to_string());
        }
    }
    None
}

fn form_param(body: &[u8], key: &str) -> Option<String> {
    let raw = String::from_utf8_lossy(body);
    for pair in raw.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(v.replace("%2C", ",").replace("%2F", "/"));
        }
    }
    None
}

fn parse_multipart_qbit_add(
    headers: &HashMap<String, String>,
    body: &[u8],
) -> (Option<TorrentMetainfo>, String, Vec<String>, String) {
    let boundary = headers
        .get("content-type")
        .and_then(|ct| ct.split("boundary=").nth(1))
        .map(|b| b.trim().trim_matches('"').to_string())
        .unwrap_or_default();
    if boundary.is_empty() {
        return (None, String::new(), Vec::new(), String::new());
    }
    let delim = format!("--{boundary}").into_bytes();
    let mut meta: Option<TorrentMetainfo> = None;
    let mut save_path = String::new();
    let mut tags = Vec::new();
    let mut category = String::new();

    let mut pos = 0usize;
    while let Some(rel) = body[pos..].windows(delim.len()).position(|w| w == delim) {
        let after = pos + rel + delim.len();
        if after + 2 <= body.len() && &body[after..after + 2] == b"--" {
            break;
        }
        let after = if after + 2 <= body.len() && &body[after..after + 2] == b"\r\n" {
            after + 2
        } else {
            after
        };
        let Some(next_rel) = body[after..].windows(delim.len()).position(|w| w == delim) else {
            break;
        };
        let mut part = &body[after..after + next_rel];
        if part.ends_with(b"\r\n") {
            part = &part[..part.len() - 2];
        }
        if let Some(hdr_end) = part.windows(4).position(|w| w == b"\r\n\r\n") {
            let hdrs = String::from_utf8_lossy(&part[..hdr_end]);
            let val = &part[hdr_end + 4..];
            if hdrs.contains("name=\"torrents\"") {
                meta = TorrentMetainfo::from_bytes(val).ok();
            } else if hdrs.contains("name=\"savepath\"") {
                save_path = String::from_utf8_lossy(val).trim().to_string();
            } else if hdrs.contains("name=\"tags\"") {
                tags = String::from_utf8_lossy(val)
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            } else if hdrs.contains("name=\"category\"") {
                category = String::from_utf8_lossy(val).trim().to_string();
            }
        }
        pos = after + next_rel;
    }
    (meta, save_path, tags, category)
}

async fn read_http(
    stream: &mut tokio::net::TcpStream,
) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let hdr_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let hdr_str = String::from_utf8_lossy(&buf[..hdr_end]);
    let mut lines = hdr_str.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = HashMap::new();
    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if kl == "content-length" {
                content_len = val.parse().unwrap_or(0);
            }
            headers.insert(kl, val);
        }
    }
    let body_start = hdr_end + 4;
    while buf.len() < body_start + content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let end = (body_start + content_len).min(buf.len());
    Some((method, target, headers, buf[body_start..end].to_vec()))
}

async fn spawn_qbit_server(state: Arc<MockQbitServerState>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                let Some((_method, target, headers, body)) = read_http(&mut sock).await else {
                    return;
                };
                let path = target.split('?').next().unwrap_or(target.as_str());
                let (code, extra_headers, resp_body) = match path {
                    "/api/v2/auth/login" => (
                        200u16,
                        vec![("Set-Cookie", "SID=w10test; Path=/".to_string())],
                        b"Ok.".to_vec(),
                    ),
                    "/api/v2/app/version" => (200, vec![], b"v5.1.0".to_vec()),
                    "/api/v2/app/webapiVersion" => (200, vec![], b"2.11.4".to_vec()),
                    "/api/v2/app/buildInfo" => (
                        200,
                        vec![("Content-Type", "application/json".to_string())],
                        serde_json::to_vec(&json!({"libtorrent": "2.0.14.0"})).unwrap(),
                    ),
                    "/api/v2/app/preferences" => (
                        200,
                        vec![("Content-Type", "application/json".to_string())],
                        b"{}".to_vec(),
                    ),
                    "/api/v2/torrents/add" => {
                        let (meta_opt, save_path, tags, category) =
                            parse_multipart_qbit_add(&headers, &body);
                        if let Some(meta) = meta_opt {
                            st.adds.fetch_add(1, Ordering::SeqCst);
                            let files = meta
                                .files
                                .iter()
                                .enumerate()
                                .map(|(idx, f)| {
                                    let rel = if meta.is_single_file {
                                        meta.name.clone()
                                    } else {
                                        PathBuf::from(&meta.name)
                                            .join(&f.relative_path)
                                            .to_string_lossy()
                                            .into_owned()
                                    };
                                    (idx, rel, f.length)
                                })
                                .collect();
                            let row = MockQbitRow {
                                hash: meta.info_hash_v1_hex.clone(),
                                name: meta.name.clone(),
                                save_path,
                                tags,
                                category,
                                state: "stoppedDL".to_string(),
                                total_size: meta.total_size,
                                added_on: 1_700_000_100,
                                is_private: meta.is_private,
                                files,
                            };
                            st.rows.lock().unwrap().insert(row.hash.clone(), row);
                        }
                        (200, vec![], b"Ok.".to_vec())
                    }
                    "/api/v2/torrents/recheck" => {
                        st.rechecks.fetch_add(1, Ordering::SeqCst);
                        if let Some(hashes) = form_param(&body, "hashes") {
                            let mut guard = st.rows.lock().unwrap();
                            for h in hashes.split('|') {
                                if let Some(row) = guard.get_mut(&h.trim().to_ascii_lowercase()) {
                                    row.state = "checkingUP".to_string();
                                }
                            }
                        }
                        (200, vec![], b"Ok.".to_vec())
                    }
                    "/api/v2/torrents/start" | "/api/v2/torrents/resume" => {
                        st.resumes.fetch_add(1, Ordering::SeqCst);
                        if let Some(hashes) = form_param(&body, "hashes") {
                            let mut guard = st.rows.lock().unwrap();
                            for h in hashes.split('|') {
                                if let Some(row) = guard.get_mut(&h.trim().to_ascii_lowercase()) {
                                    row.state = "uploading".to_string();
                                }
                            }
                        }
                        (200, vec![], b"Ok.".to_vec())
                    }
                    "/api/v2/torrents/stop" | "/api/v2/torrents/pause" => {
                        if let Some(hashes) = form_param(&body, "hashes") {
                            let mut guard = st.rows.lock().unwrap();
                            for h in hashes.split('|') {
                                if let Some(row) = guard.get_mut(&h.trim().to_ascii_lowercase()) {
                                    row.state = "stoppedUP".to_string();
                                }
                            }
                        }
                        (200, vec![], b"Ok.".to_vec())
                    }
                    "/api/v2/torrents/info" => {
                        let filter_hash =
                            query_param(&target, "hashes").map(|h| h.to_ascii_lowercase());
                        let mut guard = st.rows.lock().unwrap();
                        let snap: Vec<Value> = guard
                            .values()
                            .filter(|r| filter_hash.as_deref().is_none_or(|f| f == r.hash))
                            .map(|r| {
                                let cp = PathBuf::from(&r.save_path)
                                    .join(&r.name)
                                    .to_string_lossy()
                                    .into_owned();
                                json!({
                                    "hash": r.hash,
                                    "name": r.name,
                                    "save_path": r.save_path,
                                    "content_path": cp,
                                    "state": r.state,
                                    "progress": 1.0,
                                    "size": r.total_size,
                                    "total_size": r.total_size,
                                    "amount_left": 0,
                                    "added_on": r.added_on,
                                    "completion_on": 1_700_000_200,
                                    "tags": r.tags.join(", "),
                                    "category": r.category,
                                    "tracker": "",
                                    "is_private": r.is_private,
                                })
                            })
                            .collect();
                        if !st.stay_checking.load(Ordering::SeqCst) {
                            for r in guard.values_mut() {
                                if r.state == "checkingUP" {
                                    r.state = "stoppedUP".to_string();
                                }
                            }
                        }
                        (
                            200,
                            vec![("Content-Type", "application/json".to_string())],
                            serde_json::to_vec(&snap).unwrap(),
                        )
                    }
                    "/api/v2/torrents/files" => {
                        let h = query_param(&target, "hash")
                            .map(|v| v.to_ascii_lowercase())
                            .unwrap_or_default();
                        let guard = st.rows.lock().unwrap();
                        let files: Vec<Value> = guard
                            .get(&h)
                            .map(|r| {
                                r.files
                                    .iter()
                                    .map(|(index, name, size)| {
                                        json!({
                                            "index": index,
                                            "name": name,
                                            "size": size,
                                            "priority": 1,
                                            "progress": 1.0,
                                        })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        (
                            200,
                            vec![("Content-Type", "application/json".to_string())],
                            serde_json::to_vec(&files).unwrap(),
                        )
                    }
                    "/api/v2/torrents/properties" => {
                        let h = query_param(&target, "hash")
                            .map(|v| v.to_ascii_lowercase())
                            .unwrap_or_default();
                        let guard = st.rows.lock().unwrap();
                        let body_val = guard
                            .get(&h)
                            .map(|r| {
                                json!({
                                    "save_path": r.save_path,
                                    "addition_date": r.added_on,
                                    "total_size": r.total_size,
                                    "is_private": r.is_private,
                                })
                            })
                            .unwrap_or_else(|| json!({}));
                        (
                            200,
                            vec![("Content-Type", "application/json".to_string())],
                            serde_json::to_vec(&body_val).unwrap(),
                        )
                    }
                    "/api/v2/torrents/trackers" | "/api/v2/torrents/webseeds" => (
                        200,
                        vec![("Content-Type", "application/json".to_string())],
                        b"[]".to_vec(),
                    ),
                    _ => (404, vec![], b"not found".to_vec()),
                };

                let mut head = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp_body.len()
                );
                for (k, v) in extra_headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&resp_body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}")
}

fn encode_bencode_bytes(raw: &[u8]) -> Vec<u8> {
    let mut out = format!("{}:", raw.len()).into_bytes();
    out.extend_from_slice(raw);
    out
}

fn make_single_v1_torrent(
    name: &str,
    payload: &[u8],
    piece_len: usize,
    announce: &str,
    private: bool,
) -> Vec<u8> {
    let mut pieces = Vec::new();
    for chunk in payload.chunks(piece_len) {
        let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, chunk);
        pieces.extend_from_slice(digest.as_ref());
    }
    let mut info = Vec::from(b"d");
    info.extend_from_slice(&encode_bencode_bytes(b"length"));
    info.extend_from_slice(format!("i{}e", payload.len()).as_bytes());
    info.extend_from_slice(&encode_bencode_bytes(b"name"));
    info.extend_from_slice(&encode_bencode_bytes(name.as_bytes()));
    info.extend_from_slice(&encode_bencode_bytes(b"piece length"));
    info.extend_from_slice(format!("i{piece_len}e").as_bytes());
    info.extend_from_slice(&encode_bencode_bytes(b"pieces"));
    info.extend_from_slice(&encode_bencode_bytes(&pieces));
    if private {
        info.extend_from_slice(&encode_bencode_bytes(b"private"));
        info.extend_from_slice(b"i1e");
    }
    info.push(b'e');

    let mut root = Vec::from(b"d");
    root.extend_from_slice(&encode_bencode_bytes(b"announce"));
    root.extend_from_slice(&encode_bencode_bytes(announce.as_bytes()));
    root.extend_from_slice(&encode_bencode_bytes(b"info"));
    root.extend_from_slice(&info);
    root.push(b'e');
    root
}

fn make_runtime_cfg(
    root: &std::path::Path,
    qbit_url: &str,
    link_dir: &std::path::Path,
) -> MonarrConfig {
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = root.to_path_buf();
    cfg.general.db_path = Some(root.join("monarr.db"));
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.bt_external = true;
    cfg.modules.crossseed = true;
    cfg.modules.guardian = true;
    cfg.clients.qbittorrent = Some(QbittorrentConfig {
        id: Some("w10-rt-qbit".to_string()),
        url: qbit_url.to_string(),
        read_only: false,
        ..Default::default()
    });
    cfg.crossseed.link_dir = link_dir.to_path_buf();
    cfg.crossseed.verify_pieces_before_inject = true;
    cfg.crossseed.inject_paused = false;
    cfg.crossseed.strict_tracker_auto_resume_verified = true;
    cfg.crossseed.dry_run = false;
    cfg
}

#[tokio::test]
async fn w10_runtime_crossseed_recovery_across_two_reopens_and_write_gate_lock() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let downloads = root.join("downloads");
    let link_dir = root.join("xseed");
    std::fs::create_dir_all(&downloads).unwrap();
    std::fs::create_dir_all(&link_dir).unwrap();

    let leak_secret = "rt_passkey_do_not_expose_777";
    let pos_payload = vec![0xA1u8; 32 * 1024];
    let pos_path = downloads.join("Runtime.Pos.mkv");
    std::fs::write(&pos_path, &pos_payload).unwrap();
    let pos_bytes = make_single_v1_torrent(
        "Runtime.Pos.mkv",
        &pos_payload,
        16 * 1024,
        &format!("https://rt-pos.example/announce?passkey={leak_secret}"),
        false,
    );
    let pos_hash = TorrentMetainfo::from_bytes(&pos_bytes)
        .unwrap()
        .info_hash_v1_hex;

    let gate_payload = vec![0xB2u8; 32 * 1024];
    let gate_path = downloads.join("Runtime.Gate.mkv");
    std::fs::write(&gate_path, &gate_payload).unwrap();
    let gate_bytes = make_single_v1_torrent(
        "Runtime.Gate.mkv",
        &gate_payload,
        16 * 1024,
        &format!("https://rt-gate.example/announce?passkey={leak_secret}"),
        false,
    );
    let gate_hash = TorrentMetainfo::from_bytes(&gate_bytes)
        .unwrap()
        .info_hash_v1_hex;

    let server_state = Arc::new(MockQbitServerState::new(true));
    let qbit_url = spawn_qbit_server(Arc::clone(&server_state)).await;

    let fast_policy = monarr_crossseed::RecheckPollPolicy {
        poll_interval: Duration::from_millis(10),
        max_wait_before_checking: Duration::from_millis(120),
        max_wait_while_checking: Duration::from_millis(60),
    };

    // Open #1: Inject positive control (with source_owner) + gate-held item while qBit stays checking.
    let cfg = make_runtime_cfg(&root, &qbit_url, &link_dir);
    let pos_src_hash = "src-runtime-pos-1111";
    let gate_src_hash = "src-runtime-gate-2222";
    {
        let rt1 = MonarrRuntime::build(cfg.clone()).await.unwrap();
        assert!(
            rt1.crossseed.scheduled_write_gate().is_some(),
            "MonarrRuntime must wire RuntimeScheduledWriteGate into CrossSeedEngine"
        );
        rt1.crossseed.recheck_policy();
        let pos_id = StorageEngine::inspect_file(&pos_path).unwrap();
        let gate_id = StorageEngine::inspect_file(&gate_path).unwrap();
        {
            let mut rows = server_state.rows.lock().unwrap();
            for (sh, path, sz) in [
                (pos_src_hash, &pos_path, pos_id.size_bytes),
                (gate_src_hash, &gate_path, gate_id.size_bytes),
            ] {
                rows.insert(
                    sh.to_string(),
                    MockQbitRow {
                        hash: sh.to_string(),
                        name: path.file_name().unwrap().to_string_lossy().into_owned(),
                        save_path: downloads.to_string_lossy().into_owned(),
                        tags: Vec::new(),
                        category: String::new(),
                        state: "uploading".to_string(),
                        total_size: sz,
                        added_on: 1_700_000_000,
                        is_private: false,
                        files: vec![(
                            0,
                            path.file_name().unwrap().to_string_lossy().into_owned(),
                            sz,
                        )],
                    },
                );
            }
        }
        for (sh, path, id) in [
            (pos_src_hash, &pos_path, &pos_id),
            (gate_src_hash, &gate_path, &gate_id),
        ] {
            rt1.db
                .upsert_inode(&InodeRecord {
                    path: path.clone(),
                    dev: id.dev,
                    ino: id.ino,
                    nlink: id.nlink,
                    size_bytes: id.size_bytes,
                    partial_hash: None,
                    modified_at: chrono::Utc::now(),
                    source_transfer_hash: Some(sh.to_string()),
                })
                .await
                .unwrap();
        }

        // Inject via an engine sharing the runtime DB/storage/transfers and fast poll window
        // so both entries park in durable `checking_seen`.
        let cs1 = rt1.crossseed.clone().with_recheck_policy(fast_policy);
        for raw in [&pos_bytes, &gate_bytes] {
            let err = cs1.try_match_and_inject(raw, false).await.unwrap_err();
            assert!(
                err.to_string().contains("recheck still in progress"),
                "{err}"
            );
        }
        assert_eq!(server_state.adds.load(Ordering::SeqCst), 2);
        assert_eq!(server_state.rechecks.load(Ordering::SeqCst), 2);
        assert_eq!(server_state.resumes.load(Ordering::SeqCst), 0);

        rt1.shutdown(Duration::from_secs(5)).await;
        drop(rt1);
    }

    // Complete client recheck and simulate source_owner generation drift ONLY for gate_src_hash.
    server_state.stay_checking.store(false, Ordering::SeqCst);
    {
        let mut guard = server_state.rows.lock().unwrap();
        for row in guard.values_mut() {
            if row.state == "checkingUP" {
                row.state = "stoppedUP".to_string();
            }
        }
        if let Some(src_gate) = guard.get_mut(gate_src_hash) {
            src_gate.added_on += 60;
        }
    }

    // Open #2 (Reopen #1): startup CrossSeedEngine::run recovers pos to seeding and holds gate at `held`.
    {
        let rt2 = MonarrRuntime::build(cfg.clone()).await.unwrap();
        let cancel = CancellationToken::new();
        let c_run = cancel.clone();
        let eng = rt2.crossseed.clone().with_recheck_policy(fast_policy);
        let h = tokio::spawn(async move {
            let _ = eng.run(c_run).await;
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if rt2
                    .crossseed
                    .runtime_status()
                    .await
                    .last_recovery_summary
                    .is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        let _ = h.await;

        let st = rt2.crossseed.runtime_status().await;
        let summary = st.last_recovery_summary.as_ref().unwrap();
        assert_eq!(summary.recovered, 1, "{summary:?}");
        assert_eq!(summary.newly_held, 1, "{summary:?}");
        assert_eq!(st.pending_receipts, 0);
        assert_eq!(st.held_receipts, 1);
        assert_eq!(server_state.adds.load(Ordering::SeqCst), 2);
        assert_eq!(server_state.rechecks.load(Ordering::SeqCst), 2);
        assert_eq!(server_state.resumes.load(Ordering::SeqCst), 1);

        let r_pos = rt2
            .db
            .get_kv(&format!("bt.crossseed.v1.{pos_hash}"))
            .await
            .unwrap()
            .unwrap();
        let r_gate = rt2
            .db
            .get_kv(&format!("bt.crossseed.v1.{gate_hash}"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r_pos["stage"], "seeding");
        assert_eq!(r_gate["stage"], "held");
        assert!(!r_pos.to_string().contains(leak_secret));
        assert!(!r_gate.to_string().contains(leak_secret));
        assert!(link_dir.join(&pos_hash).join("Runtime.Pos.mkv").exists());
        assert!(link_dir.join(&gate_hash).join("Runtime.Gate.mkv").exists());
        assert_eq!(
            server_state
                .rows
                .lock()
                .unwrap()
                .get(&gate_hash)
                .unwrap()
                .state,
            "stoppedUP"
        );

        rt2.shutdown(Duration::from_secs(5)).await;
        drop(rt2);
    }

    // Open #3 (Reopen #2): lock_runtime_mutations=true -> RuntimeScheduledWriteGate is active,
    // replay via CrossSeedEngine::run is idempotent with 0 extra add/recheck/resume.
    {
        let mut locked_cfg = cfg.clone();
        locked_cfg.general.lock_runtime_mutations = true;
        let rt3 = MonarrRuntime::build(locked_cfg).await.unwrap();
        let cancel = CancellationToken::new();
        let c_run = cancel.clone();
        let eng = rt3.crossseed.clone().with_recheck_policy(fast_policy);
        let h = tokio::spawn(async move {
            let _ = eng.run(c_run).await;
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if rt3
                    .crossseed
                    .runtime_status()
                    .await
                    .last_recovery_summary
                    .is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        let _ = h.await;

        assert_eq!(server_state.adds.load(Ordering::SeqCst), 2);
        assert_eq!(server_state.rechecks.load(Ordering::SeqCst), 2);
        assert_eq!(server_state.resumes.load(Ordering::SeqCst), 1);

        // Also verify RuntimeScheduledWriteGate denies fresh injection cleanly when locked.
        let blocked_payload = vec![0xC3u8; 32 * 1024];
        let blocked_path = downloads.join("Runtime.Locked.mkv");
        std::fs::write(&blocked_path, &blocked_payload).unwrap();
        let blocked_bytes = make_single_v1_torrent(
            "Runtime.Locked.mkv",
            &blocked_payload,
            16 * 1024,
            &format!("https://rt-locked.example/announce?passkey={leak_secret}"),
            false,
        );
        rt3.storage.scan_root(&downloads, false).await.unwrap();
        let lock_err = rt3
            .crossseed
            .try_match_and_inject(&blocked_bytes, false)
            .await
            .unwrap_err();
        assert!(
            lock_err.to_string().contains("mutation lock")
                || lock_err.to_string().contains("held")
                || lock_err.to_string().contains("lock"),
            "unexpected RuntimeScheduledWriteGate error: {lock_err}"
        );
        assert_eq!(server_state.adds.load(Ordering::SeqCst), 2);

        rt3.shutdown(Duration::from_secs(5)).await;
    }
}
