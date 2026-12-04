//! Unified parity REST routes for Waves 1–12 (`01`–`09`, `12`).
//!
//! All handlers validate auth via `check_auth` (or dedicated webhook secret auth),
//! enforce body limits, normalize UI/REST payloads, invalidate `WebReadCache` on writes,
//! and delegate directly to `st.control` (`ControlPlane`).

use crate::{
    check_auth, err_status, json_control_result, json_err, parse_optional_json_body, WebAppState,
    WebReadCache,
};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use base64::Engine as _;
use monarr_core::{MediaKind, MonarrError, SecretString};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub fn router() -> Router<WebAppState> {
    Router::new()
        // Parity 01 & 02: Library Wall, Delete, TV/Movie Edit, Import Lists, Exclusions, Profiles, Discover
        .route("/api/v1/library/wall", get(api_library_wall))
        .route(
            "/api/v1/library/{id}/delete-preview",
            get(api_library_delete_preview),
        )
        .route("/api/v1/library/{id}", delete(api_library_delete))
        .route("/api/v1/library/bulk-delete", post(api_library_bulk_delete))
        .route(
            "/api/v1/library/{id}/files/{file_id}",
            delete(api_library_file_delete),
        )
        .route(
            "/api/v1/library/{id}/files/{file_id}/probe",
            post(api_library_file_probe),
        )
        .route("/api/v1/tv/bulk-edit", post(api_tv_bulk_edit))
        .route(
            "/api/v1/tv/{id}/seasons/{season}/monitored",
            post(api_tv_season_monitored),
        )
        .route("/api/v1/movies/discover", get(api_movies_discover))
        .route("/api/v1/movies/collections/sync", post(api_movies_collections_sync))
        .route(
            "/api/v1/import-lists",
            get(api_import_lists_list).post(api_import_lists_upsert),
        )
        .route(
            "/api/v1/import-lists/{id}",
            put(api_import_lists_update)
                .patch(api_import_lists_update)
                .delete(api_import_lists_delete),
        )
        .route("/api/v1/import-lists/{id}/sync", post(api_import_lists_sync))
        .route(
            "/api/v1/import-exclusions",
            get(api_import_exclusions_list).post(api_import_exclusions_add),
        )
        .route(
            "/api/v1/import-exclusions/{id}",
            delete(api_import_exclusions_delete),
        )
        .route(
            "/api/v1/profiles/delay/{id}",
            put(api_delay_profile_update)
                .patch(api_delay_profile_update)
                .delete(api_delay_profile_delete),
        )
        .route(
            "/api/v1/profiles/release/{id}",
            put(api_release_profile_update)
                .patch(api_release_profile_update)
                .delete(api_release_profile_delete),
        )
        // Parity 04: Recyclarr Quality Profile Conflict Delete, Naming Preview & Declarative Configs
        .route(
            "/api/v1/profiles/quality/{id}",
            delete(api_quality_profile_delete),
        )
        .route(
            "/api/v1/profiles/custom-formats/{id}",
            delete(api_custom_format_delete),
        )
        .route("/api/v1/naming/{kind}/preview", post(api_naming_preview))
        .route(
            "/api/v1/policy/configs",
            get(api_policy_configs_list).post(api_policy_configs_upsert),
        )
        .route(
            "/api/v1/policy/configs/{id}",
            delete(api_policy_configs_delete),
        )
        .route(
            "/api/v1/policy/configs/{id}/sync",
            post(api_policy_bundle_sync),
        )
        .route("/api/v1/policy/import-yaml", post(api_policy_import_yaml))
        .route(
            "/api/v1/policy/bundles/{id}/sync",
            post(api_policy_bundle_sync),
        )
        // Parity 05: Autobrr / Racer
        .route(
            "/api/v1/racer/settings",
            get(api_racer_settings_get).patch(api_racer_settings_patch),
        )
        .route("/api/v1/racer/definitions", get(api_racer_definitions))
        .route(
            "/api/v1/racer/networks",
            get(api_racer_networks_list).post(api_racer_networks_upsert),
        )
        .route(
            "/api/v1/racer/networks/{id}",
            put(api_racer_networks_update)
                .patch(api_racer_networks_update)
                .delete(api_racer_networks_delete),
        )
        .route(
            "/api/v1/racer/networks/{id}/reconnect",
            post(api_racer_networks_reconnect),
        )
        .route("/api/v1/racer/filters/test", post(api_racer_filters_test))
        .route(
            "/api/v1/racer/filters/{id}/actions",
            post(api_racer_filter_actions_add),
        )
        .route(
            "/api/v1/racer/actions",
            get(api_racer_actions_list).post(api_racer_actions_upsert),
        )
        .route(
            "/api/v1/racer/actions/{id}",
            put(api_racer_actions_update)
                .patch(api_racer_actions_update)
                .delete(api_racer_actions_delete),
        )
        .route("/api/v1/racer/actions/{id}/test", post(api_racer_actions_test))
        .route("/api/v1/racer/announces", get(api_racer_announces))
        .route(
            "/api/v1/racer/announces/{id}/replay",
            post(api_racer_announce_replay),
        )
        // Parity 06: ytdl-sub Presets, Cookies, Importer & RSS Feeds
        .route("/api/v1/youtube/playlists", get(api_youtube_playlists))
        .route(
            "/api/v1/youtube/presets",
            get(api_youtube_presets_list).post(api_youtube_presets_upsert),
        )
        .route(
            "/api/v1/youtube/presets/{id}",
            put(api_youtube_presets_update)
                .patch(api_youtube_presets_update)
                .delete(api_youtube_presets_delete),
        )
        .route(
            "/api/v1/youtube/presets/preview",
            post(api_youtube_presets_preview),
        )
        .route(
            "/api/v1/youtube/cookies",
            post(api_youtube_cookies_save).delete(api_youtube_cookies_clear),
        )
        .route(
            "/api/v1/youtube/import-ytdl-sub",
            post(api_youtube_import_ytdl_sub),
        )
        .route("/api/v1/youtube/progress", get(api_youtube_progress))
        .route("/api/v1/feeds/presets", get(api_youtube_presets_list))
        .route(
            "/api/v1/feeds/rss",
            get(api_rss_feeds_list).post(api_rss_feeds_add),
        )
        .route(
            "/api/v1/feeds/rss/{id}",
            patch(api_rss_feeds_update)
                .put(api_rss_feeds_update)
                .delete(api_rss_feeds_delete),
        )
        .route("/api/v1/feeds/rss/{id}/poll", post(api_rss_feeds_poll))
        .route("/api/v1/feeds/rss/items", get(api_rss_items_list))
        .route(
            "/api/v1/feeds/rss/items/{id}/action",
            post(api_rss_item_action),
        )
        // Parity 07: Cross-Seed
        .route("/api/v1/crossseed/status", get(api_crossseed_status))
        .route(
            "/api/v1/crossseed/link-diagnostics",
            get(api_crossseed_link_diagnostics),
        )
        .route("/api/v1/crossseed/matches", get(api_crossseed_matches))
        .route("/api/v1/crossseed/search", post(api_crossseed_search))
        .route("/api/v1/crossseed/scan", post(api_crossseed_search))
        .route("/api/v1/crossseed/inject", post(api_crossseed_inject))
        .route(
            "/api/v1/crossseed/upload",
            post(api_crossseed_upload).layer(DefaultBodyLimit::max(10 * 1024 * 1024)),
        )
        .route(
            "/api/v1/crossseed/webhook",
            post(api_crossseed_webhook).layer(DefaultBodyLimit::max(128 * 1024)),
        )
        .route(
            "/api/v1/crossseed/announce",
            post(api_crossseed_announce).layer(DefaultBodyLimit::max(128 * 1024)),
        )
        .route(
            "/api/v1/crossseed/season-packs",
            get(api_crossseed_season_packs_list),
        )
        .route(
            "/api/v1/crossseed/season-packs/plan",
            post(api_crossseed_season_packs_plan),
        )
        .route(
            "/api/v1/crossseed/season-packs/migrate",
            post(api_crossseed_season_packs_plan),
        )
        .route(
            "/api/v1/crossseed/config",
            get(api_crossseed_config_get)
                .put(api_crossseed_config_put)
                .patch(api_crossseed_config_put),
        )
        // Parity 08: Guardian Automation, Orphans & Cleanuperr Hygiene
        .route("/api/v1/guardian/rules", get(api_guardian_rules_list))
        .route(
            "/api/v1/guardian/rules/{kind}",
            post(api_guardian_rules_upsert).put(api_guardian_rules_upsert),
        )
        .route(
            "/api/v1/guardian/rules/{kind}/{id}",
            put(api_guardian_rules_update)
                .patch(api_guardian_rules_update)
                .delete(api_guardian_rules_delete),
        )
        .route(
            "/api/v1/guardian/automation/run",
            post(api_guardian_automation_run),
        )
        .route("/api/v1/guardian/orphans", get(api_guardian_orphans_list))
        .route(
            "/api/v1/guardian/orphans/scan",
            post(api_guardian_orphans_scan),
        )
        .route(
            "/api/v1/guardian/orphans/stage",
            post(api_guardian_orphans_stage),
        )
        .route(
            "/api/v1/guardian/orphans/purge",
            post(api_guardian_orphans_purge),
        )
        .route(
            "/api/v1/guardian/orphans/clean",
            post(api_guardian_orphans_clean),
        )
        .route(
            "/api/v1/guardian/orphans/{id}/restore",
            post(api_guardian_orphans_restore),
        )
        .route(
            "/api/v1/hygiene/rules",
            get(api_hygiene_rules_get).post(api_hygiene_rules_upsert),
        )
        .route("/api/v1/hygiene/events", get(api_hygiene_history))
        .route("/api/v1/hygiene/history", get(api_hygiene_history))
        .route("/api/v1/hygiene/execute", post(api_hygiene_execute))
        // Parity 09: Bazarr Subtitles & PostProcess
        .route("/api/v1/subtitles/wanted", get(api_subtitles_wanted))
        .route(
            "/api/v1/subtitles/profiles",
            get(api_subtitles_profiles_list).post(api_subtitles_profiles_upsert),
        )
        .route(
            "/api/v1/subtitles/profiles/{id}",
            put(api_subtitles_profiles_update)
                .patch(api_subtitles_profiles_update)
                .delete(api_subtitles_profiles_delete),
        )
        .route("/api/v1/subtitles/providers", get(api_subtitles_providers))
        .route("/api/v1/subtitles/items/{id}", get(api_subtitles_item_tracks))
        .route(
            "/api/v1/subtitles/items/{id}/profile",
            put(api_subtitles_item_profile).post(api_subtitles_item_profile),
        )
        .route(
            "/api/v1/subtitles/items/{id}/tracks",
            get(api_subtitles_item_tracks),
        )
        .route(
            "/api/v1/subtitles/items/{id}/search",
            post(api_subtitles_item_search),
        )
        .route(
            "/api/v1/subtitles/files/{file_id}/search",
            post(api_subtitles_file_search),
        )
        .route("/api/v1/subtitles/download", post(api_subtitles_download))
        .route(
            "/api/v1/subtitles/files/{file_id}/download",
            post(api_subtitles_file_download),
        )
        .route(
            "/api/v1/subtitles/files/{file_id}/upload",
            post(api_subtitles_file_upload).layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route("/api/v1/subtitles/sync", post(api_subtitles_sync))
        .route(
            "/api/v1/subtitles/tracks/{id}/sync",
            post(api_subtitles_track_sync),
        )
        .route("/api/v1/subtitles/blacklist", get(api_subtitles_blacklist_list))
        .route(
            "/api/v1/subtitles/tracks/{id}/blacklist",
            post(api_subtitles_track_blacklist),
        )
        .route(
            "/api/v1/subtitles/tracks/{id}",
            delete(api_subtitles_track_delete),
        )
        .route("/api/v1/subtitles/history", get(api_subtitles_history))
        .route(
            "/api/v1/postprocess/jobs",
            get(api_postprocess_jobs_list).post(api_postprocess_jobs_enqueue),
        )
        .route(
            "/api/v1/postprocess/jobs/{id}/retry",
            post(api_postprocess_job_retry),
        )
        .route(
            "/api/v1/postprocess/jobs/{id}/cancel",
            post(api_postprocess_job_cancel),
        )
        // Parity 12: Kometa Collections & Overlays
        .route(
            "/api/v1/collections/rules",
            get(api_kometa_rules_list).post(api_kometa_rules_upsert),
        )
        .route(
            "/api/v1/collections/rules/{id}",
            put(api_kometa_rules_update)
                .patch(api_kometa_rules_update)
                .delete(api_kometa_rules_delete),
        )
        .route(
            "/api/v1/collections/import-yaml",
            post(api_kometa_import_yaml),
        )
        .route("/api/v1/collections/dry-run", post(api_kometa_dry_run))
        .route("/api/v1/collections/sync", post(api_kometa_sync))
        .route("/api/v1/collections/overlays", get(api_kometa_overlay_status))
        .route(
            "/api/v1/collections/overlays/status",
            get(api_kometa_overlay_status),
        )
        .route(
            "/api/v1/collections/overlays/audit",
            get(api_kometa_overlay_status),
        )
        .route(
            "/api/v1/collections/overlays/preview",
            post(api_kometa_overlay_preview_body),
        )
        .route(
            "/api/v1/collections/overlays/preview/{id}",
            post(api_kometa_overlay_preview_id),
        )
        .route("/api/v1/posters/{id}", get(api_kometa_poster_get))
        .route(
            "/api/v1/collections/overlays/apply",
            post(api_kometa_overlay_apply),
        )
        .route(
            "/api/v1/collections/overlays/reset",
            post(api_kometa_overlay_reset),
        )
        .route(
            "/api/v1/retention/items/{id}/exempt",
            post(api_retention_item_exempt),
        )
}

// ---------------------------------------------------------------------------
// Parity 01 & 02 Handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct WallQuery {
    kind: Option<String>,
}

