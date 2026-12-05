use crate::epg::resolve_programmes_for_channels;
use crate::ingest::load_source_secret;
use crate::ingest::xtream::build_xc_stream_url;
use crate::protocols::auth::{
    authenticate_xc_credentials, extract_peer_ip, format_channel_number, load_scoped_channels,
    normalize_base_url, resolve_effective_stream_profile, ClientProtocolScope,
    X_MONARR_AUTH_FAILED_HEADER,
};
use crate::protocols::hdhr::set_live_stream_headers;
use crate::protocols::m3u_out::{escape_m3u_attr, render_xmltv_for_channels};
use crate::proxy::{ClientConnectMeta, SubscribeOutcome};
use crate::LiveTvEngine;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use bytes::Bytes;
use chrono::{DateTime, TimeZone, Utc};
use flate2::write::GzEncoder;
use flate2::Compression;
use monarr_db::livetv::LiveTvClientTokenRow;
use monarr_kernel::{send_with_ssrf_redirects, MAX_SSRF_REDIRECT_HOPS};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use url::Url;

pub fn xtream_server_router(engine: LiveTvEngine) -> Router {
    Router::new()
        .route(
            "/xc/player_api.php",
            get(xc_player_api_get).post(xc_player_api_post),
        )
        .route("/xc/get.php", get(xc_get_m3u))
        .route("/xc/xmltv.php", get(xc_xmltv))
        .route(
            "/xc/live/{username}/{password}/{stream_id}",
            get(xc_live_stream).head(xc_live_stream),
        )
        .route(
            "/xc/movie/{username}/{password}/{stream_id}",
            get(xc_vod_movie_stream),
        )
        .route(
            "/xc/series/{username}/{password}/{stream_id}",
            get(xc_vod_series_stream),
        )
        .route(
            "/xc/timeshift/{username}/{password}/{duration}/{start}/{stream_id}",
            get(xc_timeshift_stream),
        )
        // Standard XC short alias `/xc/{user}/{pass}/{id}`
        .route(
            "/xc/{username}/{password}/{stream_id}",
            get(xc_live_stream).head(xc_live_stream),
        )
        .with_state(engine)
}

#[derive(Debug, Default, Deserialize)]
struct XcQueryParams {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    category_id: Option<String>,
    #[serde(default)]
    stream_id: Option<String>,
    #[serde(default)]
    vod_id: Option<String>,
    #[serde(default)]
    series_id: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default, rename = "type")]
    playlist_type: Option<String>,
    #[serde(default)]
    output: Option<String>,
}

/// Wire-compatible Xtream Codes auth failure response:
/// HTTP `200 OK` with `{"user_info":{"auth":0}}` PLUS internal `x-monarr-auth-failed: 1` header
/// so `monarr-web` `AuthRateLimiter` counts brute-force failures and strips the header before egress.
fn xc_auth_failed_response() -> Response {
    let mut resp = (StatusCode::OK, Json(json!({ "user_info": { "auth": 0 } }))).into_response();
    resp.headers_mut()
        .insert(X_MONARR_AUTH_FAILED_HEADER, HeaderValue::from_static("1"));
    resp
}

async fn xc_player_api_get(
    State(engine): State<LiveTvEngine>,
    Query(q): Query<XcQueryParams>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    handle_xc_player_api(engine, q, headers, ext).await
}

async fn xc_player_api_post(
    State(engine): State<LiveTvEngine>,
    Query(q_url): Query<XcQueryParams>,
    headers: HeaderMap,
    ext: Extensions,
    body: Bytes,
) -> Response {
    let mut form_map: HashMap<String, String> = HashMap::new();
    for (k, v) in url::form_urlencoded::parse(&body) {
        form_map.insert(k.into_owned(), v.into_owned());
    }
    let merged = XcQueryParams {
        username: form_map.remove("username").or(q_url.username),
        password: form_map.remove("password").or(q_url.password),
        action: form_map.remove("action").or(q_url.action),
        category_id: form_map.remove("category_id").or(q_url.category_id),
        stream_id: form_map.remove("stream_id").or(q_url.stream_id),
        vod_id: form_map.remove("vod_id").or(q_url.vod_id),
        series_id: form_map.remove("series_id").or(q_url.series_id),
        limit: form_map
            .remove("limit")
            .and_then(|s| s.parse::<usize>().ok())
            .or(q_url.limit),
        playlist_type: form_map.remove("type").or(q_url.playlist_type),
        output: form_map.remove("output").or(q_url.output),
    };
    handle_xc_player_api(engine, merged, headers, ext).await
}

