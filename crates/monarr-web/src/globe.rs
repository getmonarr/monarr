use crate::{
    bytes_json_response, check_auth, check_ws_query_token, err_status, json_err, WebAppState,
    WebReadCache, WebTelemetryState, WsActiveGuard, WsKind,
};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::{GlobePeerView, GlobeSnapshot};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const WORLD_LAND_BIN: &[u8] = include_bytes!("ui/world_land.bin");
pub(crate) const UI_GLOBE_JS: &str = include_str!("ui/globe.js");

#[derive(Debug, Deserialize)]
pub(crate) struct GlobeSnapshotQuery {
    hash: Option<String>,
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GlobeHistoryQuery {
    mode: Option<String>,
    range: Option<String>,
    hash: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GlobeBanPeerReq {
    peer_token: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GlobeSetHomeReq {
    lat: f64,
    lon: f64,
    #[serde(default)]
    label: String,
}

pub(crate) async fn asset_world_land() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        WORLD_LAND_BIN,
    )
        .into_response()
}

pub(crate) async fn asset_globe_js() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        UI_GLOBE_JS,
    )
        .into_response()
}

pub(crate) async fn api_globe_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.globe_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

pub(crate) async fn api_globe_snapshot(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<GlobeSnapshotQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache.get_globe_snapshot_json(&st, q.hash.as_deref()).await {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

pub(crate) async fn api_globe_history(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<GlobeHistoryQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let mode = q.mode.as_deref().unwrap_or("cumulative");
    let range = q.range.as_deref().unwrap_or("24h");
    match st
        .control
        .globe_history(mode, range, q.hash.as_deref())
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

pub(crate) async fn api_globe_ban_peer(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<GlobeBanPeerReq>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.globe_ban_peer(&body.peer_token).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

pub(crate) async fn api_globe_set_home(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<GlobeSetHomeReq>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st
        .control
        .globe_set_home(body.lat, body.lon, body.label)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

pub(crate) async fn api_globe_download_atlas(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.globe_download_atlas().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

pub(crate) async fn ws_globe(
    ws: std::result::Result<
        WebSocketUpgrade,
        axum::extract::ws::rejection::WebSocketUpgradeRejection,
    >,
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(params): Query<GlobeSnapshotQuery>,
) -> Response {
    if !(check_auth(&st.cfg, &headers) || check_ws_query_token(&st.cfg, params.token.as_deref())) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let initial_hash = params
        .hash
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    match ws {
        Ok(ws) => {
            ws.on_upgrade(move |socket| handle_globe_ws(socket, st, initial_hash, tel, cache))
        }
        Err(rejection) => {
            tel.record_ws_error();
            rejection.into_response()
        }
    }
}

fn peer_composite_key(p: &GlobePeerView) -> String {
    format!("{}:{}", p.torrent_hash, p.peer_token)
}

async fn handle_globe_ws(
    mut socket: WebSocket,
    st: WebAppState,
    mut active_hash: Option<String>,
    tel: Arc<WebTelemetryState>,
    cache: Arc<WebReadCache>,
) {
    let _ws_guard = WsActiveGuard::new(tel, WsKind::Globe);
    let mut tick_ms = 500u64;
    if let Ok(status_val) = st.control.globe_status().await {
        if let Some(ms) = status_val.get("tick_ms").and_then(Value::as_u64) {
            tick_ms = ms.clamp(250, 5000);
        }
    }

    let mut prev_peers: HashMap<String, GlobePeerView> = HashMap::new();
    let mut send_full_snapshot = true;
    let mut interval = tokio::time::interval(Duration::from_millis(tick_ms));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if send_full_snapshot {
            send_full_snapshot = false;
            match cache
                .get_globe_snapshot_val(&st, active_hash.as_deref())
                .await
            {
                Ok(val) => {
                    if let Ok(snap) = serde_json::from_value::<GlobeSnapshot>((*val).clone()) {
                        prev_peers.clear();
                        for p in &snap.peers {
                            prev_peers.insert(peer_composite_key(p), p.clone());
                        }
                    }
                    let msg = json!({
                        "type": "snapshot",
                        "data": &*val,
                    });
                    if socket.send(Message::Text(msg.to_string().into())).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let err_msg = json!({
                        "type": "error",
                        "error": e.to_string(),
                    });
                    if socket
                        .send(Message::Text(err_msg.to_string().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }

        tokio::select! {
            _ = interval.tick() => {
                let Ok(val) = cache.get_globe_snapshot_val(&st, active_hash.as_deref()).await else {
                    continue;
                };
                let Ok(snap) = serde_json::from_value::<GlobeSnapshot>((*val).clone()) else {
                    continue;
                };
                let mut cur_keys = HashSet::with_capacity(snap.peers.len());
                let mut upsert = Vec::new();
                let mut next_map = HashMap::with_capacity(snap.peers.len());

                for p in snap.peers {
                    let ck = peer_composite_key(&p);
                    cur_keys.insert(ck.clone());
                    let changed = prev_peers.get(&ck) != Some(&p);
                    if changed {
                        upsert.push(p.clone());
                    }
                    next_map.insert(ck, p);
                }

                let remove: Vec<String> = prev_peers
                    .keys()
                    .filter(|k| !cur_keys.contains(*k))
                    .cloned()
                    .collect();

                prev_peers = next_map;

                let delta = json!({
                    "type": "delta",
                    "captured_at": snap.captured_at,
                    "home": snap.home,
                    "stats": snap.stats,
                    "torrents": snap.torrents,
                    "upsert": upsert,
                    "remove": remove,
                    "pulses": snap.pulses,
                });
                if socket.send(Message::Text(delta.to_string().into())).await.is_err() {
                    break;
                }
            }
            inbound = socket.recv() => {
                match inbound {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(cmd) = serde_json::from_str::<Value>(&txt) {
                            if let Some(h) = cmd.get("hash") {
                                active_hash = h
                                    .as_str()
                                    .map(|s| s.trim().to_ascii_lowercase())
                                    .filter(|s| !s.is_empty());
                                send_full_snapshot = true;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if socket.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        // Advance socket once so tokio-tungstenite flushes its queued Close reply frame.
                        let _ = tokio::time::timeout(Duration::from_millis(200), socket.recv()).await;
                        break;
                    }
                    None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_router, WebAppState};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use monarr_core::config::WebConfig;
    use monarr_core::geoip::GeoPrecision;
    use monarr_core::{
        EventBus, GlobeAtlasStatus, GlobeHomeAnchor, GlobePeerState, GlobeStats,
        GlobeTorrentSummary, ModuleDescriptor, MonarrConfig, Result, SecretString,
        TransferBackendKind,
    };
    use monarr_kernel::ControlPlane;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt;

    struct GlobeTestControl {
        tick: std::sync::atomic::AtomicU64,
    }

    #[async_trait]
    impl ControlPlane for GlobeTestControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(
            &self,
            _id: monarr_core::ModuleId,
            _enabled: bool,
        ) -> Result<ModuleDescriptor> {
            Err(monarr_core::MonarrError::ModuleUnavailable("test".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn globe_status(&self) -> Result<Value> {
            Ok(json!({
                "enabled": true,
                "tick_ms": 250,
                "history_enabled": true,
            }))
        }
        async fn globe_snapshot(&self, _info_hash: Option<&str>) -> Result<Value> {
            let n = self
                .tick
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let snap = GlobeSnapshot {
                captured_at: chrono::Utc::now(),
                home: GlobeHomeAnchor {
                    lat: 40.71,
                    lon: -74.01,
                    label: "New York".into(),
                    configured: true,
                },
                atlas: GlobeAtlasStatus {
                    city_loaded: true,
                    city_path: None,
                    city_db_type: Some("DBIP-City-Lite".into()),
                    city_build_epoch: Some(1_764_700_000),
                    asn_loaded: false,
                    asn_path: None,
                    attribution: "DB-IP".into(),
                    fallback_mode: "city".into(),
                },
                stats: GlobeStats {
                    total_peers: 1,
                    mapped_peers: 1,
                    private_peers: 0,
                    unmapped_peers: 0,
                    candidate_peers: 12,
                    feeding_us_peers: 1,
                    we_feed_peers: 0,
                    bidirectional_peers: 0,
                    total_dl_bps: 125_000 + n * 1000,
                    total_ul_bps: 0,
                    active_torrents: 1,
                },
                torrents: vec![GlobeTorrentSummary {
                    info_hash: "deadbeef1234".into(),
                    name: "Ubuntu ISO".into(),
                    backend: TransferBackendKind::NativeBt,
                    peer_count: 1,
                    dl_bps: 125_000,
                    ul_bps: 0,
                }],
                peers: vec![GlobePeerView {
                    peer_token: "p_a1b2c3d4e5f6".into(),
                    torrent_hash: "deadbeef1234".into(),
                    torrent_name: "Ubuntu ISO".into(),
                    backend: TransferBackendKind::NativeBt,
                    area_label: "Amsterdam, NL".into(),
                    country_code: Some("NL".into()),
                    geo_key: "NL:Amsterdam".into(),
                    lat: 52.37,
                    lon: 4.90,
                    precision: GeoPrecision::City,
                    network_label: Some("AS60781 Leaseweb".into()),
                    client: "qBittorrent 5.0".into(),
                    progress: 1.0,
                    dl_bps: 125_000 + n * 1000,
                    ul_bps: 0,
                    downloaded_bytes: 5_000_000,
                    uploaded_bytes: 0,
                    flags: "I D".into(),
                    rtt_ms: Some(42),
                    is_inbound: Some(false),
                    have_rx_count: n,
                    state: GlobePeerState::FeedingUs,
                }],
                pulses: Vec::new(),
            };
            Ok(serde_json::to_value(snap).unwrap())
        }
    }

    fn test_state(token: &str) -> WebAppState {
        let mut cfg = WebConfig::default();
        cfg.auth_token = Some(SecretString::new(token));
        cfg.auth_bypass_local_lan = false;
        let _ = MonarrConfig::default();
        WebAppState {
            cfg,
            control: std::sync::Arc::new(GlobeTestControl {
                tick: std::sync::atomic::AtomicU64::new(0),
            }),
            mcp: None,
            events: EventBus::default(),
        }
    }

    #[test]
    fn world_land_bin_is_valid_and_compact() {
        assert!(WORLD_LAND_BIN.len() < 80 * 1024, "world_land.bin exceeds 80 KB");
        assert!(WORLD_LAND_BIN.starts_with(b"MWLD"));
        let ring_count = u16::from_le_bytes([WORLD_LAND_BIN[4], WORLD_LAND_BIN[5]]) as usize;
        assert!(ring_count >= 100, "expected >= 100 landmass rings");
    }

    #[tokio::test]
    async fn globe_endpoints_fail_closed_and_never_expose_raw_ips() {
        let app = build_router(test_state("secret-globe-tok"), None);

        // Unauthenticated snapshot must return 401
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/globe/snapshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Authenticated snapshot returns 200 and contains zero raw IP fields
        let auth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/globe/snapshot")
                    .header("Authorization", "Bearer secret-globe-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(auth.status(), StatusCode::OK);
        let body_bytes = axum::body::to_bytes(auth.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let raw_json = String::from_utf8(body_bytes.to_vec()).unwrap();
        assert!(!raw_json.contains("\"ip\""), "raw ip field must never exist");
        let parsed: Value = serde_json::from_str(&raw_json).unwrap();
        assert_eq!(parsed["peers"][0]["peer_token"], "p_a1b2c3d4e5f6");
        assert_eq!(parsed["peers"][0]["area_label"], "Amsterdam, NL");

        // Assets serve cleanly
        let map_resp = app
            .oneshot(
                Request::builder()
                    .uri("/assets/world-land.bin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(map_resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn ws_globe_requires_auth_and_streams_snapshot() {
        let app = build_router(test_state("secret-ws-tok"), None);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let mut unauth_stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /ws/globe HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        unauth_stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 512];
        let n = unauth_stream.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]);
        assert!(head.contains("401"));

        let mut auth_stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let auth_req = format!(
            "GET /ws/globe?token=secret-ws-tok HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        auth_stream.write_all(auth_req.as_bytes()).await.unwrap();
        let mut buf2 = vec![0u8; 4096];
        let n2 = auth_stream.read(&mut buf2).await.unwrap();
        let head2 = String::from_utf8_lossy(&buf2[..n2]);
        assert!(head2.contains("101 Switching Protocols"));

        srv.abort();
    }
}
