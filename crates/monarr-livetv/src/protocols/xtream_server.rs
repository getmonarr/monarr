use crate::ingest::xtream::{build_xc_stream_url, fetch_xc_series_info_json};
use crate::ingest::{encode_url_path_segment, load_source_secret, sanitize_container_ext};
use crate::playout::{
    resolve_epg_programmes_with_playout, try_open_playout_stream_response, PlayoutStreamOutput,
};
use crate::protocols::auth::{
    authenticate_xc_credentials, extract_peer_ip, format_channel_number, load_scoped_channels,
    normalize_base_url, resolve_effective_stream_profile, unauthorized_response,
    ClientProtocolScope, X_MONARR_AUTH_FAILED_HEADER,
};
use crate::protocols::hdhr::set_live_stream_headers;
use crate::protocols::m3u_out::{
    escape_m3u_attr, render_xmltv_for_channels, sanitize_m3u_text, sanitize_m3u_url,
};
use crate::proxy::ingest_pipe::add_source_headers;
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
use monarr_core::{MonarrError, Result};
use monarr_db::livetv::{decrypt_livetv_stream_url, LiveTvClientTokenRow, LiveTvVodMappingRow};
use monarr_kernel::{send_with_ssrf_redirects_with_policy, IpScopePolicy, MAX_SSRF_REDIRECT_HOPS};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::sync::Mutex;
use std::time::Duration;
use url::Url;

const VOD_LIST_PAGE_SIZE: usize = 2000;
/// Category ID for items whose provider gave no category; the others count from 1.
const UNCATEGORIZED_VOD_ID: &str = "0";
const MAX_INDEXED_SERIES: usize = 256;

/// Container extension by episode ID.
type Episodes = HashMap<String, Option<String>>;

/// Episode IDs and container formats of the series whose details clients opened last.
///
/// Episodes have no rows of their own, and an episode ID alone does not say which series it
/// belongs to, or therefore who may watch it.
#[derive(Default)]
pub(crate) struct XcEpisodeIndex {
    /// By series mapping ID, newest first.
    series: Mutex<VecDeque<(String, Episodes)>>,
}

impl XcEpisodeIndex {
    pub(crate) fn remember(&self, mapping_id: &str, series_info: &Value) {
        let episodes: Episodes = crate::vod::normalize_episodes(series_info.get("episodes"))
            .into_values()
            .flatten()
            .filter_map(|ep| {
                let ext = ep
                    .get("container_extension")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Some((ep.get("id")?.as_str()?.to_string(), ext))
            })
            .collect();
        let mut series = self.series.lock().unwrap_or_else(|e| e.into_inner());
        series.retain(|(id, _)| id != mapping_id);
        series.push_front((mapping_id.to_string(), episodes));
        series.truncate(MAX_INDEXED_SERIES);
    }

    /// Series mappings that list this episode, with its container extension, newest first.
    fn parents_of(&self, episode_id: &str) -> Vec<(String, Option<String>)> {
        let series = self.series.lock().unwrap_or_else(|e| e.into_inner());
        series
            .iter()
            .filter_map(|(id, episodes)| Some((id.clone(), episodes.get(episode_id)?.clone())))
            .collect()
    }
}

fn may_access_vod_item(tok: &LiveTvClientTokenRow, item: &LiveTvVodMappingRow) -> bool {
    item.enabled
        && (tok.allow_adult_groups
            || !item
                .category_name
                .as_deref()
                .is_some_and(crate::curation::is_adult_group_name))
}

async fn find_xc_vod_item(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    vod_kind: &str,
    external_id: &str,
) -> Result<Option<LiveTvVodMappingRow>> {
    Ok(engine
        .db()
        .list_livetv_vod_mappings_by_external_id(vod_kind, external_id)
        .await?
        .into_iter()
        .find(|m| may_access_vod_item(tok, m)))
}

