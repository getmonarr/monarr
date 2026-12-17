//! W12 integrated local runtime controls path (`MonarrRuntime` + `WebServerModule` HTTP endpoints).

use super::*;
use monarr_core::{SecretString, TransferBackendKind};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::RwLock as StdRwLock;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct MockTorznabState {
    base_url: String,
    advertise_upgrade: Arc<AtomicBool>,
    search_calls: Arc<AtomicUsize>,
    pack_fetches: Arc<AtomicUsize>,
    upgrade_fetches: Arc<AtomicUsize>,
    pack_torrent: Vec<u8>,
    upgrade_torrent: Vec<u8>,
    hash_pack: String,
    hash_upgrade: String,
}

#[derive(Clone)]
struct MockQbitTorrent {
    hash: String,
    name: String,
    state: String,
    category: String,
    tags: Vec<String>,
    save_path: String,
    content_path: String,
    size: u64,
    progress: f64,
    ratio: f64,
    seeding_time: u64,
    tracker: String,
    is_private: bool,
    files: Vec<(String, u64)>,
}

struct MockQbitState {
    known_torrents: HashMap<Vec<u8>, MockQbitTorrent>,
    torrents: StdRwLock<Vec<MockQbitTorrent>>,
    add_counts: StdRwLock<HashMap<String, usize>>,
    deleted_hashes: StdRwLock<Vec<String>>,
}

impl MockQbitState {
    fn set_completed(&self, hash: &str) {
        let mut guard = self.torrents.write().unwrap();
        if let Some(tr) = guard.iter_mut().find(|t| t.hash.eq_ignore_ascii_case(hash)) {
            tr.state = "stalledUP".to_string();
            tr.progress = 1.0;
        }
    }

    fn snapshot(&self, hash: &str) -> Option<MockQbitTorrent> {
        self.torrents
            .read()
            .unwrap()
            .iter()
            .find(|t| t.hash.eq_ignore_ascii_case(hash))
            .cloned()
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_multipart_parts(content_type: &str, body: &[u8]) -> Option<HashMap<String, Vec<u8>>> {
    let raw_boundary = content_type
        .split("boundary=")
        .nth(1)?
        .split(';')
        .next()?
        .trim();
    let boundary = raw_boundary.trim_matches('"');
    let marker = format!("--{boundary}").into_bytes();
    let mut parts = HashMap::new();
    let mut pos = find_bytes(body, &marker)?;
    while let Some(rel_next) = find_bytes(&body[pos + marker.len()..], &marker) {
        let slice = &body[pos + marker.len()..pos + marker.len() + rel_next];
        pos += marker.len() + rel_next;
        if let Some(hdr_end) = find_bytes(slice, b"\r\n\r\n") {
            let hdr_str = String::from_utf8_lossy(&slice[..hdr_end]);
            let mut val = &slice[hdr_end + 4..];
            if val.ends_with(b"\r\n") {
                val = &val[..val.len() - 2];
            }
            if let Some(name_part) = hdr_str.split("name=\"").nth(1) {
                if let Some(name) = name_part.split('"').next() {
                    parts.insert(name.to_string(), val.to_vec());
                }
            }
        }
    }
    Some(parts)
}

fn parse_query_map(query: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

fn spawn_http_mock<F>(
    listener: TcpListener,
    stop: CancellationToken,
    handler: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn(&str, &str, &str, &str, &[u8]) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
{
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let (socket, _) = tokio::select! {
                res = listener.accept() => match res {
                    Ok(pair) => pair,
                    Err(_) => break,
                },
                _ = stop.cancelled() => break,
            };
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut reader = BufReader::new(socket);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let target = parts.next().unwrap_or("/");
                let (path, query) = target.split_once('?').unwrap_or((target, ""));
                let mut content_length = 0usize;
                let mut content_type = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().unwrap_or(0);
                        } else if k.trim().eq_ignore_ascii_case("content-type") {
                            content_type = v.trim().to_string();
                        }
                    }
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 && reader.read_exact(&mut body).await.is_err() {
                    return;
                }
                let (status, ct, payload) = h(method, path, query, &content_type, &body);
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    404 => "Not Found",
                    _ => "Error",
                };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let sock = reader.get_mut();
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&payload).await;
            });
        }
    })
}

fn handle_torznab(st: &MockTorznabState, path: &str, query: &str) -> (u16, &'static str, Vec<u8>) {
    match path {
        "/api" => {
            let params = parse_query_map(query);
            if params.get("t").map(String::as_str) == Some("caps") {
                let caps = r#"<?xml version="1.0" encoding="UTF-8"?>
<caps>
  <searching>
    <search available="yes" supportedParams="q"/>
    <tv-search available="yes" supportedParams="q,season,ep"/>
  </searching>
  <categories>
    <category id="5000" name="TV"><subcat id="5040" name="TV/HD"/></category>
  </categories>
</caps>"#;
                return (200, "application/xml", caps.as_bytes().to_vec());
            }
            st.search_calls.fetch_add(1, Ordering::SeqCst);
            let mut items = format!(
                r#"<item>
      <title>Night.Ferry.S01.720p.WEB-DL-W12PACK</title>
      <guid>w12-pack</guid>
      <link>{base}/dl/pack.torrent</link>
      <enclosure url="{base}/dl/pack.torrent" length="1073741824" type="application/x-bittorrent"/>
      <torznab:attr name="category" value="5040"/>
      <torznab:attr name="seeders" value="24"/>
      <torznab:attr name="peers" value="28"/>
      <torznab:attr name="infohash" value="{hash}"/>
    </item>"#,
                base = st.base_url,
                hash = st.hash_pack
            );
            if st.advertise_upgrade.load(Ordering::SeqCst) {
                items.push_str(&format!(
                    r#"<item>
      <title>Night.Ferry.S01E01.1080p.BluRay-W12UPG</title>
      <guid>w12-upg</guid>
      <link>{base}/dl/upgrade.torrent</link>
      <enclosure url="{base}/dl/upgrade.torrent" length="536870912" type="application/x-bittorrent"/>
      <torznab:attr name="category" value="5040"/>
      <torznab:attr name="seeders" value="32"/>
      <torznab:attr name="peers" value="36"/>
      <torznab:attr name="infohash" value="{hash}"/>
    </item>"#,
                    base = st.base_url,
                    hash = st.hash_upgrade
                ));
            }
            let rss = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel><title>TorznabW12</title>{items}</channel>
</rss>"#
            );
            (200, "application/xml", rss.into_bytes())
        }
        "/dl/pack.torrent" => {
            st.pack_fetches.fetch_add(1, Ordering::SeqCst);
            (200, "application/x-bittorrent", st.pack_torrent.clone())
        }
        "/dl/upgrade.torrent" => {
            st.upgrade_fetches.fetch_add(1, Ordering::SeqCst);
            (200, "application/x-bittorrent", st.upgrade_torrent.clone())
        }
        _ => (404, "text/plain", b"not found".to_vec()),
    }
}

