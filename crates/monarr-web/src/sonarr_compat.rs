//! Temporary, isolated Sonarr v3/v4 REST compatibility shim mounted under `/sonarr`
//! when `web.enable_sonarr_compat = true`.
//!
//! Designed for zero coupling with core Monarr UI/API: can be disabled via a single config
//! toggle or removed cleanly by deleting this file and its mount block in `lib.rs`.

use crate::arr_compat::{
    self, check_arr_auth, parse_csv_u64, unauth_response, ApiKeyQuery, ArrCompatDomain,
    ManualImportQuery, PagingQuery,
};
use crate::{err_status, json_err, WebAppState};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

const DOMAIN: ArrCompatDomain = ArrCompatDomain::Sonarr;

#[derive(Debug, Default, Deserialize)]
struct SeriesQuery {
    #[serde(rename = "tvdbId")]
    tvdb_id: Option<u64>,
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

pub fn router() -> Router<WebAppState> {
    Router::new()
        .route("/api", get(api_versions))
        .route("/api/v3/system/status", get(system_status))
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
        .route("/api/v3/tag/{id}", put(tags_update))
        .route(
            "/api/v3/series",
            get(series_list).post(series_add).put(series_update_body),
        )
        .route(
            "/api/v3/series/",
            get(series_list).post(series_add).put(series_update_body),
        )
        .route("/api/v3/series/lookup", get(series_lookup))
        .route("/api/v3/series/{id}", get(series_get).put(series_update))
        .route("/api/v3/episode", get(episode_list))
        .route("/api/v3/episode/", get(episode_list))
        .route("/api/v3/episode/monitor", put(episode_monitor))
        .route("/api/v3/episode/{id}", get(episode_get).put(episode_update))
        .route("/api/v3/episodefile", get(episode_file_list))
        .route("/api/v3/episodeFile", get(episode_file_list))
        .route("/api/v3/episodefile/{id}", get(episode_file_get))
        .route("/api/v3/episodeFile/{id}", get(episode_file_get))
        .route("/api/v3/command", get(command_list).post(command_post))
        .route("/api/v3/command/{id}", get(command_get))
        .route("/api/v3/release/push", post(release_push))
        .route("/api/v3/queue", get(queue_list))
        .route("/api/v3/queue/status", get(queue_status))
        .route("/api/v3/history", get(history_list))
        .route("/api/v3/wanted/missing", get(wanted_missing))
        .route("/api/v3/wanted/cutoff", get(wanted_cutoff))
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
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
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
        "authentication": "forms",
        "sqliteVersion": "3.46.0",
        "migrationVersion": 212,
        "urlBase": "/sonarr",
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
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    arr_compat::tags_create(st, DOMAIN, headers, q, body).await
}

async fn tags_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(_id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    arr_compat::tags_update(st, DOMAIN, headers, q, body).await
}

async fn series_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<SeriesQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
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
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_series_add(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn series_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_series_update(id, body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn series_update_body(
    State(st): State<WebAppState>,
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
        Ok(v) => Json(v).into_response(),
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
    let ep_ids = parse_csv_u64(q.episode_ids.as_deref());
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
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_episode_update(id, body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn episode_monitor(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let monitored = body
        .get("monitored")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let ep_ids: Vec<u64> = body
        .get("episodeIds")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    let mut updated = Vec::with_capacity(ep_ids.len());
    for eid in ep_ids {
        match st
            .control
            .sonarr_compat_episode_update(eid, json!({ "monitored": monitored }))
            .await
        {
            Ok(v) => updated.push(v),
            Err(e) => return json_err(err_status(&e), e.to_string()),
        }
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
    let file_ids = parse_csv_u64(q.episode_file_ids.as_deref());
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
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    arr_compat::manual_import_post(st, DOMAIN, headers, q, body).await
}

async fn health_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::health_list(st, DOMAIN, headers, q).await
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
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_queue().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn queue_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let total = st
        .control
        .sonarr_compat_queue()
        .await
        .ok()
        .and_then(|v| v.get("totalRecords").and_then(Value::as_u64))
        .unwrap_or(0);
    Json(json!({
        "id": 1,
        "totalCount": total,
        "count": total,
        "unknownCount": 0,
        "errors": false,
        "warnings": false,
        "unknownErrors": false,
        "unknownWarnings": false,
    }))
    .into_response()
}

async fn history_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st
        .control
        .sonarr_compat_history(q.page_size.unwrap_or(50))
        .await
    {
        Ok(v) => Json(v).into_response(),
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
    match st
        .control
        .sonarr_compat_wanted(false, q.page_size.unwrap_or(50))
        .await
    {
        Ok(v) => Json(v).into_response(),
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
    match st
        .control
        .sonarr_compat_wanted(true, q.page_size.unwrap_or(50))
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}
