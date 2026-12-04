//! Temporary, isolated Sonarr v3/v4 REST compatibility shim mounted under `/sonarr`
//! when `web.enable_sonarr_compat = true`.
//!
//! Designed for zero coupling with core Monarr UI/API: can be disabled via a single config
//! toggle or removed cleanly by deleting this file and its mount block in `lib.rs`.

use crate::arr_compat::{
    self, check_arr_auth, derive_authentication_mode, derive_url_base, normalize_paging,
    paginate_arr_response, parse_csv_u64, parse_episode_monitor_request, unauth_response,
    ApiKeyQuery, ArrCompatDomain, ManualImportQuery, PagingQuery, QueueDetailsQuery,
};
use crate::{bytes_json_response, err_status, json_err, WebAppState, WebReadCache};
use axum::extract::{Extension, OriginalUri, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

const DOMAIN: ArrCompatDomain = ArrCompatDomain::Sonarr;

#[derive(Debug, Default, Deserialize)]
struct SeriesQuery {
    #[serde(rename = "tvdbId")]
    tvdb_id: Option<u64>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SeriesDeleteQuery {
    #[serde(rename = "deleteFiles")]
    delete_files: Option<bool>,
    #[serde(rename = "addImportListExclusion")]
    add_import_list_exclusion: Option<bool>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct LookupQuery {
    term: Option<String>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct EpisodeQuery {
    #[serde(rename = "seriesId")]
    series_id: Option<u64>,
    #[serde(rename = "episodeIds")]
    episode_ids: Option<String>,
    #[serde(rename = "episodeFileId")]
    episode_file_id: Option<u64>,
    #[serde(rename = "includeEpisodeFile")]
    include_episode_file: Option<bool>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct EpisodeFileQuery {
    #[serde(rename = "seriesId")]
    series_id: Option<u64>,
    #[serde(rename = "episodeFileIds")]
    episode_file_ids: Option<String>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CalendarQuery {
    start: Option<String>,
    end: Option<String>,
    unmonitored: Option<bool>,
    #[serde(rename = "includeSeries")]
    include_series: Option<bool>,
    apikey: Option<String>,
}

pub fn router() -> Router<WebAppState> {
    Router::new()
        .route("/api", get(api_versions))
        .route("/api/system/status", get(system_status))
        .route("/api/v3/system/status", get(system_status))
        .route("/api/v3/system/backup", get(system_backup_list))
        .route(
            "/api/v3/config/naming",
            get(config_naming_get).put(config_naming_put),
        )
        .route("/api/v3/config/host", get(config_host_get))
        .route(
            "/api/v3/config/mediamanagement",
            get(config_mediamanagement_get),
        )
        .route(
            "/api/v3/config/mediaManagement",
            get(config_mediamanagement_get),
        )
        .route("/api/v3/downloadclient", get(download_clients_list))
        .route("/api/v3/downloadClient", get(download_clients_list))
        .route("/api/v3/notification", get(notifications_list))
        .route("/api/v3/rootfolder", get(root_folders))
        .route("/api/v3/rootFolder", get(root_folders))
        .route("/api/v3/qualityprofile", get(quality_profiles))
        .route("/api/v3/qualityProfile", get(quality_profiles))
        .route("/api/v3/profile", get(quality_profiles))
        .route("/api/v3/qualitydefinition", get(quality_definitions))
        .route("/api/v3/qualityDefinition", get(quality_definitions))
        .route("/api/v3/customformat", get(custom_formats))
        .route("/api/v3/customFormat", get(custom_formats))
        .route("/api/v3/languageprofile", get(language_profiles))
        .route("/api/v3/languageProfile", get(language_profiles))
        .route("/api/v3/tag", get(tags_list).post(tags_create))
        .route("/api/v3/tag/{id}", put(tags_update).delete(tags_delete))
        .route(
            "/api/v3/series",
            get(series_list).post(series_add).put(series_update_body),
        )
        .route(
            "/api/v3/series/",
            get(series_list).post(series_add).put(series_update_body),
        )
        .route("/api/v3/series/lookup", get(series_lookup))
        .route(
            "/api/v3/series/{id}",
            get(series_get).put(series_update).delete(series_delete),
        )
        .route("/api/v3/episode", get(episode_list))
        .route("/api/v3/episode/", get(episode_list))
        .route("/api/v3/episode/monitor", put(episode_monitor))
        .route("/api/v3/episode/{id}", get(episode_get).put(episode_update))
        .route("/api/v3/episodefile", get(episode_file_list))
        .route("/api/v3/episodeFile", get(episode_file_list))
        .route(
            "/api/v3/episodefile/{id}",
            get(episode_file_get).delete(episode_file_delete),
        )
        .route(
            "/api/v3/episodeFile/{id}",
            get(episode_file_get).delete(episode_file_delete),
        )
        .route("/api/v3/command", get(command_list).post(command_post))
        .route("/api/v3/command/{id}", get(command_get))
        .route("/api/v3/release/push", post(release_push))
        .route("/api/v3/queue", get(queue_list))
        .route("/api/v3/queue/details", get(queue_details))
        .route("/api/v3/queue/grab/{id}", post(queue_grab))
        .route("/api/v3/queue/status", get(queue_status))
        .route("/api/v3/history", get(history_list))
        .route("/api/v3/wanted/missing", get(wanted_missing))
        .route("/api/v3/wanted/cutoff", get(wanted_cutoff))
        .route("/api/v3/calendar", get(sonarr_calendar))
        .route(
            "/api/v3/manualimport",
            get(manual_import_get).post(manual_import_post),
        )
        .route("/api/v3/health", get(health_list))
}

fn check_sonarr_auth(
    cfg: &monarr_core::config::WebConfig,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> bool {
    check_arr_auth(cfg, DOMAIN, headers, query_apikey)
}

async fn api_versions(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!({ "current": "v3", "deprecated": [] })).into_response()
}

async fn system_status(
    State(st): State<WebAppState>,
    OriginalUri(orig_uri): OriginalUri,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let authentication = derive_authentication_mode(&st.cfg, DOMAIN);
    let url_base = derive_url_base(&headers, orig_uri.path(), "/sonarr");
    Json(json!({
        "appName": "Sonarr",
        "instanceName": "Monarr (Sonarr Compat)",
        "version": "4.0.14.2939",
        "buildTime": "2026-12-01T00:00:00Z",
        "isDebug": false,
        "isProduction": true,
        "isAdmin": true,
        "isUserInteractive": false,
        "startupPath": "/app/sonarr/bin",
        "appData": "/config",
        "osName": "alpine",
        "osVersion": "3.21",
        "isNetCore": true,
        "isLinux": true,
        "isOsx": false,
        "isWindows": false,
        "isDocker": true,
        "mode": "console",
        "branch": "main",
        "authentication": authentication,
        "sqliteVersion": "3.46.0",
        "migrationVersion": 212,
        "urlBase": url_base,
        "runtimeVersion": "8.0.0",
        "runtimeName": ".NET",
        "packageVersion": "4.0.14.2939",
        "packageAuthor": "monarr",
    }))
    .into_response()
}

async fn root_folders(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_root_folders().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn quality_profiles(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_quality_profiles().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn language_profiles(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([{
        "id": 1,
        "name": "English",
        "upgradeAllowed": false,
        "cutoff": { "id": 1, "name": "English" },
        "languages": [{ "language": { "id": 1, "name": "English" }, "allowed": true }]
    }]))
    .into_response()
}

async fn quality_definitions(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::quality_definitions_list(st, DOMAIN, headers, q).await
}

async fn custom_formats(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::custom_formats_list(st, DOMAIN, headers, q).await
}

async fn tags_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::tags_list(st, DOMAIN, headers, q).await
}

async fn tags_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    let resp = arr_compat::tags_create(st, DOMAIN, headers, q, body).await;
    if resp.status().is_success() {
        cache.invalidate_arr_compat().await;
    }
    resp
}

async fn tags_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    let resp = arr_compat::tags_update(st, DOMAIN, headers, id, q, body).await;
    if resp.status().is_success() {
        cache.invalidate_arr_compat().await;
    }
    resp
}

async fn tags_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    let resp = arr_compat::tags_delete(st, DOMAIN, headers, id, q).await;
    if resp.status().is_success() {
        cache.invalidate_arr_compat().await;
    }
    resp
}

async fn series_list(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<SeriesQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if q.tvdb_id.is_none() {
        return match cache.get_sonarr_series_all_json(&st).await {
            Ok(bytes) => bytes_json_response((*bytes).clone()),
            Err(e) => json_err(err_status(&e), e.to_string()),
        };
    }
    match st.control.sonarr_compat_series_list(q.tvdb_id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn series_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_series_get(id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn series_add(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_series_add(body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn series_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_series_update(id, body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn series_update_body(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(id) = body.get("id").and_then(Value::as_u64) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing series 'id' in request body",
        );
    };
    match st.control.sonarr_compat_series_update(id, body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn series_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<SeriesDeleteQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st
        .control
        .sonarr_compat_series_delete(
            id,
            q.delete_files.unwrap_or(false),
            q.add_import_list_exclusion.unwrap_or(false),
        )
        .await
    {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn series_lookup(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<LookupQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let term = q.term.unwrap_or_default();
    match st.control.sonarr_compat_lookup(&term).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn episode_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<EpisodeQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ep_ids = match parse_csv_u64(q.episode_ids.as_deref()) {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    match st
        .control
        .sonarr_compat_episodes(
            q.series_id,
            ep_ids,
            q.episode_file_id,
            q.include_episode_file.unwrap_or(false),
        )
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn episode_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st
        .control
        .sonarr_compat_episodes(None, Some(vec![id]), None, false)
        .await
    {
        Ok(v) => match v.as_array().and_then(|a| a.first()).cloned() {
            Some(ep) => Json(ep).into_response(),
            None => json_err(StatusCode::NOT_FOUND, format!("episode {id} not found")),
        },
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn episode_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_episode_update(id, body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn episode_monitor(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (ep_ids, monitored) = match parse_episode_monitor_request(&body) {
        Ok(parsed) => parsed,
        Err(resp) => return resp,
    };
    let mut updated = Vec::with_capacity(ep_ids.len());
    for eid in ep_ids {
        match st
            .control
            .sonarr_compat_episode_update(eid, json!({ "monitored": monitored }))
            .await
        {
            Ok(v) => updated.push(v),
            Err(e) => {
                if !updated.is_empty() {
                    cache.invalidate_library_and_wanted().await;
                }
                return json_err(err_status(&e), e.to_string());
            }
        }
    }
    if !updated.is_empty() {
        cache.invalidate_library_and_wanted().await;
    }
    Json(Value::Array(updated)).into_response()
}

async fn episode_file_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<EpisodeFileQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let file_ids = match parse_csv_u64(q.episode_file_ids.as_deref()) {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    match st
        .control
        .sonarr_compat_episode_files(q.series_id, file_ids)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn episode_file_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st
        .control
        .sonarr_compat_episode_files(None, Some(vec![id]))
        .await
    {
        Ok(v) => match v.as_array().and_then(|a| a.first()).cloned() {
            Some(ef) => Json(ef).into_response(),
            None => json_err(StatusCode::NOT_FOUND, format!("episodefile {id} not found")),
        },
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn episode_file_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_episode_file_delete(id).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn command_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::command_list(st, DOMAIN, headers, q).await
}

async fn command_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::command_get(st, DOMAIN, headers, id, q).await
}

async fn command_post(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    arr_compat::command_post(st, DOMAIN, headers, q, body).await
}

async fn manual_import_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ManualImportQuery>,
) -> Response {
    arr_compat::manual_import_get(st, DOMAIN, headers, q).await
}

async fn manual_import_post(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    let resp = arr_compat::manual_import_post(st, DOMAIN, headers, q, body).await;
    if resp.status().is_success() {
        cache.invalidate_library_and_wanted().await;
    }
    resp
}

async fn health_list(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::health_list(st, &cache, DOMAIN, headers, q).await
}

async fn release_push(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_release_push(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn queue_list(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 20);
    match cache.get_sonarr_queue(&st).await {
        Ok(v) => Json(paginate_arr_response((*v).clone(), page, page_size)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn queue_details(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<QueueDetailsQuery>,
) -> Response {
    arr_compat::queue_details_list(st, &cache, DOMAIN, headers, q).await
}

async fn queue_grab(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::queue_grab_by_id(st, &cache, DOMAIN, headers, id, q).await
}

async fn config_naming_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::config_naming_get(st, DOMAIN, headers, q).await
}

async fn config_naming_put(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    arr_compat::config_naming_put(st, DOMAIN, headers, q, body).await
}

async fn config_host_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::config_host_get(st, DOMAIN, headers, q).await
}

async fn config_mediamanagement_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::config_mediamanagement_get(st, DOMAIN, headers, q).await
}

async fn download_clients_list(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::download_clients_list(st, &cache, DOMAIN, headers, q).await
}

async fn notifications_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::notifications_list(st, DOMAIN, headers, q).await
}

async fn system_backup_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::system_backup_list(st, DOMAIN, headers, q).await
}

async fn queue_status(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::queue_status_for_domain(&st, &cache, DOMAIN, &headers, &q).await
}

fn deterministic_sonarr_id(raw: &str, offset: u64) -> u64 {
    if let Some(num) = raw.strip_prefix("sonarr:").and_then(|s| s.parse::<u64>().ok()) {
        return num;
    }
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in raw.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    offset + (hash % 1_000_000_000) + 1
}

async fn sonarr_calendar(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<CalendarQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cal = match st
        .control
        .calendar_events(
            q.start.as_deref(),
            q.end.as_deref(),
            q.unmonitored.unwrap_or(false),
            Some("off"),
        )
        .await
    {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };

    let include_series = q.include_series.unwrap_or(false);
    let mut out = Vec::new();
    if let Some(items) = cal.get("items").and_then(Value::as_array) {
        for (idx, it) in items.iter().enumerate() {
            let kind = it.get("kind").and_then(Value::as_str);
            let event_type = it.get("event_type").and_then(Value::as_str);
            let is_tv = kind == Some("tv") || (kind.is_none() && event_type == Some("episode_air"));
            if !is_tv {
                continue;
            }
            let cat_id = it
                .get("catalog_item_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let node_id = it
                .get("node_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let series_id = if cat_id.is_empty() {
                (idx as u64) + 1
            } else {
                deterministic_sonarr_id(cat_id, 1)
            };
            let ep_id = if node_id.is_empty() {
                100_000_000 + (idx as u64) + 1
            } else {
                deterministic_sonarr_id(node_id, 100_000_000)
            };
            let mut ep = json!({
                "id": ep_id,
                "seriesId": series_id,
                "seasonNumber": it.get("season").and_then(Value::as_i64).unwrap_or(1),
                "episodeNumber": it.get("episode").and_then(Value::as_i64).unwrap_or(1),
                "title": it.get("title").and_then(Value::as_str).unwrap_or("Episode"),
                "airDate": it.get("release_date").cloned().unwrap_or(Value::Null),
                "airDateUtc": it.get("air_date_utc").cloned().unwrap_or(Value::Null),
                "monitored": it.get("monitored").and_then(Value::as_bool).unwrap_or(true),
                "hasFile": it.get("has_file").and_then(Value::as_bool).unwrap_or(false),
                "episodeFileId": 0,
            });
            if include_series {
                if let Some(obj) = ep.as_object_mut() {
                    obj.insert(
                        "series".to_string(),
                        json!({
                            "id": series_id,
                            "title": it.get("series_title").and_then(Value::as_str).unwrap_or("Series"),
                        }),
                    );
                }
            }
            out.push(ep);
        }
    }
    Json(Value::Array(out)).into_response()
}

async fn history_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
    let fetch_limit = page.saturating_mul(page_size).min(5000);
    match st.control.sonarr_compat_history(fetch_limit).await {
        Ok(v) => Json(paginate_arr_response(v, page, page_size)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn wanted_missing(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
    let fetch_limit = page.saturating_mul(page_size).min(5000);
    match st.control.sonarr_compat_wanted(false, fetch_limit).await {
        Ok(v) => Json(paginate_arr_response(v, page, page_size)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn wanted_cutoff(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
    let fetch_limit = page.saturating_mul(page_size).min(5000);
    match st.control.sonarr_compat_wanted(true, fetch_limit).await {
        Ok(v) => Json(paginate_arr_response(v, page, page_size)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}
