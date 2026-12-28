use crate::{
    bytes_json_response, check_auth, check_ws_query_token, json_err, monarr_err_response,
    send_ws_with_timeout, EffectiveWebConfig, WebAppState, WebReadCache, WebTelemetryState,
    WsActiveGuard, WsKind, WS_IDLE_TIMEOUT, WS_PING_INTERVAL,
};
use axum::body::Bytes;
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
pub(crate) const UI_GLOBE_JS: &str =
    include_str!(concat!(env!("OUT_DIR"), "/raw-dist/globe.min.js"));

#[derive(Debug, Deserialize)]
pub(crate) struct GlobeSnapshotQuery {
    hash: Option<String>,
    backend: Option<String>,
    token: Option<String>,
    ticket: Option<String>,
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
    #[serde(default)]
    lookup_once: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GlobeGeocodeQuery {
    q: Option<String>,
}

pub(crate) async fn asset_world_land(
    headers: HeaderMap,
    Query(q): Query<AssetVersionQuery>,
) -> Response {
    globe_asset(
        headers,
        q,
        crate::assets::WORLD_LAND_BIN_GZ,
        "application/octet-stream",
        crate::assets::WORLD_LAND_ETAG,
    )
}

pub(crate) async fn asset_world_borders(
    headers: HeaderMap,
    Query(q): Query<AssetVersionQuery>,
) -> Response {
    globe_asset(
        headers,
        q,
        crate::assets::WORLD_BORDERS_BIN_GZ,
        "application/octet-stream",
        crate::assets::WORLD_BORDERS_ETAG,
    )
}

pub(crate) async fn asset_world_fiber(
    headers: HeaderMap,
    Query(q): Query<AssetVersionQuery>,
) -> Response {
    globe_asset(
        headers,
        q,
        crate::assets::WORLD_FIBER_BIN_GZ,
        "application/octet-stream",
        crate::assets::WORLD_FIBER_ETAG,
    )
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct AssetVersionQuery {
    v: Option<String>,
}

fn validate_globe_hash_filter(
    raw: Option<&str>,
) -> std::result::Result<Option<String>, &'static str> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(Some(trimmed.to_ascii_lowercase()))
    } else {
        Err("invalid hash filter: expected 40-character hex info_hash")
    }
}

pub(crate) async fn asset_globe_js(
    headers: HeaderMap,
    Query(q): Query<AssetVersionQuery>,
) -> Response {
    globe_asset(
        headers,
        q,
        crate::assets::GLOBE_JS_GZ,
        "application/javascript; charset=utf-8",
        crate::assets::GLOBE_JS_ETAG,
    )
}

pub(crate) async fn asset_geometry_js(
    headers: HeaderMap,
    Query(q): Query<AssetVersionQuery>,
) -> Response {
    globe_asset(
        headers,
        q,
        crate::assets::GEOMETRY_JS_GZ,
        "application/javascript; charset=utf-8",
        crate::assets::GEOMETRY_JS_ETAG,
    )
}

pub(crate) async fn asset_geometry_wasm(
    headers: HeaderMap,
    Query(q): Query<AssetVersionQuery>,
) -> Response {
    globe_asset(
        headers,
        q,
        crate::assets::GEOMETRY_WASM_GZ,
        "application/wasm",
        crate::assets::GEOMETRY_WASM_ETAG,
    )
}