/// The series an episode belongs to, if this token may watch that series, and the episode's
/// container extension.
async fn find_xc_episode_parent(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    episode_id: &str,
) -> Result<Option<(LiveTvVodMappingRow, Option<String>)>> {
    for (mapping_id, ext) in engine.xc_episodes().parents_of(episode_id) {
        if let Some(m) = engine.db().get_livetv_vod_mapping(&mapping_id).await? {
            if may_access_vod_item(tok, &m) {
                return Ok(Some((m, ext)));
            }
        }
    }
    Ok(None)
}

fn effective_xc_stream_id(ch: &monarr_db::livetv::LiveTvChannelRow) -> i64 {
    if let Some(id) = ch.xc_stream_id {
        return id;
    }
    let mut h = Sha256::new();
    h.update(b"monarr-xc-stream-id-v1:");
    h.update(ch.id.as_bytes());
    let digest = h.finalize();
    let val = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) & 0x7fff_ffff;
    (val.max(1)) as i64
}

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
            get(xc_vod_movie_stream).head(xc_vod_movie_stream),
        )
        .route(
            "/xc/series/{username}/{password}/{stream_id}",
            get(xc_vod_series_stream).head(xc_vod_series_stream),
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
            build_xc_vod_list(&engine, &tok, "movie", params.category_id.as_deref()).await
        }
        Some("get_vod_info") => build_xc_vod_info(&engine, &tok, params.vod_id.as_deref()).await,
        Some("get_series_categories") => build_xc_vod_categories(&engine, &tok, "series").await,
        Some("get_series") => {
            build_xc_vod_list(&engine, &tok, "series", params.category_id.as_deref()).await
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
            "allowed_output_formats": ["ts"],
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
    let channels = match load_scoped_channels(
        engine.db(),
        tok.profile_id.as_deref(),
        tok.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                monarr_kernel::redact_error(&e),
            )
                .into_response()
        }
    };

    let mut seen = std::collections::BTreeMap::<i64, String>::new();
    for sc in channels {
        if let Some(g) = sc.group {
            if !tok.allow_adult_groups && g.is_adult {
                continue;
            }
            let cid = g.xc_category_id.unwrap_or(0);
            seen.entry(cid).or_insert(g.name);
        }
    }

    let items: Vec<Value> = seen
        .into_iter()
        .map(|(cid, name)| {
            json!({
                "category_id": cid.to_string(),
                "category_name": name,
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
    for sc in channels {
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
        let stream_id = effective_xc_stream_id(&ch);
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
        .find(|sc| effective_xc_stream_id(&sc.channel) == sid)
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

    let (progs_map, _) = resolve_epg_programmes_with_playout(
        engine,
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

/// Category names this token may see. A category's ID is its position in this list plus one.
async fn xc_vod_category_names(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    vod_kind: &str,
) -> Result<Vec<String>> {
    let mut names: Vec<String> = engine
        .db()
        .list_livetv_vod_categories(None, Some(vod_kind))
        .await?
        .into_iter()
        .map(|c| c.category_name)
        .filter(|c| tok.allow_adult_groups || !crate::curation::is_adult_group_name(c))
        .collect();
    names.sort();
    Ok(names)
}

async fn build_xc_vod_categories(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    vod_kind: &str,
) -> Response {
    if !tok.allow_vod {
        return Json(Value::Array(Vec::new())).into_response();
    }
    let Ok(names) = xc_vod_category_names(engine, tok, vod_kind).await else {
        return Json(Value::Array(Vec::new())).into_response();
    };
    let mut arr: Vec<Value> = names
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
    let has_uncategorized = engine
        .db()
        .list_enabled_livetv_vod_items(vod_kind, Some(None), None, 1)
        .await
        .is_ok_and(|items| !items.is_empty());
    if has_uncategorized {
        arr.push(json!({
            "category_id": UNCATEGORIZED_VOD_ID,
            "category_name": "Uncategorized",
            "parent_id": 0,
        }));
    }
    Json(Value::Array(arr)).into_response()
}

/// The `get_vod_streams` / `get_series` listing: every item, or one category of it.
async fn build_xc_vod_list(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    vod_kind: &str,
    category_id: Option<&str>,
) -> Response {
    if !tok.allow_vod {
        return Json(Value::Array(Vec::new())).into_response();
    }
    match render_xc_vod_list(engine, tok, vod_kind, category_id).await {
        Ok(body) => (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            body,
        )
            .into_response(),
        Err(_) => Json(Value::Array(Vec::new())).into_response(),
    }
}

/// Written page by page: a catalogue can hold several hundred thousand items.
async fn render_xc_vod_list(
    engine: &LiveTvEngine,
    tok: &LiveTvClientTokenRow,
    vod_kind: &str,
    category_id: Option<&str>,
) -> Result<Vec<u8>> {
    let names = xc_vod_category_names(engine, tok, vod_kind).await?;
    let category = match category_id.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(UNCATEGORIZED_VOD_ID) => Some(None),
        Some(id) => {
            let name = id
                .parse::<usize>()
                .ok()
                .and_then(|n| names.get(n.checked_sub(1)?));
            match name {
                Some(name) => Some(Some(name.as_str())),
                None => return Ok(b"[]".to_vec()),
            }
        }
    };
    let ids: HashMap<&str, String> = names
        .iter()
        .enumerate()
        .map(|(i, name)| (name.as_str(), (i + 1).to_string()))
        .collect();

    let mut body = vec![b'['];
    let mut num = 0i64;
    let mut after = None;
    loop {
        let mut page = engine
            .db()
            .list_enabled_livetv_vod_items(vod_kind, category, after.as_ref(), VOD_LIST_PAGE_SIZE)
            .await?;
        for m in &page {
            let cat_id = match m.category_name.as_deref().filter(|c| !c.trim().is_empty()) {
                None => UNCATEGORIZED_VOD_ID,
                Some(name) => match ids.get(name) {
                    Some(id) => id.as_str(),
                    // Hidden from this token.
                    None => continue,
                },
            };
            num += 1;
            let sid = m.external_id.parse::<i64>().unwrap_or(num);
            let item = if vod_kind == "series" {
                json!({
                    "num": num,
                    "name": m.title,
                    "series_id": sid,
                    "category_id": cat_id,
                    "tmdb": m.tmdb_id,
                })
            } else {
                json!({
                    "num": num,
                    "name": m.title,
                    "stream_type": "movie",
                    "stream_id": sid,
                    "container_extension": m.container_ext.as_deref().unwrap_or("mp4"),
                    "category_id": cat_id,
                    "tmdb": m.tmdb_id,
                })
            };
            if num > 1 {
                body.push(b',');
            }
            serde_json::to_writer(&mut body, &item)
                .map_err(|e| MonarrError::Internal(e.to_string()))?;
        }
        if page.len() < VOD_LIST_PAGE_SIZE {
            break;
        }
        after = page.pop();
    }
    body.push(b']');
    Ok(body)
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
    let Ok(Some(m)) = find_xc_vod_item(engine, tok, "movie", vid).await else {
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
    let Ok(Some(m)) = find_xc_vod_item(engine, tok, "series", sid).await else {
        return Json(json!({})).into_response();
    };
    if let Ok(Some(source)) = engine.db().get_livetv_source(&m.source_id).await {
        if source.enabled && source.kind.eq_ignore_ascii_case("xtream") {
            if let Some(vk) = source.vault_secret_key.as_deref() {
                if let Ok(Some(creds)) = load_source_secret(engine.db(), engine.vault(), vk).await {
                    if let Ok(val) =
                        fetch_xc_series_info_json(engine.http(), &source, &creds, &m.external_id)
                            .await
                    {
                        engine.xc_episodes().remember(&m.id, &val);
                        return Json(val).into_response();
                    }
                }
            }
        }
    }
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
        _ => return unauthorized_response("unauthorized"),
    };

    let channels = match load_scoped_channels(
        engine.db(),
        tok.profile_id.as_deref(),
        tok.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                monarr_kernel::redact_error(&e),
            )
                .into_response()
        }
    };

    let base_url = sanitize_m3u_url(&normalize_base_url(
        engine.config().hdhr_base_url.as_deref(),
        &headers,
    ));
    let out_ext = "ts";
    let enc_user = encode_url_path_segment(user);
    let enc_pass = encode_url_path_segment(pass);
    let mut out = String::from("#EXTM3U\n");
    for sc in &channels {
        let ch = &sc.channel;
        let sid = effective_xc_stream_id(ch);
        let group = sc
            .group
            .as_ref()
            .map(|g| g.name.as_str())
            .unwrap_or("Live TV");
        let tvg_id = &ch.id;
        let logo_attr = if ch.logo_url_hint.is_some() {
            format!(
                " tvg-logo=\"{}{}\"",
                escape_m3u_attr(&base_url),
                escape_m3u_attr(&sanitize_m3u_url(&engine.logos().signed_logo_path(&ch.id)))
            )
        } else {
            String::new()
        };
        out.push_str(&format!(
            "#EXTINF:-1 tvg-id=\"{}\" tvg-name=\"{}\" tvg-chno=\"{}\"{logo_attr} group-title=\"{}\",{}\n\
             {base_url}/xc/live/{enc_user}/{enc_pass}/{sid}.{out_ext}\n",
            escape_m3u_attr(tvg_id),
            escape_m3u_attr(&ch.name),
            format_channel_number(sc.effective_number),
            escape_m3u_attr(group),
            sanitize_m3u_text(&ch.name),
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
        _ => return unauthorized_response("unauthorized"),
    };

    let channels = match load_scoped_channels(
        engine.db(),
        tok.profile_id.as_deref(),
        tok.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                monarr_kernel::redact_error(&e),
            )
                .into_response()
        }
    };

    let base_url = normalize_base_url(engine.config().hdhr_base_url.as_deref(), &headers);
    let xml = match render_xmltv_for_channels(&engine, &base_url, &channels).await {
        Ok(x) => x,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                monarr_kernel::redact_error(&e),
            )
                .into_response()
        }
    };

    let wants_gzip = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.to_ascii_lowercase().contains("gzip"));

    if wants_gzip {
        let xml_bytes = xml.into_bytes();
        let compressed = tokio::task::spawn_blocking(move || {
            let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
            enc.write_all(&xml_bytes)?;
            enc.finish()
        })
        .await;
        match compressed {
            Ok(Ok(bytes)) => {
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
            _ => {
                return (StatusCode::INTERNAL_SERVER_ERROR, "gzip encode failed").into_response();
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
        _ => return unauthorized_response("unauthorized"),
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
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                monarr_kernel::redact_error(&e),
            )
                .into_response()
        }
    };

    let Some(scoped) = channels
        .into_iter()
        .find(|sc| effective_xc_stream_id(&sc.channel) == xc_id)
    else {
        return (StatusCode::NOT_FOUND, "channel not found").into_response();
    };

    if let Some(resp) = try_open_playout_stream_response(
        &engine,
        &scoped.channel,
        PlayoutStreamOutput::MpegTs,
        method == Method::HEAD,
    )
    .await
    {
        return resp;
    }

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
        requested_session_id: None,
        owner_key: Some(format!("tok:{}", tok.id)),
        priority: 0,
    };

    let ready_timeout =
        Duration::from_secs(stream_profile.startup_timeout_secs.clamp(2, 60) as u64);
    match engine
        .hub()
        .subscribe_channel_ready(&scoped.channel, &stream_profile, meta, ready_timeout)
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
            resp
        }
        Err(monarr_core::MonarrError::Policy(msg)) => {
            (StatusCode::SERVICE_UNAVAILABLE, msg).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, monarr_kernel::redact_error(&e)).into_response(),
    }
}