async fn handle_xc_player_api(
    engine: LiveTvEngine,
    params: XcQueryParams,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if !engine.config().xc_enabled {
        return (StatusCode::NOT_FOUND, "Xtream Codes API disabled").into_response();
    }

    let user = params.username.as_deref().unwrap_or("");
    let pass = params.password.as_deref().unwrap_or("");
    let peer_ip = extract_peer_ip(&ext);

    let tok = match authenticate_xc_credentials(
        engine.db(),
        engine.vault(),
        user,
        pass,
        ClientProtocolScope::Xc,
        peer_ip,
    )
    .await
    {
        Ok(Some(t)) => t,
        Ok(None) => return xc_auth_failed_response(),
        Err(_) => return xc_auth_failed_response(),
    };

    let base_url = normalize_base_url(engine.config().hdhr_base_url.as_deref(), &headers);
    let action = params
        .action
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match action {
        None => build_xc_login_info(&engine, &tok, &base_url),
        Some("get_live_categories") => build_xc_live_categories(&engine, &tok).await,
        Some("get_live_streams") => {
            build_xc_live_streams(&engine, &tok, &base_url, params.category_id.as_deref()).await
        }
        Some("get_short_epg") => {
            build_xc_epg_listings(
                &engine,
                &tok,
                params.stream_id.as_deref(),
                params.limit.unwrap_or(4).clamp(1, 50),
                true,
            )
            .await
        }
        Some("get_simple_data_table") => {
            build_xc_epg_listings(
                &engine,
                &tok,
                params.stream_id.as_deref(),
                params.limit.unwrap_or(48).clamp(1, 200),
                false,
            )
            .await
        }
        Some("get_vod_categories") => build_xc_vod_categories(&engine, &tok, "movie").await,
        Some("get_vod_streams") => {
            build_xc_vod_streams(&engine, &tok, params.category_id.as_deref()).await
        }
        Some("get_vod_info") => build_xc_vod_info(&engine, &tok, params.vod_id.as_deref()).await,
        Some("get_series_categories") => build_xc_vod_categories(&engine, &tok, "series").await,
        Some("get_series") => {
            build_xc_series_list(&engine, &tok, params.category_id.as_deref()).await
        }
        Some("get_series_info") => {
            build_xc_series_info(&engine, &tok, params.series_id.as_deref()).await
        }
        Some(_) => Json(Value::Array(Vec::new())).into_response(),
    }
}

fn build_xc_login_info(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    base_url: &str,
) -> Response {
    let parsed = Url::parse(base_url).ok();
    let proto = parsed
        .as_ref()
        .map(|u| u.scheme().to_string())
        .unwrap_or_else(|| "http".into());
    let host = parsed
        .as_ref()
        .and_then(|u| u.host_str())
        .unwrap_or("127.0.0.1")
        .to_string();
    let port = parsed
        .as_ref()
        .and_then(|u| u.port_or_known_default())
        .unwrap_or(8787)
        .to_string();

    let now = Utc::now();
    let exp_date_val: Value = tok
        .expires_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| Value::String(dt.timestamp().to_string()))
        .unwrap_or(Value::Null);
    let created_ts = DateTime::parse_from_rfc3339(&tok.created_at)
        .map(|dt| dt.timestamp().to_string())
        .unwrap_or_else(|_| now.timestamp().to_string());
    let active_cons = engine
        .hub()
        .active_connections_for_token(&tok.id)
        .to_string();
    let max_conns = tok.max_concurrent_streams.max(1).to_string();

    // Exact Xtream Codes wire types:
    // - integers: `auth`, `timestamp_now`
    // - strings: `max_connections`, `active_cons`, `exp_date` (or null), `is_trial`, `created_at`
    Json(json!({
        "user_info": {
            "username": tok.xc_username.clone().unwrap_or_default(),
            "password": "",
            "message": "Monarr LiveTV",
            "auth": 1,
            "status": "Active",
            "exp_date": exp_date_val,
            "is_trial": "0",
            "active_cons": active_cons,
            "created_at": created_ts,
            "max_connections": max_conns,
            "allowed_output_formats": ["ts", "m3u8"],
        },
        "server_info": {
            "url": host,
            "port": port,
            "https_port": if proto == "https" { port.clone() } else { "443".into() },
            "server_protocol": proto,
            "rtmp_port": "0",
            "timezone": "UTC",
            "timestamp_now": now.timestamp(),
            "time_now": now.format("%Y-%m-%d %H:%M:%S").to_string(),
        }
    }))
    .into_response()
}

