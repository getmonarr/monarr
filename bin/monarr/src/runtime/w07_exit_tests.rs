//! W07 bootstrapped runtime exit test for Racer IRC announce latency, priority
//! arbitration (`Interactive > RacerAnnounce > RssSync > BacklogHunt`),
//! reserve enforcement, denied/deferred controls, and SQLite quota restart.

use super::*;
use chrono::Utc;
use monarr_core::{
    config::{ExternalClientsConfig, IndexerConfig, IndexerKind, QbittorrentConfig},
    CatalogItem, IndexerSearchIntent, MediaKind, MonarrEvent, SearchQuery, TransferBackendKind,
};
use monarr_db::RacerFilterRow;
use monarr_racer::{AutobrrFilterConfig, BtnAnnounceMetadata, IrcAnnounce, RacerActionUpsert};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

type MockHttpResp = (u16, Vec<(String, String)>, Vec<u8>);

fn query_param(path_and_query: &str, key: &str) -> Option<String> {
    let query = path_and_query.split_once('?')?.1;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(v.to_string());
        }
    }
    None
}

async fn read_http_request(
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
    let mut req_parts = req_line.split_whitespace();
    let method = req_parts.next()?.to_string();
    let target = req_parts.next()?.to_string();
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

async fn spawn_http_mock<F>(handler: F) -> String
where
    F: Fn(
            String,
            String,
            HashMap<String, String>,
            Vec<u8>,
        ) -> Pin<Box<dyn Future<Output = MockHttpResp> + Send>>
        + Send
        + Sync
        + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind w07 mock http");
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                if let Some((method, target, headers, body)) = read_http_request(&mut stream).await
                {
                    let (status, extra_headers, resp_body) = h(method, target, headers, body).await;
                    let reason = match status {
                        200 => "OK",
                        404 => "Not Found",
                        _ => "Status",
                    };
                    let mut head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp_body.len()
                    );
                    for (k, v) in extra_headers {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&resp_body).await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });
    format!("http://{addr}")
}

struct RuntimeTempDir(std::path::PathBuf);

impl RuntimeTempDir {
    fn new(prefix: &str) -> Self {
        let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).expect("create runtime w07 tempdir");
        Self(p)
    }
}

impl Drop for RuntimeTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_runtime_cfg(root: &std::path::Path) -> MonarrConfig {
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = root.to_path_buf();
    cfg.general.db_path = Some(root.join("monarr.db"));
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.web = false;
    cfg
}

fn build_test_torrent(name: &str, seed_byte: u8) -> (Vec<u8>, String) {
    let mut info = Vec::new();
    info.extend_from_slice(b"d6:lengthi1024e4:name");
    info.extend_from_slice(format!("{}:{name}", name.len()).as_bytes());
    info.extend_from_slice(b"12:piece lengthi16384e6:pieces20:");
    info.extend_from_slice(&[seed_byte; 20]);
    info.push(b'e');

    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &info);
    let hash = hex::encode(digest.as_ref());

    let announce = b"http://127.0.0.1/announce";
    let mut full = Vec::new();
    full.extend_from_slice(b"d8:announce");
    full.extend_from_slice(format!("{}:", announce.len()).as_bytes());
    full.extend_from_slice(announce);
    full.extend_from_slice(b"4:info");
    full.extend_from_slice(&info);
    full.push(b'e');
    (full, hash)
}