async fn xc_vod_movie_stream(
    State(engine): State<LiveTvEngine>,
    AxumPath((username, password, stream_id_raw)): AxumPath<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    proxy_xc_vod(
        engine,
        &username,
        &password,
        &stream_id_raw,
        "movie",
        method,
        headers,
        ext,
    )
    .await
}

async fn xc_vod_series_stream(
    State(engine): State<LiveTvEngine>,
    AxumPath((username, password, stream_id_raw)): AxumPath<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    proxy_xc_vod(
        engine,
        &username,
        &password,
        &stream_id_raw,
        "series",
        method,
        headers,
        ext,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn proxy_xc_vod(
    engine: LiveTvEngine,
    username: &str,
    password: &str,
    stream_id_raw: &str,
    vod_kind: &str,
    method: Method,
    headers: HeaderMap,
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
        ClientProtocolScope::Xc,
        peer_ip,
    )
    .await
    else {
        return unauthorized_response("unauthorized");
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

    // Clients play a series by episode ID; access is decided by the series it belongs to.
    let found = if vod_kind == "series" {
        find_xc_episode_parent(&engine, &tok, clean_id).await
    } else {
        find_xc_vod_item(&engine, &tok, vod_kind, clean_id)
            .await
            .map(|m| m.map(|m| (m, None)))
    };
    let (mapping, episode_ext) = match found {
        Ok(Some(found)) => found,
        Ok(None) => return (StatusCode::NOT_FOUND, "VOD item not found").into_response(),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                monarr_kernel::redact_error(&e),
            )
                .into_response()
        }
    };

    let Some(source) = engine
        .db()
        .get_livetv_source(&mapping.source_id)
        .await
        .ok()
        .flatten()
    else {
        return (StatusCode::BAD_GATEWAY, "source missing").into_response();
    };
    if !source.enabled {
        return (StatusCode::SERVICE_UNAVAILABLE, "source is disabled").into_response();
    }
    let Some(vk) = source.vault_secret_key.as_deref() else {
        return (StatusCode::BAD_GATEWAY, "source credentials missing").into_response();
    };
    let Ok(Some(creds)) = load_source_secret(engine.db(), engine.vault(), vk).await else {
        return (StatusCode::BAD_GATEWAY, "source credentials unreadable").into_response();
    };
    let safe_ext = sanitize_container_ext(
        req_ext
            .or(episode_ext.as_deref())
            .or(mapping.container_ext.as_deref()),
        "mp4",
    );
    let Ok(upstream_url) = build_xc_stream_url(&creds, vod_kind, clean_id, Some(&safe_ext)) else {
        return (StatusCode::BAD_GATEWAY, "invalid VOD upstream url").into_response();
    };

    if method == Method::HEAD {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::OK;
        resp.headers_mut()
            .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return resp;
    }

    let range_hdr = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| s.starts_with("bytes=") && s.len() <= 64)
        .map(str::to_string);

    let client = ClientConnectMeta {
        token_id: Some(tok.id.clone()),
        client_name: tok.name.clone(),
        client_ip: peer_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "unknown".into()),
        protocol: format!("xc-{vod_kind}"),
        max_concurrent_streams: u32::try_from(tok.max_concurrent_streams.max(1)).unwrap_or(2),
        is_admin: false,
        requested_session_id: None,
        owner_key: Some(format!("tok:{}", tok.id)),
        priority: 0,
    };
    let channel_id = format!("vod:{vod_kind}:{clean_id}");
    proxy_passthrough_http(
        &engine,
        &source.id,
        usize::try_from(source.max_connections.max(1)).unwrap_or(1),
        &channel_id,
        &mapping.title,
        upstream_url.as_str(),
        source.allow_private_ip,
        source.user_agent.as_deref(),
        &creds.headers,
        range_hdr,
        client,
    )
    .await
}