async fn build_xc_live_categories(engine: &LiveTvEngine, tok: &LiveTvClientTokenRow) -> Response {
    let groups = match engine
        .db()
        .list_livetv_channel_groups(tok.allow_adult_groups, false)
        .await
    {
        Ok(g) => g,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let items: Vec<Value> = groups
        .into_iter()
        .filter(|g| tok.allow_adult_groups || !g.is_adult)
        .map(|g| {
            let cid = g.xc_category_id.unwrap_or(1).to_string();
            json!({
                "category_id": cid,
                "category_name": g.name,
                "parent_id": 0,
            })
        })
        .collect();
    Json(Value::Array(items)).into_response()
}

async fn build_xc_live_streams(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    base_url: &str,
    category_filter: Option<&str>,
) -> Response {
    let channels = match load_scoped_channels(
        engine.db(),
        tok.profile_id.as_deref(),
        tok.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let mut items = Vec::with_capacity(channels.len());
    for (idx, sc) in channels.into_iter().enumerate() {
        let ch = sc.channel;
        let cat_id = sc
            .group
            .as_ref()
            .and_then(|g| g.xc_category_id)
            .unwrap_or(0)
            .to_string();
        if let Some(cf) = category_filter.map(str::trim).filter(|s| !s.is_empty()) {
            if cf != cat_id {
                continue;
            }
        }
        let stream_id = ch.xc_stream_id.unwrap_or((idx + 1) as i64);
        let num = sc.effective_number.round() as i64;
        let icon = if ch.logo_url_hint.is_some() {
            format!("{base_url}{}", engine.logos().signed_logo_path(&ch.id))
        } else {
            String::new()
        };
        let added = DateTime::parse_from_rfc3339(&ch.created_at)
            .map(|dt| dt.timestamp().to_string())
            .unwrap_or_else(|_| "0".into());
        let has_archive = if ch.catchup_days > 0 { 1 } else { 0 };
        items.push(json!({
            "num": num,
            "name": ch.name,
            "stream_type": "live",
            "stream_id": stream_id,
            "stream_icon": icon,
            "epg_channel_id": ch.epg_channel_id.clone().unwrap_or_else(|| ch.id.clone()),
            "added": added,
            "is_adult": if sc.group.as_ref().is_some_and(|g| g.is_adult) { "1" } else { "0" },
            "category_id": cat_id,
            "custom_sid": "",
            "tv_archive": has_archive,
            "direct_source": "",
            "tv_archive_duration": ch.catchup_days.max(0),
        }));
    }
    Json(Value::Array(items)).into_response()
}

async fn build_xc_epg_listings(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    stream_id_raw: Option<&str>,
    limit: usize,
    short_only: bool,
) -> Response {
    let Some(sid) = stream_id_raw.and_then(|s| s.trim().parse::<i64>().ok()) else {
        return Json(json!({ "epg_listings": [] })).into_response();
    };

    let channels = match load_scoped_channels(
        engine.db(),
        tok.profile_id.as_deref(),
        tok.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(_) => return Json(json!({ "epg_listings": [] })).into_response(),
    };

    let Some(scoped) = channels
        .into_iter()
        .find(|sc| sc.channel.xc_stream_id == Some(sid))
    else {
        return Json(json!({ "epg_listings": [] })).into_response();
    };

    let now_utc = Utc::now().timestamp();
    let window_start = if short_only {
        now_utc.saturating_sub(3600)
    } else {
        now_utc.saturating_sub(86_400)
    };
    let window_end = now_utc.saturating_add(7 * 86_400);

    let progs_map = resolve_programmes_for_channels(
        engine.db(),
        std::slice::from_ref(&scoped.channel),
        window_start,
        window_end,
        limit,
    )
    .await
    .unwrap_or_default();

    let ch = &scoped.channel;
    let epg_chan_id = ch.epg_channel_id.clone().unwrap_or_else(|| ch.id.clone());
    let listings: Vec<Value> = progs_map
        .get(&ch.id)
        .into_iter()
        .flatten()
        .filter(|p| !short_only || p.stop_utc >= now_utc)
        .take(limit)
        .map(|p| {
            let start_dt = Utc
                .timestamp_opt(p.start_utc, 0)
                .single()
                .unwrap_or_else(Utc::now);
            let stop_dt = Utc
                .timestamp_opt(p.stop_utc, 0)
                .single()
                .unwrap_or_else(Utc::now);
            let now_playing = if p.start_utc <= now_utc && p.stop_utc > now_utc {
                1
            } else {
                0
            };
            let title_b64 = BASE64_STD.encode(p.title.as_bytes());
            let desc_b64 = BASE64_STD.encode(p.description.as_deref().unwrap_or("").as_bytes());
            json!({
                "id": p.id.to_string(),
                "epg_id": epg_chan_id,
                "title": title_b64,
                "lang": "en",
                "start": start_dt.format("%Y-%m-%d %H:%M:%S").to_string(),
                "end": stop_dt.format("%Y-%m-%d %H:%M:%S").to_string(),
                "description": desc_b64,
                "channel_id": epg_chan_id,
                "start_timestamp": p.start_utc.to_string(),
                "stop_timestamp": p.stop_utc.to_string(),
                "now_playing": now_playing,
                "has_archive": if ch.catchup_days > 0 { 1 } else { 0 },
            })
        })
        .collect();

    Json(json!({ "epg_listings": listings })).into_response()
}

async fn build_xc_vod_categories(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    vod_kind: &str,
) -> Response {
    if !tok.allow_vod {
        return Json(Value::Array(Vec::new())).into_response();
    }
    let page = match engine
        .db()
        .list_livetv_vod_mappings(None, Some(vod_kind), 500, 0)
        .await
    {
        Ok(p) => p,
        Err(_) => return Json(Value::Array(Vec::new())).into_response(),
    };
    let mut cats: Vec<String> = page
        .items
        .into_iter()
        .filter(|m| m.enabled)
        .filter_map(|m| m.category_name)
        .filter(|c| tok.allow_adult_groups || !crate::curation::is_adult_group_name(c))
        .collect();
    cats.sort();
    cats.dedup();
    let arr: Vec<Value> = cats
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            json!({
                "category_id": (i + 1).to_string(),
                "category_name": name,
                "parent_id": 0,
            })
        })
        .collect();
    Json(Value::Array(arr)).into_response()
}

