//! Additive `/api/v1/livetv/*` admin routes for Dispatcharr-parity Live IPTV.
//!
//! All 5 legacy `/api/v1/livetv/*` routes (`GET|POST /channels`, `POST /import-m3u`,
//! `GET /playlist.m3u`, `GET /epg.xml`) remain untouched in `lib.rs`.
//! Every route here requires admin auth via `check_auth` (with `session_rbac_middleware`
//! enforcing fail-closed non-admin `403`), delegates directly to `ControlPlane`, and
//! bounds SSE live telemetry streams with a 16-slot `Semaphore`.

use crate::{
    check_auth, json_control_result, json_err, monarr_err_response, parse_optional_json_body,
    WebAppState, WebReadCache,
};
use axum::body::Bytes;
use axum::extract::{Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::{broadcast, OwnedSemaphorePermit, Semaphore};

const MAX_CONCURRENT_TELEMETRY_SSE: usize = 16;

static TELEMETRY_SSE_SLOTS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_TELEMETRY_SSE)));

pub fn router() -> Router<WebAppState> {
    Router::new()
        .route("/api/v1/livetv/status", get(api_livetv_status))
        // Sources
        .route(
            "/api/v1/livetv/sources",
            get(api_livetv_sources_list).post(api_livetv_sources_create),
        )
        .route(
            "/api/v1/livetv/sources/{id}",
            put(api_livetv_sources_update)
                .patch(api_livetv_sources_update)
                .delete(api_livetv_sources_delete),
        )
        .route(
            "/api/v1/livetv/sources/{id}/sync",
            post(api_livetv_sources_sync),
        )
        // Stream profiles
        .route(
            "/api/v1/livetv/stream-profiles",
            get(api_livetv_stream_profiles_list).post(api_livetv_stream_profiles_create),
        )
        .route(
            "/api/v1/livetv/stream-profiles/{id}",
            put(api_livetv_stream_profiles_update)
                .patch(api_livetv_stream_profiles_update)
                .delete(api_livetv_stream_profiles_delete),
        )
        // Groups
        .route(
            "/api/v1/livetv/groups",
            get(api_livetv_groups_list).post(api_livetv_groups_create),
        )
        .route(
            "/api/v1/livetv/groups/{id}",
            put(api_livetv_groups_update)
                .patch(api_livetv_groups_update)
                .delete(api_livetv_groups_delete),
        )
        // Channels (paginated + single-channel CRUD + stream priority bindings + control)
        .route(
            "/api/v1/livetv/channels/page",
            get(api_livetv_channels_page),
        )
        .route(
            "/api/v1/livetv/channels/{id}",
            get(api_livetv_channel_get)
                .put(api_livetv_channel_update)
                .patch(api_livetv_channel_update)
                .delete(api_livetv_channel_delete),
        )
        .route(
            "/api/v1/livetv/channels/{id}/streams",
            get(api_livetv_channel_streams_get).put(api_livetv_channel_streams_set),
        )
        .route(
            "/api/v1/livetv/channels/{id}/failover",
            post(api_livetv_channel_failover),
        )
        .route(
            "/api/v1/livetv/channels/{id}/reconnect",
            post(api_livetv_channel_reconnect),
        )
        .route(
            "/api/v1/livetv/channels/{id}/playout",
            get(api_livetv_channel_playout_get)
                .put(api_livetv_channel_playout_publish)
                .post(api_livetv_channel_playout_publish),
        )
        .route(
            "/api/v1/livetv/channels/{id}/playout/publish",
            post(api_livetv_channel_playout_publish),
        )
        .route(
            "/api/v1/livetv/channels/{id}/playout/guide",
            get(api_livetv_channel_playout_guide),
        )
        .route(
            "/api/v1/livetv/channels/{id}/playout/resolve",
            get(api_livetv_channel_playout_resolve),
        )
        // Streams catalog (paginated)
        .route("/api/v1/livetv/streams", get(api_livetv_streams_page))
        // Channel profiles
        .route(
            "/api/v1/livetv/profiles",
            get(api_livetv_profiles_list).post(api_livetv_profiles_create),
        )
        .route(
            "/api/v1/livetv/profiles/{id}",
            put(api_livetv_profiles_update)
                .patch(api_livetv_profiles_update)
                .delete(api_livetv_profiles_delete),
        )
        .route(
            "/api/v1/livetv/profiles/{id}/channels",
            put(api_livetv_profile_channels_set),
        )
        // Curation rules
        .route(
            "/api/v1/livetv/rules",
            get(api_livetv_rules_list).post(api_livetv_rules_create),
        )
        .route(
            "/api/v1/livetv/rules/{id}",
            put(api_livetv_rules_update)
                .patch(api_livetv_rules_update)
                .delete(api_livetv_rules_delete),
        )
        .route(
            "/api/v1/livetv/rules/preview",
            post(api_livetv_rules_preview),
        )
        .route("/api/v1/livetv/rules/apply", post(api_livetv_rules_apply))
        // EPG sources, guide, now/next, and auto-matcher
        .route(
            "/api/v1/livetv/epg/sources",
            get(api_livetv_epg_sources_list).post(api_livetv_epg_sources_create),
        )
        .route(
            "/api/v1/livetv/epg/sources/{id}",
            put(api_livetv_epg_sources_update)
                .patch(api_livetv_epg_sources_update)
                .delete(api_livetv_epg_sources_delete),
        )
        .route(
            "/api/v1/livetv/epg/sources/{id}/sync",
            post(api_livetv_epg_sources_sync),
        )
        .route("/api/v1/livetv/epg/guide", get(api_livetv_epg_guide))
        .route("/api/v1/livetv/epg/now", get(api_livetv_epg_now))
        .route(
            "/api/v1/livetv/epg/auto-match/preview",
            post(api_livetv_epg_automatch_preview),
        )
        .route(
            "/api/v1/livetv/epg/auto-match/apply",
            post(api_livetv_epg_automatch_apply),
        )
        // Scoped client tokens & endpoint previews
        .route(
            "/api/v1/livetv/clients",
            get(api_livetv_clients_list).post(api_livetv_clients_create),
        )
        .route(
            "/api/v1/livetv/clients/{id}",
            put(api_livetv_clients_update)
                .patch(api_livetv_clients_update)
                .delete(api_livetv_clients_delete),
        )
        .route(
            "/api/v1/livetv/clients/{id}/rotate",
            post(api_livetv_clients_rotate),
        )
        .route(
            "/api/v1/livetv/clients/{id}/revoke",
            post(api_livetv_clients_revoke),
        )
        .route(
            "/api/v1/livetv/endpoints/preview",
            get(api_livetv_endpoints_preview),
        )
        // Sessions & live telemetry
        .route("/api/v1/livetv/sessions", get(api_livetv_sessions_list))
        .route(
            "/api/v1/livetv/sessions/{id}/kick",
            post(api_livetv_session_kick),
        )
        .route("/api/v1/livetv/telemetry", get(api_livetv_telemetry))
        .route(
            "/api/v1/livetv/telemetry/stream",
            get(api_livetv_telemetry_stream),
        )
        // Onboarding, watch ticket, DVR, and VOD explorer / downloads
        .route(
            "/api/v1/livetv/sources/probe",
            post(api_livetv_sources_probe),
        )
        .route(
            "/api/v1/livetv/sources/onboard",
            post(api_livetv_sources_onboard),
        )
        .route("/api/v1/livetv/watch-ticket", post(api_livetv_watch_ticket))
        .route(
            "/api/v1/livetv/dvr/recordings",
            get(api_livetv_dvr_recordings_list).post(api_livetv_dvr_recordings_schedule),
        )
        .route(
            "/api/v1/livetv/dvr/recordings/{id}/stop",
            post(api_livetv_dvr_recordings_stop),
        )
        .route(
            "/api/v1/livetv/dvr/recordings/{id}",
            delete(api_livetv_dvr_recordings_delete),
        )
        .route(
            "/api/v1/livetv/dvr/rules",
            get(api_livetv_dvr_rules_list).post(api_livetv_dvr_rules_upsert),
        )
        .route(
            "/api/v1/livetv/dvr/rules/{id}",
            delete(api_livetv_dvr_rules_delete),
        )
        .route("/api/v1/livetv/vod/mappings", get(api_livetv_vod_mappings))
        .route(
            "/api/v1/livetv/vod/categories",
            get(api_livetv_vod_categories),
        )
        .route(
            "/api/v1/livetv/vod/{id}/episodes",
            get(api_livetv_vod_episodes),
        )
        .route("/api/v1/livetv/vod/sync", post(api_livetv_vod_sync))
        .route(
            "/api/v1/livetv/vod/downloads",
            get(api_livetv_vod_downloads_list).post(api_livetv_vod_downloads_queue),
        )
        .route(
            "/api/v1/livetv/vod/downloads/{id}/cancel",
            post(api_livetv_vod_downloads_cancel),
        )
        .route(
            "/api/v1/livetv/vod/downloads/{id}",
            delete(api_livetv_vod_downloads_delete),
        )
}

