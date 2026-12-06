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
use crate::{bytes_json_response, json_err, monarr_err_response, WebAppState, WebReadCache};
use axum::body::Body;
use axum::extract::{Extension, OriginalUri, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use monarr_core::{DeletePolicy, MediaKind, TransferAction};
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

#[derive(Debug, Default, Deserialize)]
struct ReleaseSearchQuery {
    #[serde(rename = "episodeId")]
    episode_id: Option<u64>,
    #[serde(rename = "seriesId")]
    series_id: Option<u64>,
    #[serde(rename = "seasonNumber")]
    season_number: Option<i32>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct QueueDeleteQuery {
    #[serde(rename = "removeFromClient")]
    remove_from_client: Option<bool>,
    blocklist: Option<bool>,
    #[serde(rename = "skipRedownload")]
    skip_redownload: Option<bool>,
    apikey: Option<String>,
}

pub fn router() -> Router<WebAppState> {
    Router::new()
        .route("/api", get(api_versions))
        .route("/api/system/status", get(system_status))
        .route("/api/v3/system/status", get(system_status))
        .route("/api/v3/system/backup", get(system_backup_list))
        .route("/api/v3/diskspace", get(disk_space))
        .route("/api/v3/diskSpace", get(disk_space))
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
        .route(
            "/api/v3/qualityprofile",
            get(quality_profiles).post(quality_profile_create),
        )
        .route(
            "/api/v3/qualityProfile",
            get(quality_profiles).post(quality_profile_create),
        )
        .route(
            "/api/v3/qualityprofile/{id}",
            get(quality_profile_get)
                .put(quality_profile_update)
                .delete(quality_profile_delete),
        )
        .route(
            "/api/v3/qualityProfile/{id}",
            get(quality_profile_get)
                .put(quality_profile_update)
                .delete(quality_profile_delete),
        )
        .route("/api/v3/profile", get(quality_profiles))
        .route("/api/v3/qualitydefinition", get(quality_definitions))
        .route("/api/v3/qualityDefinition", get(quality_definitions))
        .route(
            "/api/v3/customformat",
            get(custom_formats).post(custom_format_create),
        )
        .route(
            "/api/v3/customFormat",
            get(custom_formats).post(custom_format_create),
        )
        .route(
            "/api/v3/customformat/{id}",
            get(custom_format_get)
                .put(custom_format_update)
                .delete(custom_format_delete),
        )
        .route(
            "/api/v3/customFormat/{id}",
            get(custom_format_get)
                .put(custom_format_update)
                .delete(custom_format_delete),
        )
        .route(
            "/api/v3/delayprofile",
            get(delay_profiles_list).post(delay_profile_create),
        )
        .route(
            "/api/v3/delayProfile",
            get(delay_profiles_list).post(delay_profile_create),
        )
        .route(
            "/api/v3/delayprofile/{id}",
            get(delay_profile_get)
                .put(delay_profile_update)
                .delete(delay_profile_delete),
        )
        .route(
            "/api/v3/delayProfile/{id}",
            get(delay_profile_get)
                .put(delay_profile_update)
                .delete(delay_profile_delete),
        )
        .route(
            "/api/v3/releaseprofile",
            get(release_profiles_list).post(release_profile_create),
        )
        .route(
            "/api/v3/releaseProfile",
            get(release_profiles_list).post(release_profile_create),
        )
        .route(
            "/api/v3/releaseprofile/{id}",
            get(release_profile_get)
                .put(release_profile_update)
                .delete(release_profile_delete),
        )
        .route(
            "/api/v3/releaseProfile/{id}",
            get(release_profile_get)
                .put(release_profile_update)
                .delete(release_profile_delete),
        )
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
        .route(
            "/api/v3/series/editor",
            put(series_editor_update).delete(series_editor_delete),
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
        .route("/api/v3/release", get(release_search).post(release_grab))
        .route("/api/v3/release/push", post(release_push))
        .route("/api/v3/queue", get(queue_list))
        .route("/api/v3/queue/details", get(queue_details))
        .route("/api/v3/queue/grab/{id}", post(queue_grab))
        .route("/api/v3/queue/status", get(queue_status))
        .route("/api/v3/queue/bulk", delete(queue_bulk_delete))
        .route("/api/v3/queue/{id}", delete(queue_delete))
        .route("/api/v3/blocklist", get(blocklist_list))
        .route("/api/v3/blocklist/bulk", delete(blocklist_bulk_delete))
        .route("/api/v3/blocklist/{id}", delete(blocklist_delete))
        .route(
            "/api/v3/importlist",
            get(import_lists_list).post(import_lists_create),
        )
        .route(
            "/api/v3/importList",
            get(import_lists_list).post(import_lists_create),
        )
        .route(
            "/api/v3/importlist/{id}",
            get(import_list_get)
                .put(import_list_update)
                .delete(import_list_delete),
        )
        .route(
            "/api/v3/importList/{id}",
            get(import_list_get)
                .put(import_list_update)
                .delete(import_list_delete),
        )
        .route(
            "/api/v3/importlist/action/sync",
            post(import_lists_sync_all),
        )
        .route(
            "/api/v3/importlistexclusion",
            get(import_exclusions_list).post(import_exclusions_create),
        )
        .route(
            "/api/v3/importListExclusion",
            get(import_exclusions_list).post(import_exclusions_create),
        )
        .route(
            "/api/v3/importlistexclusion/bulk",
            delete(import_exclusions_bulk_delete),
        )
        .route(
            "/api/v3/importlistexclusion/{id}",
            delete(import_exclusions_delete),
        )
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
        Err(e) => monarr_err_response(&e),
    }
}

async fn quality_profiles(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::quality_profiles_list(st, DOMAIN, headers, q).await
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
            Err(e) => monarr_err_response(&e),
        };
    }
    match st.control.sonarr_compat_series_list(q.tvdb_id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
    }
}