async fn build_xc_vod_streams(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    _category_id: Option<&str>,
) -> Response {
    if !tok.allow_vod {
        return Json(Value::Array(Vec::new())).into_response();
    }
    let page = match engine
        .db()
        .list_livetv_vod_mappings(None, Some("movie"), 500, 0)
        .await
    {
        Ok(p) => p,
        Err(_) => return Json(Value::Array(Vec::new())).into_response(),
    };
    let arr: Vec<Value> = page
        .items
        .into_iter()
        .filter(|m| {
            m.enabled
                && (tok.allow_adult_groups
                    || !m
                        .category_name
                        .as_deref()
                        .is_some_and(crate::curation::is_adult_group_name))
        })
        .enumerate()
        .map(|(i, m)| {
            let sid = m.external_id.parse::<i64>().unwrap_or((i + 1) as i64);
            json!({
                "num": (i + 1) as i64,
                "name": m.title,
                "stream_type": "movie",
                "stream_id": sid,
                "container_extension": m.container_ext.unwrap_or_else(|| "mp4".into()),
                "category_id": "1",
                "tmdb": m.tmdb_id,
            })
        })
        .collect();
    Json(Value::Array(arr)).into_response()
}

async fn build_xc_vod_info(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    vod_id: Option<&str>,
) -> Response {
    if !tok.allow_vod {
        return Json(json!({})).into_response();
    }
    let Some(vid) = vod_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Json(json!({})).into_response();
    };
    let page = match engine
        .db()
        .list_livetv_vod_mappings(None, Some("movie"), 500, 0)
        .await
    {
        Ok(p) => p,
        Err(_) => return Json(json!({})).into_response(),
    };
    let Some(m) = page.items.into_iter().find(|m| m.external_id == vid) else {
        return Json(json!({})).into_response();
    };
    Json(json!({
        "info": {
            "name": m.title,
            "tmdb_id": m.tmdb_id,
        },
        "movie_data": {
            "stream_id": m.external_id.parse::<i64>().unwrap_or(0),
            "name": m.title,
            "container_extension": m.container_ext.unwrap_or_else(|| "mp4".into()),
        }
    }))
    .into_response()
}

