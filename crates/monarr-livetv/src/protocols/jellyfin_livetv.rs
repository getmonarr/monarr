use crate::playout::resolve_epg_programmes_with_playout;
use crate::protocols::auth::{
    authenticate_client_token, ct_eq_bytes, extract_peer_ip, format_channel_number,
    load_authorized_channel_for_token, load_scoped_channels, normalize_base_url,
    ClientProtocolScope, X_MONARR_AUTH_FAILED_HEADER,
};
use crate::LiveTvEngine;
use axum::extract::{Query, State};
use axum::http::{header, Extensions, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{TimeZone, Utc};
use monarr_core::MonarrError;
use monarr_db::livetv::LiveTvClientTokenRow;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

/// Jellyfin-compatible Live TV router (`/LiveTv/*`) merged under `/media` in `bin/monarr`
/// when both `mediaserver` and `live-tv` features are enabled.
pub fn jellyfin_livetv_router(engine: LiveTvEngine) -> Router {
    Router::new()
        .route("/LiveTv/Info", get(jf_livetv_info))
        .route("/LiveTv/Channels", get(jf_livetv_channels))
        .route(
            "/LiveTv/Programs",
            get(jf_livetv_programs).post(jf_livetv_programs_post),
        )
        .route("/LiveTv/LiveStreams/Open", post(jf_open_live_stream))
        .route("/LiveTv/LiveStreams/Close", post(jf_close_live_stream))
        .with_state(engine)
}

#[derive(Debug, Clone)]
struct JfAuthContext {
    profile_id: Option<String>,
    allow_adult_groups: bool,
    owner_key: String,
    #[allow(dead_code)]
    client_token: Option<LiveTvClientTokenRow>,
}

fn jf_unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(X_MONARR_AUTH_FAILED_HEADER, "1")],
        "unauthorized",
    )
        .into_response()
}