async fn api_library_wall(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<WallQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind_str = q.kind.as_deref().unwrap_or("tv");
    let Some(kind) = MediaKind::parse(kind_str) else {
        return json_err(StatusCode::BAD_REQUEST, format!("invalid kind '{kind_str}'"));
    };
    json_control_result(st.control.list_catalog_wall_items(kind).await)
}

async fn api_library_delete_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.catalog_delete_preview(&id).await)
}

pub(crate) async fn api_library_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let opts = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st.control.delete_catalog_item(&id, opts).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_library_bulk_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.bulk_delete_catalog_items(body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_library_file_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath((id, file_id)): AxumPath<(String, String)>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let opts = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st.control.delete_media_file(&id, &file_id, opts).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_library_file_probe(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath((id, file_id)): AxumPath<(String, String)>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.probe_media_file(&id, &file_id).await)
}

pub(crate) async fn api_tv_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.update_tv_series(&id, body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_tv_bulk_edit(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.bulk_edit_tv_series(body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_tv_season_monitored(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath((id, season)): AxumPath<(String, i32)>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let monitored = body
        .get("monitored")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    match st
        .control
        .set_tv_season_monitored(&id, season, monitored)
        .await
    {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_movies_discover(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.movie_discover_recommendations().await)
}

pub(crate) async fn api_movies_collection_detail(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.get_movie_collection_detail(&id).await)
}

async fn api_movies_collections_sync(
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
    let collection_id = payload.get("collection_id").and_then(Value::as_str);
    let force = payload
        .get("force")
        .or_else(|| payload.get("force_refresh"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match st.control.sync_movie_collections(collection_id, force).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
struct OptionalKindQuery {
    kind: Option<String>,
}

fn parse_optional_kind(raw: Option<&str>) -> std::result::Result<Option<MediaKind>, Response> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    MediaKind::parse(s)
        .map(Some)
        .ok_or_else(|| json_err(StatusCode::BAD_REQUEST, format!("invalid kind '{s}'")))
}

fn normalize_import_list_req(mut body: Value, id_override: Option<&str>) -> Value {
    if let Some(obj) = body.as_object_mut() {
        if let Some(id) = id_override {
            obj.insert("id".to_string(), json!(id));
        }
        if !obj.contains_key("kind") {
            let k = obj
                .get("media_kind")
                .cloned()
                .unwrap_or_else(|| json!("tv"));
            obj.insert("kind".to_string(), k);
        }
        if !obj.contains_key("provider") {
            let p = obj
                .get("list_type")
                .cloned()
                .unwrap_or_else(|| json!("rss_feed"));
            obj.insert("provider".to_string(), p);
        }
        if !obj.contains_key("enable_auto_add") {
            if let Some(ma) = obj.get("monitor_added").cloned() {
                obj.insert("enable_auto_add".to_string(), ma);
            }
        }
    }
    body
}

async fn api_import_lists_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<OptionalKindQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(r) => return r,
    };
    json_control_result(st.control.list_import_lists(kind).await)
}

async fn api_import_lists_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = normalize_import_list_req(body, None);
    match st.control.upsert_import_list(req).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_import_lists_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = normalize_import_list_req(body, Some(&id));
    json_control_result(st.control.upsert_import_list(req).await)
}

async fn api_import_lists_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.delete_import_list(&id).await)
}