fn handle_qbit(
    st: &MockQbitState,
    method: &str,
    path: &str,
    query: &str,
    content_type: &str,
    body: &[u8],
) -> (u16, &'static str, Vec<u8>) {
    match (method, path) {
        (_, "/api/v2/auth/login") => (200, "text/plain", b"Ok.".to_vec()),
        (_, "/api/v2/app/version") => (200, "text/plain", b"v5.2.3".to_vec()),
        (_, "/api/v2/app/webapiVersion") => (200, "text/plain", b"2.15.1".to_vec()),
        (_, "/api/v2/app/buildInfo") => (
            200,
            "application/json",
            br#"{"qt":"6.8.1","libtorrent":"2.0.14.0","boost":"1.86.0"}"#.to_vec(),
        ),
        (_, "/api/v2/app/preferences") => (
            200,
            "application/json",
            br#"{"anonymous_mode":false}"#.to_vec(),
        ),
        ("POST", "/api/v2/torrents/add") => {
            let Some(parts) = parse_multipart_parts(content_type, body) else {
                return (400, "text/plain", b"Fails.".to_vec());
            };
            let Some(torrent_bytes) = parts.get("torrents") else {
                return (400, "text/plain", b"Fails.".to_vec());
            };
            let Some(mut entry) = st.known_torrents.get(torrent_bytes).cloned() else {
                return (400, "text/plain", b"Fails.".to_vec());
            };
            if let Some(cat) = parts.get("category") {
                let s = String::from_utf8_lossy(cat).trim().to_string();
                if !s.is_empty() {
                    entry.category = s;
                }
            }
            if let Some(tags) = parts.get("tags") {
                for tag in String::from_utf8_lossy(tags).split(',') {
                    let clean = tag.trim().to_string();
                    if !clean.is_empty() && !entry.tags.iter().any(|t| t == &clean) {
                        entry.tags.push(clean);
                    }
                }
            }
            *st.add_counts
                .write()
                .unwrap()
                .entry(entry.hash.clone())
                .or_insert(0) += 1;
            let mut guard = st.torrents.write().unwrap();
            if let Some(existing) = guard
                .iter_mut()
                .find(|t| t.hash.eq_ignore_ascii_case(&entry.hash))
            {
                for tag in entry.tags {
                    if !existing.tags.iter().any(|t| t == &tag) {
                        existing.tags.push(tag);
                    }
                }
            } else {
                guard.push(entry);
            }
            (200, "text/plain", b"Ok.".to_vec())
        }
        (_, "/api/v2/sync/maindata") => {
            let params = parse_query_map(query);
            let req_rid: u64 = params.get("rid").and_then(|s| s.parse().ok()).unwrap_or(0);
            let rows = st.torrents.read().unwrap().clone();
            let mut torrents = serde_json::Map::new();
            for tr in rows {
                torrents.insert(
                    tr.hash.clone(),
                    json!({
                        "name": tr.name,
                        "state": tr.state,
                        "category": tr.category,
                        "tags": tr.tags.join(","),
                        "save_path": tr.save_path,
                        "content_path": tr.content_path,
                        "size": tr.size,
                        "downloaded": if tr.progress >= 1.0 { tr.size } else { tr.size / 2 },
                        "uploaded": (tr.size as f64 * tr.ratio) as u64,
                        "progress": tr.progress,
                        "ratio": tr.ratio,
                        "seeding_time": tr.seeding_time,
                        "added_on": 1_700_000_000_i64,
                        "completion_on": if tr.progress >= 1.0 { 1_700_000_100_i64 } else { 0_i64 },
                        "tracker": tr.tracker,
                        "private": tr.is_private,
                    }),
                );
            }
            let body = json!({
                "rid": req_rid.saturating_add(1),
                "full_update": true,
                "torrents": torrents,
            });
            (200, "application/json", serde_json::to_vec(&body).unwrap())
        }
        (_, "/api/v2/torrents/info") => {
            let params = parse_query_map(query);
            let hashes_filter: Option<Vec<String>> = params.get("hashes").map(|s| {
                s.split('|')
                    .map(|h| h.trim().to_ascii_lowercase())
                    .filter(|h| !h.is_empty())
                    .collect()
            });
            let include_trackers =
                params.get("includeTrackers").map(String::as_str) == Some("true");
            let include_files = params.get("includeFiles").map(String::as_str) == Some("true");
            let rows: Vec<MockQbitTorrent> = st
                .torrents
                .read()
                .unwrap()
                .iter()
                .filter(|tr| {
                    hashes_filter
                        .as_ref()
                        .is_none_or(|hs| hs.iter().any(|h| h == &tr.hash.to_ascii_lowercase()))
                })
                .cloned()
                .collect();
            let payload: Vec<Value> = rows
                .into_iter()
                .map(|tr| {
                    let mut obj = json!({
                        "hash": tr.hash,
                        "name": tr.name,
                        "state": tr.state,
                        "category": tr.category,
                        "tags": tr.tags.join(","),
                        "save_path": tr.save_path,
                        "content_path": tr.content_path,
                        "size": tr.size,
                        "downloaded": if tr.progress >= 1.0 { tr.size } else { tr.size / 2 },
                        "uploaded": (tr.size as f64 * tr.ratio) as u64,
                        "progress": tr.progress,
                        "ratio": tr.ratio,
                        "seeding_time": tr.seeding_time,
                        "added_on": 1_700_000_000_i64,
                        "completion_on": if tr.progress >= 1.0 { 1_700_000_100_i64 } else { 0_i64 },
                        "tracker": tr.tracker,
                        "private": tr.is_private,
                    });
                    if include_trackers {
                        obj["trackers"] = json!([{
                            "url": tr.tracker,
                            "status": 2,
                            "tier": 0,
                            "msg": "Working"
                        }]);
                    }
                    if include_files {
                        let files: Vec<Value> = tr
                            .files
                            .iter()
                            .enumerate()
                            .map(|(idx, (name, sz))| {
                                json!({
                                    "index": idx,
                                    "name": name,
                                    "size": sz,
                                    "progress": tr.progress
                                })
                            })
                            .collect();
                        obj["files"] = Value::Array(files);
                    }
                    obj
                })
                .collect();
            (
                200,
                "application/json",
                serde_json::to_vec(&payload).unwrap(),
            )
        }
        (_, "/api/v2/torrents/files") => {
            let params = parse_query_map(query);
            let hash = params.get("hash").map(String::as_str).unwrap_or("");
            let rows = st.torrents.read().unwrap();
            let Some(tr) = rows.iter().find(|t| t.hash.eq_ignore_ascii_case(hash)) else {
                return (404, "application/json", b"[]".to_vec());
            };
            let files: Vec<Value> = tr
                .files
                .iter()
                .enumerate()
                .map(|(idx, (name, sz))| {
                    json!({
                        "index": idx,
                        "name": name,
                        "size": sz,
                        "progress": tr.progress
                    })
                })
                .collect();
            (200, "application/json", serde_json::to_vec(&files).unwrap())
        }
        (_, "/api/v2/torrents/trackers") => {
            let params = parse_query_map(query);
            let hash = params.get("hash").map(String::as_str).unwrap_or("");
            let rows = st.torrents.read().unwrap();
            let Some(tr) = rows.iter().find(|t| t.hash.eq_ignore_ascii_case(hash)) else {
                return (404, "application/json", b"[]".to_vec());
            };
            let trackers = json!([{
                "url": tr.tracker,
                "status": 2,
                "tier": 0,
                "msg": "Working"
            }]);
            (
                200,
                "application/json",
                serde_json::to_vec(&trackers).unwrap(),
            )
        }
        (_, "/api/v2/torrents/webseeds") => (200, "application/json", b"[]".to_vec()),
        (_, "/api/v2/sync/torrentPeers") => (
            200,
            "application/json",
            br#"{"rid":1,"full_update":true,"peers":{}}"#.to_vec(),
        ),
        (_, "/api/v2/torrents/properties") => {
            let params = parse_query_map(query);
            let hash = params.get("hash").map(String::as_str).unwrap_or("");
            let rows = st.torrents.read().unwrap();
            let Some(tr) = rows.iter().find(|t| t.hash.eq_ignore_ascii_case(hash)) else {
                return (404, "application/json", b"{}".to_vec());
            };
            let props = json!({
                "save_path": tr.save_path,
                "share_ratio": tr.ratio,
                "seeding_time": tr.seeding_time,
                "is_private": tr.is_private
            });
            (200, "application/json", serde_json::to_vec(&props).unwrap())
        }
        ("POST", "/api/v2/torrents/addTags") => {
            let form = parse_query_map(&String::from_utf8_lossy(body));
            if let (Some(hashes), Some(tags)) = (form.get("hashes"), form.get("tags")) {
                let mut guard = st.torrents.write().unwrap();
                for h in hashes.split('|') {
                    if let Some(tr) = guard.iter_mut().find(|t| t.hash.eq_ignore_ascii_case(h)) {
                        for tag in tags.split(',') {
                            let clean = tag.trim().to_string();
                            if !clean.is_empty() && !tr.tags.iter().any(|t| t == &clean) {
                                tr.tags.push(clean);
                            }
                        }
                    }
                }
            }
            (200, "text/plain", b"Ok.".to_vec())
        }
        ("POST", "/api/v2/torrents/delete") => {
            let form = parse_query_map(&String::from_utf8_lossy(body));
            if let Some(hashes) = form.get("hashes") {
                let mut del = st.deleted_hashes.write().unwrap();
                for h in hashes.split('|') {
                    if !h.trim().is_empty() {
                        del.push(h.trim().to_string());
                    }
                }
            }
            (200, "text/plain", b"Ok.".to_vec())
        }
        (
            "POST",
            "/api/v2/torrents/removeTags"
            | "/api/v2/torrents/setCategory"
            | "/api/v2/torrents/setShareLimits"
            | "/api/v2/torrents/pause"
            | "/api/v2/torrents/resume"
            | "/api/v2/torrents/reannounce",
        ) => (200, "text/plain", b"Ok.".to_vec()),
        _ => (404, "text/plain", b"not found".to_vec()),
    }
}

