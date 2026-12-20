use crate::protocols::auth::{
    authenticate_client_token, extract_peer_ip, format_channel_number, is_direct_lan_peer,
    load_scoped_channels, normalize_base_url, resolve_effective_stream_profile,
    unauthorized_response, ClientProtocolScope,
};
use crate::proxy::{ClientConnectMeta, SubscribeOutcome};
use crate::LiveTvEngine;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use monarr_db::livetv::{LiveTvChannelProfileRow, LiveTvClientTokenRow};
use serde_json::{json, Value};

pub fn hdhr_router(engine: LiveTvEngine) -> Router {
    Router::new()
        // Tokenized HDHomeRun endpoints (default)
        .route("/hdhr/{token}/discover.json", get(hdhr_token_discover))
        .route("/hdhr/{token}/lineup.json", get(hdhr_token_lineup))
        .route(
            "/hdhr/{token}/lineup_status.json",
            get(hdhr_token_lineup_status),
        )
        .route("/hdhr/{token}/lineup.post", post(hdhr_token_lineup_post))
        .route("/hdhr/{token}/device.xml", get(hdhr_token_device_xml))
        .route(
            "/hdhr/{token}/auto/{chno}",
            get(hdhr_token_auto_stream).head(hdhr_token_auto_stream),
        )
        // Opt-in LAN-only unauthenticated HDHomeRun endpoints (fail-closed by default)
        .route("/hdhr/discover.json", get(hdhr_lan_discover))
        .route("/hdhr/lineup.json", get(hdhr_lan_lineup))
        .route("/hdhr/lineup_status.json", get(hdhr_lan_lineup_status))
        .route("/hdhr/lineup.post", post(hdhr_lan_lineup_post))
        .route("/hdhr/device.xml", get(hdhr_lan_device_xml))
        .route(
            "/hdhr/auto/{chno}",
            get(hdhr_lan_auto_stream).head(hdhr_lan_auto_stream),
        )
        .with_state(engine)
}

enum HdhrAuthContext {
    Token {
        raw_token: String,
        row: Box<LiveTvClientTokenRow>,
        profile: Option<LiveTvChannelProfileRow>,
        client_ip: String,
    },
    LanUnauthed {
        profile: Option<LiveTvChannelProfileRow>,
        client_ip: String,
    },
}

impl HdhrAuthContext {
    fn profile_id(&self) -> Option<&str> {
        match self {
            Self::Token { row, profile, .. } => row
                .profile_id
                .as_deref()
                .or_else(|| profile.as_ref().map(|p| p.id.as_str())),
            Self::LanUnauthed { profile, .. } => profile.as_ref().map(|p| p.id.as_str()),
        }
    }

    fn profile_row(&self) -> Option<&LiveTvChannelProfileRow> {
        match self {
            Self::Token { profile, .. } | Self::LanUnauthed { profile, .. } => profile.as_ref(),
        }
    }

    fn allow_adult(&self) -> bool {
        match self {
            Self::Token { row, .. } => row.allow_adult_groups,
            Self::LanUnauthed { .. } => false, // Always fail-closed for unauthed LAN
        }
    }

    fn base_prefix(&self, base_url: &str) -> String {
        match self {
            Self::Token { raw_token, .. } => format!("{base_url}/hdhr/{raw_token}"),
            Self::LanUnauthed { .. } => format!("{base_url}/hdhr"),
        }
    }

    fn token_row(&self) -> Option<&LiveTvClientTokenRow> {
        match self {
            Self::Token { row, .. } => Some(row.as_ref()),
            Self::LanUnauthed { .. } => None,
        }
    }

    fn client_ip(&self) -> &str {
        match self {
            Self::Token { client_ip, .. } | Self::LanUnauthed { client_ip, .. } => client_ip,
        }
    }
}

