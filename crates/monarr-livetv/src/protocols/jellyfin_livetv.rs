use crate::epg::resolve_programmes_for_channels;
use crate::protocols::auth::{format_channel_number, load_scoped_channels, normalize_base_url};
use crate::LiveTvEngine;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{TimeZone, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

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

async fn jf_livetv_info(State(engine): State<LiveTvEngine>) -> Response {
    let sources = engine.db().list_livetv_sources().await.unwrap_or_default();
    let enabled_sources = sources.iter().filter(|s| s.enabled).count();
    Json(json!({
        "Services": [{
            "Name": "Monarr LiveTV",
            "HomePageUrl": "https://monarr.local",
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
    Query(q): Query<JfChannelsQuery>,
) -> Response {
    let channels = match load_scoped_channels(engine.db(), None, false).await {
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
    Query(q): Query<JfProgramsQuery>,
) -> Response {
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
        &requested_ids,
        q.limit.unwrap_or(200).clamp(1, 1000),
    )
    .await
}

async fn jf_livetv_programs_post(
    State(engine): State<LiveTvEngine>,
    Json(body): Json<Value>,
) -> Response {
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
    render_jf_programs(&engine, &requested_ids, limit).await
}

async fn render_jf_programs(
    engine: &LiveTvEngine,
    requested_ids: &[String],
    limit: usize,
) -> Response {
    let all_scoped = match load_scoped_channels(engine.db(), None, false).await {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let filtered: Vec<_> = all_scoped
        .into_iter()
        .map(|sc| sc.channel)
        .filter(|ch| requested_ids.is_empty() || requested_ids.iter().any(|id| id == &ch.id))
        .collect();

    let now_utc = Utc::now().timestamp();
    let progs_map = match resolve_programmes_for_channels(
        engine.db(),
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
    Json(body): Json<Value>,
) -> Response {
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

    let Some(ch) = engine
        .db()
        .get_livetv_channel(channel_id)
        .await
        .ok()
        .flatten()
    else {
        return (StatusCode::NOT_FOUND, "channel not found").into_response();
    };

    let base_url = normalize_base_url(engine.config().hdhr_base_url.as_deref(), &headers);
    let live_stream_id = format!("jf-live-{}", ch.id);
    let stream_path = format!(
        "{base_url}/hdhr/auto/v{}",
        format_channel_number(ch.channel_number.unwrap_or(1.0))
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
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Some(ls_id) = q.get("liveStreamId").or_else(|| q.get("LiveStreamId")) {
        let _ = engine.hub().kick_client(ls_id).await;
    }
    StatusCode::NO_CONTENT.into_response()
}