fn parse_mediabrowser_token_param(header_val: &str) -> Option<String> {
    let trimmed = header_val.trim();
    let rest = if trimmed
        .get(..13)
        .is_some_and(|p| p.eq_ignore_ascii_case("MediaBrowser "))
    {
        &trimmed[13..]
    } else if trimmed
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("Emby "))
    {
        &trimmed[5..]
    } else {
        return None;
    };
    for part in rest.split(',') {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("token") {
            let val = v.trim().trim_matches('"').trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn extract_jf_token(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    for h_name in ["x-emby-token", "x-mediabrowser-token"] {
        if let Some(raw) = headers.get(h_name).and_then(|v| v.to_str().ok()) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    for h_name in [header::AUTHORIZATION.as_str(), "x-emby-authorization"] {
        if let Some(raw) = headers.get(h_name).and_then(|v| v.to_str().ok()) {
            let trimmed = raw.trim();
            if trimmed
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("Bearer "))
            {
                let tok = trimmed[7..].trim();
                if !tok.is_empty() {
                    return Some(tok.to_string());
                }
            }
            if let Some(tok) = parse_mediabrowser_token_param(trimmed) {
                return Some(tok);
            }
        }
    }
    if let Some(q) = uri.query() {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            if k.eq_ignore_ascii_case("api_key") {
                let tok = v.trim();
                if !tok.is_empty() {
                    return Some(tok.to_string());
                }
            }
        }
    }
    None
}

async fn authenticate_jf_request(
    engine: &LiveTvEngine,
    headers: &HeaderMap,
    uri: &Uri,
    ext: &Extensions,
) -> std::result::Result<JfAuthContext, Response> {
    let Some(presented) = extract_jf_token(headers, uri) else {
        return Err(jf_unauthorized());
    };
    let peer_ip = extract_peer_ip(ext);

    if presented.starts_with("ltv_") {
        match authenticate_client_token(engine.db(), &presented, ClientProtocolScope::M3u, peer_ip)
            .await
        {
            Ok(Some(tok)) => {
                return Ok(JfAuthContext {
                    profile_id: tok.profile_id.clone(),
                    allow_adult_groups: tok.allow_adult_groups,
                    owner_key: format!("tok:{}", tok.id),
                    client_token: Some(tok),
                });
            }
            Ok(None) => {}
            Err(e) => {
                return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response());
            }
        }
    }

    if let Some(server_tok) = engine.jellyfin_auth_token() {
        if ct_eq_bytes(presented.as_bytes(), server_tok.expose_secret().as_bytes()) {
            return Ok(JfAuthContext {
                profile_id: None,
                allow_adult_groups: true,
                owner_key: "jf-server".to_string(),
                client_token: None,
            });
        }
    }

    Err(jf_unauthorized())
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfChannelsQuery {
    #[serde(default, alias = "startIndex")]
    start_index: Option<usize>,
    #[serde(default, alias = "limit")]
    limit: Option<usize>,
    #[serde(default, alias = "enableUserData")]
    _enable_user_data: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfProgramsQuery {
    #[serde(default, alias = "channelIds")]
    channel_ids: Option<String>,
    #[serde(default, alias = "limit")]
    limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JfCloseQuery {
    #[serde(default, alias = "liveStreamId")]
    live_stream_id: Option<String>,
}

async fn jf_livetv_info(
    State(engine): State<LiveTvEngine>,
    headers: HeaderMap,
    uri: Uri,
    ext: Extensions,
) -> Response {
    if let Err(resp) = authenticate_jf_request(&engine, &headers, &uri, &ext).await {
        return resp;
    }
    let sources = engine.db().list_livetv_sources().await.unwrap_or_default();
    let enabled_sources = sources.iter().filter(|s| s.enabled).count();
    let home_page_url = normalize_base_url(engine.config().hdhr_base_url.as_deref(), &headers);
    Json(json!({
        "Services": [{
            "Name": "Monarr LiveTV",
            "HomePageUrl": home_page_url,
            "Status": "Ok",
            "Version": env!("CARGO_PKG_VERSION"),
            "HasUpdateAvailable": false,
            "IsVisible": true,
        }],
        "IsEnabled": true,
        "EnabledUsers": [],
        "ActiveSourceCount": enabled_sources,
    }))
    .into_response()
}

async fn jf_livetv_channels(
    State(engine): State<LiveTvEngine>,
    headers: HeaderMap,
    uri: Uri,
    ext: Extensions,
    Query(q): Query<JfChannelsQuery>,
) -> Response {
    let auth = match authenticate_jf_request(&engine, &headers, &uri, &ext).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let channels = match load_scoped_channels(
        engine.db(),
        auth.profile_id.as_deref(),
        auth.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let total = channels.len();
    let start = q.start_index.unwrap_or(0);
    let limit = q.limit.unwrap_or(200).clamp(1, 500);

    let items: Vec<Value> = channels
        .into_iter()
        .skip(start)
        .take(limit)
        .map(|sc| {
            let ch = sc.channel;
            let num_str = format_channel_number(sc.effective_number);
            json!({
                "Id": ch.id,
                "Name": ch.name,
                "ServerId": "monarr",
                "Type": "TvChannel",
                "ChannelType": "TV",
                "Number": num_str,
                "ChannelNumber": num_str,
                "MediaType": "Video",
                "IsHD": ch.is_hd,
                "ImageTags": {},
            })
        })
        .collect();

    Json(json!({
        "Items": items,
        "TotalRecordCount": total,
        "StartIndex": start,
    }))
    .into_response()
}

async fn jf_livetv_programs(
    State(engine): State<LiveTvEngine>,
    headers: HeaderMap,
    uri: Uri,
    ext: Extensions,
    Query(q): Query<JfProgramsQuery>,
) -> Response {
    let auth = match authenticate_jf_request(&engine, &headers, &uri, &ext).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let requested_ids: Vec<String> = q
        .channel_ids
        .as_deref()
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    render_jf_programs(
        &engine,
        &auth,
        &requested_ids,
        q.limit.unwrap_or(200).clamp(1, 1000),
    )
    .await
}

async fn jf_livetv_programs_post(
    State(engine): State<LiveTvEngine>,
    headers: HeaderMap,
    uri: Uri,
    ext: Extensions,
    Json(body): Json<Value>,
) -> Response {
    let auth = match authenticate_jf_request(&engine, &headers, &uri, &ext).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let requested_ids: Vec<String> = body
        .get("ChannelIds")
        .or_else(|| body.get("channelIds"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let limit = body
        .get("Limit")
        .or_else(|| body.get("limit"))
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1, 1000))
        .unwrap_or(200);
    render_jf_programs(&engine, &auth, &requested_ids, limit).await
}

async fn render_jf_programs(
    engine: &LiveTvEngine,
    auth: &JfAuthContext,
    requested_ids: &[String],
    limit: usize,
) -> Response {
    let all_scoped = match load_scoped_channels(
        engine.db(),
        auth.profile_id.as_deref(),
        auth.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let filtered: Vec<_> = all_scoped
        .into_iter()
        .map(|sc| sc.channel)
        .filter(|ch| requested_ids.is_empty() || requested_ids.iter().any(|id| id == &ch.id))
        .collect();

    let now_utc = Utc::now().timestamp();
    let (progs_map, _) = match resolve_epg_programmes_with_playout(
        engine,
        &filtered,
        now_utc.saturating_sub(3600),
        now_utc.saturating_add(48 * 3600),
        limit,
    )
    .await
    {
        Ok(m) => m,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let mut items = Vec::new();
    for ch in &filtered {
        if let Some(list) = progs_map.get(&ch.id) {
            for p in list {
                let start_iso = Utc
                    .timestamp_opt(p.start_utc, 0)
                    .single()
                    .unwrap_or_else(Utc::now)
                    .to_rfc3339();
                let end_iso = Utc
                    .timestamp_opt(p.stop_utc, 0)
                    .single()
                    .unwrap_or_else(Utc::now)
                    .to_rfc3339();
                items.push(json!({
                    "Id": format!("prog-{}-{}", ch.id, p.start_utc),
                    "Name": p.title,
                    "Overview": p.description,
                    "EpisodeTitle": p.subtitle,
                    "Type": "Program",
                    "ChannelId": ch.id,
                    "ChannelName": ch.name,
                    "StartDate": start_iso,
                    "EndDate": end_iso,
                    "Genres": p.category.as_ref().map(|c| vec![c.clone()]).unwrap_or_default(),
                    "IsLive": true,
                }));
                if items.len() >= limit {
                    break;
                }
            }
        }
        if items.len() >= limit {
            break;
        }
    }

    let total = items.len();
    Json(json!({
        "Items": items,
        "TotalRecordCount": total,
        "StartIndex": 0,
    }))
    .into_response()
}

async fn jf_open_live_stream(
    State(engine): State<LiveTvEngine>,
    headers: HeaderMap,
    uri: Uri,
    ext: Extensions,
    Json(body): Json<Value>,
) -> Response {
    let auth = match authenticate_jf_request(&engine, &headers, &uri, &ext).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    let channel_id = body
        .get("ItemId")
        .or_else(|| body.get("itemId"))
        .or_else(|| body.get("ChannelId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    if channel_id.is_empty() {
        return (StatusCode::BAD_REQUEST, "missing ItemId/ChannelId").into_response();
    }

    let ch = match load_authorized_channel_for_token(
        engine.db(),
        channel_id,
        auth.profile_id.as_deref(),
        auth.allow_adult_groups,
    )
    .await
    {
        Ok(Some(c)) => c,
        Ok(None) => return (StatusCode::NOT_FOUND, "channel not found").into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let live_stream_id = format!("jf-{}", Uuid::new_v4().simple());
    engine
        .hub()
        .register_jf_live_stream(&live_stream_id, &auth.owner_key, &ch.id)
        .await;
    let stream_token =
        match engine
            .hub()
            .mint_jf_stream_token(&ch.id, &live_stream_id, &auth.owner_key)
        {
            Ok(t) => t,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };

    let base_url = normalize_base_url(engine.config().hdhr_base_url.as_deref(), &headers);
    let stream_path = format!(
        "{base_url}/livetv/stream/{stream_token}/{}.ts?client_id={live_stream_id}",
        ch.id
    );

    Json(json!({
        "MediaSource": {
            "Id": ch.id,
            "LiveStreamId": live_stream_id,
            "Protocol": "Http",
            "Type": "Default",
            "Container": "mpegts",
            "Path": stream_path,
            "SupportsDirectPlay": true,
            "SupportsDirectStream": true,
            "SupportsTranscoding": true,
            "IsInfiniteStream": true,
            "RequiresOpening": false,
            "RequiresClosing": true,
        }
    }))
    .into_response()
}

async fn jf_close_live_stream(
    State(engine): State<LiveTvEngine>,
    headers: HeaderMap,
    uri: Uri,
    ext: Extensions,
    Query(q): Query<JfCloseQuery>,
) -> Response {
    let auth = match authenticate_jf_request(&engine, &headers, &uri, &ext).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };

    let Some(ls_id) = q
        .live_stream_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (StatusCode::BAD_REQUEST, "missing liveStreamId").into_response();
    };

    match engine
        .hub()
        .kick_client_for_owner(ls_id, &auth.owner_key, false)
        .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(MonarrError::Policy(msg)) => (StatusCode::FORBIDDEN, msg).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