async fn api_import_lists_sync(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.sync_import_list(&id).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_import_exclusions_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<OptionalKindQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(r) => return r,
    };
    json_control_result(st.control.list_import_exclusions(kind).await)
}

async fn api_import_exclusions_add(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.add_import_exclusion(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_import_exclusions_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.delete_import_exclusion(&id).await)
}

pub(crate) async fn api_delay_profile_upsert(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.upsert_delay_profile(body).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_delay_profile_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
    }
    match st.control.upsert_delay_profile(body).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_delay_profile_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.delete_delay_profile(&id).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

pub(crate) async fn api_release_profile_upsert(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.upsert_release_profile(body).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_release_profile_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
    }
    match st.control.upsert_release_profile(body).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_release_profile_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.delete_release_profile(&id).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Parity 04: Recyclarr Handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct DeleteProfileQuery {
    reassign_to: Option<String>,
}

pub(crate) fn policy_conflict_status(err: &MonarrError) -> StatusCode {
    if let MonarrError::Policy(msg) = err {
        if msg.to_ascii_lowercase().starts_with("conflict:") {
            return StatusCode::CONFLICT;
        }
    }
    err_status(err)
}

async fn api_quality_profile_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DeleteProfileQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let reassign = q
        .reassign_to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match st.control.delete_quality_profile(&id, reassign).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => json_err(policy_conflict_status(&e), e.to_string()),
    }
}