fn inject_path_id(mut body: Value, id: String) -> std::result::Result<Value, Response> {
    match &mut body {
        Value::Object(map) => {
            map.insert("id".to_string(), Value::String(id));
            Ok(body)
        }
        Value::Null => Ok(json!({ "id": id })),
        _ => Err(json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        )),
    }
}

fn query_map_to_typed_json(params: BTreeMap<String, String>) -> Value {
    let mut map = serde_json::Map::new();
    for (k, v) in params {
        let trimmed = v.trim();
        let val = match k.as_str() {
            "include_adult"
            | "include_hidden"
            | "include_hidden_groups"
            | "enabled_only"
            | "include_stale"
            | "dry_run"
            | "delete_file"
            | "record_now"
            | "background"
            | "enabled" => match trimmed.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => Value::Bool(true),
                "false" | "0" | "no" => Value::Bool(false),
                _ => Value::String(v),
            },
            "limit" | "offset" | "start" | "stop" | "start_utc" | "end_utc" | "stop_utc"
            | "now_utc" | "at_utc" | "hours" | "window_hours" | "duration_mins"
            | "pre_pad_mins" | "post_pad_mins" | "programme_id" | "season_num" | "episode_num"
            | "keep_latest_n" => {
                if let Ok(n) = trimmed.parse::<i64>() {
                    Value::Number(n.into())
                } else {
                    Value::String(v)
                }
            }
            _ => Value::String(v),
        };
        map.insert(k, val);
    }
    Value::Object(map)
}

