//! Comprehensive HTTP mock contract tests covering qBittorrent:
//! `4.6.7 (2.9.3)`, `5.0.5 (2.11.2)`, `5.1.4 (2.11.4)`, `5.2.4 (2.15.1)`,
//! `5.3.1 (2.16.2)`, and `5.4.0alpha1 (2.17.0)`.

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Form, Router};
use monarr_clients::qbit_supervisor::{
    download_and_verify_binary, download_and_verify_binary_loopback_http_for_test,
};
use monarr_clients::{
    resolve_qbit_vault_api_key, validate_btn_external_client, validate_ptp_external_client,
    validate_strict_whitelist_client_for_tracker, QbittorrentBackend, TransferRouter,
};
use monarr_core::config::{ExternalClientsConfig, QbittorrentConfig, QbittorrentMode};
use monarr_core::{
    is_prerelease_version, is_valid_qbit_api_key, validate_safe_qbit_preferences_json,
    AddTransferRequest, MonarrError, QbitAddOptions, QbitBatchTransferAction, QbitCapabilities,
    QbitCategoryOptions, QbitCategoryWriteMode, QbitSpeedLimitsV2, QbitTorrentCreatorRequest,
    SecretString, TransferBackend, TransferSource, TransferState, TransferTuningPatch,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;
use tokio::net::TcpListener;

const VALID_API_KEY: &str = "qbt_AbCdEfGhIjKlMnOpQrStUvWxYz12";
const ROTATED_API_KEY: &str = "qbt_9876543210ZyXwVuTsRqPoNmLkJi";

type RecordedForms = Arc<Mutex<Vec<(String, HashMap<String, String>)>>>;
type RecordedAuth = Arc<Mutex<Vec<(String, Option<String>, Option<String>, Option<String>)>>>;

#[derive(Clone)]
struct MockState {
    app_version: String,
    webapi_version: String,
    libtorrent: String,
    anonymous_mode: bool,
    recorded_forms: RecordedForms,
    recorded_auth: RecordedAuth,
    recorded_multipart: Arc<Mutex<Vec<String>>>,
    add_status: Arc<Mutex<StatusCode>>,
    add_body: Arc<Mutex<String>>,
    add_fail_first_403: Arc<AtomicUsize>,
    login_status: Arc<Mutex<StatusCode>>,
    login_calls: Arc<AtomicUsize>,
    require_x_api_key: bool,
    maindata_body: Arc<Mutex<String>>,
    peers_body: Arc<Mutex<String>>,
    info_calls: Arc<Mutex<Vec<String>>>,
    inline_files_and_trackers: bool,
    login_gate: Option<(
        tokio::sync::watch::Sender<usize>,
        tokio::sync::watch::Receiver<bool>,
    )>,
}

impl MockState {
    fn new(app_version: &str, webapi_version: &str) -> Self {
        Self {
            app_version: app_version.to_string(),
            webapi_version: webapi_version.to_string(),
            libtorrent: "2.1.3.0".to_string(),
            anonymous_mode: false,
            recorded_forms: Arc::new(Mutex::new(Vec::new())),
            recorded_auth: Arc::new(Mutex::new(Vec::new())),
            recorded_multipart: Arc::new(Mutex::new(Vec::new())),
            add_status: Arc::new(Mutex::new(StatusCode::OK)),
            add_body: Arc::new(Mutex::new("Ok.".to_string())),
            add_fail_first_403: Arc::new(AtomicUsize::new(0)),
            login_status: Arc::new(Mutex::new(StatusCode::OK)),
            login_calls: Arc::new(AtomicUsize::new(0)),
            require_x_api_key: false,
            maindata_body: Arc::new(Mutex::new(
                json!({
                    "rid": 1,
                    "full_update": true,
                    "torrents": {},
                    "server_state": {
                        "connection_status": "connected",
                        "free_space_on_disk": 50_000_000_000u64,
                        "dl_info_speed": 1000,
                        "up_info_speed": 2000,
                        "read_cache_hits": "92.5",
                        "total_buffers_size": 1048576,
                        "total_queued_size": 4096,
                        "total_wasted_session": 512,
                        "average_time_queue": 12,
                        "session_state": true,
                        "request_latency": 7,
                        "queued_tracker_announces": 3,
                        "last_external_address_v4": "198.51.100.10"
                    }
                })
                .to_string(),
            )),
            peers_body: Arc::new(Mutex::new(
                json!({
                    "rid": 1,
                    "full_update": true,
                    "peers": {
                        "203.0.113.5:51413": {
                            "ip": "203.0.113.5",
                            "port": 51413,
                            "client": "qBittorrent/5.3.1",
                            "progress": 0.75,
                            "relevance": 0.42,
                            "dl_speed": 500,
                            "up_speed": 1200,
                            "downloaded": 10000,
                            "uploaded": 25000,
                            "flags": "u D E",
                            "flags_desc": "u = uTP, D = Downloading, E = Encrypted",
                            "connection": "uTP",
                            "country": "United States",
                            "country_code": "US",
                            "host_name": "peer.example.net",
                            "contribution": 0.15
                        },
                        "i2p-peer-1": {
                            "i2p_dest": "base32examplei2pdestination.b32.i2p",
                            "client": "qBittorrent/5.3.1",
                            "progress": 1.0,
                            "flags": "U",
                            "connection": "I2P"
                        }
                    }
                })
                .to_string(),
            )),
            info_calls: Arc::new(Mutex::new(Vec::new())),
            inline_files_and_trackers: true,
            login_gate: None,
        }
    }

    fn record_headers(&self, path: &str, headers: &HeaderMap) {
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let xkey = headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let cookie = headers
            .get("cookie")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        self.recorded_auth
            .lock()
            .unwrap()
            .push((path.to_string(), auth, xkey, cookie));
    }
}

async fn spawn_mock(st: MockState) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route(
            "/api/v2/auth/login",
            post(|State(s): State<MockState>, headers: HeaderMap| async move {
                s.record_headers("/api/v2/auth/login", &headers);
                let count = s.login_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if let Some((ref arrived_tx, ref release_rx)) = s.login_gate {
                    let _ = arrived_tx.send(count);
                    let mut rx = release_rx.clone();
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(250),
                        rx.wait_for(|&released| released),
                    )
                    .await;
                }
                let code = *s.login_status.lock().unwrap();
                if code == StatusCode::OK {
                    (
                        StatusCode::OK,
                        [("set-cookie", "SID=test-cookie-sid; HttpOnly; Path=/")],
                        "Ok.",
                    )
                        .into_response()
                } else {
                    (code, "Unauthorized").into_response()
                }
            }),
        )
        .route(
            "/api/v2/app/version",
            get(|State(s): State<MockState>, headers: HeaderMap| async move {
                s.record_headers("/api/v2/app/version", &headers);
                if s.require_x_api_key && headers.get("x-api-key").is_none() {
                    return (StatusCode::UNAUTHORIZED, "need X-API-Key").into_response();
                }
                (StatusCode::OK, s.app_version.clone()).into_response()
            }),
        )
        .route(
            "/api/v2/app/webapiVersion",
            get(|State(s): State<MockState>, headers: HeaderMap| async move {
                s.record_headers("/api/v2/app/webapiVersion", &headers);
                (StatusCode::OK, s.webapi_version.clone()).into_response()
            }),
        )
        .route(
            "/api/v2/app/buildInfo",
            get(|State(s): State<MockState>| async move {
                (
                    StatusCode::OK,
                    json!({"libtorrent": s.libtorrent}).to_string(),
                )
            }),
        )
        .route(
            "/api/v2/app/preferences",
            get(|State(s): State<MockState>| async move {
                (
                    StatusCode::OK,
                    json!({
                        "anonymous_mode": s.anonymous_mode,
                        "dht": false,
                        "pex": false,
                        "lsd": false,
                        "current_network_interface": "wg0",
                        "enable_coalesce_read_write": true,
                        "share_limits_mode": "MatchAny",
                        "ip_filter_enabled": true,
                        "ip_filter_path": "/data/blocklist.p2p",
                        "send_buffer_watermark": 1024,
                        "send_buffer_low_watermark": 256,
                        "dl_limit": 1000,
                        "up_limit": 2000,
                        "alt_dl_limit": 300,
                        "alt_up_limit": 400
                    })
                    .to_string(),
                )
            }),
        )
        .route(
            "/api/v2/app/setPreferences",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/app/setPreferences".into(), f));
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/api/v2/app/networkInterfaceList",
            get(|| async { json!([{"id": "wg0", "name": "wg0"}]).to_string() }),
        )
        .route(
            "/api/v2/app/networkInterfaceAddressList",
            get(|| async { json!(["10.0.0.2"]).to_string() }),
        )
        .route(
            "/api/v2/app/getFreeSpaceAtPath",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                if q.get("path").map(String::as_str) == Some("/data/media") {
                    (StatusCode::OK, "123456789012").into_response()
                } else {
                    (StatusCode::OK, "-1").into_response()
                }
            }),
        )
        .route(
            "/api/v2/app/processInfo",
            get(|| async { json!({"launch_time": 1_796_000_000i64}).to_string() }),
        )
        .route(
            "/api/v2/app/rotateAPIKey",
            post(|| async { json!({"apiKey": ROTATED_API_KEY}).to_string() }),
        )
        .route(
            "/api/v2/app/deleteAPIKey",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/api/v2/sync/maindata",
            get(|State(s): State<MockState>, headers: HeaderMap| async move {
                s.record_headers("/api/v2/sync/maindata", &headers);
                (StatusCode::OK, s.maindata_body.lock().unwrap().clone()).into_response()
            }),
        )
        .route(
            "/api/v2/sync/torrentPeers",
            get(|State(s): State<MockState>, headers: HeaderMap| async move {
                s.record_headers("/api/v2/sync/torrentPeers", &headers);
                (StatusCode::OK, s.peers_body.lock().unwrap().clone()).into_response()
            }),
        )
        .route(
            "/api/v2/torrents/info",
            get(
                |State(s): State<MockState>,
                 headers: HeaderMap,
                 Query(q): Query<HashMap<String, String>>| async move {
                    s.record_headers("/api/v2/torrents/info", &headers);
                    let mut pairs: Vec<String> =
                        q.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    pairs.sort();
                    s.info_calls.lock().unwrap().push(pairs.join("&"));
                    let mut row = json!({
                        "hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "name": "Example.Movie.2026",
                        "state": "forcedMetaDL",
                        "save_path": "/downloads",
                        "size": 2048,
                        "progress": 1.0,
                        "ratio_limit": -2.0,
                        "seeding_time_limit": -2,
                        "inactive_seeding_time_limit": -2,
                        "share_limit_action": "Default",
                        "share_limits_mode": "Default",
                        "has_metadata": true
                    });
                    if s.inline_files_and_trackers && q.get("includeTrackers").map(String::as_str) == Some("true") {
                        row["trackers"] = json!([
                            {"url": "https://tracker.landof.tv/abc/announce", "tier": 0, "status": 5, "msg": "tracker error sample"}
                        ]);
                    }
                    if s.inline_files_and_trackers && q.get("includeFiles").map(String::as_str) == Some("true") {
                        row["files"] = json!([
                            {"index": 0, "name": "movie.mkv", "size": 2048, "progress": 1.0, "priority": 1}
                        ]);
                    }
                    (StatusCode::OK, json!([row]).to_string()).into_response()
                },
            ),
        )
        .route(
            "/api/v2/torrents/files",
            get(|| async {
                json!([{"index": 0, "name": "fallback.mkv", "size": 2048, "progress": 1.0, "priority": 1}]).to_string()
            }),
        )
        .route(
            "/api/v2/torrents/trackers",
            get(|| async {
                json!([
                    {"url": "https://t1.example/announce", "tier": 0, "status": 5, "msg": "bad announce", "next_announce": 60, "min_announce": 30},
                    {"url": "https://t2.example/announce", "tier": 1, "status": 6, "msg": "timeout"}
                ])
                .to_string()
            }),
        )
        .route(
            "/api/v2/torrents/properties",
            get(|| async { json!({"is_private": true}).to_string() }),
        )
        .route(
            "/api/v2/torrents/webseeds",
            get(|| async { json!([]).to_string() }),
        )
        .route(
            "/api/v2/torrents/add",
            post(|State(s): State<MockState>, headers: HeaderMap, body: Bytes| async move {
                s.record_headers("/api/v2/torrents/add", &headers);
                if s.add_fail_first_403.load(Ordering::SeqCst) > 0 {
                    s.add_fail_first_403.fetch_sub(1, Ordering::SeqCst);
                    return (StatusCode::FORBIDDEN, "Forbidden").into_response();
                }
                s.recorded_multipart
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&body).to_string());
                let code = *s.add_status.lock().unwrap();
                let text = s.add_body.lock().unwrap().clone();
                (code, text).into_response()
            }),
        )
        .route(
            "/api/v2/torrents/setShareLimits",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    // Enforce strict v5.3.0+ (2.15.3+) & v5.2.0+ (2.12.0+) requirements just like real qBit!
                    let ver = monarr_core::parse_semver_triple(&s.webapi_version).unwrap();
                    if ver >= (2, 12, 0) && !f.contains_key("shareLimitAction") {
                        return (StatusCode::BAD_REQUEST, "missing shareLimitAction").into_response();
                    }
                    if ver >= (2, 15, 3) && !f.contains_key("shareLimitsMode") {
                        return (StatusCode::BAD_REQUEST, "missing shareLimitsMode").into_response();
                    }
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrents/setShareLimits".into(), f));
                    StatusCode::NO_CONTENT.into_response()
                },
            ),
        )
        .route(
            "/api/v2/torrents/editTracker",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    let ver = monarr_core::parse_semver_triple(&s.webapi_version).unwrap();
                    if ver >= (2, 13, 0) && !f.contains_key("url") {
                        return (StatusCode::BAD_REQUEST, "missing url").into_response();
                    }
                    if ver < (2, 13, 0) && !f.contains_key("origUrl") {
                        return (StatusCode::BAD_REQUEST, "missing origUrl").into_response();
                    }
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrents/editTracker".into(), f));
                    StatusCode::NO_CONTENT.into_response()
                },
            ),
        )
        .route(
            "/api/v2/torrents/setTags",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    let ver = monarr_core::parse_semver_triple(&s.webapi_version).unwrap();
                    if ver < (2, 11, 4) {
                        return (StatusCode::NOT_FOUND, "no setTags before 2.11.4").into_response();
                    }
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrents/setTags".into(), f));
                    StatusCode::NO_CONTENT.into_response()
                },
            ),
        )
        .route(
            "/api/v2/torrents/removeTags",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrents/removeTags".into(), f));
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/api/v2/torrents/addTags",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrents/addTags".into(), f));
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/api/v2/torrents/createCategory",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    let exists = f["category"] == "tv/4k";
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrents/createCategory".into(), f));
                    if exists { StatusCode::CONFLICT } else { StatusCode::OK }
                },
            ),
        )
        .route(
            "/api/v2/torrents/editCategory",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    let exists = f["category"] == "tv/4k";
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrents/editCategory".into(), f));
                    if exists { StatusCode::OK } else { StatusCode::CONFLICT }
                },
            ),
        )
        .route(
            "/api/v2/torrents/categories",
            get(|| async {
                json!({
                    "tv/4k": {
                        "name": "tv/4k",
                        "savePath": "/data/tv/4k",
                        "download_path": "/data/incomplete/tv",
                        "ratio_limit": 2.5,
                        "seeding_time_limit": 10080,
                        "inactive_seeding_time_limit": 1440,
                        "share_limits_mode": "MatchAll",
                        "share_limit_action": "Stop"
                    }
                })
                .to_string()
            }),
        )
        .route(
            "/api/v2/transfer/pauseSession",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/api/v2/transfer/resumeSession",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/api/v2/transfer/getSpeedLimits",
            get(|| async {
                json!({"dl_limit": 100, "up_limit": 200, "alt_dl_limit": 50, "alt_up_limit": 60})
                    .to_string()
            }),
        )
        .route(
            "/api/v2/transfer/setSpeedLimits",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    for req in ["dl_limit", "up_limit", "alt_dl_limit", "alt_up_limit"] {
                        if !f.contains_key(req) {
                            return (StatusCode::BAD_REQUEST, "missing speed limit key")
                                .into_response();
                        }
                    }
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/transfer/setSpeedLimits".into(), f));
                    StatusCode::NO_CONTENT.into_response()
                },
            ),
        )
        .route(
            "/api/v2/torrents/downloadFile",
            get(|| async { (StatusCode::OK, b"file-bytes-ok".to_vec()) }),
        )
        .route(
            "/api/v2/torrents/fetchMetadata",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrents/fetchMetadata".into(), f));
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/api/v2/torrents/parseMetadata",
            post(|| async { json!([{"name": "Demo", "infohash_v1": "abcd"}]).to_string() }),
        )
        .route(
            "/api/v2/torrents/saveMetadata",
            get(|| async { (StatusCode::OK, b"d4:infod4:name4:demoee".to_vec()) }),
        )
        .route(
            "/api/v2/torrents/cancelFetchMetadata",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/api/v2/torrents/setComment",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrents/setComment".into(), f));
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/api/v2/torrents/pieceAvailability",
            get(|| async { json!([1, 2, 0, 3]).to_string() }),
        )
        .route(
            "/api/v2/torrents/addWebSeeds",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrents/addWebSeeds".into(), f));
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/api/v2/torrents/editWebSeed",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrents/editWebSeed".into(), f));
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/api/v2/torrents/removeWebSeeds",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrents/removeWebSeeds".into(), f));
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/api/v2/torrents/addPeers",
            post(|| async { json!({"abc": {"added": 1, "failed": 0}}).to_string() }),
        )
        .route(
            "/api/v2/torrentcreator/addTask",
            post(
                |State(s): State<MockState>, Form(f): Form<HashMap<String, String>>| async move {
                    s.recorded_forms
                        .lock()
                        .unwrap()
                        .push(("/api/v2/torrentcreator/addTask".into(), f));
                    json!({"taskID": "task-42"}).to_string()
                },
            ),
        )
        .route(
            "/api/v2/torrentcreator/status",
            get(|| async { json!([{"taskID": "task-42", "status": "Finished"}]).to_string() }),
        )
        .route(
            "/api/v2/torrentcreator/torrentFile",
            get(|| async { (StatusCode::OK, b"d8:announce4:testee".to_vec()) }),
        )
        .route(
            "/api/v2/torrentcreator/deleteTask",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .with_state(st);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn capability_matrix_and_btn_ptp_validators_cover_all_releases() {
    // 4.6.7 (2.9.3)
    let c467 = QbitCapabilities::from_versions("v4.6.7".into(), "2.9.3".into(), None, true);
    assert!(!c467.supports_stop_start);
    assert!(!c467.supports_set_tags);
    assert!(!c467.edit_tracker_uses_url);

    // 5.0.5 (2.11.2): stop/start yes, setTags NO (fixes 404!).
    let c505 = QbitCapabilities::from_versions("v5.0.5".into(), "2.11.2".into(), None, true);
    assert!(c505.supports_stop_start);
    assert!(!c505.supports_set_tags);
    assert!(!c505.supports_include_trackers);

    // 5.1.4 (2.11.4): setTags + includeTrackers yes.
    let c514 = QbitCapabilities::from_versions("v5.1.4".into(), "2.11.4".into(), None, true);
    assert!(c514.supports_set_tags);
    assert!(c514.supports_include_trackers);
    assert!(!c514.requires_share_limit_action);

    // 5.2.4 (2.15.1)
    let c524 = QbitCapabilities::from_versions("v5.2.4".into(), "2.15.1".into(), None, true);
    assert!(c524.requires_share_limit_action);
    assert!(c524.edit_tracker_uses_url);
    assert!(c524.add_returns_json);
    assert!(c524.login_401);
    assert!(c524.supports_bearer_api_key);
    assert!(c524.always_subcategories);
    assert!(!c524.requires_share_limits_mode);
    assert!(!c524.add_uses_seed_mode);

    // 5.3.1 (2.16.2)
    let c531 = QbitCapabilities::from_versions("v5.3.1".into(), "2.16.2".into(), None, true);
    assert!(c531.supports_get_free_space_at_path);
    assert!(c531.requires_share_limits_mode);
    assert!(c531.add_uses_seed_mode);
    assert!(c531.supports_download_file);
    assert!(c531.supports_speed_limits_v2);
    assert!(c531.supports_category_share_limits);
    assert!(c531.supports_pause_session);
    assert!(!c531.supports_x_api_key_header);
    assert!(!c531.supports_error_field);
    assert!(!c531.supports_cancel_fetch_metadata);

    // 5.4.0 (2.17.0)
    let c540 = QbitCapabilities::from_versions("v5.4.0".into(), "2.17.0".into(), None, false);
    assert!(c540.supports_x_api_key_header);
    assert!(c540.supports_error_field);
    assert!(c540.supports_cancel_fetch_metadata);
    assert!(!c540.btn_whitelisted);
    assert!(!c540.ptp_whitelisted);

    // Prerelease rejection BEFORE numeric parsing!
    for pre in [
        "v5.3.0beta1",
        "v5.3.1rc1",
        "v5.4.0alpha1",
        "5.3.1-dev",
        "5.3.1+git1234",
        "5.3.1git",
    ] {
        assert!(is_prerelease_version(pre), "{pre} must be prerelease");
        assert!(validate_btn_external_client("qBittorrent", pre).is_err());
        assert!(validate_ptp_external_client("qBittorrent", pre).is_err());
    }

    // BTN vs PTP differences (PTP stricter!).
    assert!(validate_btn_external_client("qBittorrent", "3.3.16").is_ok());
    assert!(validate_ptp_external_client("qBittorrent", "3.3.16").is_err());
    assert!(validate_btn_external_client("qBittorrent", "4.4.6").is_ok());
    assert!(validate_ptp_external_client("qBittorrent", "4.4.6").is_err());
    assert!(validate_ptp_external_client("qBittorrent", "4.4.5").is_ok());
    assert!(validate_ptp_external_client("qBittorrent", "4.5.1").is_err());
    assert!(validate_ptp_external_client("qBittorrent", "4.5.5").is_ok());
    assert!(validate_ptp_external_client("qBittorrent", "4.6.7").is_ok());
    assert!(validate_ptp_external_client("qBittorrent", "4.6.8").is_err());
    assert!(validate_ptp_external_client("qBittorrent", "5.0.5").is_ok());
    assert!(validate_ptp_external_client("qBittorrent", "5.0.6").is_err());
    assert!(validate_ptp_external_client("qBittorrent", "5.1.4").is_ok());
    assert!(validate_ptp_external_client("qBittorrent", "5.1.5").is_err());
    assert!(validate_ptp_external_client("qBittorrent", "5.2.4").is_ok());
    assert!(validate_ptp_external_client("qBittorrent", "5.2.5").is_err());
    assert!(validate_ptp_external_client("qBittorrent", "5.3.1").is_ok());
    assert!(validate_ptp_external_client("qBittorrent", "5.4.0").is_err());

    // Other PTP clients
    assert!(validate_ptp_external_client("Deluge", "1.3.15").is_ok());
    assert!(validate_ptp_external_client("Deluge", "2.2.0").is_ok());
    assert!(validate_ptp_external_client("Deluge", "1.2.3").is_err());
    assert!(validate_ptp_external_client("rTorrent", "0.13.8").is_ok());
    assert!(validate_ptp_external_client("rTorrent", "0.16.1").is_ok());
    assert!(validate_ptp_external_client("rTorrent", "0.12.0").is_err());
    assert!(validate_ptp_external_client("Transmission", "2.94").is_ok());
    assert!(validate_ptp_external_client("Transmission", "2.95").is_err());
    assert!(validate_ptp_external_client("Transmission", "3.00").is_ok());
    assert!(validate_ptp_external_client("Transmission", "4.0.5").is_ok());
    assert!(validate_ptp_external_client("Transmission", "4.0.6").is_err());
    assert!(validate_ptp_external_client("Transmission", "4.1.2").is_ok());
    assert!(validate_ptp_external_client("PicoTorrent", "0.2.5").is_ok());
    assert!(validate_ptp_external_client("PicoTorrent", "0.2.6").is_err());
    assert!(validate_ptp_external_client("Synapse", "1.0.2").is_ok());

    // Per-tracker dispatcher
    assert!(validate_strict_whitelist_client_for_tracker(
        "please.passthepopcorn.me",
        "qBittorrent",
        "5.2.5"
    )
    .is_err());
    assert!(validate_strict_whitelist_client_for_tracker(
        "tracker.landof.tv",
        "qBittorrent",
        "5.2.5"
    )
    .is_ok());
    assert!(validate_strict_whitelist_client_for_tracker(
        "tracker.landof.tv",
        "qBittorrent",
        "5.3.0beta1"
    )
    .is_err());

    // Safe preference allowlist + alias + security hard blocks
    let patch = validate_safe_qbit_preferences_json(&json!({
        "coalesce_reads_writes": true,
        "ip_filter_enabled": true,
        "ip_filter_path": "/data/filters/block.p2p",
        "send_buffer_low_watermark": 256,
        "send_buffer_watermark": 1024,
        "share_limits_mode": "MatchAny"
    }))
    .unwrap();
    assert_eq!(patch.enable_coalesce_read_write, Some(true));
    let wire = serde_json::to_value(&patch).unwrap();
    assert_eq!(wire["enable_coalesce_read_write"], true);
    assert!(wire.get("coalesce_reads_writes").is_none());

    for bad in [
        json!({"ip_filter_path": "/data/../etc/passwd"}),
        json!({"ip_filter_path": "/data/bad\0.p2p"}),
        json!({"web_ui_api_key": VALID_API_KEY}),
        json!({"web_ui_password": "x"}),
        json!({"web_ui_username": "x"}),
        json!({"autorun_enabled": true}),
        json!({"autorun_program": "id"}),
        json!({"send_buffer_low_watermark": 2048, "send_buffer_watermark": 1024}),
    ] {
        assert!(validate_safe_qbit_preferences_json(&bad).is_err(), "{bad}");
    }

    // Vault api_key resolution order (CDS-03: named instances never fall back to shared slots).
    let cfg = QbittorrentConfig {
        id: Some("seedbox".into()),
        url: "http://127.0.0.1:8080".into(),
        api_key: Some(SecretString::new("qbt_FallbackKey12345678901234567")),
        ..Default::default()
    };
    assert_eq!(
        cfg.vault_api_key_keys(),
        vec!["clients.qbittorrent.seedbox.api_key"]
    );
    assert_eq!(
        resolve_qbit_vault_api_key(&cfg, |k| {
            (k == "clients.qbittorrent.api_key").then(|| SecretString::new(VALID_API_KEY))
        })
        .unwrap()
        .expose_secret(),
        "qbt_FallbackKey12345678901234567"
    );
    let resolved_named = resolve_qbit_vault_api_key(&cfg, |k| {
        (k == "clients.qbittorrent.seedbox.api_key").then(|| SecretString::new(VALID_API_KEY))
    })
    .unwrap();
    assert_eq!(resolved_named.expose_secret(), VALID_API_KEY);
    let primary_cfg = QbittorrentConfig {
        id: None,
        url: "http://127.0.0.1:8080".into(),
        ..Default::default()
    };
    assert_eq!(
        primary_cfg.vault_api_key_keys(),
        vec!["clients.qbittorrent.api_key", "qbit.api_key"]
    );
    let resolved = resolve_qbit_vault_api_key(&primary_cfg, |k| {
        (k == "clients.qbittorrent.api_key").then(|| SecretString::new(VALID_API_KEY))
    })
    .unwrap();
    assert_eq!(resolved.expose_secret(), VALID_API_KEY);
    assert!(is_valid_qbit_api_key(resolved.expose_secret()));
    assert_eq!(cfg.mode, QbittorrentMode::External);
    assert!(cfg.tuner_dry_run);
}

#[tokio::test]
async fn category_writes_never_change_intent_when_the_list_is_stale() {
    use QbitCategoryWriteMode::{Create, Edit, Upsert};
    const CREATE: &str = "/api/v2/torrents/createCategory";
    const EDIT: &str = "/api/v2/torrents/editCategory";
    let st = MockState::new("v5.3.1", "2.16.2");
    let (url, server) = spawn_mock(st.clone()).await;
    let qb = QbittorrentBackend::new(QbittorrentConfig {
        url,
        api_key: Some(SecretString::new(VALID_API_KEY)),
        ..Default::default()
    })
    .unwrap();

    // tv/4k already exists. A missing category must never be recreated by Edit.
    for (mode, name, succeeds, paths) in [
        (Create, "tv/4k", false, vec![CREATE]),
        (Edit, "removed", false, vec![EDIT]),
        (Create, "new", true, vec![CREATE]),
        (Edit, "tv/4k", true, vec![EDIT]),
        (Upsert, "tv/4k", true, vec![CREATE, EDIT]),
    ] {
        let result = qb
            .upsert_category_with_options(
                name,
                &QbitCategoryOptions {
                    write_mode: mode,
                    save_path: "/data/new".into(),
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(result.is_ok(), succeeds, "{mode:?} {name}: {result:?}");
        let writes = std::mem::take(&mut *st.recorded_forms.lock().unwrap());
        assert_eq!(
            writes
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>(),
            paths
        );
        for (_, form) in writes {
            assert_eq!(form["category"], name);
            assert_eq!(form["savePath"], "/data/new");
            assert!(!form.contains_key("write_mode"));
        }
    }
    // Both the folder and the hidden seeding settings belong to the reviewed snapshot.
    let current = qb.list_categories_fresh().await.unwrap().pop().unwrap();
    let mut stale_folder = current.clone();
    stale_folder.save_path = "/data/old".into();
    let mut stale_limit = current.clone();
    stale_limit.ratio_limit = Some(3.0);
    for original in [stale_folder, stale_limit, current.clone()] {
        let result = qb
            .upsert_category_with_options(
                "tv/4k",
                &QbitCategoryOptions {
                    write_mode: Edit,
                    expected_current: Some(original.clone()),
                    save_path: "/data/new".into(),
                    ..Default::default()
                },
            )
            .await;
        let writes = std::mem::take(&mut *st.recorded_forms.lock().unwrap());
        if original == current {
            result.unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].0, EDIT);
            assert!(!writes[0].1.contains_key("expected_current"));
        } else {
            assert!(
                matches!(result, Err(MonarrError::Policy(message)) if message == QbitCategoryOptions::EDIT_CONFLICT)
            );
            assert!(writes.is_empty());
        }
    }
    server.abort();
}

#[tokio::test]
async fn category_writes_never_save_only_the_folder_when_limits_are_unsupported() {
    let st = MockState::new("v5.2.4", "2.15.1");
    let (url, server) = spawn_mock(st.clone()).await;
    let qb = QbittorrentBackend::new(QbittorrentConfig {
        url,
        api_key: Some(SecretString::new(VALID_API_KEY)),
        ..Default::default()
    })
    .unwrap();
    for (mode, name) in [
        (QbitCategoryWriteMode::Create, "new"),
        (QbitCategoryWriteMode::Edit, "tv/4k"),
    ] {
        let result = qb
            .upsert_category_with_options(
                name,
                &QbitCategoryOptions {
                    write_mode: mode,
                    save_path: "/data/new".into(),
                    ratio_limit: Some(2.5),
                    ..Default::default()
                },
            )
            .await;
        assert!(
            matches!(result, Err(MonarrError::Policy(message)) if message.contains("seeding limits"))
        );
        assert!(st.recorded_forms.lock().unwrap().is_empty());
    }
    server.abort();
}

#[tokio::test]
async fn v531_contract_covers_bugfixes_split_auth_and_power_api() {
    let st = MockState::new("v5.3.1", "2.16.2");
    *st.add_body.lock().unwrap() = json!({
        "success_count": 1,
        "failure_count": 0,
        "pending_count": 0,
        "added_torrent_ids": ["ABCDEF0123456789ABCDEF0123456789ABCDEF01"]
    })
    .to_string();
    st.add_fail_first_403.store(0, Ordering::SeqCst);

    let (url, server) = spawn_mock(st.clone()).await;
    let qb = QbittorrentBackend::new(QbittorrentConfig {
        id: Some("primary".into()),
        url,
        username: "admin".into(),
        password: SecretString::new("secret"),
        api_key: Some(SecretString::new(VALID_API_KEY)),
        mode: QbittorrentMode::Managed,
        ..Default::default()
    })
    .unwrap();

    // Stateless RPC uses Authorization: Bearer (NOT X-API-Key, NOT cookie).
    let caps = qb.ensure_capabilities().await.unwrap();
    assert!(caps.add_uses_seed_mode);
    assert!(caps.requires_share_limits_mode);
    assert!(caps.supports_category_share_limits);
    assert!(caps.supports_pause_session);
    assert!(!caps.supports_x_api_key_header);

    // Stateful sync/maindata uses dedicated cookie session (no Bearer header!) when creds exist.
    let sync_out = qb.sync_maindata_detailed().await.unwrap();
    assert!(
        sync_out.server_state.session_paused,
        "session_state=true means PAUSED"
    );
    assert!(
        sync_out.server_state.use_subcategories,
        "use_subcategories defaults true on >=2.15.0"
    );
    assert_eq!(sync_out.server_state.request_latency, Some(7));
    assert_eq!(sync_out.server_state.queued_tracker_announces, Some(3));
    assert_eq!(sync_out.server_state.read_cache_hits, "92.5");
    assert_eq!(sync_out.server_state.total_buffers_size, 1_048_576);
    {
        let auths = st.recorded_auth.lock().unwrap();
        let ver_call = auths
            .iter()
            .find(|(p, _, _, _)| p == "/api/v2/app/version")
            .unwrap();
        assert_eq!(
            ver_call.1.as_deref(),
            Some(format!("Bearer {VALID_API_KEY}").as_str())
        );
        assert!(ver_call.2.is_none());
        let sync_call = auths
            .iter()
            .find(|(p, _, _, _)| p == "/api/v2/sync/maindata")
            .unwrap();
        assert!(
            sync_call.1.is_none(),
            "sync/maindata must use cookie, not Bearer"
        );
        assert!(sync_call
            .3
            .as_deref()
            .is_some_and(|c| c.contains("SID=test-cookie-sid")));
    }

    // torrents/add sends seedMode=true (NOT skip_checking), shareLimitsMode, forced, and returns real magnet hash!
    let mut add_req = AddTransferRequest::from_source(TransferSource::Magnet(
        "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01".into(),
    ));
    add_req.skip_hash_check = true;
    add_req.ratio_limit = Some(2.0);
    let added = qb
        .add_transfer_with_options(
            add_req,
            QbitAddOptions {
                share_limits_mode: Some("MatchAny".into()),
                forced: Some(true),
                downloader: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(added.info_hash, "abcdef0123456789abcdef0123456789abcdef01");
    {
        let mp = st
            .recorded_multipart
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert!(
            mp.contains("name=\"seedMode\""),
            "must send seedMode on 2.16.2"
        );
        assert!(
            !mp.contains("name=\"skip_checking\""),
            "must NOT send skip_checking on 2.16.2"
        );
        assert!(mp.contains("name=\"shareLimitsMode\""));
        assert!(mp.contains("MatchAny"));
        assert!(mp.contains("name=\"forced\""));
    }

    // 202 pending response + 409 conflict response.
    *st.add_status.lock().unwrap() = StatusCode::ACCEPTED;
    *st.add_body.lock().unwrap() = json!({
        "success_count": 0,
        "failure_count": 0,
        "pending_count": 1,
        "added_torrent_ids": ["1111111111111111111111111111111111111111"]
    })
    .to_string();
    let pending = qb
        .add_transfer(AddTransferRequest::from_source(TransferSource::Magnet(
            "magnet:?xt=urn:btih:1111111111111111111111111111111111111111".into(),
        )))
        .await
        .unwrap();
    assert_eq!(pending.state, TransferState::FetchingMetadata);
    assert_eq!(
        pending.info_hash,
        "1111111111111111111111111111111111111111"
    );

    *st.add_status.lock().unwrap() = StatusCode::CONFLICT;
    *st.add_body.lock().unwrap() = json!({
        "success_count": 0,
        "failure_count": 1,
        "pending_count": 0,
        "added_torrent_ids": []
    })
    .to_string();
    assert!(qb
        .add_transfer(AddTransferRequest::from_source(TransferSource::Magnet(
            "magnet:?xt=urn:btih:2222222222222222222222222222222222222222".into(),
        )))
        .await
        .is_err());

    // setShareLimits automatically supplies required shareLimitAction & shareLimitsMode (would 400 if omitted!).
    qb.tune_transfer(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        &TransferTuningPatch {
            ratio_limit: Some(1.5),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    qb.batch_control(
        &["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()],
        &QbitBatchTransferAction::SetShareLimits {
            ratio_limit: Some(3.0),
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            share_limit_action: None,
            share_limits_mode: Some("MatchAll".into()),
        },
    )
    .await
    .unwrap();

    // editTracker sends `url` (not `origUrl`) + optional `tier` on >=2.13.0.
    qb.edit_tracker_with_tier(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "https://t1.example/old/announce",
        Some("https://t1.example/new/announce"),
        Some(2),
    )
    .await
    .unwrap();

    // setTags uses native endpoint on >=2.11.4.
    qb.set_tags_impl(
        &["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()],
        &["cross-seed".into()],
    )
    .await
    .unwrap();

    // Category upsert with download_path sends downloadPathEnabled=true + v5.3.1 share limits.
    qb.upsert_category_with_options(
        "tv/4k",
        &QbitCategoryOptions {
            write_mode: QbitCategoryWriteMode::Upsert,
            expected_current: None,
            save_path: "/data/tv/4k".into(),
            download_path: Some("/data/incomplete/tv".into()),
            download_path_enabled: None,
            ratio_limit: Some(2.5),
            seeding_time_limit: Some(10080),
            inactive_seeding_time_limit: Some(1440),
            share_limits_mode: Some("MatchAll".into()),
            share_limit_action: Some("Stop".into()),
        },
    )
    .await
    .unwrap();
    {
        let forms = st.recorded_forms.lock().unwrap();
        let cat = forms
            .iter()
            .find(|(p, _)| p == "/api/v2/torrents/createCategory")
            .unwrap();
        assert_eq!(
            cat.1.get("downloadPathEnabled").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            cat.1.get("downloadPath").map(String::as_str),
            Some("/data/incomplete/tv")
        );
        assert_eq!(
            cat.1.get("shareLimitsMode").map(String::as_str),
            Some("MatchAll")
        );
        assert_eq!(
            cat.1.get("shareLimitAction").map(String::as_str),
            Some("Stop")
        );
        assert_eq!(cat.1.get("ratioLimit").map(String::as_str), Some("2.5"));
    }

    // Hydrated transfer listing uses includeTrackers=true&includeFiles=true and maps forcedMetaDL -> Downloading.
    let hydrated = qb.list_transfers_hydrated(true, true).await.unwrap();
    assert_eq!(hydrated.len(), 1);
    assert_eq!(hydrated[0].state, TransferState::Downloading);
    assert_eq!(hydrated[0].files.len(), 1);
    assert_eq!(
        hydrated[0].tracker_status.as_deref(),
        Some("tracker error sample")
    );
    assert!(st
        .info_calls
        .lock()
        .unwrap()
        .iter()
        .any(|q| q == "includeFiles=true&includeTrackers=true"));

    // inspect_transfer verifies tracker statuses 5 (`tracker_error`) & 6 (`unreachable`) + I2P peer record + flags_desc/relevance!
    let detail = qb
        .inspect_transfer("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .await
        .unwrap();
    assert_eq!(detail.trackers[0].status, "tracker_error");
    assert_eq!(detail.trackers[0].next_announce, Some(60));
    assert_eq!(detail.trackers[1].status, "unreachable");
    assert_eq!(detail.peers.len(), 2);
    let i2p = detail.peers.iter().find(|p| p.i2p_dest.is_some()).unwrap();
    assert_eq!(
        i2p.i2p_dest.as_deref(),
        Some("base32examplei2pdestination.b32.i2p")
    );
    assert_eq!(i2p.port, 0);
    let clearnet = detail.peers.iter().find(|p| p.ip == "203.0.113.5").unwrap();
    assert_eq!(clearnet.country_code.as_deref(), Some("US"));
    assert_eq!(clearnet.relevance, Some(0.42));
    assert!(clearnet.flags_desc.as_deref().unwrap().contains("uTP"));

    // Power API methods
    assert_eq!(
        qb.get_free_space_at_path("/data/media").await.unwrap(),
        123_456_789_012
    );
    qb.pause_session().await.unwrap();
    assert!(qb.cached_server_state().await.session_paused);
    qb.resume_session().await.unwrap();
    assert!(!qb.cached_server_state().await.session_paused);

    let sl = qb.get_speed_limits_v2().await.unwrap();
    assert_eq!(sl.dl_limit, 100);
    let updated_sl = qb
        .set_speed_limits_v2(QbitSpeedLimitsV2 {
            dl_limit: 500,
            up_limit: 600,
            alt_dl_limit: 100,
            alt_up_limit: 150,
        })
        .await
        .unwrap();
    assert_eq!(updated_sl.up_limit, 600);
    assert_eq!(
        qb.process_info().await.unwrap().launch_time,
        Some(1_796_000_000)
    );
    assert_eq!(
        qb.download_file_bytes("abc", "0").await.unwrap(),
        b"file-bytes-ok"
    );
    qb.fetch_metadata("magnet:?xt=urn:btih:abc").await.unwrap();
    let parsed_meta = qb.parse_metadata("magnet:?xt=urn:btih:abc").await.unwrap();
    assert!(parsed_meta.is_array());
    assert!(!qb
        .save_metadata("magnet:?xt=urn:btih:abc")
        .await
        .unwrap()
        .is_empty());
    // cancelFetchMetadata gated strictly to >= 2.17.0 (must fail on 2.16.2!).
    assert!(qb
        .cancel_fetch_metadata("magnet:?xt=urn:btih:abc")
        .await
        .is_err());
    qb.set_comment(&["abc".into()], "verified").await.unwrap();
    assert_eq!(
        qb.piece_availability("abc").await.unwrap(),
        vec![1.0, 2.0, 0.0, 3.0]
    );
    qb.add_web_seeds("abc", &["https://cdn.example/file".into()])
        .await
        .unwrap();
    qb.edit_web_seed(
        "abc",
        "https://cdn.example/file",
        "https://cdn2.example/file",
    )
    .await
    .unwrap();
    qb.remove_web_seeds("abc", &["https://cdn2.example/file".into()])
        .await
        .unwrap();
    assert!(qb
        .add_peers(&["abc".into()], &["1.2.3.4:51413".into()])
        .await
        .is_ok());

    let new_key = qb.rotate_api_key().await.unwrap();
    assert_eq!(new_key.expose_secret(), ROTATED_API_KEY);
    qb.delete_api_key().await.unwrap();

    let task_id = qb
        .creator_add_task(&QbitTorrentCreatorRequest {
            source_path: "/data/media/Movie".into(),
            format: Some("v1".into()),
            private: Some(true),
            trackers: vec!["https://tracker.example/announce".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(task_id, "task-42");
    assert!(qb.creator_status(Some(&task_id)).await.unwrap().is_array());
    assert!(!qb.creator_torrent_file(&task_id).await.unwrap().is_empty());
    qb.creator_delete_task(&task_id).await.unwrap();

    // Preferences mapping uses enable_coalesce_read_write + ip_filter_path
    let prefs = qb.get_safe_preferences().await.unwrap();
    assert_eq!(prefs.enable_coalesce_read_write, Some(true));
    assert_eq!(prefs.ip_filter_path.as_deref(), Some("/data/blocklist.p2p"));

    server.abort();
}

#[tokio::test]
async fn legacy_505_and_467_fallback_and_401_backoff_and_403_add_retry() {
    // 5.0.5 (2.11.2): setTags falls back to removeTags + addTags (no 404!), skip_checking used, origUrl used.
    let st505 = MockState::new("v5.0.5", "2.11.2");
    st505.add_fail_first_403.store(1, Ordering::SeqCst);
    let (url, srv) = spawn_mock(st505.clone()).await;
    let qb = QbittorrentBackend::new(QbittorrentConfig {
        url,
        username: "admin".into(),
        password: SecretString::new("pw"),
        ..Default::default()
    })
    .unwrap();

    qb.set_tags_impl(&["h1".into()], &["t1".into()])
        .await
        .unwrap();
    qb.edit_tracker_with_tier("h1", "https://a/old/ann", Some("https://a/new/ann"), None)
        .await
        .unwrap();
    let mut add =
        AddTransferRequest::from_source(TransferSource::Magnet("magnet:?xt=urn:btih:aa".into()));
    add.skip_hash_check = true;
    // First POST returns 403 -> backend re-logins and retries!
    let _ = qb.add_transfer(add).await.unwrap();
    {
        let forms = st505.recorded_forms.lock().unwrap();
        assert!(forms
            .iter()
            .any(|(p, _)| p == "/api/v2/torrents/removeTags"));
        assert!(forms.iter().any(|(p, _)| p == "/api/v2/torrents/addTags"));
        assert!(!forms.iter().any(|(p, _)| p == "/api/v2/torrents/setTags"));
        let mp = st505
            .recorded_multipart
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert!(mp.contains("name=\"skip_checking\""));
        assert!(!mp.contains("name=\"seedMode\""));
    }
    srv.abort();

    // 401 Unauthorized triggers login backoff cooldown (second call makes 0 HTTP hits!).
    let st401 = MockState::new("v5.3.1", "2.16.2");
    *st401.login_status.lock().unwrap() = StatusCode::UNAUTHORIZED;
    let (url401, srv401) = spawn_mock(st401.clone()).await;
    let qb401 = QbittorrentBackend::new(QbittorrentConfig {
        url: url401,
        username: "admin".into(),
        password: SecretString::new("bad"),
        ..Default::default()
    })
    .unwrap();
    let e1 = qb401.health_check().await.unwrap_err().to_string();
    assert!(e1.contains("401"), "got {e1}");
    assert_eq!(st401.login_calls.load(Ordering::SeqCst), 1);
    let e2 = qb401.health_check().await.unwrap_err().to_string();
    assert!(e2.contains("backoff cooldown"), "got {e2}");
    assert_eq!(st401.login_calls.load(Ordering::SeqCst), 1);
    srv401.abort();
}

#[tokio::test]
async fn anonymous_mode_blocks_strict_tracker_and_fleet_3ip_audit_and_v540_x_api_key() {
    // anonymous_mode=true fails closed on BTN add & flags critical diagnosis issue.
    let mut st_anon = MockState::new("v5.3.1", "2.16.2");
    st_anon.anonymous_mode = true;
    let (url_anon, srv_anon) = spawn_mock(st_anon).await;
    let qb_anon = QbittorrentBackend::new(QbittorrentConfig {
        url: url_anon,
        api_key: Some(SecretString::new(VALID_API_KEY)),
        ..Default::default()
    })
    .unwrap();
    let mut req = AddTransferRequest::from_source(TransferSource::Magnet(
        "magnet:?xt=urn:btih:deadbeef&tr=https://landof.tv/announce".into(),
    ));
    req.tracker_hint = Some("landof.tv".into());
    let err = qb_anon.add_transfer(req).await.unwrap_err();
    assert!(matches!(err, MonarrError::Policy(_)), "got {err:?}");
    let diag = qb_anon.diagnose_instance().await.unwrap();
    assert!(diag
        .issues
        .iter()
        .any(|i| i.code == "anonymous_mode_enabled"));
    srv_anon.abort();

    // v5.4.0 (2.17.0) X-API-Key fallback + cancelFetchMetadata
    let mut st54 = MockState::new("v5.4.0", "2.17.0");
    st54.require_x_api_key = false;
    let (url54, srv54) = spawn_mock(st54.clone()).await;
    let qb54 = QbittorrentBackend::new(QbittorrentConfig {
        url: url54,
        api_key: Some(SecretString::new(VALID_API_KEY)),
        ..Default::default()
    })
    .unwrap();
    let caps = qb54.ensure_capabilities().await.unwrap();
    assert!(caps.supports_x_api_key_header);
    qb54.cancel_fetch_metadata("magnet:?xt=urn:btih:abc")
        .await
        .unwrap();
    srv54.abort();

    // 3-IP fleet audit: 4 distinct external IPs -> exceeded = true!
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let mut handles = Vec::new();
    for (idx, ip) in [
        "198.51.100.1",
        "198.51.100.2",
        "198.51.100.3",
        "198.51.100.4",
    ]
    .into_iter()
    .enumerate()
    {
        let st = MockState::new("v5.3.1", "2.16.2");
        *st.maindata_body.lock().unwrap() = json!({
            "rid": 1,
            "full_update": true,
            "torrents": {
                "a1": {"name": "Show", "tracker": "https://tracker.landof.tv/ann", "state": "uploading", "progress": 1.0}
            },
            "server_state": {
                "last_external_address_v4": ip
            }
        })
        .to_string();
        let (u, h) = spawn_mock(st).await;
        handles.push(h);
        let b = Arc::new(
            QbittorrentBackend::new(QbittorrentConfig {
                id: Some(format!("qb-{idx}")),
                url: u,
                api_key: Some(SecretString::new(VALID_API_KEY)),
                ..Default::default()
            })
            .unwrap(),
        );
        b.sync_maindata_detailed().await.unwrap();
        router.register_qbit_backend(b).await;
    }
    let audit = router.audit_fleet_egress_ips().await;
    assert_eq!(audit.max_allowed, 3);
    assert_eq!(audit.distinct_ips.len(), 4);
    assert!(audit.exceeded);
    assert_eq!(audit.per_instance.len(), 4);
    assert_eq!(audit.per_instance[0].strict_tracker_torrents, 1);
    for h in handles {
        h.abort();
    }
}

#[tokio::test]
async fn streaming_binary_download_verifies_sha256_and_preserves_prev() {
    let payload = b"#!/bin/sh\necho 'qBittorrent v5.3.1'\n".to_vec();
    let digest = hex::encode(Sha256::digest(&payload));
    let payload_len = payload.len() as u64;
    let app = Router::new().route(
        "/bin",
        get({
            let payload = payload.clone();
            move || {
                let p = payload.clone();
                async move { (StatusCode::OK, p) }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dir = tempdir().unwrap();
    let dest = dir.path().join("qbittorrent-nox");
    std::fs::write(&dest, b"old-version").unwrap();

    let http = reqwest::Client::new();
    // Plain HTTP must be rejected by the public download_and_verify_binary entrypoint.
    assert!(matches!(
        download_and_verify_binary(
            &http,
            &format!("http://{addr}/bin"),
            &dest,
            &digest,
            Some(payload_len),
        )
        .await,
        Err(MonarrError::Policy(_))
    ));
    assert_eq!(std::fs::read(&dest).unwrap(), b"old-version");

    // Bad digest must fail closed and leave original binary untouched.
    assert!(download_and_verify_binary_loopback_http_for_test(
        &http,
        &format!("http://{addr}/bin"),
        &dest,
        &"0".repeat(64),
        Some(payload_len),
    )
    .await
    .is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"old-version");

    // Good digest replaces binary and preserves `.prev`.
    let res = download_and_verify_binary_loopback_http_for_test(
        &http,
        &format!("http://{addr}/bin"),
        &dest,
        &digest,
        Some(payload_len),
    )
    .await
    .unwrap();
    assert_eq!(res.sha256, digest);
    assert_eq!(res.size_bytes, payload_len);
    assert!(res.rollback_path.as_ref().unwrap().exists());
    assert_eq!(
        std::fs::read(res.rollback_path.unwrap()).unwrap(),
        b"old-version"
    );
    assert_eq!(std::fs::read(&dest).unwrap(), payload);
    srv.abort();
}

#[tokio::test]
async fn v540_x_api_key_fallback_and_v514_v524_v467_http_contracts() {
    // v5.4.0 (2.17.0): endpoint rejects Bearer with 401 and accepts X-API-Key retry.
    let bearer_hits = Arc::new(AtomicUsize::new(0));
    let xkey_hits = Arc::new(AtomicUsize::new(0));
    let xkey_app = Router::new()
        .route("/api/v2/app/version", get(|| async { "v5.4.0" }))
        .route("/api/v2/app/webapiVersion", get(|| async { "2.17.0" }))
        .route(
            "/api/v2/app/buildInfo",
            get(|| async { json!({"libtorrent": "2.1.3.0"}).to_string() }),
        )
        .route(
            "/api/v2/app/processInfo",
            get({
                let bearer_hits = Arc::clone(&bearer_hits);
                let xkey_hits = Arc::clone(&xkey_hits);
                move |headers: HeaderMap| {
                    let bearer_hits = Arc::clone(&bearer_hits);
                    let xkey_hits = Arc::clone(&xkey_hits);
                    async move {
                        if headers.get("x-api-key").and_then(|h| h.to_str().ok())
                            == Some(VALID_API_KEY)
                        {
                            xkey_hits.fetch_add(1, Ordering::SeqCst);
                            return (
                                StatusCode::OK,
                                json!({"launch_time": 1_796_222_222i64}).to_string(),
                            )
                                .into_response();
                        }
                        bearer_hits.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::UNAUTHORIZED, "require X-API-Key").into_response()
                    }
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, xkey_app).await;
    });
    let qb = QbittorrentBackend::new(QbittorrentConfig {
        url: format!("http://{addr}"),
        api_key: Some(SecretString::new(VALID_API_KEY)),
        ..Default::default()
    })
    .unwrap();
    assert!(
        qb.ensure_capabilities()
            .await
            .unwrap()
            .supports_x_api_key_header
    );
    let pi = qb.process_info().await.unwrap();
    assert_eq!(pi.launch_time, Some(1_796_222_222));
    assert_eq!(bearer_hits.load(Ordering::SeqCst), 1);
    assert_eq!(xkey_hits.load(Ordering::SeqCst), 1);
    srv.abort();

    // 5.1.4 (2.11.4): setTags succeeds natively, includeTrackers=true sent (not includeFiles),
    // files fall back to /torrents/files cleanly, editTracker still uses origUrl.
    let st514 = MockState::new("v5.1.4", "2.11.4");
    let (u514, s514) = spawn_mock(st514.clone()).await;
    let qb514 = QbittorrentBackend::new(QbittorrentConfig {
        url: u514,
        ..Default::default()
    })
    .unwrap();
    qb514
        .set_tags_impl(&["h1".into()], &["tag1".into()])
        .await
        .unwrap();
    qb514
        .edit_tracker_with_tier("h1", "https://a/old/ann", Some("https://a/new/ann"), None)
        .await
        .unwrap();
    let hydrated_514 = qb514.list_transfers_hydrated(true, true).await.unwrap();
    assert_eq!(hydrated_514.len(), 1);
    assert!(hydrated_514[0]
        .files
        .iter()
        .any(|f| f.path.ends_with("fallback.mkv")));
    assert!(st514
        .info_calls
        .lock()
        .unwrap()
        .iter()
        .any(|q| q == "includeTrackers=true"));
    s514.abort();

    // 5.2.4 (2.15.1): setShareLimits supplies shareLimitAction (not shareLimitsMode),
    // editTracker uses `url`, torrents/add still uses skip_checking (not seedMode).
    let st524 = MockState::new("v5.2.4", "2.15.1");
    let (u524, s524) = spawn_mock(st524.clone()).await;
    let qb524 = QbittorrentBackend::new(QbittorrentConfig {
        url: u524,
        api_key: Some(SecretString::new(VALID_API_KEY)),
        ..Default::default()
    })
    .unwrap();
    qb524
        .batch_control(
            &["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()],
            &QbitBatchTransferAction::SetShareLimits {
                ratio_limit: Some(1.0),
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                share_limits_mode: None,
            },
        )
        .await
        .unwrap();
    qb524
        .edit_tracker_with_tier("h1", "https://a/old/ann", Some("https://a/new/ann"), None)
        .await
        .unwrap();
    let mut add524 =
        AddTransferRequest::from_source(TransferSource::Magnet("magnet:?xt=urn:btih:bb".into()));
    add524.skip_hash_check = true;
    qb524.add_transfer(add524).await.unwrap();
    {
        let forms = st524.recorded_forms.lock().unwrap();
        let sl = forms
            .iter()
            .find(|(p, _)| p == "/api/v2/torrents/setShareLimits")
            .unwrap();
        assert_eq!(
            sl.1.get("shareLimitAction").map(String::as_str),
            Some("Default")
        );
        assert!(!sl.1.contains_key("shareLimitsMode"));
        let mp = st524
            .recorded_multipart
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert!(mp.contains("name=\"skip_checking\""));
        assert!(!mp.contains("name=\"seedMode\""));
    }
    s524.abort();

    // 4.6.7 (2.9.3): sync/maindata maps `moving` -> Checking and preserves has_tracker_* on v5.3+.
    let st467 = MockState::new("v4.6.7", "2.9.3");
    *st467.maindata_body.lock().unwrap() = json!({
        "rid": 1,
        "full_update": true,
        "torrents": {
            "cccccccccccccccccccccccccccccccccccccccc": {
                "name": "Moving.Release",
                "state": "moving",
                "progress": 1.0,
                "save_path": "/downloads",
                "has_tracker_warning": true,
                "has_tracker_error": false,
                "has_other_announce_error": true,
                "share_limits_mode": "MatchAll",
                "created_by": "mktorrent 1.1",
                "creation_date": 1700000000,
                "piece_size": 4194304,
                "pieces_have": 10,
                "pieces_num": 10,
                "total_wasted": 128
            }
        },
        "server_state": {
            "session_state": false
        }
    })
    .to_string();
    let (u467, s467) = spawn_mock(st467).await;
    let qb467 = QbittorrentBackend::new(QbittorrentConfig {
        url: u467,
        ..Default::default()
    })
    .unwrap();
    let out = qb467.sync_maindata_detailed().await.unwrap();
    assert!(!out.server_state.session_paused);
    assert!(!out.server_state.use_subcategories);
    assert_eq!(out.updated[0].state, TransferState::Checking);
    assert_eq!(out.updated[0].has_tracker_warning, Some(true));
    assert_eq!(out.updated[0].has_tracker_error, Some(false));
    assert_eq!(out.updated[0].has_other_announce_error, Some(true));
    assert_eq!(
        out.updated[0].share_limits_mode.as_deref(),
        Some("MatchAll")
    );
    assert_eq!(out.updated[0].created_by.as_deref(), Some("mktorrent 1.1"));
    assert_eq!(out.updated[0].piece_size, Some(4_194_304));
    assert_eq!(out.updated[0].pieces_have, Some(10));
    assert_eq!(out.updated[0].pieces_num, Some(10));
    assert_eq!(out.updated[0].total_wasted, Some(128));
    s467.abort();
}

#[tokio::test]
async fn cold_concurrent_inventory_reads_coalesce_single_login_without_mutation_or_stale_fallback()
{
    let hash_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let hash_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let (arrived_tx, mut arrived_rx) = tokio::sync::watch::channel(0usize);
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);

    let mut st = MockState::new("v5.3.1", "2.16.2");
    st.login_gate = Some((arrived_tx, release_rx));
    *st.maindata_body.lock().unwrap() = json!({
        "rid": 1,
        "full_update": true,
        "torrents": {
            hash_a: {
                "name": "Alpha.Movie.2026",
                "state": "uploading",
                "progress": 1.0,
                "save_path": "/downloads",
                "size": 2048
            },
            hash_b: {
                "name": "Beta.Show.S01",
                "state": "downloading",
                "progress": 0.5,
                "save_path": "/downloads",
                "size": 4096
            }
        },
        "server_state": {
            "session_state": false
        }
    })
    .to_string();

    let (url, srv) = spawn_mock(st.clone()).await;
    let qb = Arc::new(
        QbittorrentBackend::new(QbittorrentConfig {
            id: Some("cold-race".into()),
            url,
            username: "admin".into(),
            password: SecretString::new("secret"),
            ..Default::default()
        })
        .unwrap(),
    );

    let qb1 = Arc::clone(&qb);
    let qb2 = Arc::clone(&qb);
    let qb3 = Arc::clone(&qb);
    let qb4 = Arc::clone(&qb);

    let t1 = tokio::spawn(async move { qb1.list_transfers().await });
    let t2 = tokio::spawn(async move { qb2.list_transfers().await });
    let t3 = tokio::spawn(async move { qb3.get_transfer(hash_a).await });
    let t4 = tokio::spawn(async move { qb4.get_transfer(hash_b).await });

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        arrived_rx.wait_for(|&n| n >= 1),
    )
    .await
    .expect("first login should arrive within bounded timeout")
    .expect("login arrival watch channel should remain open");

    // Allow concurrent cold callers to reach the login path if unserialized.
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let _ = release_tx.send(true);

    let (r1, r2, r3, r4) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(t1, t2, t3, t4)
    })
    .await
    .expect("concurrent cold inventory reads should complete within bounded timeout");

    let list1 = r1.unwrap().expect("first list_transfers should succeed");
    let list2 = r2.unwrap().expect("second list_transfers should succeed");
    let got_a = r3
        .unwrap()
        .expect("get_transfer(hash_a) should succeed")
        .expect("hash_a should be present in cold inventory");
    let got_b = r4
        .unwrap()
        .expect("get_transfer(hash_b) should succeed")
        .expect("hash_b should be present in cold inventory");

    for list in [&list1, &list2] {
        assert_eq!(list.len(), 2, "complete inventory must be returned");
        assert!(
            list.iter()
                .any(|t| t.info_hash == hash_a && t.name == "Alpha.Movie.2026"),
            "missing hash_a in inventory"
        );
        assert!(
            list.iter()
                .any(|t| t.info_hash == hash_b && t.name == "Beta.Show.S01"),
            "missing hash_b in inventory"
        );
    }
    assert_eq!(got_a.info_hash, hash_a);
    assert_eq!(got_a.name, "Alpha.Movie.2026");
    assert_eq!(got_b.info_hash, hash_b);
    assert_eq!(got_b.name, "Beta.Show.S01");

    assert_eq!(
        st.login_calls.load(Ordering::SeqCst),
        1,
        "concurrent cold inventory reads must perform exactly one login"
    );
    assert!(
        st.recorded_forms.lock().unwrap().is_empty(),
        "cold inventory reads must never mutate"
    );
    assert!(
        st.recorded_multipart.lock().unwrap().is_empty(),
        "cold inventory reads must never submit transfers"
    );
    assert!(
        st.recorded_auth
            .lock()
            .unwrap()
            .iter()
            .any(|(p, bearer, _, cookie)| {
                p == "/api/v2/sync/maindata"
                    && bearer.is_none()
                    && cookie
                        .as_deref()
                        .is_some_and(|c| c.contains("SID=test-cookie-sid"))
            }),
        "sync/maindata must use cookie session without Bearer"
    );

    srv.abort();
}

#[tokio::test]
async fn qbit_handoff_contract_holds_unsafe_inputs_and_unwritable_target() {
    use monarr_core::{TransferBackendKind, TransferMigrationRequest};
    use monarr_metainfo::bencode::BencodeValue;
    use sha1::{Digest as _, Sha1};
    use std::collections::BTreeMap;

    let tmp = tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let payload = b"qbit-531-handoff-contract-payload";
    let file_name = "contract.bin";
    std::fs::write(root.join(file_name), payload).unwrap();

    let piece_hash = Sha1::digest(payload).to_vec();
    let mut info = BTreeMap::new();
    info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
    info.insert(
        b"name".to_vec(),
        BencodeValue::Bytes(file_name.as_bytes().to_vec()),
    );
    info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
    info.insert(b"pieces".to_vec(), BencodeValue::Bytes(piece_hash));
    let info_bytes = BencodeValue::Dict(info.clone()).encode();
    let v1_hash = hex::encode(Sha1::digest(&info_bytes));
    let mut torrent_root = BTreeMap::new();
    torrent_root.insert(b"info".to_vec(), BencodeValue::Dict(info));
    let raw_v1 = BencodeValue::Dict(torrent_root).encode();

    let hybrid_hash = "1111111111111111111111111111111111111111".to_string();
    let hybrid_v2 = "2222222222222222222222222222222222222222222222222222222222222222".to_string();
    let pure_v2_trunc = "3333333333333333333333333333333333333333".to_string();
    let pure_v2_full = format!("{pure_v2_trunc}444444444444444444444444");
    let magnet_hash = "5555555555555555555555555555555555555555".to_string();
    let incomplete_hash = "6666666666666666666666666666666666666666".to_string();

    let save_path_str = root.to_string_lossy().to_string();
    let origin_writes = Arc::new(AtomicUsize::new(0));
    let dest_writes = Arc::new(AtomicUsize::new(0));
    let origin_is_private = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let origin_rows = json!([
        {
            "hash": v1_hash,
            "name": file_name,
            "state": "uploading",
            "save_path": save_path_str,
            "size": payload.len(),
            "progress": 1.0,
            "amount_left": 0,
            "has_metadata": true,
            "infohash_v2": "",
            "added_on": 1700000000i64,
            "tags": "",
            "category": "",
            "ratio_limit": -2.0,
            "seeding_time_limit": -2,
            "inactive_seeding_time_limit": -2
        },
        {
            "hash": hybrid_hash,
            "name": "Hybrid.Release",
            "state": "uploading",
            "save_path": save_path_str,
            "size": payload.len(),
            "progress": 1.0,
            "amount_left": 0,
            "has_metadata": true,
            "infohash_v2": hybrid_v2,
            "added_on": 1700000000i64
        },
        {
            "hash": pure_v2_trunc,
            "name": "PureV2.Release",
            "state": "uploading",
            "save_path": save_path_str,
            "size": payload.len(),
            "progress": 1.0,
            "amount_left": 0,
            "has_metadata": true,
            "infohash_v2": pure_v2_full,
            "added_on": 1700000000i64
        },
        {
            "hash": magnet_hash,
            "name": "Magnet.Only",
            "state": "metaDL",
            "save_path": save_path_str,
            "size": 0,
            "progress": 0.0,
            "has_metadata": false,
            "infohash_v2": "",
            "added_on": 1700000000i64
        },
        {
            "hash": incomplete_hash,
            "name": "Incomplete.Release",
            "state": "downloading",
            "save_path": save_path_str,
            "size": payload.len(),
            "progress": 0.5,
            "amount_left": 16,
            "has_metadata": true,
            "infohash_v2": "",
            "added_on": 1700000000i64
        }
    ]);

    let origin_writes_c = Arc::clone(&origin_writes);
    let origin_private_c = Arc::clone(&origin_is_private);
    let origin_export_c = raw_v1.clone();
    let payload_len = payload.len();
    let origin_app = Router::new()
        .route(
            "/api/v2/auth/login",
            post(|| async {
                (
                    StatusCode::OK,
                    [("set-cookie", "SID=origin-sid; HttpOnly; Path=/")],
                    "Ok.",
                )
            }),
        )
        .route("/api/v2/app/version", get(|| async { "v5.3.1" }))
        .route("/api/v2/app/webapiVersion", get(|| async { "2.16.2" }))
        .route(
            "/api/v2/torrents/info",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let rows = origin_rows.clone();
                async move {
                    if let Some(wanted) = q.get("hashes") {
                        let filtered: Vec<_> = rows
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter(|r| r["hash"].as_str() == Some(wanted.as_str()))
                            .cloned()
                            .collect();
                        return (StatusCode::OK, json!(filtered).to_string());
                    }
                    (StatusCode::OK, rows.to_string())
                }
            }),
        )
        .route(
            "/api/v2/torrents/files",
            get(move || async move {
                (
                    StatusCode::OK,
                    json!([{"index": 0, "name": file_name, "size": payload_len, "progress": 1.0, "priority": 1}]).to_string(),
                )
            }),
        )
        .route(
            "/api/v2/torrents/properties",
            get(move || {
                let is_priv = origin_private_c.load(Ordering::SeqCst);
                async move {
                    (
                        StatusCode::OK,
                        json!({"is_private": is_priv, "infohash_v2": ""}).to_string(),
                    )
                }
            }),
        )
        .route("/api/v2/torrents/trackers", get(|| async { "[]" }))
        .route("/api/v2/torrents/webseeds", get(|| async { "[]" }))
        .route(
            "/api/v2/torrents/export",
            get(move || {
                let bytes = origin_export_c.clone();
                async move { (StatusCode::OK, bytes) }
            }),
        )
        .route(
            "/api/v2/torrents/stop",
            post({
                let w = Arc::clone(&origin_writes_c);
                move || {
                    w.fetch_add(1, Ordering::SeqCst);
                    async { StatusCode::OK }
                }
            }),
        )
        .route(
            "/api/v2/torrents/pause",
            post({
                let w = Arc::clone(&origin_writes_c);
                move || {
                    w.fetch_add(1, Ordering::SeqCst);
                    async { StatusCode::OK }
                }
            }),
        );

    let dest_writes_c = Arc::clone(&dest_writes);
    let dest_app = Router::new()
        .route(
            "/api/v2/auth/login",
            post(|| async {
                (
                    StatusCode::OK,
                    [("set-cookie", "SID=dest-sid; HttpOnly; Path=/")],
                    "Ok.",
                )
            }),
        )
        .route("/api/v2/app/version", get(|| async { "v5.3.1" }))
        .route("/api/v2/app/webapiVersion", get(|| async { "2.16.2" }))
        .route("/api/v2/torrents/info", get(|| async { "[]" }))
        .route(
            "/api/v2/torrents/add",
            post(move || {
                dest_writes_c.fetch_add(1, Ordering::SeqCst);
                async { (StatusCode::OK, "Ok.") }
            }),
        );

    let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_url = format!("http://{}", l1.local_addr().unwrap());
    let h1 = tokio::spawn(async move {
        let _ = axum::serve(l1, origin_app).await;
    });

    let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dest_url = format!("http://{}", l2.local_addr().unwrap());
    let h2 = tokio::spawn(async move {
        let _ = axum::serve(l2, dest_app).await;
    });

    let origin = Arc::new(
        QbittorrentBackend::new(QbittorrentConfig {
            id: Some("origin".into()),
            url: origin_url,
            read_only: false,
            ..Default::default()
        })
        .unwrap(),
    );
    let dest_cfg = QbittorrentConfig {
        id: Some("destination".into()),
        url: dest_url,
        read_only: true,
        allowed_write_categories: vec![],
        ..Default::default()
    };
    let dest = Arc::new(QbittorrentBackend::new(dest_cfg.clone()).unwrap());

    let router = TransferRouter::new(Default::default());
    router.register_qbit_backend(origin.clone()).await;
    router.register_qbit_backend(dest.clone()).await;
    let db = monarr_db::Database::open_in_memory().unwrap();

    let make_req = |h: &str| TransferMigrationRequest {
        source_backend: TransferBackendKind::Qbittorrent,
        target_backend: TransferBackendKind::Qbittorrent,
        source_instance_id: Some("origin".into()),
        target_instance_id: Some("destination".into()),
        tracker_filter: None,
        info_hashes: vec![h.to_string()],
        dry_run: false,
        remove_source: false,
        skip_hash_check: false,
        start_paused: true,
        flip_tracker_route: false,
        settle_ms: 0,
    };

    // 1. Unwritable destination prevents pausing origin for an otherwise valid v1 torrent.
    let unwritable = router
        .migrate_transfers_durable(&db, &make_req(&v1_hash))
        .await
        .unwrap();
    assert_eq!((unwritable.failed, unwritable.migrated), (1, 0));
    assert_eq!(
        unwritable.items[0].detail,
        "read-only endpoint cannot accept handoff commands"
    );

    // 2. Private flag discovered via /api/v2/torrents/properties is explicitly classified.
    origin_is_private.store(true, Ordering::SeqCst);
    let priv_rep = router
        .migrate_transfers_durable(&db, &make_req(&v1_hash))
        .await
        .unwrap();
    assert_eq!((priv_rep.failed, priv_rep.migrated), (1, 0));
    assert!(
        priv_rep.items[0].detail.contains("private tracker"),
        "{:?}",
        priv_rep.items[0].detail
    );
    origin_is_private.store(false, Ordering::SeqCst);

    // 3. Hybrid, pure v2, magnet-only, and incomplete inputs are separately classified and held.
    for (hash, expected) in [
        (&hybrid_hash, "hybrid"),
        (&pure_v2_trunc, "pure v2"),
        (&magnet_hash, "magnet-only"),
        (&incomplete_hash, "incomplete"),
    ] {
        let rep = router
            .migrate_transfers_durable(&db, &make_req(hash))
            .await
            .unwrap();
        assert_eq!((rep.failed, rep.migrated), (1, 0), "{expected}: {rep:?}");
        assert!(
            rep.items[0].detail.contains(expected),
            "expected {expected:?} in {:?}",
            rep.items[0].detail
        );
    }

    assert_eq!(origin_writes.load(Ordering::SeqCst), 0);
    assert_eq!(dest_writes.load(Ordering::SeqCst), 0);

    // 4. Endpoint config drift changes the bound route identity digest.
    let route_before = dest.handoff_route(None).unwrap();
    assert!(!route_before.1);
    let mut updated = dest_cfg;
    updated.url = "http://127.0.0.1:9".into();
    dest.update_config(updated);
    let route_after = dest.handoff_route(None).unwrap();
    assert_ne!(route_before.0, route_after.0);

    h1.abort();
    h2.abort();
}

/// A qBittorrent whose only torrents are the given `/torrents/info` rows. It records every write
/// and counts exports. `exports` holds the `.torrent` it returns per hash; others are 404.
async fn spawn_rows(
    app_version: &'static str,
    webapi_version: &'static str,
    rows: serde_json::Value,
    exports: HashMap<String, Vec<u8>>,
) -> (QbittorrentBackend, RecordedForms, Arc<AtomicUsize>) {
    let writes = RecordedForms::default();
    let export_calls = Arc::new(AtomicUsize::new(0));
    let (recorded, exported) = (Arc::clone(&writes), Arc::clone(&export_calls));
    let app = Router::new()
        .route(
            "/api/v2/app/version",
            get(move || async move { app_version }),
        )
        .route(
            "/api/v2/app/webapiVersion",
            get(move || async move { webapi_version }),
        )
        .route(
            "/api/v2/torrents/info",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let mut rows = rows.as_array().unwrap().clone();
                if let Some(want) = q.get("hashes") {
                    rows.retain(|r| r["hash"] == want.as_str());
                }
                async move { json!(rows).to_string() }
            }),
        )
        .route("/api/v2/torrents/properties", get(|| async { "{}" }))
        .route(
            "/api/v2/torrents/files",
            get(|| async {
                json!([{"index": 0, "name": "a.mkv", "size": 10, "progress": 1.0, "priority": 1}])
                    .to_string()
            }),
        )
        .route(
            "/api/v2/torrents/trackers",
            get(|| async {
                json!([{"url": "https://t.example/announce", "tier": 0, "status": 2}]).to_string()
            }),
        )
        .route("/api/v2/torrents/webseeds", get(|| async { "[]" }))
        .route(
            "/api/v2/torrents/export",
            get(move |Query(q): Query<HashMap<String, String>>| {
                exported.fetch_add(1, Ordering::SeqCst);
                let raw = exports.get(&q["hash"]).cloned();
                async move {
                    match raw {
                        Some(raw) => (StatusCode::OK, raw).into_response(),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }),
        )
        .fallback(
            move |uri: axum::http::Uri, method: axum::http::Method, body: String| {
                if method == axum::http::Method::POST {
                    let form = url::form_urlencoded::parse(body.as_bytes())
                        .into_owned()
                        .collect();
                    recorded
                        .lock()
                        .unwrap()
                        .push((uri.path().to_string(), form));
                }
                async move { (StatusCode::OK, "Ok.") }
            },
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let qb = QbittorrentBackend::new(QbittorrentConfig {
        url,
        ..Default::default()
    })
    .unwrap();
    (qb, writes, export_calls)
}

fn single_file_torrent(private: bool) -> Vec<u8> {
    let mut raw = b"d8:announce26:https://t.example/announce4:infod6:lengthi10e4:name5:a.mkv12:piece lengthi16384e6:pieces20:01234567890123456789".to_vec();
    if private {
        raw.extend_from_slice(b"7:privatei1e");
    }
    raw.extend_from_slice(b"ee");
    raw
}

#[tokio::test]
async fn share_limit_edits_never_let_the_client_delete() {
    let hash = "a".repeat(40);
    for (app_version, webapi_version) in [("v5.3.1", "2.16.2"), ("v5.0.5", "2.11.2")] {
        let rows = json!([{
            "hash": hash, "name": "a.mkv", "state": "stalledUP", "progress": 1.0, "size": 10,
            "save_path": "/downloads", "private": false,
            "ratio_limit": 1.0, "seeding_time_limit": 60, "inactive_seeding_time_limit": -1,
            "share_limit_action": "RemoveWithContent", "share_limits_mode": "Default"
        }]);
        let (qb, writes, _) = spawn_rows(app_version, webapi_version, rows, HashMap::new()).await;

        for action in ["Remove", "RemoveWithContent"] {
            let tuned = qb
                .tune_transfer(
                    &hash,
                    &TransferTuningPatch {
                        category: Some("tv".into()),
                        share_limit_action: Some(action.into()),
                        ..Default::default()
                    },
                )
                .await;
            assert!(matches!(tuned, Err(MonarrError::Policy(_))), "{tuned:?}");
            let added = qb
                .add_transfer(AddTransferRequest {
                    share_limit_action: Some(action.into()),
                    ..AddTransferRequest::from_source(TransferSource::Magnet(format!(
                        "magnet:?xt=urn:btih:{}",
                        "b".repeat(40)
                    )))
                })
                .await;
            assert!(matches!(added, Err(MonarrError::Policy(_))), "{added:?}");
            let category = qb
                .upsert_category_with_options(
                    "tv",
                    &QbitCategoryOptions {
                        share_limit_action: Some(action.into()),
                        ..Default::default()
                    },
                )
                .await;
            assert!(
                matches!(category, Err(MonarrError::Policy(_))),
                "{category:?}"
            );
        }
        assert!(
            writes.lock().unwrap().is_empty(),
            "refused before any write"
        );

        // Changing only a limit must not repeat the torrent's own destructive action.
        qb.tune_transfer(
            &hash,
            &TransferTuningPatch {
                ratio_limit: Some(2.0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        qb.batch_control(
            std::slice::from_ref(&hash),
            &QbitBatchTransferAction::SetShareLimits {
                ratio_limit: Some(3.0),
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                share_limits_mode: None,
            },
        )
        .await
        .unwrap();
        let writes = writes.lock().unwrap();
        assert_eq!(writes.len(), 2);
        for (path, form) in writes.iter() {
            assert_eq!(path, "/api/v2/torrents/setShareLimits");
            assert_eq!(form["shareLimitAction"], "Stop", "{webapi_version}");
        }
    }
}

#[tokio::test]
async fn a_missing_private_flag_is_looked_up_once_and_never_read_as_public() {
    let [private, public, unknown] = ["a", "b", "c"].map(|c| c.repeat(40));
    let row = |hash: &str| {
        json!({
            "hash": hash, "name": "a.mkv", "state": "stalledUP", "progress": 1.0, "size": 10,
            "save_path": "/downloads", "tracker": "https://t.example/announce"
        })
    };
    let rows = json!([row(&private), row(&public), row(&unknown)]);
    let exports = HashMap::from([
        (private.clone(), single_file_torrent(true)),
        (public.clone(), single_file_torrent(false)),
    ]);

    let (qb, _, export_calls) = spawn_rows("v4.6.7", "2.9.3", rows.clone(), exports.clone()).await;
    for expected_calls in [3, 4] {
        let listed: HashMap<String, bool> = qb
            .removal_inventory(true)
            .await
            .unwrap()
            .into_iter()
            .map(|t| (t.info_hash, t.is_private))
            .collect();
        assert!(listed[&private]);
        assert!(!listed[&public]);
        assert!(listed[&unknown], "an unresolved torrent counts as private");
        // Only the torrent that could not be resolved is asked about again.
        assert_eq!(export_calls.load(Ordering::SeqCst), expected_calls);
    }
    assert!(qb.inspect_transfer(&private).await.unwrap().info.is_private);
    assert!(!qb.inspect_transfer(&public).await.unwrap().info.is_private);
    assert_eq!(export_calls.load(Ordering::SeqCst), 4);

    // 5.x reports the field itself, so nothing is looked up.
    let (qb5, _, export_calls) = spawn_rows("v5.1.4", "2.11.4", rows, exports).await;
    let listed = qb5.removal_inventory(true).await.unwrap();
    assert!(listed.iter().all(|t| !t.is_private));
    assert_eq!(export_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_private_torrent_keeps_its_tracker_family() {
    let hash = "a".repeat(40);
    let rows = json!([{"hash": hash, "name": "a.mkv", "state": "stalledUP"}]);
    let old = "https://t.example/old/announce";
    for private in [true, false] {
        let exports = HashMap::from([(hash.clone(), single_file_torrent(private))]);
        let (qb, writes, _) = spawn_rows("v5.3.1", "2.16.2", rows.clone(), exports).await;

        let foreign = "https://other.example/announce";
        let direct = qb
            .edit_tracker_with_tier(&hash, old, Some(foreign), None)
            .await;
        let combined = qb
            .edit_trackers(&hash, &[], &[old.into()], Some((old, foreign)))
            .await;
        if private {
            assert!(matches!(direct, Err(MonarrError::Policy(_))), "{direct:?}");
            assert!(
                matches!(combined, Err(MonarrError::Policy(_))),
                "{combined:?}"
            );
            assert!(
                writes.lock().unwrap().is_empty(),
                "refused before any write"
            );
        } else {
            direct.unwrap();
            combined.unwrap();
        }

        writes.lock().unwrap().clear();
        let rotated = "https://t.example/new/announce";
        qb.edit_trackers(&hash, &[], &[], Some((old, rotated)))
            .await
            .unwrap();
        let writes = writes.lock().unwrap();
        assert_eq!(writes[0].0, "/api/v2/torrents/editTracker");
        assert_eq!(writes[0].1["newUrl"], rotated);
    }
}