fn parse_qbit_add(headers: &HashMap<String, String>, body: &[u8]) -> (String, Vec<String>) {
    let mut info_hash = String::new();
    let mut tags = Vec::new();
    let ctype = headers
        .get("content-type")
        .map(String::as_str)
        .unwrap_or("");
    let Some(boundary) = ctype
        .split("boundary=")
        .nth(1)
        .map(|s| s.split(';').next().unwrap_or("").trim().trim_matches('"'))
        .filter(|s| !s.is_empty())
    else {
        return (info_hash, tags);
    };
    let delim = format!("--{boundary}").into_bytes();
    let mut pos = 0usize;
    while let Some(rel) = body[pos..].windows(delim.len()).position(|w| w == delim) {
        let start = pos + rel + delim.len();
        if body.get(start..start + 2) == Some(b"--") {
            break;
        }
        let after_delim = if body.get(start..start + 2) == Some(b"\r\n") {
            start + 2
        } else {
            start
        };
        let Some(next_rel) = body[after_delim..]
            .windows(delim.len())
            .position(|w| w == delim)
        else {
            break;
        };
        let mut part = &body[after_delim..after_delim + next_rel];
        if part.ends_with(b"\r\n") {
            part = &part[..part.len() - 2];
        }
        if let Some(hdr_end) = part.windows(4).position(|w| w == b"\r\n\r\n") {
            let hdrs = String::from_utf8_lossy(&part[..hdr_end]);
            let val = &part[hdr_end + 4..];
            if hdrs.contains("name=\"torrents\"") {
                if let Some(ipos) = val.windows(7).position(|w| w == b"4:infod") {
                    if val.len() > ipos + 7 {
                        let info_slice = &val[ipos + 6..val.len() - 1];
                        let d = ring::digest::digest(
                            &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
                            info_slice,
                        );
                        info_hash = hex::encode(d.as_ref());
                    }
                }
            } else if hdrs.contains("name=\"tags\"") {
                tags = String::from_utf8_lossy(val)
                    .split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect();
            }
        }
        pos = after_delim + next_rel;
    }
    (info_hash, tags)
}

#[derive(Clone)]
struct DisposableQbitRow {
    hash: String,
    tags: Vec<String>,
}

struct DisposableQbitState {
    torrents: Mutex<HashMap<String, DisposableQbitRow>>,
    add_accepts: AtomicUsize,
    add_requests: AtomicUsize,
    default_save_path: String,
}

async fn spawn_disposable_qbit(save_path: String) -> (String, Arc<DisposableQbitState>) {
    let state = Arc::new(DisposableQbitState {
        torrents: Mutex::new(HashMap::new()),
        add_accepts: AtomicUsize::new(0),
        add_requests: AtomicUsize::new(0),
        default_save_path: save_path,
    });
    let st_srv = Arc::clone(&state);
    let url = spawn_http_mock(move |_method, target, headers, body| {
        let st = Arc::clone(&st_srv);
        Box::pin(async move {
            let path = target.split('?').next().unwrap_or(target.as_str());
            match path {
                "/api/v2/auth/login" => (
                    200,
                    vec![("Set-Cookie".into(), "SID=w07sid; Path=/".into())],
                    b"Ok.".to_vec(),
                ),
                "/api/v2/app/version" => (200, vec![], b"v5.1.0".to_vec()),
                "/api/v2/app/webapiVersion" => (200, vec![], b"2.11.4".to_vec()),
                "/api/v2/app/buildInfo" => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    serde_json::to_vec(&serde_json::json!({"libtorrent": "2.0.10"})).unwrap(),
                ),
                "/api/v2/torrents/add" => {
                    st.add_requests.fetch_add(1, Ordering::SeqCst);
                    let (hash, tags) = parse_qbit_add(&headers, &body);
                    if !hash.is_empty() {
                        st.add_accepts.fetch_add(1, Ordering::SeqCst);
                        st.torrents
                            .lock()
                            .unwrap()
                            .insert(hash.clone(), DisposableQbitRow { hash, tags });
                    }
                    (200, vec![], b"Ok.".to_vec())
                }
                "/api/v2/torrents/info" => {
                    let filter_hash =
                        query_param(&target, "hashes").map(|h| h.to_ascii_lowercase());
                    let rows: Vec<Value> = st
                        .torrents
                        .lock()
                        .unwrap()
                        .values()
                        .filter(|r| {
                            filter_hash
                                .as_deref()
                                .is_none_or(|f| f == r.hash.to_ascii_lowercase())
                        })
                        .map(|r| {
                            serde_json::json!({
                                "hash": r.hash,
                                "name": format!("w07-{}", r.hash),
                                "save_path": st.default_save_path,
                                "content_path": format!("{}/w07-{}", st.default_save_path, r.hash),
                                "state": "downloading",
                                "progress": 0.1,
                                "size": 1024,
                                "added_on": 100,
                                "completion_on": 0,
                                "tags": r.tags.join(", "),
                                "category": "movies",
                                "tracker": ""
                            })
                        })
                        .collect();
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&rows).unwrap(),
                    )
                }
                "/api/v2/sync/maindata" => {
                    let guard = st.torrents.lock().unwrap();
                    let mut map = serde_json::Map::new();
                    for r in guard.values() {
                        map.insert(
                            r.hash.clone(),
                            serde_json::json!({
                                "name": format!("w07-{}", r.hash),
                                "save_path": st.default_save_path,
                                "content_path": format!("{}/w07-{}", st.default_save_path, r.hash),
                                "state": "downloading",
                                "progress": 0.1,
                                "size": 1024,
                                "added_on": 100,
                                "completion_on": 0,
                                "tags": r.tags.join(", "),
                                "category": "movies",
                            }),
                        );
                    }
                    let payload = serde_json::json!({
                        "rid": 1,
                        "full_update": true,
                        "torrents": map,
                        "server_state": {
                            "free_space_on_disk": 100_000_000_000_u64,
                            "connection_status": "connected"
                        }
                    });
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&payload).unwrap(),
                    )
                }
                "/api/v2/torrents/files" | "/api/v2/torrents/trackers" => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    b"[]".to_vec(),
                ),
                "/api/v2/torrents/properties" => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    b"{\"is_private\":false}".to_vec(),
                ),
                _ => (404, vec![], b"not found".to_vec()),
            }
        })
    })
    .await;
    (url, state)
}