#[derive(Debug, Default, Deserialize)]
struct GroupsQuery {
    #[serde(default)]
    include_adult: bool,
    #[serde(default = "default_true")]
    include_hidden: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct ChannelsPageQuery {
    #[serde(default)]
    group_id: Option<String>,
    #[serde(default)]
    profile_id: Option<String>,
    #[serde(default, alias = "q")]
    search: Option<String>,
    #[serde(default)]
    enabled_only: bool,
    #[serde(default)]
    include_adult: bool,
    #[serde(default, alias = "include_hidden")]
    include_hidden_groups: bool,
    #[serde(default = "default_page_limit")]
    limit: usize,
    #[serde(default)]
    offset: usize,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct StreamsPageQuery {
    #[serde(default)]
    source_id: Option<String>,
    #[serde(default)]
    stream_kind: Option<String>,
    #[serde(default)]
    group_title: Option<String>,
    #[serde(default, alias = "q")]
    search: Option<String>,
    #[serde(default)]
    include_stale: bool,
    #[serde(default = "default_page_limit")]
    limit: usize,
    #[serde(default)]
    offset: usize,
}

fn default_page_limit() -> usize {
    100
}

#[derive(Debug, Default, Deserialize)]
struct EndpointsPreviewQuery {
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
}

async fn api_livetv_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_status().await)
}

async fn api_livetv_sources_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_list_sources().await)
}

async fn api_livetv_sources_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_source(body).await)
}

async fn api_livetv_sources_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let body = match inject_path_id(body, id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_source(body).await)
}

async fn api_livetv_sources_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_delete_source(&id).await)
}

async fn api_livetv_sources_sync(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_sync_source(&id).await)
}

async fn api_livetv_stream_profiles_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_list_stream_profiles().await)
}

async fn api_livetv_stream_profiles_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_stream_profile(body).await)
}

async fn api_livetv_stream_profiles_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let body = match inject_path_id(body, id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_stream_profile(body).await)
}