fn validate_timeshift_duration(raw: &str) -> Result<u32> {
    if raw.is_empty() || raw.len() > 4 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(MonarrError::Parse("invalid timeshift duration".into()));
    }
    let mins: u32 = raw
        .parse()
        .map_err(|_| MonarrError::Parse("invalid timeshift duration".into()))?;
    if !(1..=1440).contains(&mins) {
        return Err(MonarrError::Parse(
            "timeshift duration out of range (1..=1440)".into(),
        ));
    }
    Ok(mins)
}

fn parse_timeshift_start(raw: &str) -> Result<DateTime<Utc>> {
    if (9..=11).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_digit()) {
        let ts: i64 = raw
            .parse()
            .map_err(|_| MonarrError::Parse("invalid timeshift unix timestamp".into()))?;
        return Utc
            .timestamp_opt(ts, 0)
            .single()
            .ok_or_else(|| MonarrError::Parse("timeshift timestamp out of range".into()));
    }

    let b = raw.as_bytes();
    let valid_shape = b.len() == 16
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[10] == b':'
        && b[11..13].iter().all(u8::is_ascii_digit)
        && b[13] == b'-'
        && b[14..16].iter().all(u8::is_ascii_digit);
    if !valid_shape {
        return Err(MonarrError::Parse(
            "invalid timeshift start format (expected unix secs or YYYY-MM-DD:HH-MM)".into(),
        ));
    }

    let ndt = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d:%H-%M")
        .map_err(|_| MonarrError::Parse("invalid timeshift calendar date/time".into()))?;
    Ok(Utc.from_utc_datetime(&ndt))
}