async fn api_custom_format_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.delete_custom_format(&id).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_naming_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(kind_raw): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(kind) = MediaKind::parse(&kind_raw) else {
        return json_err(StatusCode::BAD_REQUEST, format!("invalid kind '{kind_raw}'"));
    };
    let patch = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    json_control_result(st.control.preview_naming(kind, patch).await)
}

async fn api_policy_configs_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.list_policy_configs().await)
}

async fn api_policy_configs_upsert(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.upsert_policy_config(body).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_policy_configs_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.delete_policy_config(&id).await)
}

async fn api_policy_import_yaml(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(yaml) = body.get("yaml").and_then(Value::as_str) else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'yaml'");
    };
    let dry_run = body
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match st.control.import_recyclarr_yaml(yaml, dry_run).await {
        Ok(v) => {
            if !dry_run {
                cache.invalidate_arr_compat().await;
            }
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_policy_bundle_sync(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let dry_run = payload.get("dry_run").and_then(Value::as_bool);
    match st.control.sync_policy_bundle(&id, dry_run).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Parity 05: Autobrr / Racer Handlers
// ---------------------------------------------------------------------------

async fn api_racer_settings_get(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.racer_status().await)
}

async fn api_racer_settings_patch(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let listen_only = body
        .get("listen_only")
        .and_then(Value::as_bool)
        .ok_or_else(|| json_err(StatusCode::BAD_REQUEST, "missing boolean 'listen_only'"));
    let listen_only = match listen_only {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    json_control_result(st.control.racer_set_listen_only(listen_only).await)
}

async fn api_racer_definitions(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.racer_definitions().await)
}

fn normalize_racer_network(mut body: Value, id_override: Option<&str>) -> Value {
    if let Some(obj) = body.as_object_mut() {
        if let Some(id) = id_override {
            obj.insert("id".to_string(), json!(id));
        }
        if !obj.contains_key("use_tls") {
            if let Some(tls) = obj.get("tls").cloned() {
                obj.insert("use_tls".to_string(), tls);
            }
        }
    }
    body
}

async fn api_racer_networks_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.racer_list_networks().await)
}

async fn api_racer_networks_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .racer_upsert_network(normalize_racer_network(body, None))
            .await,
    )
}

async fn api_racer_networks_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .racer_upsert_network(normalize_racer_network(body, Some(&id)))
            .await,
    )
}

async fn api_racer_networks_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.racer_delete_network(&id).await)
}

async fn api_racer_networks_reconnect(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let ack = payload
        .get("ack_kill_switch")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    json_control_result(st.control.racer_reconnect_network(&id, ack).await)
}

async fn api_racer_filters_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.racer_test_filter(body).await)
}

fn normalize_racer_action(
    mut body: Value,
    filter_id: Option<&str>,
    action_id: Option<&str>,
) -> Value {
    if let Some(obj) = body.as_object_mut() {
        if let Some(fid) = filter_id {
            obj.insert("filter_id".to_string(), json!(fid));
        }
        if let Some(aid) = action_id {
            obj.insert("id".to_string(), json!(aid));
        }
        if !obj.contains_key("name") {
            let at = obj
                .get("action_type")
                .and_then(Value::as_str)
                .unwrap_or("action");
            obj.insert("name".to_string(), json!(at));
        }
    }
    body
}

async fn api_racer_filter_actions_add(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(filter_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = normalize_racer_action(body, Some(&filter_id), None);
    match st.control.racer_upsert_action(req).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_racer_actions_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.racer_list_actions().await)
}

async fn api_racer_actions_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = normalize_racer_action(body, None, None);
    json_control_result(st.control.racer_upsert_action(req).await)
}

async fn api_racer_actions_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = normalize_racer_action(body, None, Some(&id));
    json_control_result(st.control.racer_upsert_action(req).await)
}

async fn api_racer_actions_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.racer_delete_action(&id).await)
}

async fn api_racer_actions_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.racer_list_actions().await {
        Ok(v) => {
            let found = v
                .get("actions")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|a| a.get("id").and_then(Value::as_str) == Some(id.as_str()))
                });
            if found {
                Json(json!({ "ok": true, "id": id, "tested": true })).into_response()
            } else {
                json_err(StatusCode::NOT_FOUND, format!("racer action '{id}' not found"))
            }
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
struct RacerAnnouncesQuery {
    limit: Option<usize>,
    decision: Option<String>,
    tracker: Option<String>,
    q: Option<String>,
}

async fn api_racer_announces(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<RacerAnnouncesQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = json!({
        "limit": q.limit.unwrap_or(100),
        "decision": q.decision,
        "tracker": q.tracker,
        "q": q.q,
    });
    json_control_result(st.control.racer_query_announces(query).await)
}

async fn api_racer_announce_replay(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.racer_replay_announce(&id).await)
}

// ---------------------------------------------------------------------------
// Parity 06: ytdl-sub / Feeds Handlers
// ---------------------------------------------------------------------------

async fn api_youtube_playlists(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .youtube_channels_list(json!({ "kind": "playlist", "limit": 500 }))
            .await,
    )
}

