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
use serde::Deserialize;
use serde_json::{json, Value};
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
        .route("/api/v3/collection/{id}", put(collection_update))
        .route(
            "/api/v3/exclusions",
            get(exclusions_list).post(exclusion_add),
        )
        .route("/api/v3/exclusions/{id}", delete(exclusion_delete))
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
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_quality_profiles().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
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
        return json_err(StatusCode::BAD_REQUEST, "missing movie 'id' in request body");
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