fn pct_encode_param(val: &str) -> String {
    url::form_urlencoded::byte_serialize(val.as_bytes()).collect()
}

async fn resolve_timeshift_source_origin(
    engine: &LiveTvEngine,
    source: &monarr_db::livetv::LiveTvSourceRow,
    stream: &monarr_db::livetv::LiveTvStreamRow,
) -> Option<url::Origin> {
    if let Some(vk) = source.vault_secret_key.as_deref() {
        if let Ok(Some(creds)) = load_source_secret(engine.db(), engine.vault(), vk).await {
            if let Some(base) = creds
                .server_url
                .as_deref()
                .or(creds.url.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Ok(u) = Url::parse(base) {
                    return Some(u.origin());
                }
            }
        }
    }
    if let (Some(ct), Some(nonce)) = (&stream.url_ciphertext, &stream.url_nonce) {
        if let Ok(secret) = decrypt_livetv_stream_url(engine.vault(), &stream.id, ct, nonce) {
            if let Ok(u) = Url::parse(monarr_core::SecretString::expose_secret(&secret)) {
                return Some(u.origin());
            }
        }
    }
    None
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
        return unauthorized_response("unauthorized");
    };

    if let Err(e) = validate_timeshift_duration(&duration) {
        return (StatusCode::BAD_REQUEST, e.to_string()).into_response();
    }
    if let Err(e) = parse_timeshift_start(&start) {
        return (StatusCode::BAD_REQUEST, e.to_string()).into_response();
    }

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
        .find(|sc| effective_xc_stream_id(&sc.channel) == xc_id)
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
    if !source.enabled {
        return (StatusCode::SERVICE_UNAVAILABLE, "source is disabled").into_response();
    }

    // Expand catchup_source_template or construct upstream XC timeshift URL.
    let target_url = if let Some(tpl) = ch
        .catchup_source_template
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match expand_catchup_template(tpl, &start, &duration) {
            Ok(u) => u,
            Err(MonarrError::Parse(msg)) => return (StatusCode::BAD_REQUEST, msg).into_response(),
            Err(MonarrError::Policy(msg)) => return (StatusCode::FORBIDDEN, msg).into_response(),
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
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
        let u = pct_encode_param(creds.username.as_deref().unwrap_or(""));
        let p = pct_encode_param(creds.password.as_deref().unwrap_or(""));
        let ext_id = pct_encode_param(&primary.stream.external_id);
        let dur_enc = pct_encode_param(&duration);
        let start_enc = pct_encode_param(&start);
        format!("{base}/timeshift/{u}/{p}/{dur_enc}/{start_enc}/{ext_id}.ts")
    } else {
        return (
            StatusCode::NOT_FOUND,
            "no catchup source template configured",
        )
            .into_response();
    };

    let Ok(target_parsed) = Url::parse(&target_url) else {
        return (StatusCode::BAD_REQUEST, "invalid expanded catchup URL").into_response();
    };
    let Some(expected_origin) =
        resolve_timeshift_source_origin(&engine, &source, &primary.stream).await
    else {
        return (
            StatusCode::BAD_GATEWAY,
            "cannot establish catchup source origin",
        )
            .into_response();
    };
    if target_parsed.origin() != expected_origin {
        return (StatusCode::FORBIDDEN, "catchup URL origin mismatch").into_response();
    }
    let source_headers = match source.vault_secret_key.as_deref() {
        Some(vk) => load_source_secret(engine.db(), engine.vault(), vk)
            .await
            .ok()
            .flatten()
            .map(|creds| creds.headers.clone())
            .unwrap_or_default(),
        None => HashMap::new(),
    };

    let client = ClientConnectMeta {
        token_id: Some(tok.id.clone()),
        client_name: tok.name.clone(),
        client_ip: peer_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "unknown".into()),
        protocol: "xc-timeshift".into(),
        max_concurrent_streams: u32::try_from(tok.max_concurrent_streams.max(1)).unwrap_or(2),
        is_admin: false,
        requested_session_id: None,
        owner_key: Some(format!("tok:{}", tok.id)),
        priority: 0,
    };
    proxy_passthrough_http(
        &engine,
        &source.id,
        usize::try_from(source.max_connections.max(1)).unwrap_or(1),
        &ch.id,
        &ch.name,
        &target_url,
        source.allow_private_ip,
        source.user_agent.as_deref(),
        &source_headers,
        None,
        client,
    )
    .await
}