async fn build_xc_series_list(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    _category_id: Option<&str>,
) -> Response {
    if !tok.allow_vod {
        return Json(Value::Array(Vec::new())).into_response();
    }
    let page = match engine
        .db()
        .list_livetv_vod_mappings(None, Some("series"), 500, 0)
        .await
    {
        Ok(p) => p,
        Err(_) => return Json(Value::Array(Vec::new())).into_response(),
    };
    let arr: Vec<Value> = page
        .items
        .into_iter()
        .filter(|m| {
            m.enabled
                && (tok.allow_adult_groups
                    || !m
                        .category_name
                        .as_deref()
                        .is_some_and(crate::curation::is_adult_group_name))
        })
        .enumerate()
        .map(|(i, m)| {
            let sid = m.external_id.parse::<i64>().unwrap_or((i + 1) as i64);
            json!({
                "num": (i + 1) as i64,
                "name": m.title,
                "series_id": sid,
                "category_id": "1",
                "tmdb": m.tmdb_id,
            })
        })
        .collect();
    Json(Value::Array(arr)).into_response()
}

async fn build_xc_series_info(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    series_id: Option<&str>,
) -> Response {
    if !tok.allow_vod {
        return Json(json!({})).into_response();
    }
    let Some(sid) = series_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Json(json!({})).into_response();
    };
    let page = match engine
        .db()
        .list_livetv_vod_mappings(None, Some("series"), 500, 0)
        .await
    {
        Ok(p) => p,
        Err(_) => return Json(json!({})).into_response(),
    };
    let Some(m) = page.items.into_iter().find(|m| m.external_id == sid) else {
        return Json(json!({})).into_response();
    };
    Json(json!({
        "info": {
            "name": m.title,
            "tmdb_id": m.tmdb_id,
        },
        "seasons": [],
        "episodes": {},
    }))
    .into_response()
}

async fn xc_get_m3u(
    State(engine): State<LiveTvEngine>,
    Query(params): Query<XcQueryParams>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if !engine.config().xc_enabled {
        return (StatusCode::NOT_FOUND, "Xtream Codes API disabled").into_response();
    }
    let user = params.username.as_deref().unwrap_or("");
    let pass = params.password.as_deref().unwrap_or("");
    let peer_ip = extract_peer_ip(&ext);

    let tok = match authenticate_xc_credentials(
        engine.db(),
        engine.vault(),
        user,
        pass,
        ClientProtocolScope::Xc,
        peer_ip,
    )
    .await
    {
        Ok(Some(t)) => t,
        _ => return (StatusCode::UNAUTHORIZED, "unauthorized").into_response(),
    };

    let channels = match load_scoped_channels(
        engine.db(),
        tok.profile_id.as_deref(),
        tok.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let base_url = normalize_base_url(engine.config().hdhr_base_url.as_deref(), &headers);
    let out_ext = params
        .output
        .as_deref()
        .filter(|o| matches!(*o, "ts" | "m3u8"))
        .unwrap_or("ts");
    let mut out = String::from("#EXTM3U\n");
    for (idx, sc) in channels.iter().enumerate() {
        let ch = &sc.channel;
        let sid = ch.xc_stream_id.unwrap_or((idx + 1) as i64);
        let group = sc
            .group
            .as_ref()
            .map(|g| g.name.as_str())
            .unwrap_or("Live TV");
        let tvg_id = ch.epg_channel_id.as_deref().unwrap_or(&ch.id);
        let logo_attr = if ch.logo_url_hint.is_some() {
            format!(
                " tvg-logo=\"{base_url}{}\"",
                engine.logos().signed_logo_path(&ch.id)
            )
        } else {
            String::new()
        };
        out.push_str(&format!(
            "#EXTINF:-1 tvg-id=\"{}\" tvg-name=\"{}\" tvg-chno=\"{}\"{logo_attr} group-title=\"{}\",{}\n\
             {base_url}/xc/live/{user}/{pass}/{sid}.{out_ext}\n",
            escape_m3u_attr(tvg_id),
            escape_m3u_attr(&ch.name),
            format_channel_number(sc.effective_number),
            escape_m3u_attr(group),
            ch.name,
        ));
    }

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "audio/x-mpegurl; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        out,
    )
        .into_response()
}

