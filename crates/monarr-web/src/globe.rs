use crate::{
    bytes_json_response, check_auth, check_ws_query_token, err_status, json_err,
    send_ws_with_timeout, WebAppState, WebReadCache, WebTelemetryState, WsActiveGuard, WsKind,
};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::GlobePeerView;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
pub(crate) const WORLD_LAND_BIN: &[u8] = include_bytes!("ui/world_land.bin");
#[cfg(test)]
pub(crate) const WORLD_BORDERS_BIN: &[u8] = include_bytes!("ui/world_borders.bin");
#[cfg(test)]
pub(crate) const WORLD_FIBER_BIN: &[u8] = include_bytes!("ui/world_fiber.bin");
#[cfg(test)]
pub(crate) const UI_GLOBE_JS: &str = include_str!("ui/globe.js");

#[derive(Debug, Deserialize)]
pub(crate) struct GlobeSnapshotQuery {
    hash: Option<String>,
    backend: Option<String>,
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GlobeHistoryQuery {
    mode: Option<String>,
    range: Option<String>,
    hash: Option<String>,
    backend: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GlobeBanPeerReq {
    peer_token: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GlobeSetHomeReq {
    #[serde(default)]
    lat: Option<f64>,
    #[serde(default)]
    lon: Option<f64>,
    #[serde(default)]
    label: String,
    #[serde(default)]
    auto: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GlobeGeocodeQuery {
    q: Option<String>,
}

pub(crate) async fn asset_world_land(headers: HeaderMap) -> Response {
    crate::assets::serve_precompressed_asset(
        &headers,
        crate::assets::WORLD_LAND_BIN_GZ,
        "application/octet-stream",
        crate::assets::WORLD_LAND_ETAG,
        "public, max-age=31536000, immutable",
    )
}

pub(crate) async fn asset_world_borders(headers: HeaderMap) -> Response {
    crate::assets::serve_precompressed_asset(
        &headers,
        crate::assets::WORLD_BORDERS_BIN_GZ,
        "application/octet-stream",
        crate::assets::WORLD_BORDERS_ETAG,
        "public, max-age=31536000, immutable",
    )
}

pub(crate) async fn asset_world_fiber(headers: HeaderMap) -> Response {
    crate::assets::serve_precompressed_asset(
        &headers,
        crate::assets::WORLD_FIBER_BIN_GZ,
        "application/octet-stream",
        crate::assets::WORLD_FIBER_ETAG,
        "public, max-age=31536000, immutable",
    )
}

pub(crate) async fn asset_globe_js(headers: HeaderMap) -> Response {
    crate::assets::serve_precompressed_asset(
        &headers,
        crate::assets::GLOBE_JS_GZ,
        "application/javascript; charset=utf-8",
        crate::assets::GLOBE_JS_ETAG,
        "public, max-age=300, must-revalidate",
    )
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
    match cache
        .get_globe_snapshot_json(&st, q.hash.as_deref(), q.backend.as_deref())
        .await
    {
        Ok(bytes) => bytes_json_response(bytes),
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
        .globe_history(mode, range, q.hash.as_deref(), q.backend.as_deref())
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
    let res = if body.auto {
        st.control.globe_reset_home().await
    } else {
        let (Some(lat), Some(lon)) = (body.lat, body.lon) else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "lat and lon are required unless auto=true",
            );
        };
        st.control.globe_set_home(lat, lon, body.label).await
    };
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct GlobeDownloadAtlasReq {
    #[serde(default)]
    kind: Option<String>,
}

pub(crate) async fn api_globe_download_atlas(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Option<Json<GlobeDownloadAtlasReq>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = body
        .and_then(|Json(req)| req.kind)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "city".to_string());
    match st.control.globe_download_atlas_kind(&kind).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

pub(crate) async fn api_globe_geocode(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<GlobeGeocodeQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = q.q.as_deref().unwrap_or("");
    match st.control.globe_geocode(query).await {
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
    let initial_backend = params
        .backend
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s != "all");
    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => {
            tel.record_ws_error();
            return rejection.into_response();
        }
    };
    let Some(permit) = tel.try_acquire_ws_permit() else {
        tel.record_ws_error();
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many active websocket connections",
        );
    };
    ws.on_upgrade(move |socket| {
        handle_globe_ws(
            socket,
            st,
            initial_hash,
            initial_backend,
            tel,
            cache,
            permit,
        )
    })
}

fn peer_composite_key(p: &GlobePeerView) -> String {
    format!("{}:{}", p.torrent_hash, p.peer_token)
}

fn globe_snapshot_summary_hash(snap: &monarr_core::GlobeSnapshot) -> u64 {
    let bytes = serde_json::to_vec(&(
        &snap.home,
        &snap.stats,
        snap.active_backend,
        &snap.backends,
        &snap.torrents,
    ))
    .unwrap_or_default();
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

async fn handle_globe_ws(
    mut socket: WebSocket,
    st: WebAppState,
    mut active_hash: Option<String>,
    mut active_backend: Option<String>,
    tel: Arc<WebTelemetryState>,
    cache: Arc<WebReadCache>,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
    let _ws_guard = WsActiveGuard::new(tel, WsKind::Globe, permit);
    let mut tick_ms = 500u64;
    if let Ok(status_val) = st.control.globe_status().await {
        if let Some(ms) = status_val.get("tick_ms").and_then(Value::as_u64) {
            tick_ms = ms.clamp(250, 5000);
        }
    }

    let mut prev_peers: HashMap<String, GlobePeerView> = HashMap::new();
    let mut prev_summary_hash: Option<u64> = None;
    let mut consecutive_errors: u32 = 0;
    let mut next_retry_at: Option<tokio::time::Instant> = None;
    let mut send_full_snapshot = true;
    let mut interval = tokio::time::interval(Duration::from_millis(tick_ms));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if send_full_snapshot {
            send_full_snapshot = false;
            consecutive_errors = 0;
            next_retry_at = None;
            match cache
                .get_globe_snapshot(&st, active_hash.as_deref(), active_backend.as_deref())
                .await
            {
                Ok(cached) => {
                    prev_peers.clear();
                    for p in &cached.snapshot.peers {
                        prev_peers.insert(peer_composite_key(p), p.clone());
                    }
                    prev_summary_hash = Some(globe_snapshot_summary_hash(&cached.snapshot));
                    let mut frame = Vec::with_capacity(28 + cached.raw_json.len());
                    frame.extend_from_slice(br#"{"type":"snapshot","data":"#);
                    frame.extend_from_slice(&cached.raw_json);
                    frame.push(b'}');
                    if let Ok(txt) = String::from_utf8(frame) {
                        if !send_ws_with_timeout(&mut socket, Message::Text(txt.into())).await {
                            break;
                        }
                    }
                }
                Err(e) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let backoff_ms =
                        (tick_ms.saturating_mul(1u64 << consecutive_errors.min(4))).min(10_000);
                    next_retry_at =
                        Some(tokio::time::Instant::now() + Duration::from_millis(backoff_ms));
                    let err_msg = json!({
                        "type": "error",
                        "error": e.to_string(),
                    });
                    if !send_ws_with_timeout(&mut socket, Message::Text(err_msg.to_string().into()))
                        .await
                    {
                        break;
                    }
                }
            }
        }

        tokio::select! {
            _ = interval.tick() => {
                if next_retry_at.is_some_and(|t| tokio::time::Instant::now() < t) {
                    continue;
                }
                let cached = match cache.get_globe_snapshot(&st, active_hash.as_deref(), active_backend.as_deref()).await {
                    Ok(c) => {
                        consecutive_errors = 0;
                        next_retry_at = None;
                        c
                    }
                    Err(e) => {
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        let backoff_ms = (tick_ms.saturating_mul(1u64 << consecutive_errors.min(4))).min(10_000);
                        next_retry_at = Some(tokio::time::Instant::now() + Duration::from_millis(backoff_ms));
                        let err_msg = json!({
                            "type": "error",
                            "error": e.to_string(),
                        });
                        if !send_ws_with_timeout(&mut socket, Message::Text(err_msg.to_string().into())).await {
                            break;
                        }
                        continue;
                    }
                };
                let snap = &cached.snapshot;
                let mut cur_keys = HashSet::with_capacity(snap.peers.len());
                let mut upsert: Vec<&GlobePeerView> = Vec::new();
                let mut next_map = HashMap::with_capacity(snap.peers.len());

                for p in &snap.peers {
                    let ck = peer_composite_key(p);
                    cur_keys.insert(ck.clone());
                    let changed = prev_peers.get(&ck) != Some(p);
                    if changed {
                        upsert.push(p);
                    }
                    next_map.insert(ck, p.clone());
                }

                let remove: Vec<String> = prev_peers
                    .keys()
                    .filter(|k| !cur_keys.contains(*k))
                    .cloned()
                    .collect();

                prev_peers = next_map;
                let summary_hash = globe_snapshot_summary_hash(snap);
                if upsert.is_empty()
                    && remove.is_empty()
                    && snap.pulses.is_empty()
                    && prev_summary_hash == Some(summary_hash)
                {
                    continue;
                }
                prev_summary_hash = Some(summary_hash);

                let delta = json!({
                    "type": "delta",
                    "captured_at": snap.captured_at,
                    "home": &snap.home,
                    "stats": &snap.stats,
                    "active_backend": snap.active_backend,
                    "backends": &snap.backends,
                    "torrents": &snap.torrents,
                    "upsert": upsert,
                    "remove": remove,
                    "pulses": &snap.pulses,
                });
                if !send_ws_with_timeout(&mut socket, Message::Text(delta.to_string().into())).await {
                    break;
                }
            }
            inbound = socket.recv() => {
                match inbound {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(cmd) = serde_json::from_str::<Value>(&txt) {
                            let mut changed = false;
                            if let Some(h) = cmd.get("hash") {
                                active_hash = h
                                    .as_str()
                                    .map(|s| s.trim().to_ascii_lowercase())
                                    .filter(|s| !s.is_empty());
                                changed = true;
                            }
                            if let Some(b) = cmd.get("backend") {
                                active_backend = b
                                    .as_str()
                                    .map(|s| s.trim().to_ascii_lowercase())
                                    .filter(|s| !s.is_empty() && s != "all");
                                changed = true;
                            }
                            if changed {
                                send_full_snapshot = true;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if !send_ws_with_timeout(&mut socket, Message::Pong(p)).await {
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
        EventBus, GlobeAtlasStatus, GlobeBackendSummary, GlobeHomeAnchor, GlobePeerState,
        GlobeSnapshot, GlobeStats, GlobeTorrentSummary, ModuleDescriptor, MonarrConfig, Result,
        SecretString, TransferBackendKind,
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
        async fn globe_snapshot(
            &self,
            _info_hash: Option<&str>,
            backend: Option<&str>,
        ) -> Result<Value> {
            let n = self.tick.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let active_backend = match backend.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
                Some("qbittorrent") | Some("qbit") => Some(TransferBackendKind::Qbittorrent),
                Some("native_bt") | Some("native-bt") => Some(TransferBackendKind::NativeBt),
                _ => None,
            };
            let all_peers = vec![
                GlobePeerView {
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
                    client: "Monarr/0.1.0".into(),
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
                },
                GlobePeerView {
                    peer_token: "p_f6e5d4c3b2a1".into(),
                    torrent_hash: "cafebabe5678".into(),
                    torrent_name: "Debian ISO".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    area_label: "Frankfurt, DE".into(),
                    country_code: Some("DE".into()),
                    geo_key: "DE:Frankfurt".into(),
                    lat: 50.11,
                    lon: 8.68,
                    precision: GeoPrecision::City,
                    network_label: Some("AS24940 Hetzner".into()),
                    client: "qBittorrent 5.0".into(),
                    progress: 0.5,
                    dl_bps: 0,
                    ul_bps: 75_000,
                    downloaded_bytes: 0,
                    uploaded_bytes: 2_000_000,
                    flags: "U E".into(),
                    rtt_ms: None,
                    is_inbound: None,
                    have_rx_count: 0,
                    state: GlobePeerState::WeFeed,
                },
            ];
            let peers: Vec<GlobePeerView> = all_peers
                .into_iter()
                .filter(|p| active_backend.map(|b| p.backend == b).unwrap_or(true))
                .collect();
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
                    total_peers: peers.len(),
                    mapped_peers: peers.len(),
                    private_peers: 0,
                    unmapped_peers: 0,
                    candidate_peers: 12,
                    feeding_us_peers: peers.iter().filter(|p| p.dl_bps > 0).count(),
                    we_feed_peers: peers.iter().filter(|p| p.ul_bps > 0).count(),
                    bidirectional_peers: 0,
                    total_dl_bps: peers.iter().map(|p| p.dl_bps).sum(),
                    total_ul_bps: peers.iter().map(|p| p.ul_bps).sum(),
                    active_torrents: peers.len(),
                },
                active_backend,
                backends: vec![
                    GlobeBackendSummary {
                        backend: TransferBackendKind::NativeBt,
                        label: "Monarr BT".into(),
                        reachable: true,
                        read_only: false,
                        active_torrents: 1,
                        total_peers: 1,
                        mapped_peers: 1,
                        dl_bps: 125_000 + n * 1000,
                        ul_bps: 0,
                    },
                    GlobeBackendSummary {
                        backend: TransferBackendKind::Qbittorrent,
                        label: "qBittorrent".into(),
                        reachable: true,
                        read_only: true,
                        active_torrents: 1,
                        total_peers: 1,
                        mapped_peers: 1,
                        dl_bps: 0,
                        ul_bps: 75_000,
                    },
                ],
                torrents: vec![GlobeTorrentSummary {
                    info_hash: "deadbeef1234".into(),
                    name: "Ubuntu ISO".into(),
                    backend: TransferBackendKind::NativeBt,
                    peer_count: 1,
                    dl_bps: 125_000,
                    ul_bps: 0,
                }],
                peers,
                pulses: Vec::new(),
            };
            Ok(serde_json::to_value(snap).unwrap())
        }
        async fn globe_history(
            &self,
            mode: &str,
            range: &str,
            _info_hash: Option<&str>,
            backend: Option<&str>,
        ) -> Result<Value> {
            Ok(json!({
                "mode": mode,
                "range": range,
                "backend": backend,
                "flows": [],
                "buckets": [],
            }))
        }
        async fn globe_geocode(&self, query: &str) -> Result<Value> {
            Ok(json!({
                "results": [{
                    "label": format!("{query}, US"),
                    "detail": format!("{query}, Texas, United States"),
                    "lat": 30.27,
                    "lon": -97.74,
                    "country_code": "US",
                }]
            }))
        }
    }

    fn test_state(token: &str) -> WebAppState {
        let cfg = WebConfig {
            auth_token: Some(SecretString::new(token)),
            auth_bypass_local_lan: false,
            ..Default::default()
        };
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
        assert!(
            WORLD_LAND_BIN.len() < 80 * 1024,
            "world_land.bin exceeds 80 KB"
        );
        assert!(WORLD_LAND_BIN.starts_with(b"MWLD"));
        let ring_count = u16::from_le_bytes([WORLD_LAND_BIN[4], WORLD_LAND_BIN[5]]) as usize;
        assert!(ring_count >= 100, "expected >= 100 landmass rings");
    }

    #[test]
    fn world_borders_bin_is_valid_and_compact() {
        assert!(
            WORLD_BORDERS_BIN.len() < 40 * 1024,
            "world_borders.bin exceeds 40 KB"
        );
        assert!(WORLD_BORDERS_BIN.starts_with(b"MWBD"));
        let intl_count = u16::from_le_bytes([WORLD_BORDERS_BIN[4], WORLD_BORDERS_BIN[5]]) as usize;
        assert!(
            intl_count >= 300,
            "expected >= 300 international border lines"
        );
        let mut off = 6usize;
        for _ in 0..intl_count {
            let pt_count =
                u16::from_le_bytes([WORLD_BORDERS_BIN[off], WORLD_BORDERS_BIN[off + 1]]) as usize;
            off += 2 + pt_count * 4;
        }
        let state_count =
            u16::from_le_bytes([WORLD_BORDERS_BIN[off], WORLD_BORDERS_BIN[off + 1]]) as usize;
        assert!(
            state_count >= 90,
            "expected >= 90 state/province border lines"
        );
    }

    #[test]
    fn world_fiber_bin_is_valid_and_compact() {
        assert!(
            WORLD_FIBER_BIN.len() < 350 * 1024,
            "world_fiber.bin exceeds 350 KB ({} bytes)",
            WORLD_FIBER_BIN.len()
        );
        assert!(WORLD_FIBER_BIN.starts_with(b"MWFB"));
        let version = u16::from_le_bytes([WORLD_FIBER_BIN[4], WORLD_FIBER_BIN[5]]);
        assert_eq!(version, 1);
        let node_count = u16::from_le_bytes([WORLD_FIBER_BIN[6], WORLD_FIBER_BIN[7]]) as usize;
        let edge_count = u16::from_le_bytes([WORLD_FIBER_BIN[8], WORLD_FIBER_BIN[9]]) as usize;
        let name_count = u16::from_le_bytes([WORLD_FIBER_BIN[10], WORLD_FIBER_BIN[11]]) as usize;
        assert!(
            node_count >= 500,
            "expected >= 500 fiber nodes, got {node_count}"
        );
        assert!(
            edge_count >= 1200,
            "expected >= 1200 fiber edges, got {edge_count}"
        );
        assert!(
            name_count >= 100,
            "expected >= 100 cable names, got {name_count}"
        );

        let mut off = 12usize;
        for _ in 0..name_count {
            let len = WORLD_FIBER_BIN[off] as usize;
            off += 1 + len;
        }
        for _ in 0..node_count {
            let nlen = WORLD_FIBER_BIN[off + 5] as usize;
            off += 6 + nlen;
        }
        let mut undersea_edges = 0usize;
        let mut overland_edges = 0usize;
        for _ in 0..edge_count {
            let kind = WORLD_FIBER_BIN[off + 4];
            let pt_count =
                u16::from_le_bytes([WORLD_FIBER_BIN[off + 9], WORLD_FIBER_BIN[off + 10]]) as usize;
            if kind == 0 {
                undersea_edges += 1;
            } else {
                overland_edges += 1;
            }
            off += 11 + pt_count * 4;
        }
        assert_eq!(
            off,
            WORLD_FIBER_BIN.len(),
            "expected exact EOF after parsing MWFB"
        );
        assert!(
            undersea_edges >= 600,
            "expected >= 600 undersea edges, got {undersea_edges}"
        );
        assert!(
            overland_edges >= 200,
            "expected >= 200 overland edges, got {overland_edges}"
        );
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
        assert!(
            !raw_json.contains("\"ip\""),
            "raw ip field must never exist"
        );
        let parsed: Value = serde_json::from_str(&raw_json).unwrap();
        assert_eq!(parsed["peers"][0]["peer_token"], "p_a1b2c3d4e5f6");
        assert_eq!(parsed["peers"][0]["area_label"], "Amsterdam, NL");
        assert_eq!(parsed["backends"].as_array().unwrap().len(), 2);

        // Backend filter routes cleanly (?backend=qbittorrent)
        let qb_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/globe/snapshot?backend=qbittorrent")
                    .header("Authorization", "Bearer secret-globe-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qb_resp.status(), StatusCode::OK);
        let qb_bytes = axum::body::to_bytes(qb_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let qb_json: Value = serde_json::from_slice(&qb_bytes).unwrap();
        assert_eq!(qb_json["active_backend"], "qbittorrent");
        assert_eq!(qb_json["peers"].as_array().unwrap().len(), 1);
        assert_eq!(qb_json["peers"][0]["area_label"], "Frankfurt, DE");
        assert_eq!(qb_json["backends"].as_array().unwrap().len(), 2);

        // History endpoint forwards ?backend=
        let hist_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/globe/history?mode=cumulative&range=24h&backend=native_bt")
                    .header("Authorization", "Bearer secret-globe-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hist_resp.status(), StatusCode::OK);
        let hist_bytes = axum::body::to_bytes(hist_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let hist_json: Value = serde_json::from_slice(&hist_bytes).unwrap();
        assert_eq!(hist_json["backend"], "native_bt");

        // Assets serve cleanly
        let map_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/world-land.bin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(map_resp.status(), StatusCode::OK);

        let borders_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/world-borders.bin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(borders_resp.status(), StatusCode::OK);

        let fiber_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/world-fiber.bin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fiber_resp.status(), StatusCode::OK);

        // Geocode endpoint fails closed without auth and works with auth
        let geo_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/globe/geocode?q=Austin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(geo_unauth.status(), StatusCode::UNAUTHORIZED);

        let geo_auth = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/globe/geocode?q=Austin")
                    .header("Authorization", "Bearer secret-globe-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(geo_auth.status(), StatusCode::OK);
        let geo_bytes = axum::body::to_bytes(geo_auth.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let geo_json: Value = serde_json::from_slice(&geo_bytes).unwrap();
        assert_eq!(geo_json["results"][0]["label"], "Austin, US");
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

    #[tokio::test]
    async fn web_read_cache_shares_parsed_globe_snapshot_without_re_fetching() {
        let ctrl = Arc::new(GlobeTestControl {
            tick: std::sync::atomic::AtomicU64::new(0),
        });
        let st = WebAppState {
            cfg: WebConfig::default(),
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        };
        let cache = WebReadCache::new();
        let s1 = cache.get_globe_snapshot(&st, None, None).await.unwrap();
        let s2 = cache.get_globe_snapshot(&st, None, None).await.unwrap();
        let raw = cache
            .get_globe_snapshot_json(&st, None, None)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&s1.snapshot, &s2.snapshot));
        assert_eq!(s1.raw_json, raw);
        assert_eq!(ctrl.tick.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn globe_snapshot_summary_hash_ignores_captured_at_and_detects_changes() {
        let base = GlobeSnapshot {
            captured_at: chrono::Utc::now(),
            home: GlobeHomeAnchor {
                lat: 40.71,
                lon: -74.01,
                label: "New York".into(),
                configured: true,
            },
            atlas: GlobeAtlasStatus {
                city_loaded: false,
                city_path: None,
                city_db_type: None,
                city_build_epoch: None,
                asn_loaded: false,
                asn_path: None,
                attribution: String::new(),
                fallback_mode: "none".into(),
            },
            stats: GlobeStats {
                total_peers: 1,
                mapped_peers: 1,
                private_peers: 0,
                unmapped_peers: 0,
                candidate_peers: 0,
                feeding_us_peers: 1,
                we_feed_peers: 0,
                bidirectional_peers: 0,
                total_dl_bps: 1000,
                total_ul_bps: 0,
                active_torrents: 1,
            },
            active_backend: None,
            backends: Vec::new(),
            torrents: Vec::new(),
            peers: Vec::new(),
            pulses: Vec::new(),
        };
        let mut same = base.clone();
        same.captured_at = base.captured_at + chrono::Duration::seconds(10);
        assert_eq!(
            globe_snapshot_summary_hash(&base),
            globe_snapshot_summary_hash(&same)
        );

        let mut changed = base.clone();
        changed.stats.total_dl_bps = 2000;
        assert_ne!(
            globe_snapshot_summary_hash(&base),
            globe_snapshot_summary_hash(&changed)
        );
    }
}