/// Expand catch-up URL template tokens (`{utc}`, `{start}`, `{duration}`, `{Y}`, `{m}`, `{d}`, `{H}`, `{M}`),
/// validating `start`/`duration` strictly (no silent `Utc::now()` fallback), percent-encoding
/// interpolated values, and asserting the resulting URL preserves `template`'s origin.
pub fn expand_catchup_template(template: &str, start: &str, duration: &str) -> Result<String> {
    let dt = parse_timeshift_start(start)?;
    let _mins = validate_timeshift_duration(duration)?;
    let template_url = Url::parse(template.trim())
        .map_err(|_| MonarrError::Parse("invalid catchup URL template".into()))?;
    if !matches!(template_url.scheme(), "http" | "https") {
        return Err(MonarrError::Parse(
            "catchup template must use http or https".into(),
        ));
    }

    let utc_s = dt.timestamp().to_string();
    let y_s = dt.format("%Y").to_string();
    let m_s = dt.format("%m").to_string();
    let d_s = dt.format("%d").to_string();
    let h_s = dt.format("%H").to_string();
    let min_s = dt.format("%M").to_string();

    let expanded = template
        .trim()
        .replace("{utc}", &pct_encode_param(&utc_s))
        .replace("{start}", &pct_encode_param(start))
        .replace("{duration}", &pct_encode_param(duration))
        .replace("{Y}", &pct_encode_param(&y_s))
        .replace("{m}", &pct_encode_param(&m_s))
        .replace("{d}", &pct_encode_param(&d_s))
        .replace("{H}", &pct_encode_param(&h_s))
        .replace("{M}", &pct_encode_param(&min_s));

    let out_url = Url::parse(&expanded)
        .map_err(|_| MonarrError::Parse("expanded catchup URL is malformed".into()))?;
    if out_url.scheme() != template_url.scheme() || out_url.origin() != template_url.origin() {
        return Err(MonarrError::Policy(
            "expanded catchup URL origin mismatch".into(),
        ));
    }
    Ok(expanded)
}