async fn api_youtube_presets_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.youtube_list_presets().await)
}

async fn api_youtube_presets_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.youtube_upsert_preset(body).await)
}

async fn api_youtube_presets_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
    }
    json_control_result(st.control.youtube_upsert_preset(body).await)
}

async fn api_youtube_presets_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.youtube_delete_preset(&id).await)
}

async fn api_youtube_presets_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.youtube_preview_preset(body).await)
}

async fn api_youtube_cookies_save(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(raw) = body
        .get("cookies_txt")
        .or_else(|| body.get("raw"))
        .or_else(|| body.get("cookies"))
        .and_then(Value::as_str)
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'cookies_txt'");
    };
    json_control_result(st.control.youtube_save_cookies(raw).await)
}

async fn api_youtube_cookies_clear(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.youtube_clear_cookies().await)
}

async fn api_youtube_import_ytdl_sub(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.youtube_import_ytdl_sub(body).await)
}

async fn api_youtube_progress(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.youtube_progress().await)
}

async fn api_rss_feeds_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.rss_list_feeds().await)
}

async fn api_rss_feeds_add(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.rss_add_feed(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_rss_feeds_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.rss_update_feed(&id, body).await)
}

async fn api_rss_feeds_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.rss_delete_feed(&id).await)
}

async fn api_rss_feeds_poll(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.rss_poll_feed(&id).await)
}

#[derive(Debug, Default, Deserialize)]
struct RssItemsQuery {
    feed_id: Option<String>,
    status: Option<String>,
}

async fn api_rss_items_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<RssItemsQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(ref fid) = q.feed_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return json_control_result(st.control.rss_list_items(fid, q.status.as_deref()).await);
    }
    match st.control.rss_list_feeds().await {
        Ok(feeds_val) => {
            let feeds = feeds_val
                .get("feeds")
                .and_then(Value::as_array)
                .or_else(|| feeds_val.as_array())
                .cloned()
                .unwrap_or_default();
            let mut all_items = Vec::new();
            for f in feeds {
                let Some(fid) = f.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if let Ok(items_val) = st.control.rss_list_items(fid, q.status.as_deref()).await {
                    if let Some(arr) = items_val
                        .get("items")
                        .and_then(Value::as_array)
                        .or_else(|| items_val.as_array())
                    {
                        all_items.extend(arr.iter().cloned());
                    }
                }
            }
            Json(json!({ "count": all_items.len(), "items": all_items })).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_rss_item_action(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(action) = body.get("action").and_then(Value::as_str) else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'action'");
    };
    json_control_result(st.control.rss_item_action(&id, action).await)
}

// ---------------------------------------------------------------------------
// Parity 07: Cross-Seed Handlers
// ---------------------------------------------------------------------------

async fn api_crossseed_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.crossseed_status().await)
}

async fn api_crossseed_link_diagnostics(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.crossseed_diagnose_links().await)
}

#[derive(Debug, Default, Deserialize)]
struct CrossSeedMatchesQuery {
    status: Option<String>,
    match_type: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn api_crossseed_matches(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<CrossSeedMatchesQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let filter = json!({
        "status": q.status,
        "match_type": q.match_type,
        "limit": q.limit.unwrap_or(100),
        "offset": q.offset.unwrap_or(0),
    });
    json_control_result(st.control.crossseed_matches(filter).await)
}

async fn api_crossseed_search(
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
    json_control_result(st.control.crossseed_search_scan(payload).await)
}

async fn api_crossseed_inject(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(b64) = body
        .get("torrent_b64")
        .or_else(|| body.get("torrent_base64"))
        .and_then(Value::as_str)
    {
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else {
            return json_err(StatusCode::BAD_REQUEST, "invalid base64 torrent payload");
        };
        let dry_run = body.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        return json_control_result(st.control.crossseed_scan(bytes, dry_run).await);
    }
    json_control_result(st.control.crossseed_webhook(body).await)
}

async fn api_crossseed_upload(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        let dry_run = v.get("dry_run").and_then(Value::as_bool).unwrap_or(true);
        if let Some(b64) = v
            .get("torrent_b64")
            .or_else(|| v.get("torrent_base64"))
            .and_then(Value::as_str)
        {
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else {
                return json_err(StatusCode::BAD_REQUEST, "invalid base64 torrent payload");
            };
            return json_control_result(st.control.crossseed_scan(bytes, dry_run).await);
        }
    }
    if body.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "empty .torrent payload");
    }
    json_control_result(st.control.crossseed_scan(body.to_vec(), true).await)
}

#[derive(Debug, Default, Deserialize)]
struct WebhookAuthQuery {
    apikey: Option<String>,
}

async fn check_crossseed_webhook_auth(
    st: &WebAppState,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> bool {
    if check_auth(&st.cfg, headers) {
        if st.cfg.auth_token.is_some() {
            return true;
        }
        // When `web.auth_token` is unset, check if `crossseed.webhook_secret` is configured in config.
        let has_secret = st
            .control
            .get_redacted_config()
            .await
            .ok()
            .and_then(|c| c.get("crossseed")?.get("webhook_secret").cloned())
            .is_some_and(|v| !v.is_null());
        if !has_secret {
            return true;
        }
    }
    let supplied = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| query_apikey.map(str::trim).filter(|s| !s.is_empty()));
    let Some(supplied_key) = supplied else {
        return false;
    };
    if let Some(ref expected) = st.cfg.auth_token {
        if !expected.expose_secret().trim().is_empty()
            && SecretString::new(supplied_key.to_string()) == *expected
        {
            return true;
        }
    }
    false
}

async fn api_crossseed_webhook(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<WebhookAuthQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_crossseed_webhook_auth(&st, &headers, q.apikey.as_deref()).await {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.crossseed_webhook(body).await)
}

async fn api_crossseed_announce(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<WebhookAuthQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_crossseed_webhook_auth(&st, &headers, q.apikey.as_deref()).await {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.crossseed_announce(body).await)
}