async fn authorize_token_hdhr(
    engine: &LiveTvEngine,
    raw_token: &str,
    ext: &Extensions,
) -> std::result::Result<HdhrAuthContext, Response> {
    if !engine.config().hdhr_enabled {
        return Err((StatusCode::NOT_FOUND, "HDHomeRun disabled").into_response());
    }
    let peer_ip = extract_peer_ip(ext);
    let tok =
        match authenticate_client_token(engine.db(), raw_token, ClientProtocolScope::Hdhr, peer_ip)
            .await
        {
            Ok(Some(t)) => t,
            Ok(None) => return Err(unauthorized_response("unauthorized")),
            Err(_) => return Err((StatusCode::INTERNAL_SERVER_ERROR, "auth error").into_response()),
        };
    let profile = if let Some(pid) = tok.profile_id.as_deref() {
        engine
            .db()
            .get_livetv_channel_profile(pid)
            .await
            .ok()
            .flatten()
    } else {
        engine
            .db()
            .get_default_hdhr_channel_profile()
            .await
            .ok()
            .flatten()
    };
    Ok(HdhrAuthContext::Token {
        raw_token: raw_token.to_string(),
        row: Box::new(tok),
        profile,
        client_ip: peer_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "unknown".into()),
    })
}

async fn authorize_lan_hdhr(
    engine: &LiveTvEngine,
    headers: &HeaderMap,
    ext: &Extensions,
) -> std::result::Result<HdhrAuthContext, Response> {
    if !engine.config().hdhr_enabled {
        return Err((StatusCode::NOT_FOUND, "HDHomeRun disabled").into_response());
    }
    let peer_ip = extract_peer_ip(ext);
    if !engine.config().hdhr_allow_lan_unauthenticated || !is_direct_lan_peer(peer_ip, headers) {
        return Err(unauthorized_response(
            "unauthenticated HDHomeRun requires hdhr_allow_lan_unauthenticated and direct LAN peer",
        ));
    }
    let profile = engine
        .db()
        .get_default_hdhr_channel_profile()
        .await
        .ok()
        .flatten();
    Ok(HdhrAuthContext::LanUnauthed {
        profile,
        client_ip: peer_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "lan".into()),
    })
}

async fn hdhr_token_discover(
    State(engine): State<LiveTvEngine>,
    AxumPath(token): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    match authorize_token_hdhr(&engine, &token, &ext).await {
        Ok(ctx) => build_discover_response(&engine, &ctx, &headers).await,
        Err(resp) => resp,
    }
}

async fn hdhr_lan_discover(
    State(engine): State<LiveTvEngine>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    match authorize_lan_hdhr(&engine, &headers, &ext).await {
        Ok(ctx) => build_discover_response(&engine, &ctx, &headers).await,
        Err(resp) => resp,
    }
}