#[allow(clippy::too_many_arguments)]
async fn proxy_passthrough_http(
    engine: &LiveTvEngine,
    source_id: &str,
    max_connections: usize,
    channel_id: &str,
    channel_name: &str,
    url: &str,
    allow_private: bool,
    user_agent: Option<&str>,
    source_headers: &HashMap<String, String>,
    range_hdr: Option<String>,
    client: ClientConnectMeta,
) -> Response {
    let guard = match engine
        .hub()
        .acquire_passthrough_guard(source_id, max_connections, channel_id, channel_name, client)
        .await
    {
        Ok(g) => g,
        Err(MonarrError::RateLimited { retry_after_ms }) => {
            let secs = (retry_after_ms / 1000).max(1);
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                format!("rate limited; retry after {retry_after_ms}ms"),
            )
                .into_response();
            if let Ok(hv) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, hv);
            }
            return resp;
        }
        Err(MonarrError::Policy(msg)) => {
            return (StatusCode::SERVICE_UNAVAILABLE, msg).into_response();
        }
        Err(MonarrError::Parse(msg)) => return (StatusCode::BAD_REQUEST, msg).into_response(),
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, monarr_kernel::redact_error(&e)).into_response()
        }
    };

    let policy = if allow_private {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let req_range = range_hdr.clone();
    let resp = match send_with_ssrf_redirects_with_policy(
        engine.http(),
        reqwest::Method::GET,
        url,
        policy,
        true,
        MAX_SSRF_REDIRECT_HOPS,
        move |rb, same_origin| {
            let mut rb = add_source_headers(rb, user_agent, source_headers, same_origin);
            if let Some(ref r) = req_range {
                rb = rb.header(reqwest::header::RANGE, r.as_str());
            }
            rb
        },
    )
    .await
    {
        Ok(r) => r,
        Err(MonarrError::Policy(msg)) => {
            return (StatusCode::FORBIDDEN, msg).into_response();
        }
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, monarr_kernel::redact_error(&e)).into_response()
        }
    };

    if !resp.status().is_success() && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return (
            StatusCode::BAD_GATEWAY,
            format!("upstream returned HTTP {}", resp.status().as_u16()),
        )
            .into_response();
    }

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
    let content_range = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let content_len = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let accept_ranges = resp
        .headers()
        .get(reqwest::header::ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("video/mp2t")
        .to_string();

    let stream = futures::stream::unfold((resp, guard), |(mut r, g)| async move {
        let kick = g.kick_token();
        tokio::select! {
            biased;
            _ = kick.cancelled() => None,
            chunk = tokio::time::timeout(Duration::from_secs(30), r.chunk()) => match chunk {
                Ok(Ok(Some(bytes))) => {
                    g.record_bytes(bytes.len() as u64);
                    Some((Ok::<_, std::io::Error>(bytes), (r, g)))
                }
                _ => None,
            }
        }
    });
    let mut out = Response::new(Body::from_stream(stream));
    *out.status_mut() = status;
    if let Ok(v) = HeaderValue::from_str(&ct) {
        out.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    if let Some(cr) = content_range {
        if let Ok(hv) = HeaderValue::from_str(&cr) {
            out.headers_mut().insert(header::CONTENT_RANGE, hv);
        }
    }
    if let Some(cl) = content_len {
        if let Ok(hv) = HeaderValue::from_str(&cl) {
            out.headers_mut().insert(header::CONTENT_LENGTH, hv);
        }
    }
    if let Some(ar) = accept_ranges {
        if let Ok(hv) = HeaderValue::from_str(&ar) {
            out.headers_mut().insert(header::ACCEPT_RANGES, hv);
        }
    }
    out.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    out.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    out
}