async fn api_livetv_stream_profiles_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_delete_stream_profile(&id).await)
}

async fn api_livetv_groups_list(
    State(st): State<WebAppState>,
    Query(q): Query<GroupsQuery>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .livetv_list_groups(q.include_adult, q.include_hidden)
            .await,
    )
}

async fn api_livetv_groups_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_group(body).await)
}

async fn api_livetv_groups_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let body = match inject_path_id(body, id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_group(body).await)
}

async fn api_livetv_groups_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_delete_group(&id).await)
}

async fn api_livetv_channels_page(
    State(st): State<WebAppState>,
    Query(mut q): Query<ChannelsPageQuery>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    q.limit = q.limit.clamp(1, 500);
    let query_val = serde_json::to_value(&q).unwrap_or_else(|_| json!({}));
    json_control_result(st.control.livetv_list_channels_page(query_val).await)
}

async fn api_livetv_channel_get(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_get_channel(&id).await)
}

async fn api_livetv_channel_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let body = match inject_path_id(body, id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_channel(body).await)
}

async fn api_livetv_channel_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_delete_channel(&id).await)
}

async fn api_livetv_channel_streams_get(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_get_channel_streams(&id).await)
}

async fn api_livetv_channel_streams_set(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_set_channel_streams(&id, body).await)
}

async fn api_livetv_channel_failover(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_session_failover(&id).await)
}

async fn api_livetv_channel_reconnect(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_session_reconnect(&id).await)
}

async fn api_livetv_streams_page(
    State(st): State<WebAppState>,
    Query(mut q): Query<StreamsPageQuery>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    q.limit = q.limit.clamp(1, 500);
    let query_val = serde_json::to_value(&q).unwrap_or_else(|_| json!({}));
    json_control_result(st.control.livetv_list_streams_page(query_val).await)
}

async fn api_livetv_profiles_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_list_channel_profiles().await)
}

async fn api_livetv_profiles_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_channel_profile(body).await)
}

async fn api_livetv_profiles_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let body = match inject_path_id(body, id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_channel_profile(body).await)
}

async fn api_livetv_profiles_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_delete_channel_profile(&id).await)
}

async fn api_livetv_profile_channels_set(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_set_channel_profile_items(&id, body).await)
}

async fn api_livetv_rules_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_list_rules().await)
}

async fn api_livetv_rules_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_rule(body).await)
}

async fn api_livetv_rules_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let body = match inject_path_id(body, id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_rule(body).await)
}

async fn api_livetv_rules_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_delete_rule(&id).await)
}

async fn api_livetv_rules_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    json_control_result(st.control.livetv_rules_preview(payload).await)
}

async fn api_livetv_rules_apply(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_rules_apply(payload).await)
}

async fn api_livetv_epg_sources_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_list_epg_sources().await)
}

async fn api_livetv_epg_sources_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_epg_source(body).await)
}

async fn api_livetv_epg_sources_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let body = match inject_path_id(body, id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_epg_source(body).await)
}

async fn api_livetv_epg_sources_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_delete_epg_source(&id).await)
}

async fn api_livetv_epg_sources_sync(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_sync_epg_source(&id).await)
}

async fn api_livetv_epg_guide(
    State(st): State<WebAppState>,
    Query(params): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query_val = query_map_to_typed_json(params);
    json_control_result(st.control.livetv_epg_guide(query_val).await)
}

async fn api_livetv_epg_now(
    State(st): State<WebAppState>,
    Query(params): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query_val = query_map_to_typed_json(params);
    json_control_result(st.control.livetv_epg_now(query_val).await)
}

async fn api_livetv_epg_automatch_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    json_control_result(st.control.livetv_epg_automatch_preview(payload).await)
}

async fn api_livetv_epg_automatch_apply(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_epg_automatch_apply(payload).await)
}

async fn api_livetv_clients_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_list_clients().await)
}

async fn api_livetv_clients_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_client(body).await)
}

async fn api_livetv_clients_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let body = match inject_path_id(body, id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_upsert_client(body).await)
}

async fn api_livetv_clients_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_delete_client(&id).await)
}

async fn api_livetv_clients_rotate(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_rotate_client(&id).await)
}

async fn api_livetv_clients_revoke(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_revoke_client(&id).await)
}