async fn start_runtime_and_web(
    mut cfg: MonarrConfig,
) -> anyhow::Result<(
    Arc<MonarrRuntime>,
    String,
    CancellationToken,
    tokio::task::JoinHandle<monarr_core::Result<()>>,
)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    cfg.web.bind_addr = addr.to_string();
    let rt = MonarrRuntime::build(cfg).await?;
    rt.registry.start_enabled().await;
    let web = WebServerModule::with_live_config(
        WebAppState {
            cfg: rt.base_config.web.clone(),
            control: rt.clone(),
            mcp: None,
            events: rt.events.clone(),
        },
        Some(rt.mediaserver.clone().router()),
        rt.live_web_cfg.clone(),
    )
    .with_listener(Some(listener));
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let server = tokio::spawn(async move { monarr_core::Module::run(&web, token).await });
    Ok((rt, format!("http://{addr}"), cancel, server))
}

async fn shutdown_runtime_and_web(
    rt: Arc<MonarrRuntime>,
    cancel: CancellationToken,
    server: tokio::task::JoinHandle<monarr_core::Result<()>>,
) -> anyhow::Result<()> {
    cancel.cancel();
    server
        .await
        .map_err(|e| MonarrError::Internal(format!("web task panicked: {e}")))??;
    rt.shutdown(Duration::from_secs(5)).await;
    assert_eq!(
        Arc::strong_count(&rt),
        1,
        "runtime Arc must drop completely before reopening SQLite"
    );
    drop(rt);
    Ok(())
}