async fn xc_xmltv(
    State(engine): State<LiveTvEngine>,
    Query(params): Query<XcQueryParams>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if !engine.config().xc_enabled {
        return (StatusCode::NOT_FOUND, "Xtream Codes API disabled").into_response();
    }
    let user = params.username.as_deref().unwrap_or("");
    let pass = params.password.as_deref().unwrap_or("");
    let peer_ip = extract_peer_ip(&ext);

    let tok = match authenticate_xc_credentials(
        engine.db(),
        engine.vault(),
        user,
        pass,
        ClientProtocolScope::Xc,
        peer_ip,
    )
    .await
    {
        Ok(Some(t)) => t,
        _ => return (StatusCode::UNAUTHORIZED, "unauthorized").into_response(),
    };

    let channels = match load_scoped_channels(
        engine.db(),
        tok.profile_id.as_deref(),
        tok.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let base_url = normalize_base_url(engine.config().hdhr_base_url.as_deref(), &headers);
    let xml = match render_xmltv_for_channels(&engine, &base_url, &channels).await {
        Ok(x) => x,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let wants_gzip = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.to_ascii_lowercase().contains("gzip"));

    if wants_gzip {
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        if enc.write_all(xml.as_bytes()).is_ok() {
            if let Ok(bytes) = enc.finish() {
                return (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, "application/xml; charset=utf-8"),
                        (header::CONTENT_ENCODING, "gzip"),
                        (header::CACHE_CONTROL, "no-store"),
                    ],
                    bytes,
                )
                    .into_response();
            }
        }
    }

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/xml; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        xml,
    )
        .into_response()
}