async fn build_discover_response(
    engine: &LiveTvEngine,
    ctx: &HdhrAuthContext,
    headers: &HeaderMap,
) -> Response {
    let device_id = match engine.db().get_or_init_livetv_hdhr_device_id().await {
        Ok(id) => id,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let sources = engine.db().list_livetv_sources().await.unwrap_or_default();
    let provider_sum: usize = sources
        .iter()
        .filter(|s| s.enabled)
        .map(|s| usize::try_from(s.max_connections.max(1)).unwrap_or(1))
        .sum();
    let mut tuner_count = provider_sum
        .max(1)
        .min(engine.config().max_active_channels.max(1));
    if let Some(cap) = ctx.profile_row().and_then(|p| p.hdhr_tuner_cap) {
        tuner_count = tuner_count.min(usize::try_from(cap.max(1)).unwrap_or(1));
    }
    let root_base = normalize_base_url(engine.config().hdhr_base_url.as_deref(), headers);
    let base_url = ctx.base_prefix(&root_base);

    Json(json!({
        "FriendlyName": "Monarr HDHomeRun",
        "Manufacturer": "Monarr",
        "ModelNumber": "HDHR5-4DT",
        "FirmwareName": "hdhomerun5_atsc",
        "TunerCount": tuner_count,
        "FirmwareVersion": "20260101",
        "DeviceID": device_id,
        "DeviceAuth": "monarr-livetv",
        "BaseURL": base_url,
        "LineupURL": format!("{base_url}/lineup.json"),
    }))
    .into_response()
}

async fn hdhr_token_lineup(
    State(engine): State<LiveTvEngine>,
    AxumPath(token): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    match authorize_token_hdhr(&engine, &token, &ext).await {
        Ok(ctx) => build_lineup_response(&engine, &ctx, &headers).await,
        Err(resp) => resp,
    }
}

async fn hdhr_lan_lineup(
    State(engine): State<LiveTvEngine>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    match authorize_lan_hdhr(&engine, &headers, &ext).await {
        Ok(ctx) => build_lineup_response(&engine, &ctx, &headers).await,
        Err(resp) => resp,
    }
}

async fn build_lineup_response(
    engine: &LiveTvEngine,
    ctx: &HdhrAuthContext,
    headers: &HeaderMap,
) -> Response {
    let channels =
        match load_scoped_channels(engine.db(), ctx.profile_id(), ctx.allow_adult()).await {
            Ok(c) => c,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };
    let root_base = normalize_base_url(engine.config().hdhr_base_url.as_deref(), headers);
    let base_url = ctx.base_prefix(&root_base);

    let items: Vec<Value> = channels
        .into_iter()
        .map(|sc| {
            let num_str = format_channel_number(sc.effective_number);
            json!({
                "GuideNumber": num_str,
                "GuideName": sc.channel.name,
                "URL": format!("{base_url}/auto/v{num_str}"),
                "HD": if sc.channel.is_hd { 1 } else { 0 },
                "Favorite": if sc.channel.is_favorite { 1 } else { 0 },
            })
        })
        .collect();

    Json(Value::Array(items)).into_response()
}

async fn hdhr_token_lineup_status(
    State(engine): State<LiveTvEngine>,
    AxumPath(token): AxumPath<String>,
    ext: Extensions,
) -> Response {
    if let Err(resp) = authorize_token_hdhr(&engine, &token, &ext).await {
        return resp;
    }
    lineup_status_json()
}

async fn hdhr_lan_lineup_status(
    State(engine): State<LiveTvEngine>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = authorize_lan_hdhr(&engine, &headers, &ext).await {
        return resp;
    }
    lineup_status_json()
}

fn lineup_status_json() -> Response {
    Json(json!({
        "ScanInProgress": 0,
        "ScanPossible": 1,
        "Source": "Cable",
        "SourceList": ["Cable"],
    }))
    .into_response()
}

async fn hdhr_token_lineup_post(
    State(engine): State<LiveTvEngine>,
    AxumPath(token): AxumPath<String>,
    ext: Extensions,
) -> Response {
    if let Err(resp) = authorize_token_hdhr(&engine, &token, &ext).await {
        return resp;
    }
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

async fn hdhr_lan_lineup_post(
    State(engine): State<LiveTvEngine>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = authorize_lan_hdhr(&engine, &headers, &ext).await {
        return resp;
    }
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

async fn hdhr_token_device_xml(
    State(engine): State<LiveTvEngine>,
    AxumPath(token): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    match authorize_token_hdhr(&engine, &token, &ext).await {
        Ok(ctx) => build_device_xml(&engine, &ctx, &headers).await,
        Err(resp) => resp,
    }
}

async fn hdhr_lan_device_xml(
    State(engine): State<LiveTvEngine>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    match authorize_lan_hdhr(&engine, &headers, &ext).await {
        Ok(ctx) => build_device_xml(&engine, &ctx, &headers).await,
        Err(resp) => resp,
    }
}

async fn build_device_xml(
    engine: &LiveTvEngine,
    ctx: &HdhrAuthContext,
    headers: &HeaderMap,
) -> Response {
    let device_id = match engine.db().get_or_init_livetv_hdhr_device_id().await {
        Ok(id) => id,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let root_base = normalize_base_url(engine.config().hdhr_base_url.as_deref(), headers);
    let base_url = ctx.base_prefix(&root_base);
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <root xmlns=\"urn:schemas-upnp-org:device-1-0\">\n\
           <specVersion><major>1</major><minor>0</minor></specVersion>\n\
           <URLBase>{base_url}</URLBase>\n\
           <device>\n\
             <deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType>\n\
             <friendlyName>Monarr HDHomeRun</friendlyName>\n\
             <manufacturer>Monarr</manufacturer>\n\
             <modelName>HDHR5-4DT</modelName>\n\
             <modelNumber>HDHR5-4DT</modelNumber>\n\
             <serialNumber>{device_id}</serialNumber>\n\
             <UDN>uuid:monarr-hdhr-{device_id}</UDN>\n\
           </device>\n\
         </root>\n"
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/xml; charset=utf-8")],
        xml,
    )
        .into_response()
}

async fn hdhr_token_auto_stream(
    State(engine): State<LiveTvEngine>,
    AxumPath((token, chno_seg)): AxumPath<(String, String)>,
    method: Method,
    ext: Extensions,
) -> Response {
    match authorize_token_hdhr(&engine, &token, &ext).await {
        Ok(ctx) => handle_auto_stream(&engine, &ctx, &chno_seg, method).await,
        Err(resp) => resp,
    }
}

async fn hdhr_lan_auto_stream(
    State(engine): State<LiveTvEngine>,
    AxumPath(chno_seg): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    match authorize_lan_hdhr(&engine, &headers, &ext).await {
        Ok(ctx) => handle_auto_stream(&engine, &ctx, &chno_seg, method).await,
        Err(resp) => resp,
    }
}

async fn handle_auto_stream(
    engine: &LiveTvEngine,
    ctx: &HdhrAuthContext,
    chno_seg: &str,
    method: Method,
) -> Response {
    let raw_num = chno_seg.trim().trim_start_matches(['v', 'V']);
    let Ok(target_num) = raw_num.parse::<f64>() else {
        return (StatusCode::BAD_REQUEST, "invalid channel number").into_response();
    };

    let channels =
        match load_scoped_channels(engine.db(), ctx.profile_id(), ctx.allow_adult()).await {
            Ok(c) => c,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };

    let Some(scoped) = channels
        .into_iter()
        .find(|sc| (sc.effective_number - target_num).abs() < 1e-4)
    else {
        return (StatusCode::NOT_FOUND, "channel not found").into_response();
    };

    if let Some(resp) = crate::playout::try_open_playout_stream_response(
        engine,
        &scoped.channel,
        crate::playout::PlayoutStreamOutput::MpegTs,
        method == Method::HEAD,
    )
    .await
    {
        return resp;
    }

    // HEAD probe returns 200 video/mp2t immediately with ZERO upstream slot allocation!
    if method == Method::HEAD {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::OK;
        set_live_stream_headers(resp.headers_mut());
        return resp;
    }

    let profile = match resolve_effective_stream_profile(
        engine.db(),
        &scoped.channel,
        ctx.token_row(),
        ctx.profile_row(),
    )
    .await
    {
        Ok(p) => p,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let meta = ClientConnectMeta {
        token_id: ctx.token_row().map(|t| t.id.clone()),
        client_name: ctx
            .token_row()
            .map(|t| t.name.clone())
            .unwrap_or_else(|| "hdhr-lan".into()),
        client_ip: ctx.client_ip().to_string(),
        protocol: "hdhr".into(),
        max_concurrent_streams: ctx
            .token_row()
            .map(|t| u32::try_from(t.max_concurrent_streams.max(1)).unwrap_or(2))
            .unwrap_or(4),
        is_admin: false,
        requested_session_id: None,
        owner_key: ctx.token_row().map(|t| format!("tok:{}", t.id)),
        priority: 0,
    };

    let ready_timeout =
        std::time::Duration::from_secs(profile.startup_timeout_secs.clamp(2, 60) as u64);
    match engine
        .hub()
        .subscribe_channel_ready(&scoped.channel, &profile, meta, ready_timeout)
        .await
    {
        Ok(SubscribeOutcome::Stream(handle)) => {
            let mut resp = Response::new(Body::from_stream(handle.into_byte_stream()));
            *resp.status_mut() = StatusCode::OK;
            set_live_stream_headers(resp.headers_mut());
            resp
        }
        Ok(SubscribeOutcome::Redirect(target)) => {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::FOUND;
            if let Ok(val) = HeaderValue::from_str(target.as_str()) {
                resp.headers_mut().insert(header::LOCATION, val);
            }
            resp
        }
        Err(monarr_core::MonarrError::RateLimited { retry_after_ms }) => {
            let secs = (retry_after_ms / 1000).max(1);
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                format!("rate limited; retry after {retry_after_ms}ms"),
            )
                .into_response();
            if let Ok(hv) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, hv);
            }
            resp.headers_mut().insert(
                "x-hdhomerun-error",
                HeaderValue::from_static("805 All Tuners In Use"),
            );
            resp
        }
        Err(monarr_core::MonarrError::Policy(msg)) => {
            let mut resp = (StatusCode::SERVICE_UNAVAILABLE, msg).into_response();
            resp.headers_mut().insert(
                "x-hdhomerun-error",
                HeaderValue::from_static("806 Tuner Unavailable"),
            );
            resp
        }
        Err(e) => {
            let msg = monarr_kernel::redact_error(&e);
            let mut resp = (StatusCode::BAD_GATEWAY, msg).into_response();
            resp.headers_mut().insert(
                "x-hdhomerun-error",
                HeaderValue::from_static("804 Stream Unavailable"),
            );
            resp
        }
    }
}

pub fn set_live_stream_headers(headers: &mut HeaderMap) {
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
}