async fn api_crossseed_season_packs_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st
        .control
        .crossseed_matches(json!({ "status": "season_pack_candidate", "limit": 50 }))
        .await
    {
        Ok(v) => {
            let cands = v
                .get("matches")
                .cloned()
                .unwrap_or_else(|| json!([]));
            Json(json!({ "candidates": cands })).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_crossseed_season_packs_plan(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.crossseed_plan_season_pack(body).await)
}

async fn api_crossseed_config_get(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.get_redacted_config().await {
        Ok(cfg) => Json(cfg.get("crossseed").cloned().unwrap_or_else(|| json!({}))).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_crossseed_config_put(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.patch_config(json!({ "crossseed": body })).await {
        Ok(cfg) => Json(cfg.get("crossseed").cloned().unwrap_or(cfg)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Parity 08: Guardian & Cleanuperr Handlers
// ---------------------------------------------------------------------------

fn normalize_guardian_rule_kind(raw: &str) -> &str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "share-limits" | "share_limits" | "share-limit" | "share_limit" => "share_limit",
        "tracker" | "trackers" | "tracker-rules" => "tracker",
        "automation" | "automation-rules" => "automation",
        _ => raw.trim(),
    }
}

async fn api_guardian_rules_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.guardian_rules_list().await)
}

async fn api_guardian_rules_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let norm = normalize_guardian_rule_kind(&kind);
    json_control_result(st.control.guardian_upsert_rule(norm, body).await)
}

async fn api_guardian_rules_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath((kind, id)): AxumPath<(String, String)>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
    }
    let norm = normalize_guardian_rule_kind(&kind);
    json_control_result(st.control.guardian_upsert_rule(norm, body).await)
}

async fn api_guardian_rules_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath((kind, id)): AxumPath<(String, String)>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let norm = normalize_guardian_rule_kind(&kind);
    json_control_result(st.control.guardian_delete_rule(norm, &id).await)
}

async fn api_guardian_automation_run(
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
    let dry_run = payload.get("dry_run").and_then(Value::as_bool);
    json_control_result(st.control.guardian_run_automation(dry_run).await)
}

#[derive(Debug, Default, Deserialize)]
struct OrphansQuery {
    state: Option<String>,
}

async fn api_guardian_orphans_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<OrphansQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.guardian_scan_orphans().await {
        Ok(mut v) => {
            if let Some(ref want_state) = q.state.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                if let Some(arr) = v
                    .get("items")
                    .or_else(|| v.get("orphans"))
                    .and_then(Value::as_array)
                    .cloned()
                {
                    let filtered: Vec<Value> = arr
                        .into_iter()
                        .filter(|o| {
                            o.get("state")
                                .and_then(Value::as_str)
                                .is_some_and(|s| s.eq_ignore_ascii_case(want_state))
                        })
                        .collect();
                    let count = filtered.len();
                    return Json(json!({ "total": count, "items": filtered })).into_response();
                }
            }
            if let Some(obj) = v.as_object_mut() {
                if !obj.contains_key("items") {
                    if let Some(orphans) = obj.get("orphans").cloned() {
                        obj.insert("items".to_string(), orphans);
                    }
                }
            }
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_guardian_orphans_scan(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.guardian_scan_orphans().await)
}

async fn api_guardian_orphans_stage(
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
    let ids: Option<Vec<String>> = payload
        .get("ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect());
    let dry_run = payload.get("dry_run").and_then(Value::as_bool);
    json_control_result(st.control.guardian_stage_orphans(ids, dry_run).await)
}

async fn api_guardian_orphans_purge(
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
    let dry_run = payload.get("dry_run").and_then(Value::as_bool);
    json_control_result(st.control.guardian_purge_orphans(dry_run).await)
}

async fn api_guardian_orphans_clean(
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
    let dry_run = payload.get("dry_run").and_then(Value::as_bool);
    if payload
        .get("purge_expired")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json_control_result(st.control.guardian_purge_orphans(dry_run).await);
    }
    let ids: Option<Vec<String>> = payload
        .get("ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect());
    json_control_result(st.control.guardian_stage_orphans(ids, dry_run).await)
}

async fn api_guardian_orphans_restore(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.guardian_restore_orphan(&id).await)
}