fn globe_asset(
    headers: HeaderMap,
    q: AssetVersionQuery,
    bytes: &'static [u8],
    mime: &'static str,
    etag: &'static str,
) -> Response {
    let expected_v = etag.trim_matches('"');
    let cache_control = if q.v.as_deref().map(str::trim) == Some(expected_v) {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=300, must-revalidate"
    };
    crate::assets::serve_precompressed_asset(&headers, bytes, mime, etag, cache_control)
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
        Err(e) => monarr_err_response(&e),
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
    let valid_hash = match validate_globe_hash_filter(q.hash.as_deref()) {
        Ok(h) => h,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    match cache
        .get_globe_snapshot_json(&st, valid_hash.as_deref(), q.backend.as_deref())
        .await
    {
        Ok(bytes) => bytes_json_response(sanitize_globe_snapshot_bytes(bytes)),
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
    let res = if body.lookup_once {
        if body.auto || body.lat.is_some() || body.lon.is_some() {
            return json_err(
                StatusCode::BAD_REQUEST,
                "A WAN preview cannot also set home",
            );
        }
        st.control.globe_lookup_wan().await
    } else if body.auto {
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn ws_globe(
    ws: std::result::Result<
        WebSocketUpgrade,
        axum::extract::ws::rejection::WebSocketUpgradeRejection,
    >,
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(ws_tickets): Extension<Arc<crate::auth::WsTicketStore>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(params): Query<GlobeSnapshotQuery>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let mut authorized = check_auth(eff_cfg, &headers)
        || check_ws_query_token(eff_cfg, params.token.as_deref())
        || params
            .ticket
            .as_deref()
            .is_some_and(|t| ws_tickets.consume(t, crate::auth::WsTicketScope::Globe));
    if !authorized {
        let cookie_tok = crate::auth::extract_session_cookie(&headers);
        if let Some(tok) = cookie_tok.as_deref().or(params.token.as_deref()) {
            if let Ok(val) = st.control.seerr_validate_session(tok).await {
                if val.get("valid").and_then(Value::as_bool).unwrap_or(false)
                    && val
                        .get("user")
                        .and_then(|u| u.get("role"))
                        .and_then(Value::as_str)
                        .is_some_and(|r| r.eq_ignore_ascii_case("admin"))
                {
                    authorized = true;
                }
            }
        }
    }
    if !authorized {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let initial_hash = match validate_globe_hash_filter(params.hash.as_deref()) {
        Ok(h) => h,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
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
    ws.max_message_size(64 * 1024).on_upgrade(move |socket| {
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

fn build_globe_ws_delta(
    snap: &monarr_core::GlobeSnapshot,
    prev_peers: &mut HashMap<String, GlobePeerView>,
    prev_summary_hash: &mut Option<u64>,
    summary_hash: u64,
) -> Option<Value> {
    let (clean_peers, clean_torrents, clean_backends, clean_pulses, private_swarm_peers) =
        filter_swarm_from_globe_parts(&snap.peers, &snap.torrents, &snap.backends, &snap.pulses);
    let private_swarm_peers = private_swarm_peers.max(snap.stats.private_swarm_peers);
    let stripped_peers = snap.peers.len().saturating_sub(clean_peers.len());
    let stripped_torrents = snap.torrents.len().saturating_sub(clean_torrents.len());

    let mut cur_keys = HashSet::with_capacity(clean_peers.len());
    let mut upsert: Vec<&GlobePeerView> = Vec::new();
    let mut next_map = HashMap::with_capacity(clean_peers.len());

    for p in clean_peers {
        let ck = peer_composite_key(p);
        cur_keys.insert(ck.clone());
        if prev_peers.get(&ck) != Some(p) {
            upsert.push(p);
        }
        next_map.insert(ck, p.clone());
    }

    let remove: Vec<String> = prev_peers
        .keys()
        .filter(|k| !cur_keys.contains(*k))
        .cloned()
        .collect();

    *prev_peers = next_map;
    if upsert.is_empty()
        && remove.is_empty()
        && clean_pulses.is_empty()
        && *prev_summary_hash == Some(summary_hash)
    {
        return None;
    }
    *prev_summary_hash = Some(summary_hash);

    let mut stats_val = serde_json::to_value(&snap.stats).unwrap_or_else(|_| json!({}));
    if let Value::Object(ref mut m) = stats_val {
        if stripped_peers > 0 {
            for k in ["total_peers", "mapped_peers"] {
                if let Some(cur) = m.get(k).and_then(Value::as_u64) {
                    m.insert(k.into(), json!(cur.saturating_sub(stripped_peers as u64)));
                }
            }
        }
        if stripped_torrents > 0 {
            if let Some(cur) = m.get("active_torrents").and_then(Value::as_u64) {
                m.insert(
                    "active_torrents".into(),
                    json!(cur.saturating_sub(stripped_torrents as u64)),
                );
            }
        }
        m.insert("private_swarm_peers".into(), json!(private_swarm_peers));
    }
    let active_backend = snap
        .active_backend
        .filter(|b| *b != monarr_core::TransferBackendKind::MonarrSwarm);

    Some(json!({
        "type": "delta",
        "captured_at": snap.captured_at,
        "home": &snap.home,
        "stats": stats_val,
        "private_swarm_peers": private_swarm_peers,
        "active_backend": active_backend,
        "backends": clean_backends,
        "torrents": clean_torrents,
        "upsert": upsert,
        "remove": remove,
        "pulses": clean_pulses,
    }))
}

fn is_swarm_backend_str(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "monarr_swarm" | "monarr-swarm" | "swarm"
    )
}

fn filter_swarm_from_globe_parts<'a>(
    peers: &'a [GlobePeerView],
    torrents: &'a [monarr_core::GlobeTorrentSummary],
    backends: &'a [monarr_core::GlobeBackendSummary],
    pulses: &'a [monarr_core::GlobePulse],
) -> (
    Vec<&'a GlobePeerView>,
    Vec<&'a monarr_core::GlobeTorrentSummary>,
    Vec<&'a monarr_core::GlobeBackendSummary>,
    Vec<&'a monarr_core::GlobePulse>,
    usize,
) {
    let mut swarm_hashes: HashSet<String> = HashSet::new();
    let mut backend_reported_swarm_peers = 0usize;
    let mut clean_backends = Vec::with_capacity(backends.len());
    for b in backends {
        if b.backend == monarr_core::TransferBackendKind::MonarrSwarm {
            backend_reported_swarm_peers =
                backend_reported_swarm_peers.saturating_add(b.total_peers);
        } else {
            clean_backends.push(b);
        }
    }

    let mut clean_torrents = Vec::with_capacity(torrents.len());
    for t in torrents {
        if t.backend == monarr_core::TransferBackendKind::MonarrSwarm {
            swarm_hashes.insert(t.info_hash.to_ascii_lowercase());
        } else {
            clean_torrents.push(t);
        }
    }

    let mut stripped_swarm_peers = 0usize;
    let mut clean_peers = Vec::with_capacity(peers.len());
    for p in peers {
        let is_swarm = p.backend == monarr_core::TransferBackendKind::MonarrSwarm
            || swarm_hashes.contains(&p.torrent_hash.to_ascii_lowercase());
        if is_swarm {
            swarm_hashes.insert(p.torrent_hash.to_ascii_lowercase());
            stripped_swarm_peers = stripped_swarm_peers.saturating_add(1);
        } else {
            clean_peers.push(p);
        }
    }

    let clean_pulses: Vec<_> = pulses
        .iter()
        .filter(|p| !swarm_hashes.contains(&p.torrent_hash.to_ascii_lowercase()))
        .collect();

    let private_swarm_peers = backend_reported_swarm_peers.max(stripped_swarm_peers);
    (
        clean_peers,
        clean_torrents,
        clean_backends,
        clean_pulses,
        private_swarm_peers,
    )
}

/// Strip all `TransferBackendKind::MonarrSwarm` entries (zero GeoIP coordinates/arcs/pulses)
/// and expose only the numeric `private_swarm_peers` KPI on `/api/v1/globe/snapshot` and `/ws/globe`.
pub(crate) fn sanitize_globe_snapshot_bytes(bytes: Bytes) -> Bytes {
    let Ok(mut val) = serde_json::from_slice::<Value>(&bytes) else {
        return Bytes::from_static(b"{}");
    };
    let Some(obj) = val.as_object_mut() else {
        return Bytes::from_static(b"{}");
    };

    let mut swarm_hashes: HashSet<String> = HashSet::new();
    let mut backend_swarm_peers = 0usize;
    if let Some(Value::Array(backends)) = obj.get_mut("backends") {
        backends.retain(|b| {
            let is_swarm = b
                .get("backend")
                .and_then(Value::as_str)
                .is_some_and(is_swarm_backend_str);
            if is_swarm {
                backend_swarm_peers = backend_swarm_peers.saturating_add(
                    b.get("total_peers").and_then(Value::as_u64).unwrap_or(0) as usize,
                );
            }
            !is_swarm
        });
    }

    let mut stripped_torrents = 0usize;
    if let Some(Value::Array(torrents)) = obj.get_mut("torrents") {
        torrents.retain(|t| {
            let is_swarm = t
                .get("backend")
                .and_then(Value::as_str)
                .is_some_and(is_swarm_backend_str);
            if is_swarm {
                stripped_torrents += 1;
                if let Some(h) = t.get("info_hash").and_then(Value::as_str) {
                    swarm_hashes.insert(h.to_ascii_lowercase());
                }
            }
            !is_swarm
        });
    }

    let mut stripped_peers = 0usize;
    if let Some(Value::Array(peers)) = obj.get_mut("peers") {
        peers.retain(|p| {
            let backend_swarm = p
                .get("backend")
                .and_then(Value::as_str)
                .is_some_and(is_swarm_backend_str);
            let hash_swarm = p
                .get("torrent_hash")
                .and_then(Value::as_str)
                .is_some_and(|h| swarm_hashes.contains(&h.to_ascii_lowercase()));
            if backend_swarm || hash_swarm {
                stripped_peers += 1;
                if let Some(h) = p.get("torrent_hash").and_then(Value::as_str) {
                    swarm_hashes.insert(h.to_ascii_lowercase());
                }
                return false;
            }
            true
        });
    }

    if let Some(Value::Array(pulses)) = obj.get_mut("pulses") {
        pulses.retain(|p| {
            !p.get("torrent_hash")
                .and_then(Value::as_str)
                .is_some_and(|h| swarm_hashes.contains(&h.to_ascii_lowercase()))
        });
    }

    if obj
        .get("active_backend")
        .and_then(Value::as_str)
        .is_some_and(is_swarm_backend_str)
    {
        obj.insert("active_backend".into(), Value::Null);
    }

    let existing_top = obj
        .get("private_swarm_peers")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let existing_stats = obj
        .get("stats")
        .and_then(|s| s.get("private_swarm_peers"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let private_swarm_peers = existing_top
        .max(existing_stats)
        .max(backend_swarm_peers)
        .max(stripped_peers);

    obj.insert("private_swarm_peers".into(), json!(private_swarm_peers));
    if let Some(Value::Object(stats)) = obj.get_mut("stats") {
        if stripped_peers > 0 {
            for k in ["total_peers", "mapped_peers"] {
                if let Some(cur) = stats.get(k).and_then(Value::as_u64) {
                    stats.insert(k.into(), json!(cur.saturating_sub(stripped_peers as u64)));
                }
            }
        }
        if stripped_torrents > 0 {
            if let Some(cur) = stats.get("active_torrents").and_then(Value::as_u64) {
                stats.insert(
                    "active_torrents".into(),
                    json!(cur.saturating_sub(stripped_torrents as u64)),
                );
            }
        }
        stats.insert("private_swarm_peers".into(), json!(private_swarm_peers));
    }

    serde_json::to_vec(&val)
        .map(Bytes::from)
        .unwrap_or_else(|_| Bytes::from_static(b"{}"))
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
    socket: WebSocket,
    st: WebAppState,
    active_hash: Option<String>,
    active_backend: Option<String>,
    tel: Arc<WebTelemetryState>,
    cache: Arc<WebReadCache>,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
    handle_globe_ws_with_keepalive(
        socket,
        st,
        active_hash,
        active_backend,
        tel,
        cache,
        permit,
        WS_PING_INTERVAL,
        WS_IDLE_TIMEOUT,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn handle_globe_ws_with_keepalive(
    mut socket: WebSocket,
    st: WebAppState,
    mut active_hash: Option<String>,
    mut active_backend: Option<String>,
    tel: Arc<WebTelemetryState>,
    cache: Arc<WebReadCache>,
    permit: tokio::sync::OwnedSemaphorePermit,
    ping_every: Duration,
    idle_timeout: Duration,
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
    let mut last_activity = tokio::time::Instant::now();
    let mut ping_interval =
        tokio::time::interval_at(tokio::time::Instant::now() + ping_every, ping_every);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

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
                    let (clean_peers, _, _, _, _) = filter_swarm_from_globe_parts(
                        &cached.snapshot.peers,
                        &cached.snapshot.torrents,
                        &cached.snapshot.backends,
                        &cached.snapshot.pulses,
                    );
                    prev_peers.clear();
                    for p in clean_peers {
                        prev_peers.insert(peer_composite_key(p), p.clone());
                    }
                    prev_summary_hash = Some(globe_snapshot_summary_hash(&cached.snapshot));
                    let clean_raw = sanitize_globe_snapshot_bytes(cached.raw_json.clone());
                    let mut frame = Vec::with_capacity(28 + clean_raw.len());
                    frame.extend_from_slice(br#"{"type":"snapshot","data":"#);
                    frame.extend_from_slice(&clean_raw);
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
            _ = ping_interval.tick() => {
                if last_activity.elapsed() >= idle_timeout {
                    break;
                }
                if !send_ws_with_timeout(&mut socket, Message::Ping(Bytes::new())).await {
                    break;
                }
            }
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
                let summary_hash = globe_snapshot_summary_hash(snap);
                let Some(delta) = build_globe_ws_delta(
                    snap,
                    &mut prev_peers,
                    &mut prev_summary_hash,
                    summary_hash,
                ) else {
                    continue;
                };
                if !send_ws_with_timeout(&mut socket, Message::Text(delta.to_string().into())).await {
                    break;
                }
            }
            inbound = socket.recv() => {
                match inbound {
                    Some(Ok(Message::Text(txt))) => {
                        last_activity = tokio::time::Instant::now();
                        if let Ok(cmd) = serde_json::from_str::<Value>(&txt) {
                            let mut changed = false;
                            if let Some(h) = cmd.get("hash") {
                                if h.is_null() {
                                    active_hash = None;
                                    changed = true;
                                } else if let Some(raw_hash) = h.as_str() {
                                    match validate_globe_hash_filter(Some(raw_hash)) {
                                        Ok(valid) => {
                                            active_hash = valid;
                                            changed = true;
                                        }
                                        Err(msg) => {
                                            let err_msg = json!({
                                                "type": "error",
                                                "error": msg,
                                            });
                                            if !send_ws_with_timeout(
                                                &mut socket,
                                                Message::Text(err_msg.to_string().into()),
                                            )
                                            .await
                                            {
                                                break;
                                            }
                                        }
                                    }
                                } else {
                                    let err_msg = json!({
                                        "type": "error",
                                        "error": "invalid hash filter: expected 40-character hex info_hash",
                                    });
                                    if !send_ws_with_timeout(
                                        &mut socket,
                                        Message::Text(err_msg.to_string().into()),
                                    )
                                    .await
                                    {
                                        break;
                                    }
                                }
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
                        last_activity = tokio::time::Instant::now();
                        if !send_ws_with_timeout(&mut socket, Message::Pong(p)).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Binary(_))) => {
                        last_activity = tokio::time::Instant::now();
                    }
                    Some(Ok(Message::Close(_))) => {
                        // Advance socket once so tokio-tungstenite flushes its queued Close reply frame.
                        let _ = tokio::time::timeout(Duration::from_millis(200), socket.recv()).await;
                        break;
                    }
                    None | Some(Err(_)) => break,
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
                Some("transmission") => Some(TransferBackendKind::Transmission),
                _ => None,
            };
            let all_peers = vec![
                GlobePeerView {
                    peer_token: "p_a1b2c3d4e5f6".into(),
                    torrent_hash: "deadbeef1234".into(),
                    torrent_name: "Ubuntu ISO".into(),
                    backend: TransferBackendKind::Transmission,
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
                    private_swarm_peers: 0,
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
                        backend: TransferBackendKind::Transmission,
                        instance_id: Some("transmission".into()),
                        label: "Transmission".into(),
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
                        instance_id: Some("qbit-main".into()),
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
                    backend: TransferBackendKind::Transmission,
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
        async fn globe_lookup_wan(&self) -> Result<Value> {
            Ok(json!({ "label": "Test city", "lat": 1.23, "lon": 4.56 }))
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
                    .uri("/api/v1/globe/history?mode=cumulative&range=24h&backend=qbittorrent")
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
        assert_eq!(hist_json["backend"], "qbittorrent");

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

        // An explicit WAN lookup only previews a location. Reject ambiguous
        // payloads instead of silently choosing between preview and mutation.
        for (auth, body, expected) in [
            (
                false,
                json!({"lookup_once": true}),
                StatusCode::UNAUTHORIZED,
            ),
            (
                true,
                json!({"lookup_once": true, "auto": true}),
                StatusCode::BAD_REQUEST,
            ),
            (
                true,
                json!({"lookup_once": true, "lat": 1, "lon": 2}),
                StatusCode::BAD_REQUEST,
            ),
            (true, json!({"lookup_once": true}), StatusCode::OK),
        ] {
            let mut req = Request::builder()
                .method("POST")
                .uri("/api/v1/globe/home")
                .header("Content-Type", "application/json");
            if auth {
                req = req.header("Authorization", "Bearer secret-globe-tok");
            }
            let resp = app
                .clone()
                .oneshot(req.body(Body::from(body.to_string())).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), expected);
            if expected.is_success() {
                let bytes = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
                let home: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(home["label"], "Test city");
            }
        }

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
                private_swarm_peers: 0,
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

    #[tokio::test]
    async fn w2b_globe_hash_validation_and_immutable_asset_cache() {
        // 1. validate_globe_hash_filter accepts empty/40-hex and rejects malformed hashes.
        assert_eq!(validate_globe_hash_filter(None), Ok(None));
        assert_eq!(validate_globe_hash_filter(Some("   ")), Ok(None));
        let upper_hash = "0123456789ABCDEF0123456789ABCDEF01234567";
        assert_eq!(
            validate_globe_hash_filter(Some(upper_hash)),
            Ok(Some(upper_hash.to_ascii_lowercase()))
        );
        assert!(validate_globe_hash_filter(Some("short-hash")).is_err());
        assert!(
            validate_globe_hash_filter(Some("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz")).is_err()
        );

        let ctrl = Arc::new(GlobeTestControl {
            tick: std::sync::atomic::AtomicU64::new(0),
        });
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("globe-tok")),
                    ..Default::default()
                },
                control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // 2. /assets/globe.js uses immutable cache ONLY when ?v= matches GLOBE_JS_ETAG.
        let unversioned = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/globe.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unversioned.status(), StatusCode::OK);
        assert_eq!(
            unversioned
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=300, must-revalidate")
        );

        let expected_v = crate::assets::GLOBE_JS_ETAG.trim_matches('"');
        let versioned = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/assets/globe.js?v={expected_v}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(versioned.status(), StatusCode::OK);
        assert_eq!(
            versioned
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=31536000, immutable")
        );

        let wrong_v = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/globe.js?v=stale0000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            wrong_v
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=300, must-revalidate")
        );

        // 3. Invalid hash filter is rejected with 400 before bypassing WebReadCache.
        let bad_snap = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/globe/snapshot?hash=not-40-hex")
                    .header(axum::http::header::AUTHORIZATION, "Bearer globe-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_snap.status(), StatusCode::BAD_REQUEST);
        assert_eq!(ctrl.tick.load(std::sync::atomic::Ordering::Relaxed), 0);

        let bad_ws = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/ws/globe?hash=not-40-hex")
                    .header(axum::http::header::AUTHORIZATION, "Bearer globe-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_ws.status(), StatusCode::BAD_REQUEST);
        assert_eq!(ctrl.tick.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn globe_snapshot_excludes_monarr_swarm_coords_and_exposes_numeric_kpi_only() {
        let raw = json!({
            "captured_at": "2026-12-26T12:00:00Z",
            "home": { "lat": 40.71, "lon": -74.01, "label": "Home", "configured": true },
            "stats": {
                "total_peers": 3,
                "mapped_peers": 3,
                "private_peers": 0,
                "active_torrents": 2
            },
            "active_backend": "monarr_swarm",
            "backends": [
                {
                    "backend": "qbittorrent",
                    "label": "qBittorrent",
                    "reachable": true,
                    "read_only": false,
                    "active_torrents": 1,
                    "total_peers": 1,
                    "mapped_peers": 1,
                    "dl_bps": 100,
                    "ul_bps": 0
                },
                {
                    "backend": "monarr_swarm",
                    "label": "MonarrSwarm",
                    "reachable": true,
                    "read_only": true,
                    "active_torrents": 1,
                    "total_peers": 2,
                    "mapped_peers": 2,
                    "dl_bps": 500,
                    "ul_bps": 250
                }
            ],
            "torrents": [
                { "info_hash": "aaaa", "name": "Public", "backend": "qbittorrent", "peer_count": 1, "dl_bps": 100, "ul_bps": 0 },
                { "info_hash": "bbbb", "name": "PrivateSwarm", "backend": "monarr_swarm", "peer_count": 2, "dl_bps": 500, "ul_bps": 250 }
            ],
            "peers": [
                { "peer_token": "p_pub", "torrent_hash": "aaaa", "backend": "qbittorrent", "lat": 52.37, "lon": 4.90 },
                { "peer_token": "p_sw1", "torrent_hash": "bbbb", "backend": "monarr_swarm", "lat": 48.85, "lon": 2.35 },
                { "peer_token": "p_sw2", "torrent_hash": "bbbb", "backend": "qbittorrent", "lat": 35.68, "lon": 139.69 }
            ],
            "pulses": [
                { "kind": "have", "peer_token": "p_pub", "torrent_hash": "aaaa", "lat": 52.37, "lon": 4.90 },
                { "kind": "have", "peer_token": "p_sw1", "torrent_hash": "bbbb", "lat": 48.85, "lon": 2.35 }
            ]
        });
        let sanitized = sanitize_globe_snapshot_bytes(Bytes::from(raw.to_string()));
        let parsed: Value = serde_json::from_slice(&sanitized).unwrap();
        assert_eq!(parsed["private_swarm_peers"], 2);
        assert_eq!(parsed["stats"]["private_swarm_peers"], 2);
        assert_eq!(parsed["stats"]["total_peers"], 1);
        assert_eq!(parsed["stats"]["mapped_peers"], 1);
        assert_eq!(parsed["stats"]["active_torrents"], 1);
        assert!(parsed["active_backend"].is_null());
        assert_eq!(parsed["backends"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["torrents"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["peers"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["peers"][0]["peer_token"], "p_pub");
        assert_eq!(parsed["pulses"].as_array().unwrap().len(), 1);
        let text = String::from_utf8(sanitized.to_vec()).unwrap();
        assert!(!text.contains("p_sw1"));
        assert!(!text.contains("p_sw2"));
        assert!(!text.contains("48.85"));
        assert!(!text.contains("PrivateSwarm"));
    }

    #[test]
    fn globe_ws_delta_excludes_swarm_hashes_removes_and_adjusts_stats() {
        let mk_peer = |tok: &str, hash: &str, backend: TransferBackendKind| GlobePeerView {
            peer_token: tok.into(),
            torrent_hash: hash.into(),
            torrent_name: "T".into(),
            backend,
            area_label: "Amsterdam, NL".into(),
            country_code: Some("NL".into()),
            geo_key: "NL:AMS".into(),
            lat: 52.37,
            lon: 4.90,
            precision: monarr_core::GeoPrecision::City,
            network_label: None,
            client: "Client".into(),
            progress: 0.5,
            dl_bps: 100,
            ul_bps: 0,
            downloaded_bytes: 100,
            uploaded_bytes: 0,
            flags: "".into(),
            rtt_ms: None,
            is_inbound: None,
            have_rx_count: 0,
            state: GlobePeerState::FeedingUs,
        };

        let snap1 = GlobeSnapshot {
            captured_at: chrono::Utc::now(),
            home: GlobeHomeAnchor {
                lat: 40.71,
                lon: -74.01,
                label: "Home".into(),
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
                private_swarm_peers: 0,
                total_peers: 3,
                mapped_peers: 3,
                private_peers: 0,
                unmapped_peers: 0,
                candidate_peers: 0,
                feeding_us_peers: 3,
                we_feed_peers: 0,
                bidirectional_peers: 0,
                total_dl_bps: 300,
                total_ul_bps: 0,
                active_torrents: 2,
            },
            active_backend: Some(TransferBackendKind::MonarrSwarm),
            backends: vec![GlobeBackendSummary {
                backend: TransferBackendKind::MonarrSwarm,
                instance_id: None,
                label: "MonarrSwarm".into(),
                reachable: true,
                read_only: true,
                active_torrents: 1,
                total_peers: 2,
                mapped_peers: 2,
                dl_bps: 200,
                ul_bps: 0,
            }],
            torrents: vec![
                GlobeTorrentSummary {
                    info_hash: "aaaa".into(),
                    name: "Public".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    peer_count: 1,
                    dl_bps: 100,
                    ul_bps: 0,
                },
                GlobeTorrentSummary {
                    info_hash: "bbbb".into(),
                    name: "PrivateSwarm".into(),
                    backend: TransferBackendKind::MonarrSwarm,
                    peer_count: 2,
                    dl_bps: 200,
                    ul_bps: 0,
                },
            ],
            peers: vec![
                mk_peer("p_pub", "aaaa", TransferBackendKind::Qbittorrent),
                mk_peer("p_sw1", "bbbb", TransferBackendKind::MonarrSwarm),
                // Same swarm hash even if tagged with a different backend must still be excluded.
                mk_peer("p_sw2", "bbbb", TransferBackendKind::Qbittorrent),
            ],
            pulses: vec![monarr_core::GlobePulse {
                kind: monarr_core::GlobePulseKind::Have,
                peer_token: "p_sw1".into(),
                torrent_hash: "bbbb".into(),
                lat: 48.85,
                lon: 2.35,
                area_label: "Paris".into(),
            }],
        };

        let mut prev_peers = HashMap::new();
        let mut prev_hash = None;
        let delta1 = build_globe_ws_delta(
            &snap1,
            &mut prev_peers,
            &mut prev_hash,
            globe_snapshot_summary_hash(&snap1),
        )
        .expect("initial delta");
        assert_eq!(delta1["private_swarm_peers"], 2);
        assert_eq!(delta1["stats"]["private_swarm_peers"], 2);
        assert_eq!(delta1["stats"]["total_peers"], 1);
        assert_eq!(delta1["stats"]["mapped_peers"], 1);
        assert_eq!(delta1["stats"]["active_torrents"], 1);
        assert!(delta1["active_backend"].is_null());
        assert_eq!(delta1["upsert"].as_array().unwrap().len(), 1);
        assert_eq!(delta1["upsert"][0]["peer_token"], "p_pub");
        assert!(delta1["pulses"].as_array().unwrap().is_empty());
        assert_eq!(prev_peers.len(), 1);
        assert!(!prev_peers.contains_key("bbbb:p_sw1"));
        assert!(!prev_peers.contains_key("bbbb:p_sw2"));

        // Removing swarm peers on next snapshot must never emit swarm keys in `remove`.
        let mut snap2 = snap1.clone();
        snap2.peers.truncate(1);
        let delta2 = build_globe_ws_delta(&snap2, &mut prev_peers, &mut prev_hash, 999)
            .expect("second delta");
        assert!(delta2["remove"].as_array().unwrap().is_empty());
        assert!(!delta2.to_string().contains("p_sw"));
    }
}