fn json_stream_response(rx: tokio::sync::mpsc::Receiver<monarr_core::Result<Vec<u8>>>) -> Response {
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        Body::from_stream(stream),
    )
        .into_response()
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
    let include_episode_file = q.include_episode_file.unwrap_or(false);
    match st
        .control
        .sonarr_compat_episodes_stream(q.series_id, ep_ids, q.episode_file_id, include_episode_file)
        .await
    {
        Ok(rx) => json_stream_response(rx),
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
                return monarr_err_response(&e);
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
        .sonarr_compat_episode_files_stream(q.series_id, file_ids)
        .await
    {
        Ok(rx) => json_stream_response(rx),
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
    if let Some(num) = raw
        .strip_prefix("sonarr:")
        .and_then(|s| s.parse::<u64>().ok())
    {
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
        Err(e) => return monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
    }
}

async fn disk_space(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_root_folders().await {
        Ok(v) => {
            let folders = v.as_array().cloned().unwrap_or_default();
            let disks: Vec<Value> = folders
                .into_iter()
                .map(|f| {
                    let path = f
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or("/")
                        .to_string();
                    let label = f
                        .get("label")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| {
                            std::path::Path::new(&path)
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or(&path)
                                .to_string()
                        });
                    json!({
                        "path": path,
                        "label": label,
                        "freeSpace": f.get("freeSpace").and_then(Value::as_u64).unwrap_or(0),
                        "totalSpace": f.get("totalSpace").and_then(Value::as_u64).unwrap_or(0),
                    })
                })
                .collect();
            Json(Value::Array(disks)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn load_parsed_cfs(
    st: &WebAppState,
    kind: MediaKind,
) -> Vec<(u64, monarr_scoring::CustomFormat)> {
    st.control
        .arr_compat_custom_formats(kind)
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .enumerate()
        .filter_map(|(idx, v)| {
            let cid = v
                .get("id")
                .and_then(Value::as_u64)
                .unwrap_or(idx as u64 + 1);
            monarr_scoring::CustomFormat::from_canonical_or_arr_json(v, kind)
                .ok()
                .map(|ccf| (cid, ccf.format))
        })
        .collect()
}

pub(crate) async fn hydrate_and_normalize_quality_profile_v3(
    st: &WebAppState,
    kind: MediaKind,
    raw: &Value,
    fallback_id: u64,
) -> Value {
    let mut inner = raw
        .get("profile_json")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| raw.clone());
    if let Some(obj) = inner.as_object_mut() {
        if !obj.contains_key("id") {
            if let Some(id_v) = raw.get("id") {
                obj.insert("id".to_string(), id_v.clone());
            }
        }
        if !obj.contains_key("name") {
            if let Some(name_v) = raw.get("name") {
                obj.insert("name".to_string(), name_v.clone());
            }
        }
    }
    let cfs = load_parsed_cfs(st, kind).await;
    let cf_refs: Vec<(u64, &monarr_scoring::CustomFormat)> =
        cfs.iter().map(|(id, cf)| (*id, cf)).collect();
    arr_compat::normalize_quality_profile_v3(&inner, fallback_id, kind, &cf_refs)
}

pub(crate) fn normalize_custom_format_dto(val: &Value, fallback_id: u64, kind: MediaKind) -> Value {
    let mut prepared = val.clone();
    if let Some(obj) = prepared.as_object_mut() {
        if !obj.contains_key("specifications") {
            if let Some(sj) = obj.get("specs_json").cloned() {
                obj.insert("specifications".to_string(), sj);
            }
        }
    }
    let compat_id = prepared
        .get("id")
        .and_then(Value::as_u64)
        .or_else(|| {
            prepared
                .get("id")
                .and_then(Value::as_str)
                .and_then(|s| s.rsplit(':').next())
                .and_then(|s| s.parse::<u64>().ok())
        })
        .unwrap_or(fallback_id);
    let norm = arr_compat::normalize_custom_format_v3(&prepared, compat_id, kind);
    if norm.get("id").and_then(Value::as_u64).is_some()
        && norm.get("includeCustomFormatWhenRenaming").is_some()
    {
        return norm;
    }
    let name = prepared
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Custom Format");
    let include_when_renaming = prepared
        .get("includeCustomFormatWhenRenaming")
        .or_else(|| prepared.get("include_when_renaming"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let specs = prepared
        .get("specifications")
        .cloned()
        .unwrap_or_else(|| json!([]));
    json!({
        "id": compat_id,
        "name": name,
        "includeCustomFormatWhenRenaming": include_when_renaming,
        "specifications": specs,
    })
}

pub(crate) async fn resolve_custom_format_id(
    st: &WebAppState,
    kind: MediaKind,
    id: u64,
) -> std::result::Result<String, Response> {
    match st.control.custom_formats_list(Some(kind)).await {
        Ok(Value::Array(arr)) => {
            if let Some(matched) = arr.iter().enumerate().find_map(|(idx, r)| {
                let rid = r.get("id").and_then(Value::as_str)?;
                let compat_id = rid
                    .rsplit(':')
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(idx as u64 + 1);
                if compat_id == id || rid == id.to_string() {
                    Some(rid.to_string())
                } else {
                    None
                }
            }) {
                Ok(matched)
            } else {
                Err(json_err(
                    StatusCode::NOT_FOUND,
                    format!("customformat {id} not found"),
                ))
            }
        }
        Ok(_) => Ok(id.to_string()),
        Err(e) if e.is_module_unavailable() => Ok(id.to_string()),
        Err(e) => Err(monarr_err_response(&e)),
    }
}

async fn quality_profile_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cfs = load_parsed_cfs(&st, MediaKind::Tv).await;
    let cf_refs: Vec<(u64, &monarr_scoring::CustomFormat)> =
        cfs.iter().map(|(cid, cf)| (*cid, cf)).collect();
    match st.control.sonarr_compat_quality_profiles().await {
        Ok(v) => {
            let found = v.as_array().and_then(|arr| {
                arr.iter().enumerate().find_map(|(idx, p)| {
                    let norm = arr_compat::normalize_quality_profile_v3(
                        p,
                        idx as u64 + 1,
                        MediaKind::Tv,
                        &cf_refs,
                    );
                    if norm.get("id").and_then(Value::as_u64) == Some(id) {
                        Some(norm)
                    } else {
                        None
                    }
                })
            });
            match found {
                Some(p) => Json(p).into_response(),
                None => json_err(
                    StatusCode::NOT_FOUND,
                    format!("qualityprofile {id} not found"),
                ),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn quality_profile_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("kind".to_string(), json!("tv"));
    }
    match st.control.quality_profile_upsert(body).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            let dto = hydrate_and_normalize_quality_profile_v3(&st, MediaKind::Tv, &v, 1).await;
            (StatusCode::CREATED, Json(dto)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn quality_profile_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Ok(rows) = st.control.quality_profiles_list(Some(MediaKind::Tv)).await {
        if let Some(arr) = rows.as_array() {
            if let Some(matched) = arr.iter().enumerate().find_map(|(idx, r)| {
                let rid = r.get("id").and_then(Value::as_str)?;
                let compat_id = rid
                    .strip_prefix("sonarr:")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or_else(|| deterministic_sonarr_id(rid, 100 + idx as u64));
                if compat_id == id || rid == id.to_string() {
                    Some(rid.to_string())
                } else {
                    None
                }
            }) {
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("id".to_string(), json!(matched));
                }
            }
        }
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("kind".to_string(), json!("tv"));
    }
    match st.control.quality_profile_upsert(body).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            let dto = hydrate_and_normalize_quality_profile_v3(&st, MediaKind::Tv, &v, id).await;
            Json(dto).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

#[derive(Debug, Default, Deserialize)]
struct QualityProfileDeleteQuery {
    apikey: Option<String>,
    #[serde(alias = "reassignTo")]
    reassign_to: Option<String>,
}

async fn quality_profile_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<QualityProfileDeleteQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let rows = st
        .control
        .quality_profiles_list(Some(MediaKind::Tv))
        .await
        .ok();
    let resolve_qp = |raw_num: u64| -> Option<String> {
        let arr = rows.as_ref()?.as_array()?;
        arr.iter().enumerate().find_map(|(idx, r)| {
            let rid = r.get("id").and_then(Value::as_str)?;
            let compat_id = rid
                .strip_prefix("sonarr:")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or_else(|| deterministic_sonarr_id(rid, 100 + idx as u64));
            if compat_id == raw_num || rid == raw_num.to_string() {
                Some(rid.to_string())
            } else {
                None
            }
        })
    };
    let target_id = resolve_qp(id).unwrap_or_else(|| id.to_string());
    let reassign_target = q
        .reassign_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<u64>()
                .ok()
                .and_then(resolve_qp)
                .unwrap_or_else(|| s.to_string())
        });
    match st
        .control
        .delete_quality_profile(&target_id, reassign_target.as_deref())
        .await
    {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => json_err(
            crate::parity_routes::policy_conflict_status(&e),
            e.to_string(),
        ),
    }
}

async fn custom_format_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.arr_compat_custom_formats(MediaKind::Tv).await {
        Ok(v) => {
            let found = v.as_array().and_then(|arr| {
                arr.iter().enumerate().find_map(|(idx, cf)| {
                    let norm = normalize_custom_format_dto(cf, idx as u64 + 1, MediaKind::Tv);
                    if norm.get("id").and_then(Value::as_u64) == Some(id) {
                        Some(norm)
                    } else {
                        None
                    }
                })
            });
            match found {
                Some(cf) => Json(cf).into_response(),
                None => json_err(
                    StatusCode::NOT_FOUND,
                    format!("customformat {id} not found"),
                ),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn custom_format_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("kind".to_string(), json!("tv"));
        if !obj.contains_key("include_when_renaming") {
            if let Some(v) = obj.get("includeCustomFormatWhenRenaming").cloned() {
                obj.insert("include_when_renaming".to_string(), v);
            }
        }
    }
    match st.control.custom_format_upsert(body).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            let dto = normalize_custom_format_dto(&v, 1, MediaKind::Tv);
            (StatusCode::CREATED, Json(dto)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn custom_format_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let resolved_id = match resolve_custom_format_id(&st, MediaKind::Tv, id).await {
        Ok(rid) => rid,
        Err(resp) => return resp,
    };
    if let Some(obj) = body.as_object_mut() {
        obj.insert("id".to_string(), json!(resolved_id));
        obj.insert("kind".to_string(), json!("tv"));
        if !obj.contains_key("include_when_renaming") {
            if let Some(v) = obj.get("includeCustomFormatWhenRenaming").cloned() {
                obj.insert("include_when_renaming".to_string(), v);
            }
        }
    }
    match st.control.custom_format_upsert(body).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            let dto = normalize_custom_format_dto(&v, id, MediaKind::Tv);
            Json(dto).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn custom_format_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let mut target_id = id.to_string();
    if let Ok(rows) = st.control.custom_formats_list(Some(MediaKind::Tv)).await {
        if let Some(arr) = rows.as_array() {
            if let Some(matched) = arr.iter().enumerate().find_map(|(idx, r)| {
                let rid = r.get("id").and_then(Value::as_str)?;
                let compat_id = rid
                    .rsplit(':')
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(idx as u64 + 1);
                if compat_id == id || rid == id.to_string() {
                    Some(rid.to_string())
                } else {
                    None
                }
            }) {
                target_id = matched;
            }
        }
    }
    match st.control.delete_custom_format(&target_id).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn delay_profile_row_to_sonarr(idx: usize, row: &Value) -> Value {
    let raw_id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    let id = raw_id
        .rsplit(':')
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(idx as u64 + 1);
    let pj = row.get("profile_json").unwrap_or(row);
    json!({
        "id": id,
        "name": row.get("name").cloned().unwrap_or(json!("Default")),
        "enableUsenet": pj.get("enable_usenet").and_then(Value::as_bool).unwrap_or(true),
        "enableTorrent": pj.get("enable_torrent").and_then(Value::as_bool).unwrap_or(true),
        "preferredProtocol": pj.get("preferred_protocol").and_then(Value::as_str).unwrap_or("torrent"),
        "usenetDelay": pj.get("usenet_delay_mins").and_then(Value::as_u64).unwrap_or(0),
        "torrentDelay": pj.get("torrent_delay_mins").and_then(Value::as_u64).unwrap_or(0),
        "bypassIfHighestQuality": pj.get("bypass_if_highest_quality").and_then(Value::as_bool).unwrap_or(false),
        "bypassIfAboveCustomFormatScore": pj.get("bypass_if_above_custom_format_score").and_then(Value::as_bool).unwrap_or(false),
        "minimumCustomFormatScore": pj.get("minimum_custom_format_score").and_then(Value::as_i64).unwrap_or(0),
        "order": row.get("order_index").and_then(Value::as_i64).unwrap_or(idx as i64 + 1),
        "tags": [],
    })
}

async fn delay_profiles_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.delay_profiles_list(Some(MediaKind::Tv)).await {
        Ok(v) => {
            let rows = v.as_array().cloned().unwrap_or_default();
            let mapped: Vec<Value> = rows
                .iter()
                .enumerate()
                .map(|(idx, r)| delay_profile_row_to_sonarr(idx, r))
                .collect();
            Json(Value::Array(mapped)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn delay_profile_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.delay_profiles_list(Some(MediaKind::Tv)).await {
        Ok(v) => {
            let rows = v.as_array().cloned().unwrap_or_default();
            let found = rows
                .iter()
                .enumerate()
                .map(|(idx, r)| delay_profile_row_to_sonarr(idx, r))
                .find(|dp| dp.get("id").and_then(Value::as_u64) == Some(id));
            match found {
                Some(dp) => Json(dp).into_response(),
                None => json_err(
                    StatusCode::NOT_FOUND,
                    format!("delayprofile {id} not found"),
                ),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn sonarr_delay_body_to_req(body: &Value, id_override: Option<String>) -> Value {
    let mut pj = serde_json::Map::new();
    if let Some(v) = body
        .get("enableUsenet")
        .or_else(|| body.get("enable_usenet"))
    {
        pj.insert("enable_usenet".to_string(), v.clone());
    }
    if let Some(v) = body
        .get("enableTorrent")
        .or_else(|| body.get("enable_torrent"))
    {
        pj.insert("enable_torrent".to_string(), v.clone());
    }
    if let Some(v) = body
        .get("preferredProtocol")
        .or_else(|| body.get("preferred_protocol"))
    {
        pj.insert("preferred_protocol".to_string(), v.clone());
    }
    if let Some(v) = body
        .get("usenetDelay")
        .or_else(|| body.get("usenet_delay_mins"))
    {
        pj.insert("usenet_delay_mins".to_string(), v.clone());
    }
    if let Some(v) = body
        .get("torrentDelay")
        .or_else(|| body.get("torrent_delay_mins"))
    {
        pj.insert("torrent_delay_mins".to_string(), v.clone());
    }
    if let Some(v) = body
        .get("bypassIfHighestQuality")
        .or_else(|| body.get("bypass_if_highest_quality"))
    {
        pj.insert("bypass_if_highest_quality".to_string(), v.clone());
    }
    if let Some(v) = body
        .get("bypassIfAboveCustomFormatScore")
        .or_else(|| body.get("bypass_if_above_custom_format_score"))
    {
        pj.insert("bypass_if_above_custom_format_score".to_string(), v.clone());
    }
    if let Some(v) = body
        .get("minimumCustomFormatScore")
        .or_else(|| body.get("minimum_custom_format_score"))
    {
        pj.insert("minimum_custom_format_score".to_string(), v.clone());
    }
    let mut out = json!({
        "kind": "tv",
        "name": body.get("name").and_then(Value::as_str).unwrap_or("Delay Profile"),
        "order_index": body.get("order").or_else(|| body.get("order_index")).and_then(Value::as_i64).unwrap_or(0),
        "profile_json": Value::Object(pj),
    });
    if let Some(rid) = id_override {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("id".to_string(), json!(rid));
        }
    }
    out
}

async fn resolve_sonarr_delay_id(st: &WebAppState, id: u64) -> Option<String> {
    let rows = st
        .control
        .delay_profiles_list(Some(MediaKind::Tv))
        .await
        .ok()?;
    let arr = rows.as_array()?;
    arr.iter().enumerate().find_map(|(idx, r)| {
        let raw_id = r.get("id").and_then(Value::as_str)?;
        let mapped = delay_profile_row_to_sonarr(idx, r);
        if mapped.get("id").and_then(Value::as_u64) == Some(id) || raw_id == id.to_string() {
            Some(raw_id.to_string())
        } else {
            None
        }
    })
}

async fn delay_profile_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let req = sonarr_delay_body_to_req(&body, None);
    match st.control.upsert_delay_profile(req).await {
        Ok(v) => (
            StatusCode::CREATED,
            Json(delay_profile_row_to_sonarr(0, &v)),
        )
            .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn delay_profile_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let resolved = resolve_sonarr_delay_id(&st, id)
        .await
        .unwrap_or_else(|| id.to_string());
    let req = sonarr_delay_body_to_req(&body, Some(resolved));
    match st.control.upsert_delay_profile(req).await {
        Ok(v) => Json(delay_profile_row_to_sonarr(0, &v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn delay_profile_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(resolved) = resolve_sonarr_delay_id(&st, id).await else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("delayprofile {id} not found"),
        );
    };
    match st.control.delete_delay_profile(&resolved).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

fn release_profile_row_to_sonarr(idx: usize, row: &Value) -> Value {
    let raw_id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    let id = raw_id
        .rsplit(':')
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(idx as u64 + 1);
    let pj = row.get("profile_json").unwrap_or(row);
    json!({
        "id": id,
        "name": row.get("name").cloned().unwrap_or(json!("Release Profile")),
        "enabled": row.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        "required": pj.get("required").cloned().unwrap_or_else(|| json!([])),
        "ignored": pj.get("ignored").cloned().unwrap_or_else(|| json!([])),
        "indexerId": 0,
        "tags": [],
    })
}

async fn release_profiles_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.release_profiles_list(Some(MediaKind::Tv)).await {
        Ok(v) => {
            let rows = v.as_array().cloned().unwrap_or_default();
            let mapped: Vec<Value> = rows
                .iter()
                .enumerate()
                .map(|(idx, r)| release_profile_row_to_sonarr(idx, r))
                .collect();
            Json(Value::Array(mapped)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn release_profile_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.release_profiles_list(Some(MediaKind::Tv)).await {
        Ok(v) => {
            let rows = v.as_array().cloned().unwrap_or_default();
            let found = rows
                .iter()
                .enumerate()
                .map(|(idx, r)| release_profile_row_to_sonarr(idx, r))
                .find(|rp| rp.get("id").and_then(Value::as_u64) == Some(id));
            match found {
                Some(rp) => Json(rp).into_response(),
                None => json_err(
                    StatusCode::NOT_FOUND,
                    format!("releaseprofile {id} not found"),
                ),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn sonarr_release_body_to_req(body: &Value, id_override: Option<String>) -> Value {
    let mut pj = serde_json::Map::new();
    if let Some(v) = body.get("required") {
        pj.insert("required".to_string(), v.clone());
    }
    if let Some(v) = body.get("ignored") {
        pj.insert("ignored".to_string(), v.clone());
    }
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let mut out = json!({
        "kind": "tv",
        "name": body.get("name").and_then(Value::as_str).unwrap_or("Release Profile"),
        "enabled": enabled,
        "profile_json": Value::Object(pj),
    });
    if let Some(rid) = id_override {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("id".to_string(), json!(rid));
        }
    }
    out
}

async fn resolve_sonarr_release_id(st: &WebAppState, id: u64) -> Option<String> {
    let rows = st
        .control
        .release_profiles_list(Some(MediaKind::Tv))
        .await
        .ok()?;
    let arr = rows.as_array()?;
    arr.iter().enumerate().find_map(|(idx, r)| {
        let raw_id = r.get("id").and_then(Value::as_str)?;
        let mapped = release_profile_row_to_sonarr(idx, r);
        if mapped.get("id").and_then(Value::as_u64) == Some(id) || raw_id == id.to_string() {
            Some(raw_id.to_string())
        } else {
            None
        }
    })
}

async fn release_profile_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let req = sonarr_release_body_to_req(&body, None);
    match st.control.upsert_release_profile(req).await {
        Ok(v) => (
            StatusCode::CREATED,
            Json(release_profile_row_to_sonarr(0, &v)),
        )
            .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn release_profile_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let resolved = resolve_sonarr_release_id(&st, id)
        .await
        .unwrap_or_else(|| id.to_string());
    let req = sonarr_release_body_to_req(&body, Some(resolved));
    match st.control.upsert_release_profile(req).await {
        Ok(v) => Json(release_profile_row_to_sonarr(0, &v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn release_profile_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(resolved) = resolve_sonarr_release_id(&st, id).await else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("releaseprofile {id} not found"),
        );
    };
    match st.control.delete_release_profile(&resolved).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn series_editor_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids: Vec<u64> = body
        .get("seriesIds")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    if ids.len() > 200 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "series/editor capped at 200 seriesIds per request",
        );
    }
    let mut updated = Vec::with_capacity(ids.len());
    for sid in ids {
        let mut patch = body.clone();
        if let Some(obj) = patch.as_object_mut() {
            obj.remove("seriesIds");
            obj.insert("id".to_string(), json!(sid));
        }
        match st.control.sonarr_compat_series_update(sid, patch).await {
            Ok(v) => updated.push(v),
            Err(e) => {
                if !updated.is_empty() {
                    cache.invalidate_library_and_wanted().await;
                }
                return monarr_err_response(&e);
            }
        }
    }
    if !updated.is_empty() {
        cache.invalidate_library_and_wanted().await;
    }
    Json(Value::Array(updated)).into_response()
}

async fn series_editor_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids: Vec<u64> = body
        .get("seriesIds")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    if ids.len() > 200 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "series/editor capped at 200 seriesIds per request",
        );
    }
    let delete_files = body
        .get("deleteFiles")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let add_exclusion = body
        .get("addImportListExclusion")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut results = Vec::with_capacity(ids.len());
    for sid in ids {
        match st
            .control
            .sonarr_compat_series_delete(sid, delete_files, add_exclusion)
            .await
        {
            Ok(v) => results.push(v),
            Err(e) => {
                if !results.is_empty() {
                    cache.invalidate_library_and_wanted().await;
                }
                return monarr_err_response(&e);
            }
        }
    }
    if !results.is_empty() {
        cache.invalidate_library_and_wanted().await;
    }
    Json(Value::Array(results)).into_response()
}

async fn release_search(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ReleaseSearchQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let mut series_id = q.series_id;
    let mut season_number = q.season_number;
    if series_id.is_none() {
        if let Some(ep_id) = q.episode_id {
            if let Ok(ep_val) = st
                .control
                .sonarr_compat_episodes(None, Some(vec![ep_id]), None, false)
                .await
            {
                if let Some(ep) = ep_val.as_array().and_then(|a| a.first()) {
                    series_id = ep.get("seriesId").and_then(Value::as_u64);
                    if season_number.is_none() {
                        season_number = ep
                            .get("seasonNumber")
                            .and_then(Value::as_i64)
                            .map(|s| s as i32);
                    }
                }
            }
        }
    }
    let Some(sid) = series_id else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "GET /api/v3/release requires seriesId or episodeId",
        );
    };
    let series_dto = match st.control.sonarr_compat_series_get(sid).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let tv_items = match st.control.list_library(Some(MediaKind::Tv)).await {
        Ok(items) => items,
        Err(e) => return monarr_err_response(&e),
    };
    let dto_path = series_dto.get("path").and_then(Value::as_str);
    let dto_tvdb = series_dto
        .get("tvdbId")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0);
    let dto_title = series_dto.get("title").and_then(Value::as_str);
    let Some(matched_item) = tv_items.into_iter().find(|it| {
        dto_path.is_some_and(|p| it.root_path.to_string_lossy() == p)
            || dto_tvdb.is_some_and(|tid| {
                it.metadata_json.get("tvdb_id").and_then(Value::as_u64) == Some(tid)
            })
            || dto_title.is_some_and(|t| it.title.eq_ignore_ascii_case(t))
    }) else {
        return json_err(StatusCode::NOT_FOUND, format!("series {sid} not found"));
    };

    let req = json!({
        "season": season_number,
        "user_invoked": true,
    });
    let report = match st.control.interactive_search(&matched_item.id, req).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };

    let results = report
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mapped: Vec<Value> = results
        .into_iter()
        .map(|r| {
            let cand = r.get("candidate").unwrap_or(&Value::Null);
            let rejections = r
                .get("rejections")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let approved = r.get("approved").and_then(Value::as_bool).unwrap_or(false);
            let title = cand
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            json!({
                "guid": cand.get("id").cloned().unwrap_or_else(|| json!(title)),
                "quality": {
                    "quality": { "name": r.get("quality").and_then(Value::as_str).unwrap_or("Unknown") },
                },
                "customFormats": r.get("matched_custom_formats").cloned().unwrap_or_else(|| json!([])),
                "customFormatScore": r.get("custom_format_score").and_then(Value::as_i64).unwrap_or(0),
                "size": cand.get("size_bytes").and_then(Value::as_u64).unwrap_or(0),
                "indexer": cand.get("indexer_name").or_else(|| cand.get("indexer_id")).cloned().unwrap_or(json!("Indexer")),
                "title": title,
                "approved": approved,
                "rejected": !approved,
                "rejections": rejections,
                "seeders": cand.get("seeders").cloned().unwrap_or(Value::Null),
                "leechers": cand.get("leechers").cloned().unwrap_or(Value::Null),
                "protocol": cand.get("protocol").and_then(Value::as_str).unwrap_or("torrent"),
                "downloadUrl": cand.get("download_url").cloned().unwrap_or(Value::Null),
                "infoHash": cand.get("info_hash").cloned().unwrap_or(Value::Null),
                "publishDate": cand.get("published_at").cloned().unwrap_or(Value::Null),
                "seriesId": sid,
                "seasonNumber": season_number,
                "candidate": cand,
                "nodeIds": r.get("target_node_ids").cloned().unwrap_or_else(|| json!([])),
            })
        })
        .collect();
    Json(Value::Array(mapped)).into_response()
}

async fn release_grab(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let resp = if let (Some(sid), Some(cand)) = (
        body.get("seriesId").and_then(Value::as_u64),
        body.get("candidate").cloned(),
    ) {
        if let Ok(series_dto) = st.control.sonarr_compat_series_get(sid).await {
            if let Ok(tv_items) = st.control.list_library(Some(MediaKind::Tv)).await {
                let dto_path = series_dto.get("path").and_then(Value::as_str);
                let dto_title = series_dto.get("title").and_then(Value::as_str);
                if let Some(it) = tv_items.into_iter().find(|it| {
                    dto_path.is_some_and(|p| it.root_path.to_string_lossy() == p)
                        || dto_title.is_some_and(|t| it.title.eq_ignore_ascii_case(t))
                }) {
                    let grab_req = json!({
                        "candidate": cand,
                        "profile": it.quality_profile,
                        "node_ids": body.get("nodeIds").cloned().unwrap_or_else(|| json!([])),
                    });
                    return match st.control.library_item_grab(&it.id, grab_req).await {
                        Ok(v) => {
                            cache.invalidate_transfers().await;
                            Json(v).into_response()
                        }
                        Err(e) => monarr_err_response(&e),
                    };
                }
            }
        }
        st.control.sonarr_compat_release_push(body).await
    } else {
        st.control.sonarr_compat_release_push(body).await
    };
    match resp {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn remove_queue_record(
    st: &WebAppState,
    cache: &WebReadCache,
    id: u64,
    q: &QueueDeleteQuery,
) -> std::result::Result<(), Response> {
    let queue_val = cache
        .get_sonarr_queue(st)
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let records = queue_val
        .get("records")
        .and_then(Value::as_array)
        .or_else(|| queue_val.as_array())
        .cloned()
        .unwrap_or_default();
    let Some(matched) = records
        .into_iter()
        .find(|rec| rec.get("id").and_then(Value::as_u64) == Some(id))
    else {
        return Err(json_err(
            StatusCode::NOT_FOUND,
            format!("queue item {id} not found"),
        ));
    };
    let Some(hash) = matched
        .get("downloadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("queue item {id} has no downloadId"),
        ));
    };

    if q.blocklist.unwrap_or(false) {
        st.control
            .blocklist_transfer(hash, "removed via Sonarr v3 queue delete")
            .await
            .map_err(|e| monarr_err_response(&e))?;
    }
    if q.remove_from_client.unwrap_or(true) {
        st.control
            .control_transfer(hash, TransferAction::Remove, DeletePolicy::SafeHardlink)
            .await
            .map_err(|e| monarr_err_response(&e))?;
    }
    Ok(())
}

async fn queue_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<QueueDeleteQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let _ = q.skip_redownload;
    if let Err(resp) = remove_queue_record(&st, &cache, id, &q).await {
        return resp;
    }
    cache.invalidate_transfers().await;
    Json(json!({ "deleted": true, "id": id })).into_response()
}

async fn queue_bulk_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<QueueDeleteQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids: Vec<u64> = body
        .get("ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    for id in &ids {
        if let Err(resp) = remove_queue_record(&st, &cache, *id, &q).await {
            cache.invalidate_transfers().await;
            return resp;
        }
    }
    cache.invalidate_transfers().await;
    Json(json!({ "deleted": ids.len(), "ids": ids })).into_response()
}

fn blocklist_row_to_sonarr(row: &Value) -> Value {
    let raw_id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    let cid = deterministic_sonarr_id(raw_id, 1);
    let series_id = row
        .get("catalog_item_id")
        .and_then(Value::as_str)
        .map(|s| deterministic_sonarr_id(s, 1));
    let ep_ids: Vec<u64> = row
        .get("node_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|nid| deterministic_sonarr_id(nid, 100_000_000))
                .collect()
        })
        .unwrap_or_default();
    json!({
        "id": cid,
        "internalId": raw_id,
        "seriesId": series_id,
        "episodeIds": ep_ids,
        "sourceTitle": row.get("source_title").cloned().unwrap_or(json!("")),
        "quality": row.get("quality_json").cloned().unwrap_or_else(|| json!({})),
        "languages": row.get("languages_json").cloned().unwrap_or_else(|| json!([])),
        "date": row.get("created_at").cloned().unwrap_or(Value::Null),
        "protocol": row.get("protocol").cloned().unwrap_or(json!("torrent")),
        "indexer": row.get("indexer").cloned().unwrap_or(Value::Null),
        "message": row.get("message").cloned().unwrap_or(Value::Null),
        "customFormats": [],
    })
}

async fn blocklist_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
    match st.control.blocklist_list(None).await {
        Ok(v) => {
            let rows = v.as_array().cloned().unwrap_or_default();
            let mapped: Vec<Value> = rows.iter().map(blocklist_row_to_sonarr).collect();
            let total = mapped.len();
            let wrapped = json!({
                "page": page,
                "pageSize": page_size,
                "sortKey": "date",
                "sortDirection": "descending",
                "totalRecords": total,
                "records": mapped,
            });
            Json(paginate_arr_response(wrapped, page, page_size)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn blocklist_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let rows = match st.control.blocklist_list(None).await {
        Ok(v) => v.as_array().cloned().unwrap_or_default(),
        Err(e) => return monarr_err_response(&e),
    };
    let num_id = id.parse::<u64>().ok();
    let matched_internal = rows.into_iter().find_map(|r| {
        let raw = r.get("id").and_then(Value::as_str)?.to_string();
        if raw == id || num_id.is_some_and(|n| deterministic_sonarr_id(&raw, 1) == n) {
            Some(raw)
        } else {
            None
        }
    });
    let Some(internal_id) = matched_internal else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("blocklist entry {id} not found"),
        );
    };
    match st.control.blocklist_remove(&internal_id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn blocklist_bulk_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids: Vec<u64> = body
        .get("ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    let rows = match st.control.blocklist_list(None).await {
        Ok(v) => v.as_array().cloned().unwrap_or_default(),
        Err(e) => return monarr_err_response(&e),
    };
    let mut removed = 0usize;
    for target in ids {
        if let Some(internal_id) = rows.iter().find_map(|r| {
            let raw = r.get("id").and_then(Value::as_str)?;
            if deterministic_sonarr_id(raw, 1) == target {
                Some(raw.to_string())
            } else {
                None
            }
        }) {
            match st.control.blocklist_remove(&internal_id).await {
                Ok(_) => removed += 1,
                Err(e) => return monarr_err_response(&e),
            }
        }
    }
    Json(json!({ "deleted": removed })).into_response()
}

fn import_list_row_to_sonarr(idx: usize, row: &Value) -> Value {
    let raw_id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    let id = deterministic_sonarr_id(raw_id, idx as u64 + 1);
    json!({
        "id": id,
        "monarrId": raw_id,
        "name": row.get("name").cloned().unwrap_or_else(|| json!("Import List")),
        "enable": row.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        "enableAuto": row.get("enable_auto_add").and_then(Value::as_bool).unwrap_or(true),
        "searchForMissingEpisodes": row.get("search_on_add").and_then(Value::as_bool).unwrap_or(false),
        "implementation": row.get("provider").cloned().unwrap_or_else(|| json!("rss_feed")),
        "rootFolderPath": row.get("root_path").cloned().unwrap_or_else(|| json!("/media/tv")),
        "fields": [],
    })
}

fn sonarr_import_list_body_to_req(body: &Value, id_override: Option<String>) -> Value {
    let mut out = json!({
        "name": body.get("name").and_then(Value::as_str).unwrap_or("Import List"),
        "kind": "tv",
        "provider": body.get("provider").or_else(|| body.get("implementation")).and_then(Value::as_str).unwrap_or("rss_feed"),
        "enabled": body.get("enable").or_else(|| body.get("enabled")).and_then(Value::as_bool).unwrap_or(true),
        "enable_auto_add": body.get("enableAuto").or_else(|| body.get("enable_auto_add")).and_then(Value::as_bool).unwrap_or(true),
        "search_on_add": body.get("searchForMissingEpisodes").or_else(|| body.get("search_on_add")).and_then(Value::as_bool).unwrap_or(false),
        "root_path": body.get("rootFolderPath").or_else(|| body.get("root_path")).cloned().unwrap_or(Value::Null),
    });
    if let Some(rid) = id_override {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("id".to_string(), json!(rid));
        }
    }
    out
}

async fn resolve_sonarr_import_list_id(st: &WebAppState, id: u64) -> Option<String> {
    let v = st
        .control
        .list_import_lists(Some(MediaKind::Tv))
        .await
        .ok()?;
    let arr = v
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| v.as_array())?;
    arr.iter().enumerate().find_map(|(idx, r)| {
        let raw = r.get("id").and_then(Value::as_str)?;
        if deterministic_sonarr_id(raw, idx as u64 + 1) == id || raw == id.to_string() {
            Some(raw.to_string())
        } else {
            None
        }
    })
}

async fn import_lists_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.list_import_lists(Some(MediaKind::Tv)).await {
        Ok(v) => {
            let arr = v
                .get("items")
                .and_then(Value::as_array)
                .or_else(|| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mapped: Vec<Value> = arr
                .iter()
                .enumerate()
                .map(|(idx, r)| import_list_row_to_sonarr(idx, r))
                .collect();
            Json(Value::Array(mapped)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn import_lists_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let req = sonarr_import_list_body_to_req(&body, None);
    match st.control.upsert_import_list(req).await {
        Ok(v) => (StatusCode::CREATED, Json(import_list_row_to_sonarr(0, &v))).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn import_list_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.list_import_lists(Some(MediaKind::Tv)).await {
        Ok(v) => {
            let arr = v
                .get("items")
                .and_then(Value::as_array)
                .or_else(|| v.as_array())
                .cloned()
                .unwrap_or_default();
            let found = arr
                .iter()
                .enumerate()
                .map(|(idx, r)| import_list_row_to_sonarr(idx, r))
                .find(|item| item.get("id").and_then(Value::as_u64) == Some(id));
            match found {
                Some(item) => Json(item).into_response(),
                None => json_err(StatusCode::NOT_FOUND, format!("importlist {id} not found")),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn import_list_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let resolved = resolve_sonarr_import_list_id(&st, id)
        .await
        .unwrap_or_else(|| id.to_string());
    let req = sonarr_import_list_body_to_req(&body, Some(resolved));
    match st.control.upsert_import_list(req).await {
        Ok(v) => Json(import_list_row_to_sonarr(0, &v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn import_list_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(resolved) = resolve_sonarr_import_list_id(&st, id).await else {
        return json_err(StatusCode::NOT_FOUND, format!("importlist {id} not found"));
    };
    match st.control.delete_import_list(&resolved).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn import_lists_sync_all(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let lists = match st.control.list_import_lists(Some(MediaKind::Tv)).await {
        Ok(v) => v
            .get("items")
            .and_then(Value::as_array)
            .or_else(|| v.as_array())
            .cloned()
            .unwrap_or_default(),
        Err(e) => return monarr_err_response(&e),
    };
    let mut synced = Vec::new();
    for l in lists {
        if let Some(lid) = l.get("id").and_then(Value::as_str) {
            if let Ok(rep) = st.control.sync_import_list(lid).await {
                synced.push(rep);
            }
        }
    }
    cache.invalidate_library_and_wanted().await;
    Json(json!({ "synced": synced.len(), "reports": synced })).into_response()
}

fn exclusion_row_to_sonarr(idx: usize, row: &Value) -> Value {
    let raw_id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    let tvdb_id = row
        .get("external_id")
        .and_then(Value::as_str)
        .and_then(|s| s.strip_prefix("tvdb:"))
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| row.get("tvdb_id").and_then(Value::as_u64))
        .unwrap_or(0);
    json!({
        "id": deterministic_sonarr_id(raw_id, idx as u64 + 1),
        "monarrId": raw_id,
        "tvdbId": tvdb_id,
        "title": row.get("title").cloned().unwrap_or_else(|| json!("")),
    })
}

async fn import_exclusions_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.list_import_exclusions(Some(MediaKind::Tv)).await {
        Ok(v) => {
            let arr = v
                .get("items")
                .and_then(Value::as_array)
                .or_else(|| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mapped: Vec<Value> = arr
                .iter()
                .enumerate()
                .map(|(idx, r)| exclusion_row_to_sonarr(idx, r))
                .collect();
            Json(Value::Array(mapped)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn import_exclusions_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let req = json!({
        "kind": "tv",
        "tvdb_id": body.get("tvdbId").or_else(|| body.get("tvdb_id")).cloned().unwrap_or(Value::Null),
        "external_id": body.get("external_id").cloned().unwrap_or(Value::Null),
        "title": body.get("title").and_then(Value::as_str).unwrap_or(""),
    });
    match st.control.add_import_exclusion(req).await {
        Ok(v) => (StatusCode::CREATED, Json(exclusion_row_to_sonarr(0, &v))).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn import_exclusions_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let rows = match st.control.list_import_exclusions(Some(MediaKind::Tv)).await {
        Ok(v) => v
            .get("items")
            .and_then(Value::as_array)
            .or_else(|| v.as_array())
            .cloned()
            .unwrap_or_default(),
        Err(e) => return monarr_err_response(&e),
    };
    let Some(resolved) = rows.iter().enumerate().find_map(|(idx, r)| {
        let raw = r.get("id").and_then(Value::as_str)?;
        if deterministic_sonarr_id(raw, idx as u64 + 1) == id || raw == id.to_string() {
            Some(raw.to_string())
        } else {
            None
        }
    }) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("importlistexclusion {id} not found"),
        );
    };
    match st.control.delete_import_exclusion(&resolved).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn import_exclusions_bulk_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids: Vec<u64> = body
        .get("ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    let rows = match st.control.list_import_exclusions(Some(MediaKind::Tv)).await {
        Ok(v) => v
            .get("items")
            .and_then(Value::as_array)
            .or_else(|| v.as_array())
            .cloned()
            .unwrap_or_default(),
        Err(e) => return monarr_err_response(&e),
    };
    let mut deleted = 0usize;
    for target in ids {
        if let Some(resolved) = rows.iter().enumerate().find_map(|(idx, r)| {
            let raw = r.get("id").and_then(Value::as_str)?;
            if deterministic_sonarr_id(raw, idx as u64 + 1) == target {
                Some(raw.to_string())
            } else {
                None
            }
        }) {
            if st.control.delete_import_exclusion(&resolved).await.is_ok() {
                deleted += 1;
            }
        }
    }
    Json(json!({ "deleted": deleted })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use monarr_core::config::WebConfig;
    use monarr_core::{
        EventBus, ModuleDescriptor, ModuleId, MonarrError, Result, SearchQuery, SecretString,
        TransferInfo,
    };
    use monarr_kernel::ControlPlane;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use tower::ServiceExt;

    struct MockSonarrControl {
        removed_hashes: Mutex<Vec<String>>,
        blocklisted_hashes: Mutex<Vec<String>>,
        removed_blocklist_ids: Mutex<Vec<String>>,
        updated_series: Mutex<Vec<(u64, Value)>>,
        deleted_series: Mutex<Vec<(u64, bool, bool)>>,
        upserted_qps: Mutex<Vec<Value>>,
    }

    impl MockSonarrControl {
        fn new() -> Self {
            Self {
                removed_hashes: Mutex::new(Vec::new()),
                blocklisted_hashes: Mutex::new(Vec::new()),
                removed_blocklist_ids: Mutex::new(Vec::new()),
                updated_series: Mutex::new(Vec::new()),
                deleted_series: Mutex::new(Vec::new()),
                upserted_qps: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for MockSonarrControl {
        async fn require_module_enabled(&self, _id: monarr_core::ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[monarr_core::ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::ModuleUnavailable("mock".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(Vec::new())
        }
        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            if matches!(action, TransferAction::Remove) {
                self.removed_hashes
                    .lock()
                    .unwrap()
                    .push(info_hash.to_string());
            }
            Ok(())
        }
        async fn blocklist_transfer(&self, info_hash: &str, _reason: &str) -> Result<Value> {
            self.blocklisted_hashes
                .lock()
                .unwrap()
                .push(info_hash.to_string());
            Ok(json!({ "blocklisted": true }))
        }
        async fn blocklist_list(&self, _item_id: Option<&str>) -> Result<Value> {
            Ok(json!([{
                "id": "bl-row-1",
                "catalog_item_id": "sonarr:10",
                "node_ids": ["sonarr:10:s01e01"],
                "source_title": "Bad.Show.S01E01.mkv",
                "protocol": "torrent",
                "indexer": "BTN",
                "quality_json": {},
                "languages_json": [],
                "message": "bad file",
                "created_at": "2026-12-04T00:00:00Z",
            }]))
        }
        async fn blocklist_remove(&self, id: &str) -> Result<Value> {
            self.removed_blocklist_ids
                .lock()
                .unwrap()
                .push(id.to_string());
            Ok(json!({ "deleted": 1, "id": id }))
        }
        async fn sonarr_compat_root_folders(&self) -> Result<Value> {
            Ok(json!([{
                "id": 1,
                "path": "/media/tv",
                "label": "tv",
                "accessible": true,
                "freeSpace": 123_456_789_u64,
                "totalSpace": 987_654_321_u64,
            }]))
        }
        async fn sonarr_compat_queue(&self) -> Result<Value> {
            Ok(json!({
                "page": 1,
                "pageSize": 20,
                "totalRecords": 1,
                "records": [{
                    "id": 42,
                    "seriesId": 10,
                    "title": "Severance.S02E01.1080p",
                    "downloadId": "AABBCCDD11223344",
                }]
            }))
        }
        async fn sonarr_compat_series_update(&self, id: u64, body: Value) -> Result<Value> {
            self.updated_series.lock().unwrap().push((id, body.clone()));
            Ok(json!({ "id": id, "updated": true }))
        }
        async fn sonarr_compat_series_delete(
            &self,
            id: u64,
            delete_files: bool,
            add_import_exclusion: bool,
        ) -> Result<Value> {
            self.deleted_series
                .lock()
                .unwrap()
                .push((id, delete_files, add_import_exclusion));
            Ok(json!({ "id": id, "deleted": true }))
        }
        async fn quality_profile_upsert(&self, req: Value) -> Result<Value> {
            self.upserted_qps.lock().unwrap().push(req.clone());
            Ok(req)
        }
        async fn delay_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!([{
                "id": "sonarr:dp:1",
                "name": "Default",
                "order_index": 1,
                "profile_json": { "enable_torrent": true, "torrent_delay_mins": 15 }
            }]))
        }
        async fn release_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!([{
                "id": "sonarr:rp:1",
                "name": "Prefer HDR",
                "enabled": true,
                "profile_json": { "required": ["HDR"], "ignored": ["CAM"] }
            }]))
        }
        async fn search_indexers(&self, _q: SearchQuery) -> Result<Value> {
            Ok(json!([]))
        }
        async fn list_library(
            &self,
            _kind: Option<MediaKind>,
        ) -> Result<Vec<monarr_core::CatalogItem>> {
            Ok(vec![monarr_core::CatalogItem {
                id: "sonarr:10".into(),
                kind: MediaKind::Tv,
                title: "Severance".into(),
                year: Some(2022),
                external_id: Some("tvdb:371980".into()),
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: PathBuf::from("/media/tv/Severance"),
                status: "wanted".into(),
                metadata_json: json!({ "tvdb_id": 371980 }),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }])
        }
        async fn sonarr_compat_series_get(&self, id: u64) -> Result<Value> {
            Ok(json!({
                "id": id,
                "title": "Severance",
                "path": "/media/tv/Severance",
                "tvdbId": 371980,
            }))
        }
        async fn interactive_search(&self, _item_id: &str, _req: Value) -> Result<Value> {
            Ok(json!({
                "results": [{
                    "candidate": {
                        "id": "cand-1",
                        "indexer_id": "btn",
                        "indexer_name": "BTN",
                        "title": "Severance.S02E01.1080p.WEB-DL-NTb",
                        "download_url": "https://btn.example/dl/1",
                        "size_bytes": 1_500_000_000_u64,
                        "seeders": 42,
                        "protocol": "torrent"
                    },
                    "quality": "WEBDL-1080p",
                    "custom_format_score": 150,
                    "matched_custom_formats": ["NTb"],
                    "approved": true,
                    "rejections": [],
                    "target_node_ids": ["sonarr:10:s02e01"]
                }]
            }))
        }
    }

    fn test_app(ctrl: Arc<MockSonarrControl>) -> Router {
        let cfg = WebConfig {
            sonarr_compat_api_key: Some(SecretString::new("sonarr-test-key")),
            ..Default::default()
        };
        let state = WebAppState {
            cfg,
            control: ctrl,
            mcp: None,
            events: EventBus::default(),
        };
        let cache = Arc::new(WebReadCache::new());
        router().layer(Extension(cache)).with_state(state)
    }

    #[tokio::test]
    async fn sonarr_compat_v3_full_surface_endpoints() {
        let ctrl = Arc::new(MockSonarrControl::new());
        let app = test_app(Arc::clone(&ctrl));

        // 1. /api/v3/diskspace returns real freeSpace & totalSpace
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/diskspace")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 64)
            .await
            .unwrap();
        let disks: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(disks[0]["freeSpace"], 123_456_789_u64);
        assert_eq!(disks[0]["totalSpace"], 987_654_321_u64);

        // 2. /api/v3/blocklist GET + DELETE
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/blocklist?page=1&pageSize=10")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bl_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(bl_json["totalRecords"], 1);
        let bl_cid = bl_json["records"][0]["id"].as_u64().unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/v3/blocklist/{bl_cid}"))
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            ctrl.removed_blocklist_ids.lock().unwrap().as_slice(),
            ["bl-row-1"]
        );

        // 3. /api/v3/queue/{id} DELETE removes from client & blocklists when requested
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v3/queue/42?removeFromClient=true&blocklist=true")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            ctrl.blocklisted_hashes.lock().unwrap().as_slice(),
            ["AABBCCDD11223344"]
        );
        assert_eq!(
            ctrl.removed_hashes.lock().unwrap().as_slice(),
            ["AABBCCDD11223344"]
        );

        // 4. /api/v3/series/editor PUT & DELETE
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v3/series/editor")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "seriesIds": [10, 11], "monitored": false }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(ctrl.updated_series.lock().unwrap().len(), 2);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v3/series/editor")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "seriesIds": [10], "deleteFiles": true, "addImportListExclusion": true }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            ctrl.deleted_series.lock().unwrap().as_slice(),
            [(10, true, true)]
        );

        // 5. /api/v3/release GET interactive search
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/release?seriesId=10&seasonNumber=2")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let releases: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(releases[0]["title"], "Severance.S02E01.1080p.WEB-DL-NTb");
        assert_eq!(releases[0]["customFormatScore"], 150);

        // 6. /api/v3/delayprofile & /api/v3/releaseprofile GET + /api/v3/qualityprofile POST
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/delayprofile")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/qualityprofile")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "name": "WEB-2160p" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(ctrl.upserted_qps.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn sonarr_compat_episode_and_file_routes_stream_json_and_map_not_found() {
        struct StreamingSonarrControl;

        #[async_trait]
        impl ControlPlane for StreamingSonarrControl {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true }))
            }
            async fn list_modules(&self) -> Vec<ModuleDescriptor> {
                Vec::new()
            }
            async fn toggle_module(
                &self,
                _id: ModuleId,
                _enabled: bool,
            ) -> Result<ModuleDescriptor> {
                Err(MonarrError::ModuleUnavailable("mock".into()))
            }
            async fn get_redacted_config(&self) -> Result<Value> {
                Ok(json!({}))
            }
            async fn patch_config(&self, _patch: Value) -> Result<Value> {
                Ok(json!({}))
            }
            async fn sonarr_compat_episodes(
                &self,
                series_id: Option<u64>,
                _episode_ids: Option<Vec<u64>>,
                _episode_file_id: Option<u64>,
                include_episode_file: bool,
            ) -> Result<Value> {
                if series_id == Some(999) {
                    return Err(MonarrError::NotFound("series 999 not found".into()));
                }
                Ok(json!([{
                    "id": 101,
                    "seriesId": series_id.unwrap_or(10),
                    "hasFile": include_episode_file,
                }]))
            }
            async fn sonarr_compat_episode_files_stream(
                &self,
                series_id: Option<u64>,
                _file_ids: Option<Vec<u64>>,
            ) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>>>> {
                if series_id == Some(999) {
                    return Err(MonarrError::NotFound("series 999 not found".into()));
                }
                let (tx, rx) = tokio::sync::mpsc::channel(4);
                tokio::spawn(async move {
                    let _ = tx.send(Ok(br#"[{"id":501,"#.to_vec())).await;
                    let _ = tx.send(Ok(br#""seriesId":10}]"#.to_vec())).await;
                });
                Ok(rx)
            }
        }

        let cfg = WebConfig {
            sonarr_compat_api_key: Some(SecretString::new("sonarr-test-key")),
            ..Default::default()
        };
        let state = WebAppState {
            cfg,
            control: Arc::new(StreamingSonarrControl),
            mcp: None,
            events: EventBus::default(),
        };
        let cache = Arc::new(WebReadCache::new());
        let app = router().layer(Extension(cache)).with_state(state);

        // 1. /api/v3/episode uses default ControlPlane stream fallback
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/episode?seriesId=10&includeEpisodeFile=true")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        let eps: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(eps, json!([{ "id": 101, "seriesId": 10, "hasFile": true }]));

        // 2. /api/v3/episodefile streams multi-chunk JSON
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/episodefile?seriesId=10")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        let files: Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(files, json!([{ "id": 501, "seriesId": 10 }]));

        // 3. Invalid seriesId returns HTTP 404 synchronously before streaming
        for uri in [
            "/api/v3/episode?seriesId=999",
            "/api/v3/episodefile?seriesId=999",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(uri)
                        .header("X-Api-Key", "sonarr-test-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "uri={uri}");
        }
    }
}