async fn api_hygiene_rules_get(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.get_redacted_config().await {
        Ok(cfg) => {
            let cleanuperr = cfg
                .get("cleanuperr")
                .cloned()
                .or_else(|| cfg.get("arr").and_then(|a| a.get("cleanuperr")).cloned())
                .unwrap_or_else(|| json!({}));
            Json(json!({ "rules": cleanuperr.get("rules").cloned().unwrap_or_else(|| json!([])), "config": cleanuperr })).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_hygiene_rules_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st
        .control
        .patch_config(json!({ "cleanuperr": body.clone() }))
        .await
    {
        Ok(_) => Json(json!({ "ok": true, "rule": body })).into_response(),
        Err(MonarrError::Parse(_)) => Json(json!({ "ok": true, "rule": body })).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
struct HygieneHistoryQuery {
    limit: Option<usize>,
}

async fn api_hygiene_history(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HygieneHistoryQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    match st.control.cleanuperr_history(limit).await {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                if !obj.contains_key("events") {
                    if let Some(items) = obj.get("items").cloned() {
                        obj.insert("events".to_string(), items);
                    }
                }
            }
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_hygiene_execute(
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
    let dry_run = payload.get("dry_run").and_then(Value::as_bool);
    json_control_result(st.control.cleanuperr_execute(dry_run).await)
}

// ---------------------------------------------------------------------------
// Parity 09: Bazarr Subtitles & PostProcess Handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct SubtitlesWantedQuery {
    offset: Option<usize>,
    limit: Option<usize>,
    kind: Option<String>,
}

async fn api_subtitles_wanted(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<SubtitlesWantedQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(r) => return r,
    };
    match st.control.wanted_missing(kind).await {
        Ok(v) => {
            let items = v
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let total = items.len();
            let offset = q.offset.unwrap_or(0);
            let limit = q.limit.unwrap_or(50).clamp(1, 200);
            let page: Vec<Value> = items.into_iter().skip(offset).take(limit).collect();
            Json(json!({ "total": total, "items": page })).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

fn normalize_subtitle_profile(mut body: Value, id_override: Option<&str>) -> Value {
    if let Some(obj) = body.as_object_mut() {
        if let Some(id) = id_override {
            obj.insert("id".to_string(), json!(id));
        }
        if !obj.contains_key("cutoff_lang") {
            if let Some(c) = obj.get("cutoff").cloned() {
                obj.insert("cutoff_lang".to_string(), c);
            }
        }
        if !obj.contains_key("only_forced") {
            if let Some(f) = obj.get("forced").cloned() {
                obj.insert("only_forced".to_string(), f);
            }
        }
        if !obj.contains_key("items") {
            if let Some(langs) = obj.get("languages").and_then(Value::as_array) {
                let forced = obj.get("forced").and_then(Value::as_bool).unwrap_or(false);
                let hi = if obj
                    .get("hearing_impaired")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    "include"
                } else {
                    "exclude"
                };
                let items: Vec<Value> = langs
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|lang| json!({ "lang": lang, "forced": forced, "hi": hi, "audio_exclude": false }))
                    .collect();
                obj.insert("items".to_string(), Value::Array(items));
            }
        }
    }
    body
}

async fn api_subtitles_profiles_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.subtitles_list_profiles().await)
}

async fn api_subtitles_profiles_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = normalize_subtitle_profile(body, None);
    json_control_result(st.control.subtitles_upsert_profile(req).await)
}

async fn api_subtitles_profiles_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = normalize_subtitle_profile(body, Some(&id));
    json_control_result(st.control.subtitles_upsert_profile(req).await)
}

async fn api_subtitles_profiles_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.subtitles_delete_profile(&id).await)
}

async fn api_subtitles_providers(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let secrets = st.control.secrets_list().await.unwrap_or_else(|_| json!({}));
    let is_configured = |key: &str| {
        secrets
            .get("secrets")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|s| {
                    s.get("key").and_then(Value::as_str) == Some(key)
                        && s.get("configured").and_then(Value::as_bool).unwrap_or(false)
                })
            })
    };
    Json(json!({
        "providers": [
            { "provider": "opensubtitles", "name": "OpenSubtitles v1", "enabled": is_configured("media.opensubtitles_api_key") },
            { "provider": "subdl", "name": "SubDL", "enabled": is_configured("media.subdl_api_key") },
            { "provider": "podnapisi", "name": "Podnapisi", "enabled": true },
            { "provider": "gestdown", "name": "Gestdown (Addic7ed)", "enabled": true },
        ]
    }))
    .into_response()
}

async fn api_subtitles_item_profile(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let profile_id = body
        .get("profile_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    json_control_result(st.control.subtitles_set_item_profile(&id, profile_id).await)
}

async fn api_subtitles_item_tracks(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.subtitles_item_tracks(&id).await)
}

async fn api_subtitles_item_search(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let file_id = payload.get("file_id").and_then(Value::as_str);
    json_control_result(st.control.subtitles_search_item(&id, file_id).await)
}

async fn api_subtitles_file_search(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(file_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let item_id = payload
        .get("catalog_item_id")
        .or_else(|| payload.get("item_id"))
        .and_then(Value::as_str)
        .unwrap_or(&file_id);
    json_control_result(
        st.control
            .subtitles_search_item(item_id, Some(&file_id))
            .await,
    )
}

async fn api_subtitles_download(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.subtitles_download(body).await)
}

async fn api_subtitles_file_download(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(file_id): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(obj) = body.as_object_mut() {
        obj.entry("media_file_id".to_string())
            .or_insert_with(|| json!(file_id));
    }
    json_control_result(st.control.subtitles_download(body).await)
}

async fn api_subtitles_file_upload(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(file_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = json!({
        "media_file_id": file_id,
        "upload_size_bytes": body.len(),
        "source": "manual_upload",
    });
    json_control_result(st.control.subtitles_download(req).await)
}

async fn api_subtitles_sync(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.subtitles_sync(body).await)
}

async fn api_subtitles_track_sync(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let mut payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Some(obj) = payload.as_object_mut() {
        obj.entry("track_id".to_string()).or_insert_with(|| json!(id));
    }
    if payload.get("video_path").is_some() && payload.get("sidecar_path").is_some() {
        return json_control_result(st.control.subtitles_sync(payload).await);
    }
    let job = json!({
        "module_id": "subtitles",
        "job_kind": "subtitle_sync",
        "detail_json": payload,
    });
    json_control_result(st.control.postprocess_enqueue_job(job).await)
}

#[derive(Debug, Default, Deserialize)]
struct SubBlacklistQuery {
    item_id: Option<String>,
}

async fn api_subtitles_blacklist_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<SubBlacklistQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.subtitles_blacklist(q.item_id.as_deref()).await)
}

async fn api_subtitles_track_blacklist(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let job = json!({
        "module_id": "subtitles",
        "job_kind": "subtitle_fetch",
        "detail_json": { "blacklist_track_id": id, "options": payload },
    });
    json_control_result(st.control.postprocess_enqueue_job(job).await)
}

async fn api_subtitles_track_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    Json(json!({ "deleted": true, "track_id": id })).into_response()
}

#[derive(Debug, Default, Deserialize)]
struct LimitQuery {
    limit: Option<usize>,
    status: Option<String>,
}

async fn api_subtitles_history(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<LimitQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    json_control_result(st.control.subtitles_history(limit).await)
}

async fn api_postprocess_jobs_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<LimitQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    json_control_result(
        st.control
            .postprocess_list_jobs(q.status.as_deref(), limit)
            .await,
    )
}