async fn verify_stream_full_and_range(
    http: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    mf_id: &str,
    expected_bytes: &[u8],
) -> anyhow::Result<()> {
    let stream_url = format!("{base_url}/media/Videos/{mf_id}/stream");
    let anon = http.get(&stream_url).send().await?;
    assert!(matches!(anon.status().as_u16(), 401 | 403));

    let info = http
        .get(format!("{base_url}/media/Videos/{mf_id}/media-info"))
        .bearer_auth(api_key)
        .header("x-monarr-playback", "1")
        .send()
        .await?;
    assert_eq!(info.status(), 200);
    let cookie = info.headers()["set-cookie"]
        .to_str()
        .map_err(|e| MonarrError::Parse(e.to_string()))?
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    assert!(cookie.starts_with("monarr_play="));

    let full = http
        .get(&stream_url)
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await?;
    assert_eq!(full.status(), 200);
    let body = full.bytes().await?;
    assert_eq!(body.as_ref(), expected_bytes);

    let start = 17usize;
    let end = 144usize;
    let ranged = http
        .get(&stream_url)
        .header(reqwest::header::COOKIE, &cookie)
        .header(reqwest::header::RANGE, format!("bytes={start}-{end}"))
        .send()
        .await?;
    assert_eq!(ranged.status(), 206);
    assert_eq!(
        ranged.headers()[reqwest::header::CONTENT_RANGE]
            .to_str()
            .unwrap(),
        format!("bytes {start}-{end}/{}", expected_bytes.len())
    );
    let slice = ranged.bytes().await?;
    assert_eq!(slice.as_ref(), &expected_bytes[start..=end]);
    Ok(())
}