async fn api_livetv_endpoints_preview(
    State(st): State<WebAppState>,
    Query(q): Query<EndpointsPreviewQuery>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let derived_base = q.base_url.or_else(|| {
        headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(|h| format!("http://{h}"))
    });
    json_control_result(
        st.control
            .livetv_endpoints_preview(q.client_id.as_deref(), derived_base.as_deref())
            .await,
    )
}

async fn api_livetv_sessions_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_list_sessions().await)
}

async fn api_livetv_session_kick(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_session_kick(&id).await)
}

async fn api_livetv_telemetry(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_telemetry_snapshot().await)
}

struct TelemetrySseState {
    initial: Option<Value>,
    rx: broadcast::Receiver<Value>,
    _permit: OwnedSemaphorePermit,
}

async fn api_livetv_telemetry_stream(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Ok(permit) = Arc::clone(&TELEMETRY_SSE_SLOTS).try_acquire_owned() else {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many concurrent Live TV telemetry SSE streams (max 16)",
        );
    };
    let rx = match st.control.livetv_telemetry_subscribe().await {
        Ok(rx) => rx,
        Err(e) => return monarr_err_response(&e),
    };
    let initial = st.control.livetv_telemetry_snapshot().await.ok();

    let stream_state = TelemetrySseState {
        initial,
        rx,
        _permit: permit,
    };

    let stream = futures::stream::unfold(stream_state, |mut state| async move {
        if let Some(init) = state.initial.take() {
            let ev = Event::default().event("telemetry").data(init.to_string());
            return Some((Ok::<Event, Infallible>(ev), state));
        }
        loop {
            match state.rx.recv().await {
                Ok(val) => {
                    let ev = Event::default().event("telemetry").data(val.to_string());
                    return Some((Ok::<Event, Infallible>(ev), state));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });

    let mut resp = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp
}

async fn api_livetv_vod_mappings(
    State(st): State<WebAppState>,
    Query(params): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query_val = query_map_to_typed_json(params);
    json_control_result(st.control.livetv_vod_mappings(query_val).await)
}

async fn api_livetv_vod_sync(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_vod_sync(payload).await)
}

#[derive(Debug, Default, Deserialize)]
struct DeleteFileQuery {
    #[serde(default)]
    delete_file: bool,
}

async fn api_livetv_sources_probe(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    json_control_result(st.control.livetv_probe_source(payload).await)
}

async fn api_livetv_sources_onboard(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    cache.invalidate_status().await;
    json_control_result(st.control.livetv_onboard_source(payload).await)
}

async fn api_livetv_watch_ticket(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut resp = json_control_result(st.control.livetv_mint_watch_ticket(payload).await);
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn api_livetv_dvr_recordings_list(
    State(st): State<WebAppState>,
    Query(params): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .livetv_dvr_list_recordings(query_map_to_typed_json(params))
            .await,
    )
}

async fn api_livetv_dvr_recordings_schedule(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    json_control_result(st.control.livetv_dvr_schedule_recording(payload).await)
}

async fn api_livetv_dvr_recordings_stop(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_dvr_stop_recording(&id).await)
}

async fn api_livetv_dvr_recordings_delete(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DeleteFileQuery>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .livetv_dvr_delete_recording(&id, q.delete_file)
            .await,
    )
}

async fn api_livetv_dvr_rules_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_dvr_list_rules().await)
}

async fn api_livetv_dvr_rules_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    json_control_result(st.control.livetv_dvr_upsert_rule(payload).await)
}

async fn api_livetv_dvr_rules_delete(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_dvr_delete_rule(&id).await)
}

async fn api_livetv_vod_categories(
    State(st): State<WebAppState>,
    Query(params): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .livetv_vod_categories(query_map_to_typed_json(params))
            .await,
    )
}

async fn api_livetv_vod_episodes(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_vod_series_info(&id).await)
}

async fn api_livetv_vod_downloads_list(
    State(st): State<WebAppState>,
    Query(params): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .livetv_vod_list_downloads(query_map_to_typed_json(params))
            .await,
    )
}

async fn api_livetv_vod_downloads_queue(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    json_control_result(st.control.livetv_vod_queue_download(payload).await)
}