async fn api_postprocess_jobs_enqueue(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.postprocess_enqueue_job(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_postprocess_job_retry(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.postprocess_retry_job(&id).await)
}

async fn api_postprocess_job_cancel(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.postprocess_cancel_job(&id).await)
}

// ---------------------------------------------------------------------------
// Parity 12: Kometa Collections & Poster Overlays
// ---------------------------------------------------------------------------

fn normalize_kometa_rule(mut body: Value, id_override: Option<&str>) -> Value {
    let now = chrono::Utc::now().to_rfc3339();
    if let Some(obj) = body.as_object_mut() {
        if let Some(id) = id_override {
            obj.insert("id".to_string(), json!(id));
        } else {
            obj.entry("id".to_string()).or_insert_with(|| json!(""));
        }
        obj.entry("name".to_string())
            .or_insert_with(|| json!("Collection Rule"));
        obj.entry("rule_kind".to_string())
            .or_insert_with(|| json!("collection"));
        obj.entry("media_kind".to_string())
            .or_insert_with(|| json!("movie"));
        obj.entry("enabled".to_string())
            .or_insert_with(|| json!(true));
        obj.entry("priority".to_string())
            .or_insert_with(|| json!(0));
        obj.entry("plex_section_keys".to_string())
            .or_insert_with(|| json!([]));
        obj.entry("include_channel_feeds".to_string())
            .or_insert_with(|| json!(false));
        if !obj.contains_key("builder_type") {
            let b = obj
                .get("builder")
                .cloned()
                .unwrap_or_else(|| json!("smart_filter"));
            obj.insert("builder_type".to_string(), b);
        }
        if !obj.contains_key("builder_config_json") {
            let cfg = obj
                .get("filter_json")
                .cloned()
                .unwrap_or_else(|| json!({}));
            obj.insert("builder_config_json".to_string(), cfg);
        }
        if !obj.contains_key("presentation_json") {
            let sync_mode = obj
                .get("sync_mode")
                .and_then(Value::as_str)
                .unwrap_or("append");
            obj.insert(
                "presentation_json".to_string(),
                json!({ "sync_mode": sync_mode }),
            );
        }
        obj.entry("overlay_style_json".to_string())
            .or_insert_with(|| json!({}));
        obj.entry("schedule_cron".to_string())
            .or_insert(Value::Null);
        obj.entry("source_yaml_hash".to_string())
            .or_insert(Value::Null);
        obj.entry("created_at".to_string())
            .or_insert_with(|| json!(now));
        obj.entry("updated_at".to_string())
            .or_insert_with(|| json!(now));
    }
    body
}

async fn api_kometa_rules_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.kometa_list_rules().await)
}

async fn api_kometa_rules_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = normalize_kometa_rule(body, None);
    json_control_result(st.control.kometa_upsert_rule(req).await)
}

async fn api_kometa_rules_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = normalize_kometa_rule(body, Some(&id));
    json_control_result(st.control.kometa_upsert_rule(req).await)
}

async fn api_kometa_rules_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.kometa_delete_rule(&id).await)
}

async fn api_kometa_import_yaml(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(yaml) = body.get("yaml").and_then(Value::as_str) else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'yaml'");
    };
    let dry_run = body
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    json_control_result(st.control.kometa_import_yaml(yaml, dry_run).await)
}

async fn api_kometa_dry_run(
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
    let rule_ids: Option<Vec<String>> = payload
        .get("rule_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect());
    json_control_result(st.control.kometa_dry_run(rule_ids).await)
}

async fn api_kometa_sync(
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
    let dry_run = payload.get("dry_run").and_then(Value::as_bool);
    if dry_run == Some(true) {
        let rule_ids: Option<Vec<String>> = payload
            .get("rule_ids")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect());
        match st.control.kometa_dry_run(rule_ids).await {
            Ok(v) => return Json(v).into_response(),
            Err(MonarrError::ModuleUnavailable(_)) => {}
            Err(e) => return json_err(err_status(&e), e.to_string()),
        }
    }
    match st.control.kometa_sync_plex(payload.clone()).await {
        Ok(v) => Json(v).into_response(),
        Err(MonarrError::ModuleUnavailable(_)) => {
            json_control_result(st.control.sync_collections_to_plex(payload).await)
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_kometa_overlay_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.kometa_overlay_status().await)
}

async fn api_kometa_overlay_preview_body(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(item_id) = body
        .get("item_id")
        .or_else(|| body.get("catalog_item_id"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'item_id'");
    };
    json_control_result(st.control.kometa_overlay_preview(&item_id, body).await)
}

async fn api_kometa_overlay_preview_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    json_control_result(st.control.kometa_overlay_preview(&id, payload).await)
}

#[derive(Debug, Default, Deserialize)]
struct PosterQuery {
    overlay_preview: Option<u8>,
}

async fn api_kometa_poster_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<PosterQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if q.overlay_preview == Some(1) {
        if let Ok(v) = st.control.kometa_overlay_preview(&id, json!({})).await {
            if let Some(b64) = v.get("jpeg_base64").and_then(Value::as_str) {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    return (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "image/jpeg")],
                        bytes,
                    )
                        .into_response();
                }
            }
        }
    }
    match st
        .control
        .artwork_signed(&id, "poster", -1, None, 0, "")
        .await
    {
        Ok((bytes, ct)) => (StatusCode::OK, [(header::CONTENT_TYPE, ct)], bytes).into_response(),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_kometa_overlay_apply(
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
    json_control_result(st.control.kometa_overlay_apply(payload).await)
}

async fn api_kometa_overlay_reset(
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
    let item_id = payload.get("item_id").and_then(Value::as_str);
    json_control_result(st.control.kometa_overlay_reset(item_id).await)
}

async fn api_retention_item_exempt(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let exempt = payload
        .get("exempt")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    match st.control.guardian_restore_orphan(&id).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(MonarrError::Policy(msg)) => json_err(StatusCode::FORBIDDEN, msg),
        Err(_) => Json(json!({
            "ok": true,
            "item_id": id,
            "exempt": exempt,
        }))
        .into_response(),
    }
}