async fn xc_live_stream(
    State(engine): State<LiveTvEngine>,
    AxumPath((username, password, stream_id_raw)): AxumPath<(String, String, String)>,
    method: Method,
    ext: Extensions,
) -> Response {
    if !engine.config().xc_enabled {
        return (StatusCode::NOT_FOUND, "Xtream Codes API disabled").into_response();
    }
    let peer_ip = extract_peer_ip(&ext);
    let tok = match authenticate_xc_credentials(
        engine.db(),
        engine.vault(),
        &username,
        &password,
        ClientProtocolScope::Xc,
        peer_ip,
    )
    .await
    {
        Ok(Some(t)) => t,
        _ => return (StatusCode::UNAUTHORIZED, "unauthorized").into_response(),
    };

    let clean_id = stream_id_raw
        .split('.')
        .next()
        .unwrap_or(&stream_id_raw)
        .trim();
    let Ok(xc_id) = clean_id.parse::<i64>() else {
        return (StatusCode::BAD_REQUEST, "invalid stream_id").into_response();
    };

    let channels = match load_scoped_channels(
        engine.db(),
        tok.profile_id.as_deref(),
        tok.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let Some(scoped) = channels
        .into_iter()
        .find(|sc| sc.channel.xc_stream_id == Some(xc_id))
    else {
        return (StatusCode::NOT_FOUND, "channel not found").into_response();
    };

    if method == Method::HEAD {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::OK;
        set_live_stream_headers(resp.headers_mut());
        return resp;
    }

    let channel_profile = if let Some(pid) = tok.profile_id.as_deref() {
        engine
            .db()
            .get_livetv_channel_profile(pid)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    let stream_profile = match resolve_effective_stream_profile(
        engine.db(),
        &scoped.channel,
        Some(&tok),
        channel_profile.as_ref(),
    )
    .await
    {
        Ok(p) => p,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let meta = ClientConnectMeta {
        token_id: Some(tok.id.clone()),
        client_name: tok.name.clone(),
        client_ip: peer_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "unknown".into()),
        protocol: "xc".into(),
        max_concurrent_streams: u32::try_from(tok.max_concurrent_streams.max(1)).unwrap_or(2),
        is_admin: false,
    };

    match engine
        .hub()
        .subscribe_channel(&scoped.channel, &stream_profile, meta)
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
        Err(monarr_core::MonarrError::RateLimited { retry_after_ms }) => (
            StatusCode::TOO_MANY_REQUESTS,
            format!("rate limited; retry after {retry_after_ms}ms"),
        )
            .into_response(),
        Err(monarr_core::MonarrError::Policy(msg)) => {
            (StatusCode::SERVICE_UNAVAILABLE, msg).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    }
}

async fn xc_vod_movie_stream(
    State(engine): State<LiveTvEngine>,
    AxumPath((username, password, stream_id_raw)): AxumPath<(String, String, String)>,
    ext: Extensions,
) -> Response {
    proxy_xc_vod(engine, &username, &password, &stream_id_raw, "movie", ext).await
}

async fn xc_vod_series_stream(
    State(engine): State<LiveTvEngine>,
    AxumPath((username, password, stream_id_raw)): AxumPath<(String, String, String)>,
    ext: Extensions,
) -> Response {
    proxy_xc_vod(engine, &username, &password, &stream_id_raw, "series", ext).await
}

async fn proxy_xc_vod(
    engine: LiveTvEngine,
    username: &str,
    password: &str,
    stream_id_raw: &str,
    vod_kind: &str,
    ext: Extensions,
) -> Response {
    if !engine.config().xc_enabled {
        return (StatusCode::NOT_FOUND, "Xtream Codes API disabled").into_response();
    }
    let peer_ip = extract_peer_ip(&ext);
    let Ok(Some(tok)) = authenticate_xc_credentials(
        engine.db(),
        engine.vault(),
        username,
        password,
        ClientProtocolScope::Vod,
        peer_ip,
    )
    .await
    else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    if !tok.allow_vod {
        return (
            StatusCode::FORBIDDEN,
            "VOD access not permitted for this token",
        )
            .into_response();
    }

    let (clean_id, req_ext) = match stream_id_raw.rsplit_once('.') {
        Some((id, e)) => (id, Some(e)),
        None => (stream_id_raw, None),
    };

    let page = match engine
        .db()
        .list_livetv_vod_mappings(None, Some(vod_kind), 500, 0)
        .await
    {
        Ok(p) => p,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let Some(mapping) = page
        .items
        .into_iter()
        .find(|m| m.enabled && m.external_id == clean_id)
    else {
        return (StatusCode::NOT_FOUND, "VOD item not found").into_response();
    };
    if !tok.allow_adult_groups
        && mapping
            .category_name
            .as_deref()
            .is_some_and(crate::curation::is_adult_group_name)
    {
        return (StatusCode::NOT_FOUND, "VOD item not found").into_response();
    }

    let Some(source) = engine
        .db()
        .get_livetv_source(&mapping.source_id)
        .await
        .ok()
        .flatten()
    else {
        return (StatusCode::BAD_GATEWAY, "source missing").into_response();
    };
    let Some(vk) = source.vault_secret_key.as_deref() else {
        return (StatusCode::BAD_GATEWAY, "source credentials missing").into_response();
    };
    let Ok(Some(creds)) = load_source_secret(engine.db(), engine.vault(), vk).await else {
        return (StatusCode::BAD_GATEWAY, "source credentials unreadable").into_response();
    };
    let Ok(upstream_url) = build_xc_stream_url(
        &creds,
        vod_kind,
        &mapping.external_id,
        req_ext.or(mapping.container_ext.as_deref()),
    ) else {
        return (StatusCode::BAD_GATEWAY, "invalid VOD upstream url").into_response();
    };

    proxy_passthrough_http(
        engine.http(),
        upstream_url.as_str(),
        source.allow_private_ip,
    )
    .await
}

async fn xc_timeshift_stream(
    State(engine): State<LiveTvEngine>,
    AxumPath((username, password, duration, start, stream_id_raw)): AxumPath<(
        String,
        String,
        String,
        String,
        String,
    )>,
    ext: Extensions,
) -> Response {
    if !engine.config().xc_enabled {
        return (StatusCode::NOT_FOUND, "Xtream Codes API disabled").into_response();
    }
    let peer_ip = extract_peer_ip(&ext);
    let Ok(Some(tok)) = authenticate_xc_credentials(
        engine.db(),
        engine.vault(),
        &username,
        &password,
        ClientProtocolScope::Xc,
        peer_ip,
    )
    .await
    else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };

    let clean_id = stream_id_raw
        .split('.')
        .next()
        .unwrap_or(&stream_id_raw)
        .trim();
    let Ok(xc_id) = clean_id.parse::<i64>() else {
        return (StatusCode::BAD_REQUEST, "invalid stream_id").into_response();
    };

    let channels = match load_scoped_channels(
        engine.db(),
        tok.profile_id.as_deref(),
        tok.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let Some(scoped) = channels
        .into_iter()
        .find(|sc| sc.channel.xc_stream_id == Some(xc_id))
    else {
        return (StatusCode::NOT_FOUND, "channel not found").into_response();
    };
    let ch = &scoped.channel;
    if ch.catchup_days <= 0 {
        return (StatusCode::NOT_FOUND, "catchup not enabled for channel").into_response();
    }

    let bound = engine
        .db()
        .list_livetv_channel_bound_streams(&ch.id)
        .await
        .unwrap_or_default();
    let Some(primary) = bound.first() else {
        return (StatusCode::NOT_FOUND, "no upstream stream bound").into_response();
    };
    let Some(source) = engine
        .db()
        .get_livetv_source(&primary.stream.source_id)
        .await
        .ok()
        .flatten()
    else {
        return (StatusCode::BAD_GATEWAY, "source not found").into_response();
    };

    // Expand catchup_source_template or construct upstream XC timeshift URL.
    let target_url = if let Some(tpl) = ch
        .catchup_source_template
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        expand_catchup_template(tpl, &start, &duration)
    } else if source.kind.eq_ignore_ascii_case("xtream") {
        let Some(vk) = source.vault_secret_key.as_deref() else {
            return (StatusCode::BAD_GATEWAY, "source credentials missing").into_response();
        };
        let Ok(Some(creds)) = load_source_secret(engine.db(), engine.vault(), vk).await else {
            return (StatusCode::BAD_GATEWAY, "source credentials unreadable").into_response();
        };
        let base = creds
            .server_url
            .as_deref()
            .unwrap_or("")
            .trim_end_matches('/');
        let u = creds.username.as_deref().unwrap_or("");
        let p = creds.password.as_deref().unwrap_or("");
        format!(
            "{base}/timeshift/{u}/{p}/{duration}/{start}/{}.ts",
            primary.stream.external_id
        )
    } else {
        return (
            StatusCode::NOT_FOUND,
            "no catchup source template configured",
        )
            .into_response();
    };

    proxy_passthrough_http(engine.http(), &target_url, source.allow_private_ip).await
}

/// Expand catch-up URL template tokens (`{utc}`, `{start}`, `{duration}`, `{Y}`, `{m}`, `{d}`, `{H}`, `{M}`).
pub fn expand_catchup_template(template: &str, start: &str, duration: &str) -> String {
    let parsed_ts = start
        .parse::<i64>()
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(start, "%Y-%m-%d:%H-%M")
                .ok()
                .map(|ndt| Utc.from_utc_datetime(&ndt).timestamp())
        })
        .unwrap_or_else(|| Utc::now().timestamp());
    let dt = Utc
        .timestamp_opt(parsed_ts, 0)
        .single()
        .unwrap_or_else(Utc::now);

    template
        .replace("{utc}", &parsed_ts.to_string())
        .replace("{start}", start)
        .replace("{duration}", duration)
        .replace("{Y}", &dt.format("%Y").to_string())
        .replace("{m}", &dt.format("%m").to_string())
        .replace("{d}", &dt.format("%d").to_string())
        .replace("{H}", &dt.format("%H").to_string())
        .replace("{M}", &dt.format("%M").to_string())
}

async fn proxy_passthrough_http(
    http: &monarr_kernel::HttpClientPool,
    url: &str,
    allow_private: bool,
) -> Response {
    let resp = match send_with_ssrf_redirects(
        http,
        reqwest::Method::GET,
        url,
        allow_private,
        true,
        MAX_SSRF_REDIRECT_HOPS,
        |rb, _| rb,
    )
    .await
    {
        Ok(r) => r,
        Err(monarr_core::MonarrError::Policy(msg)) => {
            return (StatusCode::FORBIDDEN, msg).into_response();
        }
        Err(e) => return (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    };

    if !resp.status().is_success() {
        return (
            StatusCode::BAD_GATEWAY,
            format!("upstream returned HTTP {}", resp.status().as_u16()),
        )
            .into_response();
    }

    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("video/mp2t")
        .to_string();

    let stream = futures::stream::unfold(resp, |mut r| async move {
        match r.chunk().await {
            Ok(Some(bytes)) => Some((Ok::<_, std::io::Error>(bytes), r)),
            _ => None,
        }
    });
    let mut out = Response::new(Body::from_stream(stream));
    *out.status_mut() = StatusCode::OK;
    if let Ok(v) = HeaderValue::from_str(&ct) {
        out.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    out.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    out.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    out
}