async fn wait_for_racer_action(
    rx: &mut tokio::sync::broadcast::Receiver<MonarrEvent>,
    expected_title: &str,
) -> (String, Option<String>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(MonarrEvent::RacerActionExecuted {
                title,
                status,
                detail,
                ..
            })) if title == expected_title => return (status, detail),
            Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                panic!("event bus closed waiting for {expected_title}");
            }
            Err(_) => panic!("timed out waiting for RacerActionExecuted for {expected_title}"),
        }
    }
}

#[tokio::test]
async fn w07_exit_bootstrapped_racer_announce_latency_arbitration_and_restart() -> Result<()> {
    let tmp = RuntimeTempDir::new("monarr-w07-runtime-racer");
    let dl_root = tmp.0.join("downloads");
    let movie_root = tmp.0.join("movies");
    std::fs::create_dir_all(&dl_root)?;
    std::fs::create_dir_all(&movie_root)?;

    let (qb_url, qb_state) = spawn_disposable_qbit(dl_root.to_string_lossy().to_string()).await;
    let (tor_race, hash_race) = build_test_torrent("W07.Exit.Race.2026.1080p.WEB-DL", 0x71);
    let (_tor_ctrl, hash_ctrl) = build_test_torrent("W07.Exit.BlockedCtrl.2026.1080p.WEB-DL", 0x72);
    let (tor_post, _hash_post) = build_test_torrent("W07.Exit.PostRestart.2026.1080p.WEB-DL", 0x73);

    struct ProviderMockState {
        torrents: HashMap<String, Vec<u8>>,
        trace: Mutex<Vec<String>>,
        counts: Mutex<HashMap<String, usize>>,
        hold_entered: Notify,
        release_hold: Notify,
    }

    let mut tor_map = HashMap::new();
    tor_map.insert("7701".to_string(), tor_race);
    tor_map.insert("7703".to_string(), tor_post);

    let provider_state = Arc::new(ProviderMockState {
        torrents: tor_map,
        trace: Mutex::new(Vec::new()),
        counts: Mutex::new(HashMap::new()),
        hold_entered: Notify::new(),
        release_hold: Notify::new(),
    });

    let empty_torznab_xml =
        br#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel></channel></rss>"#
            .to_vec();
    let idx_url = {
        let st = Arc::clone(&provider_state);
        spawn_http_mock(move |_method, target, _headers, _body| {
            let st = Arc::clone(&st);
            let xml = empty_torznab_xml.clone();
            Box::pin(async move {
                let path = target.split('?').next().unwrap_or(target.as_str());
                if path == "/api" {
                    let q = query_param(&target, "q").unwrap_or_else(|| "rss".to_string());
                    let label = format!("search:{q}");
                    st.trace.lock().unwrap().push(label.clone());
                    *st.counts.lock().unwrap().entry(label).or_insert(0) += 1;
                    if q == "BacklogHold" {
                        st.hold_entered.notify_one();
                        st.release_hold.notified().await;
                    }
                    return (
                        200,
                        vec![("Content-Type".into(), "application/xml".into())],
                        xml,
                    );
                }
                if path == "/ajax.php" {
                    let id = query_param(&target, "id").unwrap_or_default();
                    let label = format!("dl:{id}");
                    st.trace.lock().unwrap().push(label.clone());
                    *st.counts.lock().unwrap().entry(label).or_insert(0) += 1;
                    if let Some(bytes) = st.torrents.get(&id) {
                        return (
                            200,
                            vec![("Content-Type".into(), "application/x-bittorrent".into())],
                            bytes.clone(),
                        );
                    }
                }
                (404, vec![], b"missing".to_vec())
            })
        })
    }
    .await;

    let mut shared_extra = BTreeMap::new();
    shared_extra.insert("tracker_scope".to_string(), "w07-racer-scope".to_string());

    let make_cfg = || {
        let mut cfg = test_runtime_cfg(&tmp.0);
        cfg.storage.download_roots = vec![dl_root.clone()];
        cfg.modules.racer = true;
        cfg.racer.listen_only = false;
        cfg.modules.indexers = true;
        cfg.modules.bt_external = true;
        cfg.modules.media_movies = true;
        cfg.media.movie_root = movie_root.clone();
        cfg.media.movie_automation_enabled = true;
        cfg.media.movie_automation_dry_run = false;
        cfg.media.movie_download_category = "movies".to_string();
        cfg.clients = ExternalClientsConfig {
            default_backend: TransferBackendKind::Qbittorrent,
            qbittorrent: Some(QbittorrentConfig {
                id: Some("qbit-primary".into()),
                url: qb_url.clone(),
                ..Default::default()
            }),
            ..Default::default()
        };
        cfg.indexers = vec![
            IndexerConfig {
                id: "mockgazelle".into(),
                name: "MockGazelle".into(),
                kind: IndexerKind::Gazelle,
                url: idx_url.clone(),
                api_key: Some(SecretString::new("gz-w07-key")),
                hunt_enabled: false,
                requests_per_minute: 600,
                burst: 30,
                max_queries_per_hour: Some(8),
                interactive_reserve: Some(2),
                ignore_env_proxy: Some(true),
                extra_params: shared_extra.clone(),
                ..Default::default()
            },
            IndexerConfig {
                id: "mocktorznab".into(),
                name: "MockTorznab".into(),
                kind: IndexerKind::Torznab,
                url: format!("{idx_url}/api"),
                api_key: Some(SecretString::new("tz-w07-key")),
                categories: vec![2000],
                requests_per_minute: 600,
                burst: 30,
                max_queries_per_hour: Some(8),
                interactive_reserve: Some(2),
                ignore_env_proxy: Some(true),
                extra_params: shared_extra.clone(),
                ..Default::default()
            },
        ];
        cfg
    };

    // ---- Boot 1: Arbitrated Racer announce under backlog/RSS/interactive contention ----
    let (remaining_before_restart, match_elapsed, accept_elapsed) = {
        let rt = MonarrRuntime::build(make_cfg()).await?;
        rt.registry.start_enabled().await;
        let _ = rt.transfers.poll_delta_completions().await;
        let mut rx = rt.events.subscribe();

        let now = Utc::now();
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "radarr:9990701".into(),
                kind: MediaKind::Movie,
                title: "W07 Exit Race".into(),
                year: Some(2026),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: movie_root.join("W07 Exit Race (2026)"),
                status: "wanted".into(),
                metadata_json: serde_json::json!({
                    "tmdb_id": 9990701,
                    "minimum_availability": "released",
                    "digital_release": (now - chrono::Duration::days(30)).to_rfc3339(),
                    "runtime": 100
                }),
                created_at: now,
                updated_at: now,
            })
            .await?;

        let flt = AutobrrFilterConfig {
            id: Some("w07-flt-imm".into()),
            name: "W07 Immediate".into(),
            enabled: true,
            priority: 10,
            tracker: Some("mockgazelle".into()),
            ..Default::default()
        };
        rt.racer_store
            .upsert_filter(&RacerFilterRow {
                id: "w07-flt-imm".into(),
                name: "W07 Immediate".into(),
                enabled: true,
                priority: 10,
                filter_json: serde_json::to_value(&flt).unwrap(),
                updated_at: now,
            })
            .await?;
        rt.racer_store
            .upsert_action(RacerActionUpsert {
                id: Some("w07-act-imm".into()),
                filter_id: "w07-flt-imm".into(),
                name: "Send Primary".into(),
                action_type: "transfer_client".into(),
                enabled: true,
                priority: 1,
                continue_on_error: false,
                delay_secs: 0,
                max_grabs_per_hour: None,
                retry_max: 0,
                retry_backoff_secs: 0,
                config_json: serde_json::json!({
                    "backend_id": "qbit-primary",
                    "preferred_backend": "qbittorrent",
                    "category": "movies"
                }),
                api_key: None,
            })
            .await?;
        rt.racer_store.set_listen_only(false).await?;
        rt.racer.reload_from_store().await?;

        let scoped_query = |q: &str| SearchQuery {
            indexer_ids: vec!["mocktorznab".into()],
            text: Some(q.to_string()),
            kind: Some(MediaKind::Movie),
            categories: vec![2000],
            ..Default::default()
        };

        // 1. Park an initial BacklogHunt request holding the shared tracker arbiter.
        let rt_hold = Arc::clone(&rt);
        let q_hold = scoped_query("BacklogHold");
        let hold_task = tokio::spawn(async move {
            rt_hold
                .indexers
                .search_with_intent(&q_hold, IndexerSearchIntent::BacklogHunt)
                .await
        });
        provider_state.hold_entered.notified().await;

        // 2. Queue contending intents in inverse/mixed order while arbiter is busy.
        let rt_bl = Arc::clone(&rt);
        let q_bl = scoped_query("BacklogQueued");
        let bl_task = tokio::spawn(async move {
            rt_bl
                .indexers
                .search_with_intent(&q_bl, IndexerSearchIntent::BacklogHunt)
                .await
        });

        let rt_rss = Arc::clone(&rt);
        let q_rss = scoped_query("RssContender");
        let rss_task = tokio::spawn(async move {
            rt_rss
                .indexers
                .search_with_intent(&q_rss, IndexerSearchIntent::RssSync)
                .await
        });

        let rt_int = Arc::clone(&rt);
        let q_int = scoped_query("InteractiveContender");
        let int_task = tokio::spawn(async move {
            rt_int
                .indexers
                .search_with_intent(&q_int, IndexerSearchIntent::Interactive)
                .await
        });

        // 3. Inject Racer IRC announce on shared tracker scope and measure match + accept latency.
        let announce_t0 = Instant::now();
        let matched = rt.racer.process_announce(IrcAnnounce {
            tracker: "mockgazelle".into(),
            title: "W07.Exit.Race.2026.1080p.WEB-DL".into(),
            download_url: "irc://mockgazelle/torrent/7701".into(),
            size_bytes: 2_500_000_000,
            is_freeleech: true,
            metadata: None,
        });
        assert!(matched.is_some(), "IRC announce must match Racer filter");
        let match_elapsed = announce_t0.elapsed();

        // Allow queued contenders + Racer action task to park in ProviderArbiter before release.
        tokio::time::sleep(Duration::from_millis(60)).await;
        provider_state.release_hold.notify_one();

        let (irc_status, irc_detail) =
            wait_for_racer_action(&mut rx, "W07.Exit.Race.2026.1080p.WEB-DL").await;
        let accept_elapsed = announce_t0.elapsed();
        assert_eq!(
            irc_status, "succeeded",
            "Racer announce dispatch failed: {irc_detail:?}"
        );
        assert_eq!(qb_state.add_accepts.load(Ordering::SeqCst), 1);

        let _ = tokio::join!(hold_task, bl_task, rss_task, int_task);

        // Verify strict priority order observed by the counting HTTP provider:
        // Interactive > RacerAnnounce > RssSync > BacklogHunt.
        let trace = provider_state.trace.lock().unwrap().clone();
        let pos = |needle: &str| {
            trace
                .iter()
                .position(|entry| entry == needle)
                .unwrap_or_else(|| panic!("missing trace entry '{needle}' in {trace:?}"))
        };
        assert_eq!(pos("search:BacklogHold"), 0);
        let idx_int = pos("search:InteractiveContender");
        let idx_irc = pos("dl:7701");
        let idx_rss = pos("search:RssContender");
        let idx_bl = pos("search:BacklogQueued");
        assert!(
            idx_int < idx_irc && idx_irc < idx_rss && idx_rss < idx_bl,
            "expected Interactive < RacerAnnounce < RssSync < BacklogHunt, got trace={trace:?}"
        );

        // 4. Duplicate replay creates 0 additional client acceptances or provider fetches.
        assert!(rt
            .racer
            .process_announce(IrcAnnounce {
                tracker: "mockgazelle".into(),
                title: "W07.Exit.Race.2026.1080p.WEB-DL.DUP".into(),
                download_url: format!("irc://mockgazelle/hash/{hash_race}"),
                size_bytes: 2_500_000_000,
                is_freeleech: true,
                metadata: Some(BtnAnnounceMetadata {
                    info_hash: Some(hash_race.clone()),
                    ..Default::default()
                }),
            })
            .is_some());
        let (dup_status, _) =
            wait_for_racer_action(&mut rx, "W07.Exit.Race.2026.1080p.WEB-DL.DUP").await;
        assert!(
            matches!(dup_status.as_str(), "duplicate" | "rejected"),
            "unexpected duplicate replay status: {dup_status}"
        );
        assert_eq!(qb_state.add_accepts.load(Ordering::SeqCst), 1);

        // 5. Blocked/denied control: durable blocklist refuses before fetch & reserves 0 rows.
        let (ctrl_ck, _, _) = Database::canonical_release_identity(
            Some(&hash_ctrl),
            None,
            Some("mockgazelle"),
            Some("irc://mockgazelle/torrent/7702"),
            Some("W07.Exit.BlockedCtrl.2026.1080p.WEB-DL"),
        );
        rt.db
            .commit_blocklist_decision(
                &hash_ctrl,
                "w07 denied control",
                None,
                None,
                None,
                None,
                Some(&ctrl_ck),
                Some("tid:mockgazelle:7702"),
                Some("W07.Exit.BlockedCtrl.2026.1080p.WEB-DL"),
                false,
            )
            .await?;
        assert!(rt
            .racer
            .process_announce(IrcAnnounce {
                tracker: "mockgazelle".into(),
                title: "W07.Exit.BlockedCtrl.2026.1080p.WEB-DL".into(),
                download_url: "irc://mockgazelle/torrent/7702".into(),
                size_bytes: 2_500_000_000,
                is_freeleech: true,
                metadata: None,
            })
            .is_some());
        let (ctrl_status, _) =
            wait_for_racer_action(&mut rx, "W07.Exit.BlockedCtrl.2026.1080p.WEB-DL").await;
        assert_eq!(ctrl_status, "rejected");
        assert_eq!(
            provider_state
                .counts
                .lock()
                .unwrap()
                .get("dl:7702")
                .copied()
                .unwrap_or(0),
            0,
            "denied control must never fetch torrent from provider"
        );
        assert!(
            rt.db.torrent_attempt(&hash_ctrl).await?.is_none(),
            "denied control must hold 0 torrent_attempts reservations"
        );
        assert_eq!(qb_state.add_accepts.load(Ordering::SeqCst), 1);

        // 6. Quota cap (8) and interactive_reserve (2): 5 calls spent so far -> 1 backlog left.
        let fill = rt
            .indexers
            .search_with_intent(
                &scoped_query("BacklogFill"),
                IndexerSearchIntent::BacklogHunt,
            )
            .await;
        assert!(fill.errors.is_empty(), "{:?}", fill.errors);

        let deferred = rt
            .indexers
            .search_with_intent(
                &scoped_query("BacklogDeferred"),
                IndexerSearchIntent::BacklogHunt,
            )
            .await;
        assert!(
            deferred.errors.contains_key("mocktorznab"),
            "BacklogHunt at interactive reserve boundary must defer cleanly"
        );
        assert_eq!(
            provider_state
                .counts
                .lock()
                .unwrap()
                .get("search:BacklogDeferred")
                .copied()
                .unwrap_or(0),
            0,
            "deferred BacklogHunt must not burn HTTP provider requests"
        );

        let interactive_reserved = rt
            .indexers
            .search_with_intent(
                &scoped_query("InteractiveReserve"),
                IndexerSearchIntent::Interactive,
            )
            .await;
        assert!(
            interactive_reserved.errors.is_empty(),
            "{:?}",
            interactive_reserved.errors
        );

        let rem_g = rt
            .indexers
            .remaining_hourly_quota("mockgazelle")
            .await
            .unwrap();
        let rem_t = rt
            .indexers
            .remaining_hourly_quota("mocktorznab")
            .await
            .unwrap();
        assert_eq!(rem_g, 1);
        assert_eq!(rem_t, 1);

        rt.shutdown(Duration::from_secs(5)).await;
        (rem_g, match_elapsed, accept_elapsed)
    };

    // ---- Boot 2: SQLite quota persists across runtime restart ----
    {
        let rt2 = MonarrRuntime::build(make_cfg()).await?;
        rt2.registry.start_enabled().await;
        let _ = rt2.transfers.poll_delta_completions().await;
        let mut rx2 = rt2.events.subscribe();

        assert_eq!(
            rt2.indexers.remaining_hourly_quota("mockgazelle").await,
            Some(remaining_before_restart)
        );
        assert_eq!(
            rt2.indexers.remaining_hourly_quota("mocktorznab").await,
            Some(remaining_before_restart)
        );

        // BacklogHunt remains blocked after restart without hitting provider.
        let post_bl = rt2
            .indexers
            .search_with_intent(
                &SearchQuery {
                    indexer_ids: vec!["mocktorznab".into()],
                    text: Some("BacklogPostRestart".into()),
                    kind: Some(MediaKind::Movie),
                    categories: vec![2000],
                    ..Default::default()
                },
                IndexerSearchIntent::BacklogHunt,
            )
            .await;
        assert!(post_bl.errors.contains_key("mocktorznab"));
        assert_eq!(
            provider_state
                .counts
                .lock()
                .unwrap()
                .get("search:BacklogPostRestart")
                .copied()
                .unwrap_or(0),
            0
        );

        // RacerAnnounce still uses the final reserved slot after restart!
        assert!(rt2
            .racer
            .process_announce(IrcAnnounce {
                tracker: "mockgazelle".into(),
                title: "W07.Exit.PostRestart.2026.1080p.WEB-DL".into(),
                download_url: "irc://mockgazelle/torrent/7703".into(),
                size_bytes: 2_500_000_000,
                is_freeleech: true,
                metadata: None,
            })
            .is_some());
        let (post_status, post_detail) =
            wait_for_racer_action(&mut rx2, "W07.Exit.PostRestart.2026.1080p.WEB-DL").await;
        assert_eq!(
            post_status, "succeeded",
            "post-restart RacerAnnounce failed: {post_detail:?}"
        );
        assert_eq!(qb_state.add_accepts.load(Ordering::SeqCst), 2);
        assert_eq!(qb_state.add_requests.load(Ordering::SeqCst), 2);
        assert_eq!(
            rt2.indexers.remaining_hourly_quota("mockgazelle").await,
            Some(0)
        );
        assert_eq!(
            rt2.indexers.remaining_hourly_quota("mocktorznab").await,
            Some(0)
        );

        let counts = provider_state.counts.lock().unwrap().clone();
        assert_eq!(counts.get("search:BacklogHold").copied(), Some(1));
        assert_eq!(counts.get("search:InteractiveContender").copied(), Some(1));
        assert_eq!(counts.get("dl:7701").copied(), Some(1));
        assert_eq!(counts.get("search:RssContender").copied(), Some(1));
        assert_eq!(counts.get("search:BacklogQueued").copied(), Some(1));
        assert_eq!(counts.get("search:BacklogFill").copied(), Some(1));
        assert_eq!(counts.get("search:InteractiveReserve").copied(), Some(1));
        assert_eq!(counts.get("dl:7703").copied(), Some(1));

        println!(
            "W07 exit Racer runtime latency: match={:?}, announce_to_client_accept={:?}, qbit_accepts={}, remaining_after_restart_slot=0",
            match_elapsed,
            accept_elapsed,
            qb_state.add_accepts.load(Ordering::SeqCst)
        );

        rt2.shutdown(Duration::from_secs(5)).await;
    }

    Ok(())
}