#[cfg(all(
    feature = "media-tv",
    feature = "bt-external",
    feature = "mediaserver",
    feature = "indexers",
    feature = "guardian"
))]
#[tokio::test]
async fn w12_integrated_runtime_controls_pack_obstruction_upgrade_reopens_and_playback(
) -> anyhow::Result<()> {
    let tmp = TempDirGuard::new("monarr-w12-runtime-controls");
    let root = tmp.0.canonicalize()?;
    let dl_root = root.join("downloads");
    let tv_root = root.join("tv");
    let movie_root = root.join("movies");
    let protected_root = root.join("protected-seed-lib");
    let db_path = root.join("monarr-w12.sqlite");
    let pack_dir = dl_root.join("Night.Ferry.S01.720p.WEB-DL-W12PACK");
    let upg_dir = dl_root.join("Night.Ferry.S01E01.1080p.BluRay-W12UPG");
    let paused_dir = dl_root.join("paused-sibling");
    let protected_dl_dir = dl_root.join("protected-seed");
    for d in [
        &tv_root,
        &movie_root,
        &protected_root,
        &pack_dir,
        &upg_dir,
        &paused_dir,
        &protected_dl_dir,
    ] {
        std::fs::create_dir_all(d)?;
    }

    let make_mkv = |tag: &[u8], len: usize| -> Vec<u8> {
        let mut out = vec![0x1a, 0x45, 0xdf, 0xa3];
        out.extend_from_slice(tag);
        out.resize(len, b'W');
        out
    };
    let e01_name = "Night.Ferry.S01E01.720p.WEB-DL.mkv";
    let e02_name = "Night.Ferry.S01E02.720p.WEB-DL.mkv";
    let upg_name = "Night.Ferry.S01E01.1080p.BluRay.mkv";
    let e01_bytes = make_mkv(b"W12-PACK-E01-720P", 4096);
    let e02_bytes = make_mkv(b"W12-PACK-E02-720P", 4096);
    let upg_bytes = make_mkv(b"W12-UPGRADE-E01-1080P-BLURAY", 5120);
    std::fs::write(pack_dir.join(e01_name), &e01_bytes)?;
    std::fs::write(pack_dir.join(e02_name), &e02_bytes)?;
    std::fs::write(upg_dir.join(upg_name), &upg_bytes)?;

    let paused_file = paused_dir.join("Night.Ferry.S01E03.720p.WEB-DL.mkv");
    std::fs::write(&paused_file, b"paused-sibling-bytes")?;
    let protected_dl_file = protected_dl_dir.join("Protected.Seed.S01.mkv");
    let protected_lib_file = protected_root.join("Protected.Seed.S01.mkv");
    std::fs::write(&protected_dl_file, b"protected-seed-bytes")?;
    std::fs::hard_link(&protected_dl_file, &protected_lib_file)?;

    fn build_private_v1_torrent(
        announce: &str,
        dir_name: &str,
        files: &[(&str, &[u8])],
    ) -> Vec<u8> {
        let mut out = build_bencoded_v1_torrent(announce, dir_name, files);
        // Canonical bencode info dict order places `7:privatei1e` immediately after `6:pieces...`.
        assert!(out.ends_with(b"ee"));
        out.truncate(out.len() - 2);
        out.extend_from_slice(b"7:privatei1eee");
        out
    }

    let idx_listener = TcpListener::bind("127.0.0.1:0").await?;
    let idx_base = format!("http://{}", idx_listener.local_addr()?);
    let idx_announce = format!("{idx_base}/announce");

    let pack_torrent = build_private_v1_torrent(
        &idx_announce,
        "Night.Ferry.S01.720p.WEB-DL-W12PACK",
        &[(e01_name, &e01_bytes), (e02_name, &e02_bytes)],
    );
    let upg_torrent = build_private_v1_torrent(
        &idx_announce,
        "Night.Ferry.S01E01.1080p.BluRay-W12UPG",
        &[(upg_name, &upg_bytes)],
    );
    let hash_pack = TransferRouter::extract_info_hash_from_request(
        &monarr_core::AddTransferRequest::from_source(monarr_core::TransferSource::TorrentBytes(
            pack_torrent.clone(),
        )),
    )
    .expect("pack info_hash");
    let hash_upgrade = TransferRouter::extract_info_hash_from_request(
        &monarr_core::AddTransferRequest::from_source(monarr_core::TransferSource::TorrentBytes(
            upg_torrent.clone(),
        )),
    )
    .expect("upgrade info_hash");
    assert_ne!(hash_pack, hash_upgrade);

    let advertise_upgrade = Arc::new(AtomicBool::new(false));
    let search_calls = Arc::new(AtomicUsize::new(0));
    let pack_fetches = Arc::new(AtomicUsize::new(0));
    let upgrade_fetches = Arc::new(AtomicUsize::new(0));
    let idx_state = Arc::new(MockTorznabState {
        base_url: idx_base.clone(),
        advertise_upgrade: advertise_upgrade.clone(),
        search_calls: search_calls.clone(),
        pack_fetches: pack_fetches.clone(),
        upgrade_fetches: upgrade_fetches.clone(),
        pack_torrent: pack_torrent.clone(),
        upgrade_torrent: upg_torrent.clone(),
        hash_pack: hash_pack.clone(),
        hash_upgrade: hash_upgrade.clone(),
    });
    let mock_cancel = CancellationToken::new();
    let idx_task = spawn_http_mock(
        idx_listener,
        mock_cancel.clone(),
        move |_method, path, query, _ct, _body| handle_torznab(&idx_state, path, query),
    );

    let hash_paused = "1111111111111111111111111111111111111111".to_string();
    let hash_protected = "2222222222222222222222222222222222222222".to_string();
    let paused_sib = MockQbitTorrent {
        hash: hash_paused.clone(),
        name: "Night.Ferry.S01E03.Paused".into(),
        state: "pausedUP".into(),
        category: "tv".into(),
        tags: vec!["keep".into()],
        save_path: dl_root.to_string_lossy().into_owned(),
        content_path: paused_file.to_string_lossy().into_owned(),
        size: 20,
        progress: 1.0,
        ratio: 0.2,
        seeding_time: 3600,
        tracker: "https://broadcasthe.net/announce".into(),
        is_private: true,
        files: vec![(
            "paused-sibling/Night.Ferry.S01E03.720p.WEB-DL.mkv".into(),
            20,
        )],
    };
    let protected_sib = MockQbitTorrent {
        hash: hash_protected.clone(),
        name: "Protected.Seed.S01".into(),
        state: "stalledUP".into(),
        category: "tv".into(),
        tags: vec!["keep".into()],
        save_path: dl_root.to_string_lossy().into_owned(),
        content_path: protected_dl_file.to_string_lossy().into_owned(),
        size: 20,
        progress: 1.0,
        ratio: 0.5,
        seeding_time: 36000,
        tracker: "https://broadcasthe.net/announce".into(),
        is_private: true,
        files: vec![("protected-seed/Protected.Seed.S01.mkv".into(), 20)],
    };
    let mut known_torrents = HashMap::new();
    known_torrents.insert(
        pack_torrent,
        MockQbitTorrent {
            hash: hash_pack.clone(),
            name: "Night.Ferry.S01.720p.WEB-DL-W12PACK".into(),
            state: "downloading".into(),
            category: "tv".into(),
            tags: Vec::new(),
            save_path: dl_root.to_string_lossy().into_owned(),
            content_path: pack_dir.to_string_lossy().into_owned(),
            size: (e01_bytes.len() + e02_bytes.len()) as u64,
            progress: 0.5,
            ratio: 0.3,
            seeding_time: 7200,
            tracker: idx_announce.clone(),
            is_private: true,
            files: vec![
                (
                    format!("Night.Ferry.S01.720p.WEB-DL-W12PACK/{e01_name}"),
                    e01_bytes.len() as u64,
                ),
                (
                    format!("Night.Ferry.S01.720p.WEB-DL-W12PACK/{e02_name}"),
                    e02_bytes.len() as u64,
                ),
            ],
        },
    );
    known_torrents.insert(
        upg_torrent,
        MockQbitTorrent {
            hash: hash_upgrade.clone(),
            name: "Night.Ferry.S01E01.1080p.BluRay-W12UPG".into(),
            state: "downloading".into(),
            category: "tv".into(),
            tags: Vec::new(),
            save_path: dl_root.to_string_lossy().into_owned(),
            content_path: upg_dir.to_string_lossy().into_owned(),
            size: upg_bytes.len() as u64,
            progress: 0.5,
            ratio: 0.4,
            seeding_time: 1800,
            tracker: idx_announce,
            is_private: true,
            files: vec![(
                format!("Night.Ferry.S01E01.1080p.BluRay-W12UPG/{upg_name}"),
                upg_bytes.len() as u64,
            )],
        },
    );
    let qb_state = Arc::new(MockQbitState {
        known_torrents,
        torrents: StdRwLock::new(vec![paused_sib, protected_sib]),
        add_counts: StdRwLock::new(HashMap::new()),
        deleted_hashes: StdRwLock::new(Vec::new()),
    });
    let qb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let qb_url = format!("http://{}", qb_listener.local_addr()?);
    let qb_state_srv = Arc::clone(&qb_state);
    let qb_task = spawn_http_mock(
        qb_listener,
        mock_cancel.clone(),
        move |method, path, query, ct, body| {
            handle_qbit(&qb_state_srv, method, path, query, ct, body)
        },
    );

    let api_key = "w12-runtime-control-key";
    let build_cfg = || {
        let mut cfg = test_monarr_config(&root);
        cfg.general.db_path = Some(db_path.clone());
        cfg.general.lock_runtime_mutations = false;
        cfg.storage.download_roots = vec![dl_root.clone()];
        cfg.storage.media_roots = vec![tv_root.clone(), movie_root.clone(), protected_root.clone()];
        cfg.storage.import_mode = ImportMode::Hardlink;
        cfg.media.tv_root = tv_root.clone();
        cfg.media.movie_root = movie_root.clone();
        cfg.media.tv_download_category = "tv".into();
        cfg.media.tv_automation_enabled = true;
        cfg.media.tv_automation_dry_run = false;
        cfg.media.auto_import_on_complete = true;
        cfg.media.metadata_backfill_enabled = false;
        cfg.modules.web = false;
        cfg.modules.indexers = true;
        cfg.modules.bt_external = true;
        cfg.modules.media_tv = true;
        cfg.modules.mediaserver = true;
        cfg.modules.guardian = true;
        cfg.globe.auto_detect_wan_home = false;
        cfg.web.auth_bypass_local_lan = false;
        cfg.web.auth_token = Some(SecretString::new(api_key));
        cfg.web.sonarr_compat_api_key = Some(SecretString::new(api_key));
        cfg.web.enable_sonarr_compat = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".into());
        cfg.clients = ExternalClientsConfig {
            default_backend: TransferBackendKind::Qbittorrent,
            sync_interval_secs: 600,
            qbittorrent: Some(monarr_core::config::QbittorrentConfig {
                id: Some("qbit-w12".into()),
                url: qb_url.clone(),
                default_category: Some("tv".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        cfg.indexers = vec![monarr_core::config::IndexerConfig {
            id: "torznab-w12".into(),
            name: "TorznabW12".into(),
            kind: monarr_core::config::IndexerKind::Torznab,
            url: format!("{idx_base}/api"),
            api_key: Some(SecretString::new("tz-w12-key")),
            categories: vec![5000, 5040],
            burst: 30,
            requests_per_minute: 120,
            ignore_env_proxy: Some(true),
            ..Default::default()
        }];
        cfg
    };

    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;

    // =========================================================================
    // BOOT #1: Search & grab 2-episode pack via HTTP control endpoints,
    // verify duplicate grab rejected, obstruct E02, import E01, cleanly shutdown
    // =========================================================================
    let (series_id, e01_id, e02_id, e01_initial_mf_id, e02_obstructed_dest) = {
        let (rt, base, cancel, server) = start_runtime_and_web(build_cfg()).await?;

        let series: Value = http
            .post(format!("{base}/api/v1/library"))
            .bearer_auth(api_key)
            .json(&json!({
                "kind": "tv",
                "title": "Night Ferry",
                "year": 2024,
                "monitored": true,
                "quality_profile": "HD-1080p",
                "root_path": tv_root
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let series_id = series["id"].as_str().unwrap().to_string();

        let s01: Value = http
            .post(format!("{base}/api/v1/library/{series_id}/nodes"))
            .bearer_auth(api_key)
            .json(&json!({
                "node_kind": "season",
                "index_number": 1,
                "title": "Season 1",
                "monitored": true
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let s01_id = s01["id"].as_str().unwrap().to_string();

        let e01: Value = http
            .post(format!("{base}/api/v1/library/{series_id}/nodes"))
            .bearer_auth(api_key)
            .json(&json!({
                "node_kind": "episode",
                "parent_node_id": s01_id,
                "index_number": 1,
                "secondary_index": 1,
                "title": "Episode 1",
                "air_or_release_at": "2024-02-01T00:00:00Z",
                "monitored": true
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let e02: Value = http
            .post(format!("{base}/api/v1/library/{series_id}/nodes"))
            .bearer_auth(api_key)
            .json(&json!({
                "node_kind": "episode",
                "parent_node_id": s01_id,
                "index_number": 1,
                "secondary_index": 2,
                "title": "Episode 2",
                "air_or_release_at": "2024-02-08T00:00:00Z",
                "monitored": true
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let s02: Value = http
            .post(format!("{base}/api/v1/library/{series_id}/nodes"))
            .bearer_auth(api_key)
            .json(&json!({
                "node_kind": "season",
                "index_number": 2,
                "title": "Season 2",
                "monitored": true
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let s02_id = s02["id"].as_str().unwrap().to_string();
        let e03_unaired: Value = http
            .post(format!("{base}/api/v1/library/{series_id}/nodes"))
            .bearer_auth(api_key)
            .json(&json!({
                "node_kind": "episode",
                "parent_node_id": s02_id,
                "index_number": 2,
                "secondary_index": 1,
                "title": "Season 2 Episode 1 (Unaired)",
                "air_or_release_at": "2099-01-01T00:00:00Z",
                "monitored": true
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let e01_id = e01["id"].as_str().unwrap().to_string();
        let e02_id = e02["id"].as_str().unwrap().to_string();
        let e03_unaired_id = e03_unaired["id"].as_str().unwrap().to_string();

        let search: Value = http
            .post(format!(
                "{base}/api/v1/library/{series_id}/interactive-search"
            ))
            .bearer_auth(api_key)
            .json(&json!({ "season": 1, "user_invoked": true, "include_youtube": false }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let pack_row = search["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["candidate"]["title"] == "Night.Ferry.S01.720p.WEB-DL-W12PACK")
            .expect("pack candidate present");
        assert_eq!(pack_row["approved"], true, "pack_row={pack_row:?}");
        let pack_targets: Vec<&str> = pack_row["target_node_ids"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(!pack_targets.contains(&e03_unaired_id.as_str()));
        let pack_rev = pack_row["policy_revision"]
            .as_str()
            .expect("pack policy_revision");

        let grab_body = json!({
            "candidate": pack_row["candidate"],
            "node_ids": [&e01_id, &e02_id],
            "policy_revision": pack_rev
        });
        let grab_resp = http
            .post(format!("{base}/api/v1/library/{series_id}/grab"))
            .bearer_auth(api_key)
            .json(&grab_body)
            .send()
            .await?;
        let grab_status = grab_resp.status();
        let grab_text = grab_resp.text().await?;
        assert!(
            grab_status.is_success(),
            "pack grab {grab_status}: {grab_text}"
        );
        let grab_json: Value = serde_json::from_str(&grab_text)?;
        assert_eq!(grab_json["info_hash"].as_str(), Some(hash_pack.as_str()));

        // Duplicate intent submission must fail closed (1 accepted submission per intent)
        let dup_grab = http
            .post(format!("{base}/api/v1/library/{series_id}/grab"))
            .bearer_auth(api_key)
            .json(&grab_body)
            .send()
            .await?;
        assert!(
            !dup_grab.status().is_success(),
            "duplicate pack grab should be rejected, got {}",
            dup_grab.status()
        );
        assert_eq!(pack_fetches.load(Ordering::SeqCst), 1);
        assert_eq!(
            qb_state.add_counts.read().unwrap().get(&hash_pack).copied(),
            Some(1)
        );

        // Obstruct E02 destination before pack completes
        let series_item = rt.db.get_catalog_item(&series_id).await?.unwrap();
        let e02_node = rt
            .db
            .list_catalog_nodes(&series_id)
            .await?
            .into_iter()
            .find(|n| n.id == e02_id)
            .unwrap();
        let e02_src = pack_dir.join(e02_name);
        let e02_dest = SonarrDomain::plan_sonarr_import_path(
            &series_item,
            &[e02_node],
            &e02_src,
            &rt.media.load_sonarr_naming().await,
            e02_src.file_stem().unwrap().to_str().unwrap(),
            &[],
        );
        std::fs::create_dir_all(e02_dest.parent().unwrap())?;
        std::fs::write(&e02_dest, b"occupied-e02-obstruction")?;

        // Establish baseline sync_maindata snapshot before completion, then mark pack completed.
        assert!(rt.transfers.poll_delta_completions().await?.is_empty());
        qb_state.set_completed(&hash_pack);
        let completed_deltas = rt.transfers.poll_delta_completions().await?;
        assert!(!completed_deltas.is_empty());
        let partial_imports = rt
            .media
            .process_completed_transfer(&hash_pack, &dl_root)
            .await?;
        assert_eq!(partial_imports.len(), 1);
        assert_eq!(std::fs::read(&e02_dest)?, b"occupied-e02-obstruction");

        let prov: Value = http
            .get(format!("{base}/api/v1/library/{series_id}/provenance"))
            .bearer_auth(api_key)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let files = prov["files"].as_array().unwrap();
        assert_eq!(files.len(), 1);
        let e01_initial_mf_id = files[0]["media_file_id"].as_str().unwrap().to_string();
        assert_eq!(files[0]["nlink"].as_u64(), Some(2));

        let audit: Value = http
            .get(format!("{base}/api/v1/guardian/audit"))
            .bearer_auth(api_key)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(audit["auto_prune_enabled"], false);
        assert_eq!(audit["dry_run_default"], true);

        shutdown_runtime_and_web(rt, cancel, server).await?;
        (series_id, e01_id, e02_id, e01_initial_mf_id, e02_dest)
    };

    // Clear E02 obstruction before Reopen #1
    std::fs::remove_file(&e02_obstructed_dest)?;

    // =========================================================================
    // REOPEN #1: Reopen runtime & DB, import E02 without duplicating E01,
    // verify full+range playback, upgrade E01 via HTTP controls while E02 &
    // pack/paused/protected siblings remain intact, trigger Sonarr Backup, shutdown
    // =========================================================================
    let (e01_upgraded_mf_id, e02_mf_id) = {
        let (rt, base, cancel, server) = start_runtime_and_web(build_cfg()).await?;

        assert!(rt.transfers.poll_delta_completions().await?.is_empty());
        let newly_imported = rt.media.reconcile_pending_imports(None).await?;
        assert_eq!(newly_imported, 1);
        assert_eq!(std::fs::read(&e02_obstructed_dest)?, e02_bytes);

        let prov1: Value = http
            .get(format!("{base}/api/v1/library/{series_id}/provenance"))
            .bearer_auth(api_key)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let files1 = prov1["files"].as_array().unwrap();
        assert_eq!(files1.len(), 2);
        let e02_mf_id = files1
            .iter()
            .find(|f| f["media_file_id"].as_str() != Some(e01_initial_mf_id.as_str()))
            .unwrap()["media_file_id"]
            .as_str()
            .unwrap()
            .to_string();

        verify_stream_full_and_range(&http, &base, api_key, &e01_initial_mf_id, &e01_bytes).await?;
        verify_stream_full_and_range(&http, &base, api_key, &e02_mf_id, &e02_bytes).await?;

        // Advertise and grab E01 upgrade (1080p BluRay) through HTTP controls
        advertise_upgrade.store(true, Ordering::SeqCst);
        let search_upg: Value = http
            .post(format!(
                "{base}/api/v1/library/{series_id}/interactive-search"
            ))
            .bearer_auth(api_key)
            .json(&json!({
                "node_id": &e01_id,
                "season": 1,
                "user_invoked": true,
                "include_youtube": false
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let upg_row = search_upg["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["candidate"]["title"] == "Night.Ferry.S01E01.1080p.BluRay-W12UPG")
            .expect("upgrade candidate present");
        assert_eq!(upg_row["approved"], true, "upg_row={upg_row:?}");
        let upg_rev = upg_row["policy_revision"]
            .as_str()
            .expect("upgrade policy_revision");
        let upg_grab_body = json!({
            "candidate": upg_row["candidate"],
            "node_ids": [&e01_id],
            "policy_revision": upg_rev
        });
        let upg_grab_resp = http
            .post(format!("{base}/api/v1/library/{series_id}/grab"))
            .bearer_auth(api_key)
            .json(&upg_grab_body)
            .send()
            .await?;
        let upg_grab_status = upg_grab_resp.status();
        let upg_grab_text = upg_grab_resp.text().await?;
        assert!(
            upg_grab_status.is_success(),
            "upgrade grab {upg_grab_status}: {upg_grab_text}"
        );
        let dup_upg_grab = http
            .post(format!("{base}/api/v1/library/{series_id}/grab"))
            .bearer_auth(api_key)
            .json(&upg_grab_body)
            .send()
            .await?;
        assert!(
            !dup_upg_grab.status().is_success(),
            "duplicate upgrade grab rejected"
        );
        assert_eq!(upgrade_fetches.load(Ordering::SeqCst), 1);
        assert_eq!(
            qb_state
                .add_counts
                .read()
                .unwrap()
                .get(&hash_upgrade)
                .copied(),
            Some(1)
        );

        qb_state.set_completed(&hash_upgrade);
        let upg_deltas = rt.transfers.poll_delta_completions().await?;
        assert!(upg_deltas.iter().any(|t| t.info_hash == hash_upgrade));
        let upg_imports = rt
            .media
            .process_completed_transfer(&hash_upgrade, &dl_root)
            .await?;
        assert_eq!(upg_imports.len(), 1);
        let e01_upgraded_mf_id = upg_imports[0].media_file_id.clone();
        assert_ne!(e01_upgraded_mf_id, e01_initial_mf_id);

        // Superseded E01 stream returns 404; E02 & upgraded E01 stay playable
        let retired = http
            .get(format!("{base}/media/Videos/{e01_initial_mf_id}/stream"))
            .bearer_auth(api_key)
            .send()
            .await?;
        assert_eq!(retired.status(), 404);
        verify_stream_full_and_range(&http, &base, api_key, &e01_upgraded_mf_id, &upg_bytes)
            .await?;
        verify_stream_full_and_range(&http, &base, api_key, &e02_mf_id, &e02_bytes).await?;

        // Trigger Sonarr compatibility Backup command via HTTP
        let cmd: Value = http
            .post(format!("{base}/sonarr/api/v3/command"))
            .header("x-api-key", api_key)
            .json(&json!({ "name": "Backup" }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(cmd["status"], "completed");
        let backups: Value = http
            .get(format!("{base}/sonarr/api/v3/system/backup"))
            .header("x-api-key", api_key)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(backups.as_array().unwrap().len(), 1);

        // Preview-only Guardian prune leaves pack, paused sibling & protected seed untouched
        let dry_prune: Value = http
            .post(format!("{base}/api/v1/guardian/prune"))
            .bearer_auth(api_key)
            .json(&json!({ "dry_run": true, "delete_policy": "safe_hardlink" }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(dry_prune["dry_run"], true);

        shutdown_runtime_and_web(rt, cancel, server).await?;
        (e01_upgraded_mf_id, e02_mf_id)
    };

    // =========================================================================
    // REOPEN #2: Second DB/runtime reopen, zero extra imports or adds,
    // verify upgraded E01 & E02 streaming, backup persistence, and intact siblings
    // =========================================================================
    {
        let (rt, base, cancel, server) = start_runtime_and_web(build_cfg()).await?;

        assert_eq!(rt.media.reconcile_pending_imports(None).await?, 0);
        assert!(rt.transfers.poll_delta_completions().await?.is_empty());

        let prov2: Value = http
            .get(format!("{base}/api/v1/library/{series_id}/provenance"))
            .bearer_auth(api_key)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let mut prov2_ids: Vec<&str> = prov2["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["media_file_id"].as_str())
            .collect();
        prov2_ids.sort_unstable();
        let mut expected_ids = vec![e01_upgraded_mf_id.as_str(), e02_mf_id.as_str()];
        expected_ids.sort_unstable();
        assert_eq!(prov2_ids, expected_ids);

        let transfers_resp: Value = http
            .get(format!("{base}/api/v1/transfers?category=tv"))
            .bearer_auth(api_key)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let live_rows = transfers_resp["transfers"].as_array().unwrap();
        assert_eq!(live_rows.len(), 4);

        let backups2: Value = http
            .get(format!("{base}/sonarr/api/v3/system/backup"))
            .header("x-api-key", api_key)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(backups2.as_array().unwrap().len(), 1);

        verify_stream_full_and_range(&http, &base, api_key, &e01_upgraded_mf_id, &upg_bytes)
            .await?;
        verify_stream_full_and_range(&http, &base, api_key, &e02_mf_id, &e02_bytes).await?;

        shutdown_runtime_and_web(rt, cancel, server).await?;
    }

    // One accepted submission per intent, pack & siblings intact, paused state preserved
    assert_eq!(pack_fetches.load(Ordering::SeqCst), 1);
    assert_eq!(upgrade_fetches.load(Ordering::SeqCst), 1);
    assert_eq!(
        qb_state.add_counts.read().unwrap().get(&hash_pack).copied(),
        Some(1)
    );
    assert_eq!(
        qb_state
            .add_counts
            .read()
            .unwrap()
            .get(&hash_upgrade)
            .copied(),
        Some(1)
    );
    assert!(qb_state.deleted_hashes.read().unwrap().is_empty());

    let paused_final = qb_state.snapshot(&hash_paused).unwrap();
    assert_eq!(paused_final.state, "pausedUP");
    assert_eq!(std::fs::read(&paused_file)?, b"paused-sibling-bytes");
    let protected_final = qb_state.snapshot(&hash_protected).unwrap();
    assert_eq!(protected_final.state, "stalledUP");
    assert_eq!(StorageEngine::inspect_file(&protected_dl_file)?.nlink, 2);
    assert_eq!(std::fs::read(&protected_lib_file)?, b"protected-seed-bytes");
    assert!(qb_state.snapshot(&hash_pack).is_some());
    assert!(qb_state.snapshot(&hash_upgrade).is_some());
    let _ = (e01_id, e02_id);

    mock_cancel.cancel();
    idx_task.await.ok();
    qb_task.await.ok();
    Ok(())
}