async fn api_livetv_vod_downloads_cancel(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.livetv_vod_cancel_download(&id).await)
}

async fn api_livetv_vod_downloads_delete(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DeleteFileQuery>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .livetv_vod_delete_download(&id, q.delete_file)
            .await,
    )
}

fn with_no_store(mut resp: Response) -> Response {
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    resp
}

async fn api_livetv_channel_playout_get(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    with_no_store(json_control_result(
        st.control.livetv_playout_get(&id).await,
    ))
}

async fn api_livetv_channel_playout_publish(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    with_no_store(json_control_result(
        st.control.livetv_playout_publish(&id, payload).await,
    ))
}

async fn api_livetv_channel_playout_guide(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    with_no_store(json_control_result(
        st.control
            .livetv_playout_guide(&id, query_map_to_typed_json(params))
            .await,
    ))
}

async fn api_livetv_channel_playout_resolve(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    with_no_store(json_control_result(
        st.control
            .livetv_playout_handoff(&id, query_map_to_typed_json(params))
            .await,
    ))
}

#[cfg(test)]
mod tests {
    use super::router;
    use crate::WebAppState;
    use async_trait::async_trait;
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Method, Request, StatusCode};
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, Result, SecretString};
    use monarr_kernel::ControlPlane;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[derive(Default)]
    struct MockPlayoutControl {
        publishes: Mutex<Vec<(String, Value)>>,
        guides: Mutex<Vec<(String, Value)>>,
        handoffs: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl ControlPlane for MockPlayoutControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            unreachable!("not used in playout route test")
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn livetv_playout_get(&self, channel_id: &str) -> Result<Value> {
            Ok(
                json!({ "channel_id": channel_id, "configured": true, "playout": { "active": { "revision": 1 } } }),
            )
        }
        async fn livetv_playout_publish(&self, channel_id: &str, req: Value) -> Result<Value> {
            self.publishes
                .lock()
                .unwrap()
                .push((channel_id.to_string(), req.clone()));
            Ok(json!({ "channel_id": channel_id, "active": { "revision": 2 } }))
        }
        async fn livetv_playout_guide(&self, channel_id: &str, query: Value) -> Result<Value> {
            self.guides
                .lock()
                .unwrap()
                .push((channel_id.to_string(), query));
            Ok(json!({ "channel_id": channel_id, "entries": [] }))
        }
        async fn livetv_playout_handoff(&self, channel_id: &str, query: Value) -> Result<Value> {
            self.handoffs
                .lock()
                .unwrap()
                .push((channel_id.to_string(), query));
            Ok(json!({ "channel_id": channel_id, "revision": 2, "media_status": "primary" }))
        }
    }

    #[tokio::test]
    async fn p15e_playout_routes_enforce_auth_and_forward_publish_guide_and_resolve() {
        let ctrl = Arc::new(MockPlayoutControl::default());
        let app = router().with_state(WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("adm-secret")),
                ..Default::default()
            },
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        });

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/livetv/channels/ch-v1/playout")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let get_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/livetv/channels/ch-v1/playout")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_res.status(), StatusCode::OK);
        assert_eq!(
            get_res.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, no-store"
        );

        let pub_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/livetv/channels/ch-v1/playout/publish")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"source_id":"src-1","expected_revision":1}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pub_res.status(), StatusCode::OK);
        let pub_json: Value =
            serde_json::from_slice(&to_bytes(pub_res.into_body(), 16 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(pub_json["active"]["revision"], 2);
        assert_eq!(ctrl.publishes.lock().unwrap().len(), 1);

        let guide_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/livetv/channels/ch-v1/playout/guide?start_utc=1000&end_utc=2000")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guide_res.status(), StatusCode::OK);
        assert_eq!(ctrl.guides.lock().unwrap()[0].1["start_utc"], 1000);
        assert_eq!(ctrl.guides.lock().unwrap()[0].1["end_utc"], 2000);

        let resolve_res = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/livetv/channels/ch-v1/playout/resolve?at_utc=1500")
                    .header(header::AUTHORIZATION, "Bearer adm-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resolve_res.status(), StatusCode::OK);
        assert_eq!(ctrl.handoffs.lock().unwrap()[0].1["at_utc"], 1500);
    }
}
