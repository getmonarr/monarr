//! Temporary, isolated Radarr v3/v5 REST compatibility shim mounted under `/radarr`
//! when `web.enable_radarr_compat = true`.

use crate::arr_compat::{
    self, check_arr_auth, derive_authentication_mode, derive_url_base, normalize_paging,
    paginate_arr_response, parse_csv_u64, unauth_response, ApiKeyQuery, ArrCompatDomain,
    ManualImportQuery, PagingQuery, QueueDetailsQuery,
};
use crate::{bytes_json_response, err_status, json_err, WebAppState, WebReadCache};
use axum::extract::{Extension, OriginalUri, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use monarr_core::{redact_url_secrets, DeletePolicy, MediaKind, TransferAction};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;

const DOMAIN: ArrCompatDomain = ArrCompatDomain::Radarr;

#[derive(Debug, Default, Deserialize)]
struct MovieQuery {
    #[serde(rename = "tmdbId")]
    tmdb_id: Option<u64>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct MovieLookupQuery {
    term: Option<String>,
    #[serde(rename = "tmdbId")]
    tmdb_id: Option<u64>,
    #[serde(rename = "imdbId")]
    imdb_id: Option<String>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct MovieDeleteQuery {
    #[serde(rename = "deleteFiles")]
    delete_files: Option<bool>,
    #[serde(rename = "addImportExclusion")]
    add_import_exclusion: Option<bool>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct MovieFileQuery {
    #[serde(rename = "movieId")]
    movie_id: Option<u64>,
    #[serde(rename = "movieFileIds")]
    movie_file_ids: Option<String>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CalendarQuery {
    start: Option<String>,
    end: Option<String>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct MovieIdQuery {
    #[serde(rename = "movieId")]
    movie_id: Option<u64>,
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
        .route("/api/v3/diskspace", get(diskspace_list))
        .route("/api/v3/diskSpace", get(diskspace_list))
        .route(
            "/api/v3/qualityprofile",
            get(quality_profiles).post(quality_profile_create),
        )
        .route(
            "/api/v3/qualityProfile",
            get(quality_profiles).post(quality_profile_create),
        )
        .route("/api/v3/profile", get(quality_profiles))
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
        .route("/api/v3/qualitydefinition", get(quality_definitions))
        .route("/api/v3/qualityDefinition", get(quality_definitions))
        .route(
            "/api/v3/qualitydefinition/{id}",
            put(quality_definition_update),
        )
        .route(
            "/api/v3/qualityDefinition/{id}",
            put(quality_definition_update),
        )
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
        .route("/api/v3/tag", get(tags_list).post(tags_create))
        .route("/api/v3/tag/{id}", put(tags_update).delete(tags_delete))
        .route(
            "/api/v3/movie",
            get(movie_list).post(movie_add).put(movie_update_body),
        )
        .route(
            "/api/v3/movie/",
            get(movie_list).post(movie_add).put(movie_update_body),
        )
        .route(
            "/api/v3/movie/editor",
            put(movie_editor_put).delete(movie_editor_delete),
        )
        .route("/api/v3/movie/lookup", get(movie_lookup))
        .route("/api/v3/movie/lookup/tmdb", get(movie_lookup))
        .route("/api/v3/movie/lookup/imdb", get(movie_lookup))
        .route(
            "/api/v3/movie/{id}",
            get(movie_get).put(movie_update).delete(movie_delete),
        )
        .route("/api/v3/moviefile", get(movie_file_list))
        .route("/api/v3/movieFile", get(movie_file_list))
        .route(
            "/api/v3/moviefile/{id}",
            get(movie_file_get).delete(movie_file_delete),
        )
        .route(
            "/api/v3/movieFile/{id}",
            get(movie_file_get).delete(movie_file_delete),
        )
        .route("/api/v3/collection", get(collection_list))
        .route(
            "/api/v3/collection/{id}",
            get(collection_get).put(collection_update),
        )
        .route(
            "/api/v3/exclusions",
            get(exclusions_list).post(exclusion_add),
        )
        .route("/api/v3/exclusions/{id}", delete(exclusion_delete))
        .route(
            "/api/v3/importlist",
            get(importlist_list).post(importlist_create),
        )
        .route(
            "/api/v3/importList",
            get(importlist_list).post(importlist_create),
        )
        .route(
            "/api/v3/importlist/{id}",
            get(importlist_get)
                .put(importlist_update)
                .delete(importlist_delete),
        )
        .route(
            "/api/v3/importList/{id}",
            get(importlist_get)
                .put(importlist_update)
                .delete(importlist_delete),
        )
        .route("/api/v3/importlist/action/sync", post(importlist_sync_all))
        .route("/api/v3/command", get(command_list).post(command_post))
        .route("/api/v3/command/{id}", get(command_get))
        .route("/api/v3/release", get(release_search).post(release_grab))
        .route("/api/v3/release/push", post(release_push))
        .route("/api/v3/rename", get(rename_preview))
        .route("/api/v3/queue", get(queue_list))
        .route("/api/v3/queue/details", get(queue_details))
        .route("/api/v3/queue/grab/{id}", post(queue_grab))
        .route("/api/v3/queue/status", get(queue_status))
        .route("/api/v3/queue/bulk", delete(queue_bulk_delete))
        .route("/api/v3/queue/{id}", delete(queue_delete))
        .route("/api/v3/blocklist", get(blocklist_list))
        .route("/api/v3/blocklist/bulk", delete(blocklist_bulk_delete))
        .route("/api/v3/blocklist/{id}", delete(blocklist_delete))
        .route("/api/v3/history", get(history_list))
        .route("/api/v3/wanted/missing", get(wanted_missing))
        .route("/api/v3/wanted/cutoff", get(wanted_cutoff))
        .route("/api/v3/calendar", get(calendar_list))
        .route(
            "/api/v3/manualimport",
            get(manual_import_get).post(manual_import_post),
        )
        .route("/api/v3/health", get(health_list))
}

async fn api_versions(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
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
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let authentication = derive_authentication_mode(&st.cfg, DOMAIN);
    let url_base = derive_url_base(&headers, orig_uri.path(), "/radarr");
    Json(json!({
        "appName": "Radarr",
        "instanceName": "Monarr (Radarr Compat)",
        "version": "5.14.0.9383",
        "buildTime": "2026-12-01T00:00:00Z",
        "isDebug": false,
        "isProduction": true,
        "isAdmin": true,
        "isUserInteractive": false,
        "startupPath": "/app/radarr/bin",
        "appData": "/config",
        "osName": "alpine",
        "osVersion": "3.21",
        "isNetCore": true,
        "isLinux": true,
        "isOsx": false,
        "isWindows": false,
        "isDocker": true,
        "mode": "console",
        "branch": "master",
        "authentication": authentication,
        "sqliteVersion": "3.46.0",
        "migrationVersion": 236,
        "urlBase": url_base,
        "runtimeVersion": "8.0.0",
        "runtimeName": ".NET",
        "packageVersion": "5.14.0.9383",
        "packageAuthor": "monarr",
    }))
    .into_response()
}

async fn root_folders(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_root_folders().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn quality_profiles(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::quality_profiles_list(st, DOMAIN, headers, q).await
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

async fn movie_list(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<MovieQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if q.tmdb_id.is_none() {
        return match cache.get_radarr_movies_all_json(&st).await {
            Ok(bytes) => bytes_json_response((*bytes).clone()),
            Err(e) => json_err(err_status(&e), e.to_string()),
        };
    }
    match st.control.radarr_compat_movie_list(q.tmdb_id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn movie_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_movie_get(id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn movie_add(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_movie_add(body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn movie_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_movie_update(id, body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn movie_update_body(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(id) = body.get("id").and_then(Value::as_u64) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing movie 'id' in request body",
        );
    };
    match st.control.radarr_compat_movie_update(id, body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn movie_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<MovieDeleteQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st
        .control
        .radarr_compat_movie_delete(
            id,
            q.delete_files.unwrap_or(false),
            q.add_import_exclusion.unwrap_or(false),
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

async fn movie_lookup(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<MovieLookupQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let term = q.term.unwrap_or_default();
    match st
        .control
        .radarr_compat_lookup(&term, q.tmdb_id, q.imdb_id.as_deref())
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn movie_file_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<MovieFileQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let file_ids = match parse_csv_u64(q.movie_file_ids.as_deref()) {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    match st
        .control
        .radarr_compat_movie_files(q.movie_id, file_ids)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn movie_file_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st
        .control
        .radarr_compat_movie_files(None, Some(vec![id]))
        .await
    {
        Ok(v) => match v.as_array().and_then(|a| a.first()).cloned() {
            Some(mf) => Json(mf).into_response(),
            None => json_err(StatusCode::NOT_FOUND, format!("moviefile {id} not found")),
        },
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn movie_file_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_movie_file_delete(id).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn collection_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_collections().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn collection_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_collection_update(id, body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn exclusions_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_exclusions_list().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn exclusion_add(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_exclusion_add(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn exclusion_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_exclusion_delete(id).await {
        Ok(v) => Json(v).into_response(),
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

async fn release_push(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_release_push(body).await {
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
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 20);
    match cache.get_radarr_queue(&st).await {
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

async fn history_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
    let fetch_limit = page.saturating_mul(page_size).min(5000);
    match st.control.radarr_compat_history(fetch_limit).await {
        Ok(v) => Json(paginate_arr_response(v, page, page_size)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn wanted_missing(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
    let fetch_limit = page.saturating_mul(page_size).min(5000);
    match st.control.radarr_compat_wanted(false, fetch_limit).await {
        Ok(v) => Json(paginate_arr_response(v, page, page_size)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn wanted_cutoff(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
    let fetch_limit = page.saturating_mul(page_size).min(5000);
    match st.control.radarr_compat_wanted(true, fetch_limit).await {
        Ok(v) => Json(paginate_arr_response(v, page, page_size)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn calendar_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<CalendarQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_calendar(q.start, q.end).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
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

fn deterministic_blocklist_compat_id(raw: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in raw.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    700_000_000 + (hash % 100_000_000)
}

fn resolve_monarr_movie_id(movie_val: &Value, fallback_id: u64) -> String {
    movie_val
        .get("monarrId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            movie_val
                .get("tmdbId")
                .and_then(Value::as_u64)
                .map(|tid| format!("radarr:{tid}"))
        })
        .unwrap_or_else(|| format!("radarr:{fallback_id}"))
}

async fn diskspace_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(Value::Array(roots)) = st.control.radarr_compat_root_folders().await {
        for r in roots {
            if let Some(p) = r.get("path").and_then(Value::as_str) {
                if seen.insert(p.to_string()) {
                    out.push(json!({
                        "path": p,
                        "label": "Movies",
                        "freeSpace": r.get("freeSpace").and_then(Value::as_u64).unwrap_or(0),
                        "totalSpace": r.get("totalSpace").and_then(Value::as_u64).unwrap_or(0),
                    }));
                }
            }
        }
    }
    if let Ok(stats) = st.control.storage_stats().await {
        if let Some(dl_roots) = stats.get("download_roots").and_then(Value::as_array) {
            for r in dl_roots {
                let Some(p) = r.get("path").and_then(Value::as_str).or_else(|| r.as_str()) else {
                    continue;
                };
                if seen.insert(p.to_string()) {
                    out.push(json!({
                        "path": p,
                        "label": "Downloads",
                        "freeSpace": r.get("free_space_bytes").or_else(|| r.get("freeSpace")).and_then(Value::as_u64).unwrap_or(0),
                        "totalSpace": r.get("total_space_bytes").or_else(|| r.get("totalSpace")).and_then(Value::as_u64).unwrap_or(0),
                    }));
                }
            }
        }
    }
    Json(Value::Array(out)).into_response()
}

async fn quality_profile_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cfs = crate::sonarr_compat::load_parsed_cfs(&st, MediaKind::Movie).await;
    let cf_refs: Vec<(u64, &monarr_scoring::CustomFormat)> =
        cfs.iter().map(|(cid, cf)| (*cid, cf)).collect();
    match st.control.radarr_compat_quality_profiles().await {
        Ok(v) => {
            let found = v.as_array().and_then(|arr| {
                arr.iter().enumerate().find_map(|(idx, p)| {
                    let norm = arr_compat::normalize_quality_profile_v3(
                        p,
                        idx as u64 + 1,
                        MediaKind::Movie,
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
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn quality_profile_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("kind".to_string(), json!("movie"));
        obj.entry("source_app".to_string())
            .or_insert_with(|| json!("radarr-compat"));
    }
    match st.control.quality_profile_upsert(body).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            let dto = crate::sonarr_compat::hydrate_and_normalize_quality_profile_v3(
                &st,
                MediaKind::Movie,
                &v,
                1,
            )
            .await;
            (StatusCode::CREATED, Json(dto)).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn resolve_radarr_qp_id(
    st: &WebAppState,
    id: u64,
    fallback_prefix: bool,
) -> std::result::Result<String, Response> {
    match st
        .control
        .quality_profiles_list(Some(MediaKind::Movie))
        .await
    {
        Ok(Value::Array(arr)) => {
            if let Some(matched) = arr.iter().enumerate().find_map(|(idx, r)| {
                let rid = r.get("id").and_then(Value::as_str)?;
                let compat_id = rid
                    .strip_prefix("radarr:")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or_else(|| {
                        monarr_scoring::compat_quality_profile_id(rid, "radarr:", idx)
                    });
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
                    format!("qualityprofile {id} not found"),
                ))
            }
        }
        Ok(_) | Err(monarr_core::MonarrError::ModuleUnavailable(_)) => Ok(if fallback_prefix {
            format!("radarr:{id}")
        } else {
            id.to_string()
        }),
        Err(e) => Err(json_err(err_status(&e), e.to_string())),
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
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let resolved_id = match resolve_radarr_qp_id(&st, id, true).await {
        Ok(rid) => rid,
        Err(resp) => return resp,
    };
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Custom")
        .to_string();
    if let Some(obj) = body.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
    }
    let req = json!({
        "id": resolved_id,
        "kind": "movie",
        "name": name,
        "source_app": "radarr-compat",
        "profile_json": body,
    });
    match st.control.quality_profile_upsert(req).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            let dto = crate::sonarr_compat::hydrate_and_normalize_quality_profile_v3(
                &st,
                MediaKind::Movie,
                &v,
                id,
            )
            .await;
            Json(dto).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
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
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let target_id = match resolve_radarr_qp_id(&st, id, false).await {
        Ok(rid) => rid,
        Err(resp) => return resp,
    };
    let reassign_target = match q
        .reassign_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            if let Ok(num) = raw.parse::<u64>() {
                Some(
                    resolve_radarr_qp_id(&st, num, false)
                        .await
                        .unwrap_or_else(|_| raw.to_string()),
                )
            } else {
                Some(raw.to_string())
            }
        }
        None => None,
    };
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

async fn quality_definition_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("kind".to_string(), json!("movie"));
        obj.entry("id".to_string()).or_insert_with(|| json!(id));
    }
    match st.control.quality_definition_upsert(body).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn custom_format_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.arr_compat_custom_formats(MediaKind::Movie).await {
        Ok(v) => {
            let found = v.as_array().and_then(|arr| {
                arr.iter().enumerate().find_map(|(idx, cf)| {
                    let norm = crate::sonarr_compat::normalize_custom_format_dto(
                        cf,
                        idx as u64 + 1,
                        MediaKind::Movie,
                    );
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
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn custom_format_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(StatusCode::BAD_REQUEST, "custom format missing 'name'");
    };
    let req = json!({
        "kind": "movie",
        "name": name,
        "include_when_renaming": body
            .get("includeCustomFormatWhenRenaming")
            .or_else(|| body.get("include_when_renaming"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        "specifications": body.get("specifications").cloned().unwrap_or_else(|| json!([])),
    });
    match st.control.custom_format_upsert(req).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            let dto = crate::sonarr_compat::normalize_custom_format_dto(&v, 1, MediaKind::Movie);
            (StatusCode::CREATED, Json(dto)).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn custom_format_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(StatusCode::BAD_REQUEST, "custom format missing 'name'");
    };
    let resolved_id =
        match crate::sonarr_compat::resolve_custom_format_id(&st, MediaKind::Movie, id).await {
            Ok(rid) => rid,
            Err(resp) => return resp,
        };
    let req = json!({
        "id": resolved_id,
        "kind": "movie",
        "name": name,
        "include_when_renaming": body
            .get("includeCustomFormatWhenRenaming")
            .or_else(|| body.get("include_when_renaming"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        "specifications": body.get("specifications").cloned().unwrap_or_else(|| json!([])),
    });
    match st.control.custom_format_upsert(req).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            let dto = crate::sonarr_compat::normalize_custom_format_dto(&v, id, MediaKind::Movie);
            Json(dto).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn custom_format_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let target_id =
        match crate::sonarr_compat::resolve_custom_format_id(&st, MediaKind::Movie, id).await {
            Ok(rid) => rid,
            Err(resp) => return resp,
        };
    match st.control.delete_custom_format(&target_id).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn movie_editor_put(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids: Vec<u64> = body
        .get("movieIds")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).take(200).collect())
        .unwrap_or_default();
    if ids.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "movie/editor missing 'movieIds'");
    }
    let mut patch = serde_json::Map::new();
    for k in [
        "monitored",
        "qualityProfileId",
        "minimumAvailability",
        "rootFolderPath",
        "moveFiles",
        "tags",
    ] {
        if let Some(v) = body.get(k) {
            patch.insert(k.to_string(), v.clone());
        }
    }
    let patch_val = Value::Object(patch);
    let mut updated = Vec::new();
    for id in ids {
        match st
            .control
            .radarr_compat_movie_update(id, patch_val.clone())
            .await
        {
            Ok(v) => updated.push(v),
            Err(e) => return json_err(err_status(&e), e.to_string()),
        }
    }
    cache.invalidate_library_and_wanted().await;
    Json(Value::Array(updated)).into_response()
}

async fn movie_editor_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids: Vec<u64> = body
        .get("movieIds")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).take(200).collect())
        .unwrap_or_default();
    if ids.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "movie/editor delete missing 'movieIds'",
        );
    }
    let delete_files = body
        .get("deleteFiles")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let add_exclusion = body
        .get("addImportExclusion")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    for id in &ids {
        if let Err(e) = st
            .control
            .radarr_compat_movie_delete(*id, delete_files, add_exclusion)
            .await
        {
            return json_err(err_status(&e), e.to_string());
        }
    }
    cache.invalidate_library_and_wanted().await;
    Json(json!({ "deleted": ids.len(), "movieIds": ids })).into_response()
}

async fn collection_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_collections().await {
        Ok(Value::Array(cols)) => {
            if let Some(found) = cols.into_iter().find(|c| {
                c.get("id").and_then(Value::as_u64) == Some(id)
                    || c.get("tmdbId").and_then(Value::as_u64) == Some(id)
            }) {
                Json(found).into_response()
            } else {
                json_err(StatusCode::NOT_FOUND, format!("collection {id} not found"))
            }
        }
        Ok(_) => json_err(StatusCode::NOT_FOUND, format!("collection {id} not found")),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

fn radarr_stable_id(raw: &str, fallback: u64) -> u64 {
    raw.rsplit(':')
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ fallback;
            for b in raw.as_bytes() {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            (h & 0x7fff_ffff).max(1)
        })
}

fn import_list_row_to_radarr(idx: usize, row: &Value) -> Value {
    let raw_id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    let id = radarr_stable_id(raw_id, idx as u64 + 1);
    json!({
        "id": id,
        "monarrId": raw_id,
        "name": row.get("name").cloned().unwrap_or_else(|| json!("Import List")),
        "enabled": row.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        "enableAuto": row.get("enable_auto_add").and_then(Value::as_bool).unwrap_or(true),
        "searchOnAdd": row.get("search_on_add").and_then(Value::as_bool).unwrap_or(false),
        "implementation": row.get("provider").cloned().unwrap_or_else(|| json!("rss_feed")),
        "rootFolderPath": row.get("root_path").cloned().unwrap_or_else(|| json!("/media/movies")),
        "fields": [],
    })
}

fn radarr_import_list_body_to_req(body: &Value, id_override: Option<String>) -> Value {
    let mut out = json!({
        "name": body.get("name").and_then(Value::as_str).unwrap_or("Import List"),
        "kind": "movie",
        "provider": body.get("provider").or_else(|| body.get("implementation")).and_then(Value::as_str).unwrap_or("rss_feed"),
        "enabled": body.get("enabled").or_else(|| body.get("enable")).and_then(Value::as_bool).unwrap_or(true),
        "enable_auto_add": body.get("enableAuto").or_else(|| body.get("enable_auto_add")).and_then(Value::as_bool).unwrap_or(true),
        "search_on_add": body.get("searchOnAdd").or_else(|| body.get("search_on_add")).and_then(Value::as_bool).unwrap_or(false),
        "root_path": body.get("rootFolderPath").or_else(|| body.get("root_path")).cloned().unwrap_or(Value::Null),
    });
    if let Some(rid) = id_override {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("id".to_string(), json!(rid));
        }
    }
    out
}

async fn resolve_radarr_import_list_id(st: &WebAppState, id: u64) -> Option<String> {
    let v = st
        .control
        .list_import_lists(Some(MediaKind::Movie))
        .await
        .ok()?;
    let arr = v
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| v.as_array())?;
    arr.iter().enumerate().find_map(|(idx, r)| {
        let raw = r.get("id").and_then(Value::as_str)?;
        if radarr_stable_id(raw, idx as u64 + 1) == id || raw == id.to_string() {
            Some(raw.to_string())
        } else {
            None
        }
    })
}

async fn importlist_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.list_import_lists(Some(MediaKind::Movie)).await {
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
                .map(|(idx, r)| import_list_row_to_radarr(idx, r))
                .collect();
            Json(Value::Array(mapped)).into_response()
        }
        Err(monarr_core::MonarrError::ModuleUnavailable(_)) => Json(json!([])).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn importlist_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let req = radarr_import_list_body_to_req(&body, None);
    match st.control.upsert_import_list(req).await {
        Ok(v) => (StatusCode::CREATED, Json(import_list_row_to_radarr(0, &v))).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn importlist_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.list_import_lists(Some(MediaKind::Movie)).await {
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
                .map(|(idx, r)| import_list_row_to_radarr(idx, r))
                .find(|item| item.get("id").and_then(Value::as_u64) == Some(id));
            match found {
                Some(item) => Json(item).into_response(),
                None => json_err(StatusCode::NOT_FOUND, format!("importlist {id} not found")),
            }
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn importlist_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let resolved = resolve_radarr_import_list_id(&st, id)
        .await
        .unwrap_or_else(|| id.to_string());
    let req = radarr_import_list_body_to_req(&body, Some(resolved));
    match st.control.upsert_import_list(req).await {
        Ok(v) => Json(import_list_row_to_radarr(0, &v)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn importlist_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(resolved) = resolve_radarr_import_list_id(&st, id).await else {
        return json_err(StatusCode::NOT_FOUND, format!("importlist {id} not found"));
    };
    match st.control.delete_import_list(&resolved).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn importlist_sync_all(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let lists = match st.control.list_import_lists(Some(MediaKind::Movie)).await {
        Ok(v) => v
            .get("items")
            .and_then(Value::as_array)
            .or_else(|| v.as_array())
            .cloned()
            .unwrap_or_default(),
        Err(e) => return json_err(err_status(&e), e.to_string()),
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

async fn release_search(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<MovieIdQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(movie_id) = q.movie_id else {
        return json_err(StatusCode::BAD_REQUEST, "GET /release requires 'movieId'");
    };
    let movie_val = match st.control.radarr_compat_movie_get(movie_id).await {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    let item_id = resolve_monarr_movie_id(&movie_val, movie_id);
    let rep = match st
        .control
        .interactive_search(&item_id, json!({ "user_invoked": true }))
        .await
    {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    let mut out = Vec::new();
    for (idx, r) in rep
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(250)
        .enumerate()
    {
        let cand = r.get("candidate").cloned().unwrap_or(Value::Null);
        let title = cand
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let dl_url = cand
            .get("download_url")
            .and_then(Value::as_str)
            .map(redact_url_secrets)
            .unwrap_or_default();
        let approved = r.get("approved").and_then(Value::as_bool).unwrap_or(false);
        let rejs: Vec<String> = r
            .get("rejections")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|rj| {
                rj.get("message")
                    .and_then(Value::as_str)
                    .or_else(|| rj.as_str())
                    .map(ToOwned::to_owned)
            })
            .collect();
        let cfs: Vec<Value> = r
            .get("matched_custom_formats")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|cf| cf.as_str().map(|n| json!({ "name": n })))
            .collect();
        out.push(json!({
            "guid": cand.get("id").cloned().unwrap_or_else(|| json!(idx.to_string())),
            "qualityWeight": idx + 1,
            "quality": {
                "quality": {
                    "name": r.get("quality_label").and_then(Value::as_str).unwrap_or("Unknown")
                }
            },
            "customFormats": cfs,
            "customFormatScore": r.get("custom_format_score").and_then(Value::as_i64).unwrap_or(0),
            "size": cand.get("size_bytes").and_then(Value::as_u64).unwrap_or(0),
            "indexerId": cand.get("indexer_id").cloned().unwrap_or_else(|| json!("0")),
            "indexer": cand.get("indexer_name").cloned().unwrap_or_else(|| json!("Indexer")),
            "title": title,
            "approved": approved,
            "temporarilyRejected": r.get("temporarily_rejected").and_then(Value::as_bool).unwrap_or(false),
            "rejected": !approved,
            "rejections": rejs,
            "publishDate": cand.get("published_at").cloned().unwrap_or(Value::Null),
            "downloadUrl": dl_url,
            "infoHash": cand.get("info_hash").cloned().unwrap_or(Value::Null),
            "protocol": cand.get("protocol").and_then(Value::as_str).unwrap_or("torrent"),
            "seeders": cand.get("seeders").cloned().unwrap_or(Value::Null),
            "leechers": cand.get("leechers").cloned().unwrap_or(Value::Null),
            "movieId": movie_id,
            "candidate": cand,
        }));
    }
    Json(Value::Array(out)).into_response()
}

async fn release_grab(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(movie_id) = body.get("movieId").and_then(Value::as_u64) else {
        return json_err(StatusCode::BAD_REQUEST, "POST /release missing 'movieId'");
    };
    let movie_val = match st.control.radarr_compat_movie_get(movie_id).await {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    let item_id = resolve_monarr_movie_id(&movie_val, movie_id);
    let cand = if let Some(c) = body.get("candidate") {
        c.clone()
    } else {
        json!({
            "id": body.get("guid").cloned().unwrap_or_else(|| json!("manual-grab")),
            "indexer_id": body.get("indexerId").cloned().unwrap_or_else(|| json!("radarr-compat")),
            "indexer_name": body.get("indexer").cloned().unwrap_or_else(|| json!("Radarr Compat")),
            "title": body.get("title").cloned().unwrap_or_else(|| json!("")),
            "download_url": body.get("downloadUrl").cloned().unwrap_or_else(|| json!("")),
            "info_hash": body.get("infoHash").cloned().unwrap_or(Value::Null),
            "size_bytes": body.get("size").and_then(Value::as_u64).unwrap_or(0),
            "seeders": body.get("seeders").cloned().unwrap_or(Value::Null),
            "leechers": body.get("leechers").cloned().unwrap_or(Value::Null),
            "is_freeleech": false,
            "download_volume_factor": 1.0,
            "upload_volume_factor": 1.0,
            "categories": [2000],
            "protocol": body.get("protocol").and_then(Value::as_str).unwrap_or("torrent"),
        })
    };
    let req = json!({
        "candidate": cand,
        "category": "movies",
    });
    match st.control.library_item_grab(&item_id, req).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn rename_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<MovieIdQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(movie_id) = q.movie_id else {
        return json_err(StatusCode::BAD_REQUEST, "GET /rename requires 'movieId'");
    };
    let movie_val = match st.control.radarr_compat_movie_get(movie_id).await {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    let item_id = resolve_monarr_movie_id(&movie_val, movie_id);
    let preview = match st.control.rename_preview(&item_id).await {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    let compat_files = st
        .control
        .radarr_compat_movie_files(Some(movie_id), None)
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    let mut out = Vec::new();
    for item in preview
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let existing = item
            .get("current_path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let new_path = item
            .get("proposed_path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if existing.is_empty() || new_path.is_empty() || existing == new_path {
            continue;
        }
        let file_compat_id = compat_files
            .iter()
            .find(|f| f.get("path").and_then(Value::as_str) == Some(existing))
            .and_then(|f| f.get("id").and_then(Value::as_u64))
            .unwrap_or(1);
        out.push(json!({
            "movieId": movie_id,
            "movieFileId": file_compat_id,
            "existingPath": existing,
            "newPath": new_path,
        }));
    }
    Json(Value::Array(out)).into_response()
}

async fn remove_queue_id_internal(
    st: &WebAppState,
    queue_records: &[Value],
    queue_id: u64,
    remove_from_client: bool,
    blocklist: bool,
    skip_redownload: bool,
) -> Result<Value, (StatusCode, String)> {
    let rec = queue_records
        .iter()
        .find(|r| r.get("id").and_then(Value::as_u64) == Some(queue_id))
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                format!("queue id {queue_id} not found"),
            )
        })?;
    let info_hash = rec
        .get("downloadId")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "queue item missing downloadId".to_string(),
            )
        })?;
    let movie_id = rec.get("movieId").and_then(Value::as_u64);
    if blocklist {
        if let Err(e) = st
            .control
            .blocklist_transfer(info_hash, "Removed from Radarr compat queue")
            .await
        {
            return Err((err_status(&e), e.to_string()));
        }
    }
    if remove_from_client {
        if let Err(e) = st
            .control
            .control_transfer(
                info_hash,
                TransferAction::Remove,
                DeletePolicy::SafeHardlink,
            )
            .await
        {
            return Err((err_status(&e), e.to_string()));
        }
    }
    if !skip_redownload {
        if let Some(mid) = movie_id {
            let _ = st
                .control
                .arr_compat_command_execute(
                    "radarr",
                    json!({
                        "name": "MoviesSearch",
                        "movieId": mid,
                    }),
                )
                .await;
        }
    }
    Ok(json!({
        "id": queue_id,
        "removedFromClient": remove_from_client,
        "blocklisted": blocklist,
    }))
}

async fn queue_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<QueueDeleteQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let queue_val = match st.control.radarr_compat_queue().await {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    let records = queue_val
        .get("records")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let res = remove_queue_id_internal(
        &st,
        &records,
        id,
        q.remove_from_client.unwrap_or(true),
        q.blocklist.unwrap_or(false),
        q.skip_redownload.unwrap_or(false),
    )
    .await;
    match res {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err((code, msg)) => json_err(code, msg),
    }
}

async fn queue_bulk_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<QueueDeleteQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids: Vec<u64> = body
        .get("ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).take(200).collect())
        .unwrap_or_default();
    if ids.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "queue/bulk missing 'ids'");
    }
    let queue_val = match st.control.radarr_compat_queue().await {
        Ok(v) => v,
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    let records = queue_val
        .get("records")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut removed = Vec::new();
    for id in ids {
        match remove_queue_id_internal(
            &st,
            &records,
            id,
            q.remove_from_client.unwrap_or(true),
            q.blocklist.unwrap_or(false),
            q.skip_redownload.unwrap_or(false),
        )
        .await
        {
            Ok(v) => removed.push(v),
            Err((code, msg)) => return json_err(code, msg),
        }
    }
    cache.invalidate_transfers().await;
    Json(Value::Array(removed)).into_response()
}

fn map_blocklist_row_to_radarr(row: &Value) -> Value {
    let raw_id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    json!({
        "id": deterministic_blocklist_compat_id(raw_id),
        "monarrId": raw_id,
        "sourceTitle": row.get("source_title").cloned().unwrap_or_else(|| json!("")),
        "quality": row.get("quality_json").cloned().unwrap_or_else(|| json!({})),
        "languages": row.get("languages_json").cloned().unwrap_or_else(|| json!([])),
        "date": row.get("created_at").cloned().unwrap_or(Value::Null),
        "protocol": row.get("protocol").cloned().unwrap_or_else(|| json!("torrent")),
        "indexer": row.get("indexer").cloned().unwrap_or(Value::Null),
        "message": row.get("message").cloned().unwrap_or(Value::Null),
        "infoHash": row.get("info_hash").cloned().unwrap_or(Value::Null),
    })
}

async fn blocklist_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
    let rows = match st.control.blocklist_list(None).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    let mapped: Vec<Value> = rows.iter().map(map_blocklist_row_to_radarr).collect();
    let total = mapped.len();
    let offset = (page - 1).saturating_mul(page_size);
    let paged: Vec<Value> = mapped.into_iter().skip(offset).take(page_size).collect();
    Json(json!({
        "page": page,
        "pageSize": page_size,
        "sortKey": "date",
        "sortDirection": "descending",
        "totalRecords": total,
        "records": paged,
    }))
    .into_response()
}

fn resolve_blocklist_uuid(rows: &[Value], id_or_compat: &str) -> Option<String> {
    if let Ok(compat_id) = id_or_compat.parse::<u64>() {
        rows.iter()
            .filter_map(|r| r.get("id").and_then(Value::as_str))
            .find(|raw| deterministic_blocklist_compat_id(raw) == compat_id || *raw == id_or_compat)
            .map(ToOwned::to_owned)
    } else {
        rows.iter()
            .filter_map(|r| r.get("id").and_then(Value::as_str))
            .find(|raw| *raw == id_or_compat)
            .map(ToOwned::to_owned)
    }
}

async fn blocklist_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let rows = match st.control.blocklist_list(None).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    let Some(uuid) = resolve_blocklist_uuid(&rows, &id) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("blocklist entry '{id}' not found"),
        );
    };
    match st.control.blocklist_remove(&uuid).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn blocklist_bulk_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids: Vec<String> = body
        .get("ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_u64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(ToOwned::to_owned))
                })
                .take(200)
                .collect()
        })
        .unwrap_or_default();
    if ids.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "blocklist/bulk missing 'ids'");
    }
    let rows = match st.control.blocklist_list(None).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return json_err(err_status(&e), e.to_string()),
    };
    let mut deleted = 0usize;
    for raw in ids {
        if let Some(uuid) = resolve_blocklist_uuid(&rows, &raw) {
            if let Err(e) = st.control.blocklist_remove(&uuid).await {
                return json_err(err_status(&e), e.to_string());
            }
            deleted += 1;
        }
    }
    Json(json!({ "deleted": deleted })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_router;
    use async_trait::async_trait;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, Result, SecretString};
    use monarr_kernel::ControlPlane;
    use std::sync::Mutex;
    use tower::ServiceExt;

    #[derive(Default)]
    struct RadarrWebMock {
        updated_movies: Mutex<Vec<(u64, Value)>>,
        deleted_movies: Mutex<Vec<(u64, bool, bool)>>,
        grabbed: Mutex<Vec<(String, Value)>>,
        blocklisted_transfers: Mutex<Vec<(String, String)>>,
        removed_transfers: Mutex<Vec<String>>,
        executed_commands: Mutex<Vec<Value>>,
        removed_blocklist: Mutex<Vec<String>>,
        upserted_cfs: Mutex<Vec<Value>>,
        upserted_qps: Mutex<Vec<Value>>,
        upserted_qdefs: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl ControlPlane for RadarrWebMock {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(monarr_core::MonarrError::ModuleUnavailable("test".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn storage_stats(&self) -> Result<Value> {
            Ok(json!({
                "download_roots": [{
                    "path": "/downloads",
                    "free_space_bytes": 500_000_000_u64,
                    "total_space_bytes": 1_000_000_000_u64
                }]
            }))
        }
        async fn radarr_compat_root_folders(&self) -> Result<Value> {
            Ok(json!([{
                "id": 1,
                "path": "/media/movies",
                "accessible": true,
                "freeSpace": 900_000_000_u64,
                "totalSpace": 2_000_000_000_u64
            }]))
        }
        async fn radarr_compat_movie_get(&self, id: u64) -> Result<Value> {
            Ok(json!({
                "id": id,
                "monarrId": format!("radarr:{id}"),
                "tmdbId": id,
                "title": "Arrival"
            }))
        }
        async fn radarr_compat_movie_update(&self, id: u64, body: Value) -> Result<Value> {
            self.updated_movies.lock().unwrap().push((id, body.clone()));
            Ok(json!({ "id": id, "updated": body }))
        }
        async fn radarr_compat_movie_delete(
            &self,
            id: u64,
            delete_files: bool,
            add_import_exclusion: bool,
        ) -> Result<Value> {
            self.deleted_movies
                .lock()
                .unwrap()
                .push((id, delete_files, add_import_exclusion));
            Ok(json!({ "deleted": id }))
        }
        async fn radarr_compat_collections(&self) -> Result<Value> {
            Ok(
                json!([{ "id": 422837, "tmdbId": 422837, "title": "Dune Collection", "monitored": true }]),
            )
        }
        async fn interactive_search(&self, _item_id: &str, _req: Value) -> Result<Value> {
            Ok(json!({
                "results": [{
                    "approved": true,
                    "temporarily_rejected": false,
                    "quality_label": "WEBDL-1080p",
                    "custom_format_score": 150,
                    "matched_custom_formats": ["x265"],
                    "rejections": [],
                    "candidate": {
                        "id": "cand-1",
                        "indexer_id": "ptp",
                        "indexer_name": "PTP",
                        "title": "Arrival.2016.1080p.WEB-DL.x265-GRP",
                        "download_url": "https://ptp.example/dl?passkey=secret",
                        "info_hash": "hash1234",
                        "size_bytes": 4_000_000_000_u64,
                        "protocol": "torrent",
                        "seeders": 25,
                        "leechers": 2
                    }
                }]
            }))
        }
        async fn library_item_grab(&self, item_id: &str, req: Value) -> Result<Value> {
            self.grabbed
                .lock()
                .unwrap()
                .push((item_id.to_string(), req.clone()));
            Ok(json!({ "grabbed": true, "infoHash": "hash1234" }))
        }
        async fn rename_preview(&self, _item_id: &str) -> Result<Value> {
            Ok(json!({
                "items": [{
                    "current_path": "/media/movies/Arrival/old.mkv",
                    "proposed_path": "/media/movies/Arrival (2016)/Arrival (2016) [WEBDL-1080p].mkv"
                }]
            }))
        }
        async fn radarr_compat_movie_files(
            &self,
            _movie_id: Option<u64>,
            _file_ids: Option<Vec<u64>>,
        ) -> Result<Value> {
            Ok(json!([{ "id": 88, "path": "/media/movies/Arrival/old.mkv" }]))
        }
        async fn radarr_compat_queue(&self) -> Result<Value> {
            Ok(json!({
                "records": [{
                    "id": 901,
                    "movieId": 329865,
                    "downloadId": "qhash901",
                    "title": "Arrival.2016.1080p.WEB-DL"
                }]
            }))
        }
        async fn blocklist_transfer(&self, info_hash: &str, reason: &str) -> Result<Value> {
            self.blocklisted_transfers
                .lock()
                .unwrap()
                .push((info_hash.to_string(), reason.to_string()));
            Ok(json!({ "blocklisted": true }))
        }
        async fn control_transfer(
            &self,
            info_hash: &str,
            _action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            self.removed_transfers
                .lock()
                .unwrap()
                .push(info_hash.to_string());
            Ok(())
        }
        async fn arr_compat_command_execute(&self, _domain: &str, body: Value) -> Result<Value> {
            self.executed_commands.lock().unwrap().push(body);
            Ok(json!({ "status": "completed" }))
        }
        async fn blocklist_list(&self, _item_id: Option<&str>) -> Result<Value> {
            Ok(json!([{
                "id": "bl-uuid-1",
                "source_title": "Bad.Release.2020.1080p",
                "info_hash": "dead0001",
                "protocol": "torrent",
                "indexer": "ptp",
                "quality_json": {},
                "languages_json": [],
                "message": "crc",
                "created_at": "2026-12-01T00:00:00Z"
            }]))
        }
        async fn blocklist_remove(&self, id: &str) -> Result<Value> {
            self.removed_blocklist.lock().unwrap().push(id.to_string());
            Ok(json!({ "deleted": 1 }))
        }
        async fn custom_format_upsert(&self, req: Value) -> Result<Value> {
            self.upserted_cfs.lock().unwrap().push(req.clone());
            Ok(req)
        }
        async fn quality_profile_upsert(&self, req: Value) -> Result<Value> {
            self.upserted_qps.lock().unwrap().push(req.clone());
            Ok(req)
        }
        async fn quality_definition_upsert(&self, req: Value) -> Result<Value> {
            self.upserted_qdefs.lock().unwrap().push(req.clone());
            Ok(req)
        }
    }

    async fn json_resp(res: Response) -> Value {
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn radarr_v3_parity_routes_enforce_auth_and_delegate_cleanly() {
        let mock = Arc::new(RadarrWebMock::default());
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    enable_radarr_compat: true,
                    radarr_compat_api_key: Some(SecretString::new("rk-parity")),
                    ..Default::default()
                },
                control: Arc::clone(&mock) as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // Auth guard on new route
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/diskspace")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // /diskspace combines movie roots and download roots
        let ds_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/diskspace")
                    .header("x-api-key", "rk-parity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ds_res.status(), StatusCode::OK);
        let ds = json_resp(ds_res).await;
        assert_eq!(ds.as_array().unwrap().len(), 2);

        // /release GET + POST
        let rel_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/release?movieId=329865")
                    .header("x-api-key", "rk-parity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rel_res.status(), StatusCode::OK);
        let rels = json_resp(rel_res).await;
        assert_eq!(rels[0]["customFormatScore"], 150);
        assert!(!rels[0]["downloadUrl"].as_str().unwrap().contains("secret"));

        let grab_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/release")
                    .header("x-api-key", "rk-parity")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "movieId": 329865,
                            "candidate": rels[0]["candidate"]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(grab_res.status(), StatusCode::OK);
        assert_eq!(mock.grabbed.lock().unwrap().len(), 1);

        // /rename GET preview
        let ren_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/rename?movieId=329865")
                    .header("x-api-key", "rk-parity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ren_res.status(), StatusCode::OK);
        let ren = json_resp(ren_res).await;
        assert_eq!(ren[0]["movieFileId"], 88);

        // /movie/editor PUT & DELETE
        let ed_put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/movie/editor")
                    .header("x-api-key", "rk-parity")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"movieIds":[329865],"monitored":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ed_put.status(), StatusCode::OK);
        assert_eq!(mock.updated_movies.lock().unwrap().len(), 1);

        let ed_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/movie/editor")
                    .header("x-api-key", "rk-parity")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"movieIds":[329865],"addImportExclusion":true}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ed_del.status(), StatusCode::OK);
        assert_eq!(
            mock.deleted_movies.lock().unwrap()[0],
            (329865, false, true)
        );

        // /queue/{id} DELETE with blocklist + redownload
        let q_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/queue/901?removeFromClient=true&blocklist=true&skipRedownload=false")
                    .header("x-api-key", "rk-parity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(q_del.status(), StatusCode::OK);
        assert_eq!(mock.blocklisted_transfers.lock().unwrap()[0].0, "qhash901");
        assert_eq!(mock.removed_transfers.lock().unwrap()[0], "qhash901");
        assert_eq!(
            mock.executed_commands.lock().unwrap()[0]["name"],
            "MoviesSearch"
        );

        // /blocklist GET + DELETE by compat id
        let bl_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/blocklist?page=1&pageSize=10")
                    .header("x-api-key", "rk-parity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bl_res.status(), StatusCode::OK);
        let bl = json_resp(bl_res).await;
        assert_eq!(bl["totalRecords"], 1);
        let bl_cid = bl["records"][0]["id"].as_u64().unwrap();
        let bl_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/radarr/api/v3/blocklist/{bl_cid}"))
                    .header("x-api-key", "rk-parity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bl_del.status(), StatusCode::OK);
        assert_eq!(mock.removed_blocklist.lock().unwrap()[0], "bl-uuid-1");

        // /customformat POST + /qualityprofile/{id} PUT + /qualitydefinition/{id} PUT + /collection/{id} GET
        let cf_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/customformat")
                    .header("x-api-key", "rk-parity")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"x265","includeCustomFormatWhenRenaming":true,"specifications":[]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cf_post.status(), StatusCode::CREATED);
        assert_eq!(mock.upserted_cfs.lock().unwrap()[0]["kind"], "movie");

        let qp_put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/qualityprofile/4")
                    .header("x-api-key", "rk-parity")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"Ultra-HD","cutoff":19,"items":[]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qp_put.status(), StatusCode::OK);
        assert_eq!(mock.upserted_qps.lock().unwrap()[0]["id"], "radarr:4");

        let col_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/collection/422837")
                    .header("x-api-key", "rk-parity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(col_get.status(), StatusCode::OK);
    }
}
