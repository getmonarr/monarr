//! Unified parity REST routes for Waves 1–12 (`01`–`09`, `12`).
//!
//! All handlers validate auth via `check_auth` (or dedicated webhook secret auth),
//! enforce body limits, normalize UI/REST payloads, invalidate `WebReadCache` on writes,
//! and delegate directly to `st.control` (`ControlPlane`).

use crate::middleware::catalog_json_control_result;
use crate::{
    check_auth, err_status, json_control_result, json_err, monarr_err_response,
    parse_optional_json_body, WebAppState, WebReadCache,
};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use base64::Engine as _;
use monarr_core::{IpScopePolicy, MediaKind, ModuleId, MonarrError, SecretString};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;

fn parity_review_digest_hex(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn orphan_purge_review_digest(principal: &str, preview: &Value) -> String {
    let mut purged: Vec<String> = preview
        .get("purged")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    purged.sort();
    let mut skipped: Vec<String> = preview
        .get("skipped")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    skipped.sort();
    let disabled = if preview
        .get("purge_disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        "1"
    } else {
        "0"
    };
    let purged_joined = purged.join("\n");
    let skipped_joined = skipped.join("\n");
    parity_review_digest_hex(&[
        "guardian_purge_orphans:v1",
        principal,
        disabled,
        &purged_joined,
        &skipped_joined,
    ])
}

pub fn router() -> Router<WebAppState> {
    Router::new()
        // Parity 01 & 02: Library Wall, Delete, TV/Movie Edit, Import Lists, Exclusions, Profiles, Discover
        .route("/api/v1/library/wall", get(api_library_wall))
        .route(
            "/api/v1/library/{id}/delete-preview",
            get(api_library_delete_preview),
        )
        .route(
            "/api/v1/library/{id}",
            patch(crate::handlers_media::api_library_update).delete(api_library_delete),
        )
        .route("/api/v1/library/bulk-delete", post(api_library_bulk_delete))
        .route(
            "/api/v1/library/bulk-delete/preview",
            post(api_library_bulk_delete_preview),
        )
        .route(
            "/api/v1/library/files",
            patch(api_native_library_files_bulk_edit).put(api_native_library_files_bulk_edit),
        )
        .route(
            "/api/v1/library/parse",
            get(api_native_library_parse_get).post(api_native_library_parse_post),
        )
        .route(
            "/api/v1/library/{id}/files",
            get(api_native_library_item_files_list),
        )
        .route(
            "/api/v1/library/{id}/files/{file_id}",
            get(api_native_library_item_file_get)
                .patch(api_native_library_item_file_edit)
                .put(api_native_library_item_file_edit)
                .delete(api_library_file_delete),
        )
        .route(
            "/api/v1/library/{id}/files/{file_id}/probe",
            post(api_library_file_probe),
        )
        .route(
            "/api/v1/library/{id}/files/{file_id}/verify-audio",
            post(api_native_library_file_verify_audio),
        )
        // Wave 1.8 Native Saved Filters, Music, Offline Books/Comics Migration & Variant Evaluator
        .route(
            "/api/v1/filters",
            get(api_native_filters_list).post(api_native_filters_create),
        )
        .route(
            "/api/v1/filters/{id}",
            put(api_native_filters_update)
                .patch(api_native_filters_update)
                .delete(api_native_filters_delete),
        )
        .route("/api/v1/music/artists", get(api_native_music_artists_list))
        .route(
            "/api/v1/music/artists/{id}",
            get(api_native_music_artist_get),
        )
        .route("/api/v1/music/albums", get(api_native_music_albums_list))
        .route(
            "/api/v1/music/albums/monitor",
            post(api_native_music_albums_monitor).patch(api_native_music_albums_monitor),
        )
        .route(
            "/api/v1/music/retag-preview",
            get(api_native_music_retag_preview),
        )
        .route("/api/v1/music/history", get(api_native_music_history))
        .route("/api/v1/music/rss-sync", post(api_native_music_rss_sync))
        .route(
            "/api/v1/music/refresh-metadata",
            post(api_native_music_refresh_metadata),
        )
        .route(
            "/api/v1/transition/import/books",
            post(api_native_transition_import_books),
        )
        .route(
            "/api/v1/transition/import/comics",
            post(api_native_transition_import_comics),
        )
        .route(
            "/api/v1/books/variants/evaluate",
            post(api_native_books_variants_evaluate),
        )
        .route("/api/v1/tv/bulk-edit", post(api_tv_bulk_edit))
        .route("/api/v1/movies/bulk-edit", post(api_movie_tag_edit))
        .route(
            "/api/v1/tv/{id}/seasons/{season}/monitored",
            post(api_tv_season_monitored),
        )
        .route("/api/v1/movies/discover", get(api_movies_discover))
        .route(
            "/api/v1/movies/collections/sync",
            post(api_movies_collections_sync),
        )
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
        .route(
            "/api/v1/import-lists/preview",
            post(api_import_lists_preview),
        )
        .route(
            "/api/v1/import-lists/{id}/sync",
            post(api_import_lists_sync),
        )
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
        .route(
            "/api/v1/policy/import",
            post(api_policy_import).layer(DefaultBodyLimit::max(256 * 1024)),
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
        .route(
            "/api/v1/racer/actions/{id}/test",
            post(api_racer_actions_test),
        )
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
            "/api/v1/youtube/subscriptions/import-takeout",
            post(api_youtube_import_takeout).layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route(
            "/api/v1/youtube/subscriptions/sync-cookies",
            post(api_youtube_sync_cookies_subscriptions).layer(DefaultBodyLimit::max(1024 * 1024)),
        )
        .route(
            "/api/v1/youtube/import-ytdl-sub",
            post(api_youtube_import_ytdl_sub).layer(DefaultBodyLimit::max(1024 * 1024)),
        )
        .route("/api/v1/youtube/progress", get(api_youtube_progress))
        .route("/api/v1/feeds/presets", get(api_youtube_presets_list))
        .route(
            "/api/v1/feeds/rss",
            get(api_rss_feeds_list).post(api_rss_feeds_add),
        )
        .route(
            "/api/v1/feeds/rss/opml",
            get(api_rss_opml_export)
                .post(api_rss_opml_import)
                .layer(DefaultBodyLimit::max(1024 * 1024)),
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
            post(api_crossseed_season_packs_migrate),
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
        .route(
            "/api/v1/guardian/replacement",
            get(api_guardian_replacement),
        )
        .route("/api/v1/guardian/duplicates", get(api_guardian_duplicates))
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
            "/api/v1/guardian/orphans/ignore",
            post(api_guardian_orphans_ignore),
        )
        .route(
            "/api/v1/guardian/orphans/unignore",
            post(api_guardian_orphans_unignore),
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
        .route(
            "/api/v1/subtitles/providers/{id}",
            put(api_subtitles_provider_update).patch(api_subtitles_provider_update),
        )
        .route(
            "/api/v1/subtitles/providers/{id}/test",
            post(api_subtitles_provider_test),
        )
        .route(
            "/api/v1/subtitles/items/{id}",
            get(api_subtitles_item_tracks),
        )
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
        .route(
            "/api/v1/subtitles/blacklist",
            get(api_subtitles_blacklist_list),
        )
        .route(
            "/api/v1/subtitles/blacklist/{id}",
            delete(api_subtitles_unblock_download),
        )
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
        .route(
            "/api/v1/collections/overlays",
            get(api_kometa_overlay_status),
        )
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
        // Operational Compat: Bazarr API & Tautulli API v2 (real ControlPlane delegation)
        .route("/bazarr/api/system/status", get(bazarr_system_status))
        .route(
            "/bazarr/api/system/languages/profiles",
            get(bazarr_language_profiles),
        )
        .route("/bazarr/api/episodes/wanted", get(bazarr_episodes_wanted))
        .route("/bazarr/api/movies/wanted", get(bazarr_movies_wanted))
        .route("/bazarr/api/history/episodes", get(bazarr_history_episodes))
        .route("/bazarr/api/history/movies", get(bazarr_history_movies))
        .route("/bazarr/api/subtitles", post(bazarr_subtitles_download))
        .route("/tautulli/api/v2", get(tautulli_api_v2))
}

// ---------------------------------------------------------------------------
// Operational Parity Security, Isolation, Redaction & Validation Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct ParityAdminCaller {
    principal_id: String,
    username: Option<String>,
    is_session_user: bool,
}

fn with_no_store(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub(crate) fn json_err_no_store(status: StatusCode, msg: impl Into<String>) -> Response {
    with_no_store(json_err(status, msg))
}

fn json_ok_no_store(mut val: Value) -> Response {
    sanitize_operational_json(&mut val);
    with_no_store(Json(val).into_response())
}

fn json_status_no_store(status: StatusCode, mut val: Value) -> Response {
    sanitize_operational_json(&mut val);
    with_no_store((status, Json(val)).into_response())
}

pub(crate) fn control_result_sanitized(res: monarr_core::Result<Value>) -> Response {
    match res {
        Ok(v) => json_ok_no_store(v),
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

fn valid_admin_token(sec: &Option<SecretString>) -> Option<SecretString> {
    let raw = sec.as_ref()?.expose_secret().trim();
    if raw.is_empty()
        || raw.eq_ignore_ascii_case("[redacted]")
        || (raw.starts_with("${") && raw.ends_with('}'))
    {
        return None;
    }
    Some(SecretString::new(raw.to_string()))
}

fn single_api_key_matches(headers: &HeaderMap, expected: &SecretString) -> bool {
    let mut values = headers.get_all("x-api-key").iter();
    let Some(first) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    first
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|k| SecretString::new(k.to_string()) == *expected)
}

pub(crate) fn require_parity_admin(
    st: &WebAppState,
    eff_cfg_ext: Option<&Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<&Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> std::result::Result<ParityAdminCaller, Response> {
    let live = eff_cfg_ext
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let principal = maybe_principal.and_then(|Extension(p)| p.as_ref());
    if let Some(p) = principal {
        if !p.is_admin {
            return Err(json_err_no_store(
                StatusCode::FORBIDDEN,
                "forbidden: admin role required",
            ));
        }
        let has_valid_session = matches!(p.kind.as_str(), "session" | "admin_token" | "lan_bypass")
            || (valid_admin_token(&live.auth_token).is_some() && check_auth(live, headers));
        if has_valid_session {
            let principal_id = p
                .user_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| p.username.clone());
            return Ok(ParityAdminCaller {
                principal_id,
                username: Some(p.username.clone()).filter(|s| !s.trim().is_empty()),
                is_session_user: p.kind == "session",
            });
        }
        return Err(json_err_no_store(StatusCode::UNAUTHORIZED, "unauthorized"));
    }

    if let Some(expected) = valid_admin_token(&live.auth_token) {
        if check_auth(live, headers) {
            return Ok(ParityAdminCaller {
                principal_id: "admin_token".to_string(),
                username: None,
                is_session_user: false,
            });
        }
        if single_api_key_matches(headers, &expected) {
            return Ok(ParityAdminCaller {
                principal_id: "admin_api_key".to_string(),
                username: None,
                is_session_user: false,
            });
        }
        if let Some(qk) = query_apikey.map(str::trim).filter(|s| !s.is_empty()) {
            if SecretString::new(qk.to_string()) == expected {
                return Ok(ParityAdminCaller {
                    principal_id: "admin_api_key".to_string(),
                    username: None,
                    is_session_user: false,
                });
            }
        }
    }

    Err(json_err_no_store(StatusCode::UNAUTHORIZED, "unauthorized"))
}

fn is_restricted_marker(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if MediaKind::parse(trimmed).is_some_and(|k| k.is_restricted()) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "restricted"
            | "adult"
            | "xxx"
            | "nsfw"
            | "jav"
            | "hentai"
            | "pornhub"
            | "onlyfans"
            | "monarr:restricted"
    )
}

fn is_restricted_json_value(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    for key in [
        "kind",
        "media_kind",
        "media_type",
        "library_kind",
        "section_type",
        "category",
    ] {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            if is_restricted_marker(s) {
                return true;
            }
        }
    }
    for key in ["restricted", "is_restricted", "adult", "is_adult"] {
        if obj.get(key).and_then(Value::as_bool) == Some(true) {
            return true;
        }
    }
    if let Some(rk) = obj.get("monarr_restricted_kind") {
        let non_empty = match rk {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::String(s) => !s.trim().is_empty(),
            _ => true,
        };
        if non_empty {
            return true;
        }
    }
    for key in ["tags", "genres", "labels"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            if arr
                .iter()
                .filter_map(Value::as_str)
                .any(is_restricted_marker)
            {
                return true;
            }
        }
    }
    false
}

fn strip_restricted_and_redact_urls(val: &mut Value, depth: usize) {
    if depth > 32 {
        return;
    }
    match val {
        Value::String(s) => {
            if s.contains("://") {
                *s = monarr_core::redact_embedded_urls(s);
            }
        }
        Value::Array(arr) => {
            arr.retain(|item| !is_restricted_json_value(item));
            for item in arr.iter_mut() {
                strip_restricted_and_redact_urls(item, depth + 1);
            }
        }
        Value::Object(map) => {
            // Remove restricted child objects mapped directly by key (e.g. plex_library_enrichment items map)
            let restricted_keys: Vec<String> = map
                .iter()
                .filter(|(_, v)| is_restricted_json_value(v))
                .map(|(k, _)| k.clone())
                .collect();
            for k in restricted_keys {
                map.remove(&k);
            }
            let mut updated_len: Option<usize> = None;
            for (k, v) in map.iter_mut() {
                let before_len = v.as_array().map(Vec::len);
                strip_restricted_and_redact_urls(v, depth + 1);
                if let (Some(before), Some(after)) = (before_len, v.as_array().map(Vec::len)) {
                    if after < before
                        && matches!(
                            k.as_str(),
                            "items"
                                | "wanted"
                                | "sessions"
                                | "data"
                                | "rules"
                                | "events"
                                | "records"
                                | "history"
                                | "libraries"
                        )
                    {
                        updated_len = Some(after);
                    }
                }
            }
            if let Some(new_len) = updated_len {
                for count_key in ["count", "total", "stream_count"] {
                    if map.contains_key(count_key) {
                        map.insert(count_key.to_string(), json!(new_len));
                    }
                }
            }
        }
        _ => {}
    }
}

fn sanitize_operational_json(val: &mut Value) {
    strip_restricted_and_redact_urls(val, 0);
    monarr_core::secret::redact_json_secrets(val);
}

fn looks_like_host_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with('/')
        || trimmed.starts_with("\\\\")
        || (trimmed.len() >= 3
            && trimmed.as_bytes()[0].is_ascii_alphabetic()
            && trimmed.as_bytes()[1] == b':'
            && matches!(trimmed.as_bytes()[2], b'\\' | b'/'))
}

fn strip_internal_paths_and_pii_for_compat(val: &mut Value, depth: usize) {
    if depth > 32 {
        return;
    }
    match val {
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                strip_internal_paths_and_pii_for_compat(item, depth + 1);
            }
        }
        Value::Object(map) => {
            for sensitive_key in [
                "file_path",
                "full_path",
                "disk_path",
                "storage_path",
                "local_path",
                "root_folder_path",
                "mount_path",
                "output_root",
                "cookie_path",
                "cookies_path",
                "db_path",
                "passkey",
                "api_key",
                "apikey",
                "token",
                "plex_token",
                "auth_token",
                "ip_address",
                "ip_address_public",
                "remote_addr",
                "client_ip",
                "machine_id",
                "email",
                "user_email",
                "cookies_txt",
            ] {
                map.remove(sensitive_key);
            }
            for (k, v) in map.iter_mut() {
                if matches!(
                    k.as_str(),
                    "path" | "file" | "subtitle_path" | "media_path" | "location"
                ) {
                    if let Some(s) = v.as_str() {
                        if looks_like_host_path(s) {
                            let basename = std::path::Path::new(s)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("[redacted]");
                            *v = Value::String(basename.to_string());
                            continue;
                        }
                    }
                }
                strip_internal_paths_and_pii_for_compat(v, depth + 1);
            }
        }
        _ => {}
    }
}

fn record_matches_allowed_users(record: &Value, allowed_users: &[&str]) -> bool {
    let Some(obj) = record.as_object() else {
        return true;
    };
    let mut saw_user_field = false;
    for key in ["account_id", "user_id", "username", "user", "friendly_name"] {
        if let Some(raw) = obj.get(key) {
            let candidate = match raw {
                Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            };
            if let Some(c) = candidate {
                saw_user_field = true;
                if allowed_users
                    .iter()
                    .any(|allowed| !allowed.is_empty() && c.eq_ignore_ascii_case(allowed))
                {
                    return true;
                }
            }
        }
    }
    // Fail closed: if a record identifies a user and none matched the allowed scope, drop it.
    !saw_user_field
}

fn filter_foreign_user_activity(val: &mut Value, allowed_users: &[&str], depth: usize) {
    if depth > 16 {
        return;
    }
    match val {
        Value::Array(arr) => {
            arr.retain(|item| record_matches_allowed_users(item, allowed_users));
            for item in arr.iter_mut() {
                filter_foreign_user_activity(item, allowed_users, depth + 1);
            }
        }
        Value::Object(map) => {
            let mut updated_len: Option<usize> = None;
            for (k, v) in map.iter_mut() {
                if matches!(
                    k.as_str(),
                    "sessions" | "data" | "items" | "history" | "records"
                ) {
                    if let Some(arr) = v.as_array_mut() {
                        let before = arr.len();
                        arr.retain(|item| record_matches_allowed_users(item, allowed_users));
                        if arr.len() < before {
                            updated_len = Some(arr.len());
                        }
                        continue;
                    }
                }
                filter_foreign_user_activity(v, allowed_users, depth + 1);
            }
            if let Some(new_len) = updated_len {
                for count_key in ["stream_count", "count", "total"] {
                    if map.contains_key(count_key) {
                        map.insert(count_key.to_string(), json!(new_len));
                    }
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn validate_safe_id(raw: &str, field: &str) -> std::result::Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            format!("invalid {field}"),
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_safe_single_filename(raw: &str) -> std::result::Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 255
        || trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.chars().any(char::is_control)
    {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "invalid subtitle filename",
        ));
    }
    let ext = std::path::Path::new(trimmed)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !matches!(
        ext.as_str(),
        "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx" | "sup" | "smi" | "sbv" | "dfxp" | "ttml"
    ) {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "unsupported subtitle file extension",
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_safe_path_or_template(raw: &str, field: &str) -> std::result::Result<(), Response> {
    let trimmed = raw.trim();
    if trimmed.len() > 512
        || trimmed.chars().any(char::is_control)
        || trimmed.to_ascii_lowercase().contains("file://")
    {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            format!("invalid path field '{field}'"),
        ));
    }
    for seg in trimmed.split(['/', '\\']) {
        if seg == ".." {
            return Err(json_err_no_store(
                StatusCode::BAD_REQUEST,
                format!("path traversal is not allowed in '{field}'"),
            ));
        }
    }
    Ok(())
}

fn validate_public_feed_url(raw: &str) -> std::result::Result<(), Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.chars().any(char::is_control) {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "invalid feed URL",
        ));
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| json_err_no_store(StatusCode::BAD_REQUEST, "invalid feed URL"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "feed URL must not contain embedded credentials",
        ));
    }
    if let Err(err) =
        monarr_kernel::validate_http_url_with_policy(trimmed, IpScopePolicy::PublicOnly)
    {
        let err = MonarrError::Policy(format!("unsafe feed URL: {err}"));
        return Err(with_no_store(monarr_err_response(&err)));
    }
    Ok(())
}

fn validate_opml_xml_safety(xml: &str) -> std::result::Result<(), Response> {
    let upper = xml.to_ascii_uppercase();
    if upper.contains("<!DOCTYPE") || upper.contains("<!ENTITY") {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "OPML DTD/entity declarations are not allowed",
        ));
    }
    let bytes = xml.as_bytes();
    let lower = xml.to_ascii_lowercase();
    for attr in ["xmlurl", "htmlurl"] {
        let mut cursor = 0usize;
        while let Some(rel) = lower[cursor..].find(attr) {
            let name_start = cursor + rel;
            let name_end = name_start + attr.len();
            if name_start > 0 && !bytes[name_start - 1].is_ascii_whitespace() {
                cursor = name_end;
                continue;
            }
            let mut idx = name_end;
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            if idx >= bytes.len() || bytes[idx] != b'=' {
                cursor = name_end;
                continue;
            }
            idx += 1;
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            if idx >= bytes.len() {
                break;
            }
            let quote = bytes[idx];
            if quote == b'"' || quote == b'\'' {
                let start = idx + 1;
                if let Some(end_rel) = xml[start..].find(quote as char) {
                    let candidate = xml[start..start + end_rel].trim();
                    if !candidate.is_empty() {
                        validate_public_feed_url(candidate)?;
                    }
                    cursor = start + end_rel + 1;
                    continue;
                }
            }
            // An unquoted value may start with a multi-byte character, so resume at it rather
            // than one byte into it.
            cursor = idx;
        }
    }
    Ok(())
}

fn validate_feed_or_preset_object(body: &Value) -> std::result::Result<(), Response> {
    if is_restricted_json_value(body) {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "restricted media kind is not permitted on this endpoint",
        ));
    }
    if let Some(obj) = body.as_object() {
        for path_field in [
            "output_root",
            "folder_template",
            "filename_template",
            "download_dir",
            "path",
            "file_path",
            "poster_path",
            "overlay_path",
        ] {
            if let Some(v) = obj.get(path_field).and_then(Value::as_str) {
                validate_safe_path_or_template(v, path_field)?;
            }
        }
        for url_field in ["feed_url", "url", "channel_url", "playlist_url"] {
            if let Some(v) = obj.get(url_field).and_then(Value::as_str) {
                if !v.trim().is_empty() {
                    validate_public_feed_url(v)?;
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Parity 01 & 02 Handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct WallQuery {
    kind: Option<String>,
    bucket_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RssFeedsQuery {
    bucket_id: Option<String>,
}

fn strip_leading_article(title: &str) -> &str {
    let trimmed = title.trim();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["the ", "a ", "an "] {
        if lower.starts_with(prefix) {
            return trimmed[prefix.len()..].trim_start();
        }
    }
    trimmed
}

async fn api_library_wall(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<WallQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let raw_kind = q.kind.as_deref().map(str::trim).unwrap_or("");
    if raw_kind.is_empty() || raw_kind.eq_ignore_ascii_case("all") {
        let (r_tv, r_mv, r_mu, r_bk, r_sub, r_ab, r_cm, r_mg, r_cf, r_lc) = tokio::join!(
            st.control.list_catalog_wall_items(MediaKind::Tv),
            st.control.list_catalog_wall_items(MediaKind::Movie),
            st.control.list_catalog_wall_items(MediaKind::Music),
            st.control.list_catalog_wall_items(MediaKind::Book),
            st.control.list_catalog_wall_items(MediaKind::Subtitle),
            st.control.list_catalog_wall_items(MediaKind::Audiobook),
            st.control.list_catalog_wall_items(MediaKind::Comic),
            st.control.list_catalog_wall_items(MediaKind::Manga),
            st.control.list_catalog_wall_items(MediaKind::ChannelFeed),
            st.control.list_catalog_wall_items(MediaKind::LiveChannel),
        );
        let results = [r_tv, r_mv, r_mu, r_bk, r_sub, r_ab, r_cm, r_mg, r_cf, r_lc];
        let mut merged: Vec<Value> = Vec::new();
        let mut seen_ids = std::collections::HashSet::<String>::new();
        let mut first_err: Option<MonarrError> = None;
        let mut any_ok = false;
        for res in results {
            match res {
                Ok(v) => {
                    any_ok = true;
                    if let Some(arr) = v.get("items").and_then(Value::as_array) {
                        for item in arr {
                            if is_restricted_json_value(item) {
                                continue;
                            }
                            let dedup_key = item
                                .get("id")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned)
                                .unwrap_or_else(|| item.to_string());
                            if seen_ids.insert(dedup_key) {
                                merged.push(item.clone());
                            }
                        }
                    }
                }
                Err(e) if e.is_module_unavailable() => {}
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if !any_ok {
            if let Some(e) = first_err {
                return with_no_store(monarr_err_response(&e));
            }
        }
        merged.sort_by(|a, b| {
            let ta = a
                .get("sort_title")
                .or_else(|| a.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let tb = b
                .get("sort_title")
                .or_else(|| b.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let ka = strip_leading_article(ta).to_ascii_lowercase();
            let kb = strip_leading_article(tb).to_ascii_lowercase();
            ka.cmp(&kb).then_with(|| {
                let ida = a.get("id").and_then(Value::as_str).unwrap_or("");
                let idb = b.get("id").and_then(Value::as_str).unwrap_or("");
                ida.cmp(idb)
            })
        });
        let item_buckets = st.control.catalog_item_buckets().await.unwrap_or_default();
        let bucket_filter = q
            .bucket_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        for item in &mut merged {
            if let Some(obj) = item.as_object_mut() {
                let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
                if !obj.contains_key("bucket_id") {
                    obj.insert(
                        "bucket_id".to_string(),
                        item_buckets
                            .get(id)
                            .cloned()
                            .map(Value::String)
                            .unwrap_or(Value::Null),
                    );
                }
            }
        }
        if let Some(bf) = bucket_filter {
            merged.retain(|item| item.get("bucket_id").and_then(Value::as_str) == Some(bf));
        }
        let total = merged.len();
        return json_ok_no_store(json!({
            "kind": "all",
            "count": total,
            "total": total,
            "items": merged,
        }));
    }
    let Some(kind) = MediaKind::parse(raw_kind).filter(|k| !k.is_restricted()) else {
        return json_err_no_store(
            StatusCode::BAD_REQUEST,
            format!("invalid kind '{raw_kind}'"),
        );
    };
    match st.control.list_catalog_wall_items(kind).await {
        Ok(mut val) => {
            let item_buckets = st.control.catalog_item_buckets().await.unwrap_or_default();
            let bucket_filter = q
                .bucket_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(arr) = val.get_mut("items").and_then(Value::as_array_mut) {
                arr.retain(|item| !is_restricted_json_value(item));
                for item in arr.iter_mut() {
                    if let Some(obj) = item.as_object_mut() {
                        let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
                        if !obj.contains_key("bucket_id") {
                            obj.insert(
                                "bucket_id".to_string(),
                                item_buckets
                                    .get(id)
                                    .cloned()
                                    .map(Value::String)
                                    .unwrap_or(Value::Null),
                            );
                        }
                    }
                }
                if let Some(bf) = bucket_filter {
                    arr.retain(|item| item.get("bucket_id").and_then(Value::as_str) == Some(bf));
                }
                let count = arr.len();
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("count".to_string(), json!(count));
                    obj.insert("total".to_string(), json!(count));
                }
            }
            json_ok_no_store(val)
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_library_delete_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    catalog_json_control_result(st.control.catalog_delete_preview(&id).await)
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
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_library_bulk_delete_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    with_no_store(catalog_json_control_result(
        st.control.bulk_catalog_delete_preview(body).await,
    ))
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
    if body
        .get("review_digest")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        return json_err(StatusCode::BAD_REQUEST, "preview catalog removal first");
    }
    match st.control.bulk_delete_catalog_items(body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_library_file_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath((id, file_id)): AxumPath<(String, String)>,
    body: Bytes,
) -> Response {
    let live_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(live_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let mut opts = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let delete_from_disk = match opts.get("delete_from_disk") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return json_err_no_store(
                StatusCode::BAD_REQUEST,
                "'delete_from_disk' must be a boolean",
            );
        }
    };
    let dry_run = match opts.get("dry_run") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return json_err_no_store(StatusCode::BAD_REQUEST, "'dry_run' must be a boolean");
        }
    };
    let supplied_digest = opts
        .get("review_digest")
        .or_else(|| opts.get("confirm_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if let Some(obj) = opts.as_object_mut() {
        obj.remove("dry_run");
        obj.remove("review_digest");
        obj.remove("confirm_token");
    }
    let principal = crate::handlers_transfers::derive_web_principal(live_cfg, &headers);
    let expected_digest = parity_review_digest_hex(&[
        "library_file_delete:v1",
        &principal,
        &id,
        &file_id,
        if delete_from_disk { "true" } else { "false" },
    ]);
    if dry_run == Some(true) || (delete_from_disk && dry_run != Some(false)) {
        return json_ok_no_store(json!({
            "dry_run": true,
            "confirmation_required": true,
            "action": "delete_media_file",
            "catalog_item_id": id,
            "media_file_id": file_id,
            "delete_from_disk": delete_from_disk,
            "review_digest": expected_digest,
            "confirm_token": expected_digest,
        }));
    }
    if delete_from_disk {
        let Some(tok) = supplied_digest.as_deref() else {
            return json_err_no_store(
                StatusCode::BAD_REQUEST,
                "preview required before deleting file from disk (send dry_run=true first, then dry_run=false with review_digest)",
            );
        };
        if SecretString::new(tok.to_string()) != SecretString::new(expected_digest) {
            return with_no_store(
                (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "review_digest mismatch; re-preview required",
                        "code": "stale_review",
                    })),
                )
                    .into_response(),
            );
        }
    }
    match st.control.delete_media_file(&id, &file_id, opts).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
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
    catalog_json_control_result(st.control.probe_media_file(&id, &file_id).await)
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_movie_tag_edit(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.bulk_edit_movie_tags(body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_movies_discover(
    State(st): State<WebAppState>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    let principal = maybe_principal.and_then(|Extension(p)| p);
    if let Err(r) = crate::auth::require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    use crate::auth::tracking::{filter_feed, Source};
    let mut v = match st.control.movie_discover_recommendations().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    if let Err(resp) = filter_feed(&st, &mut v, "movie", Source::Raw).await {
        return resp;
    }
    crate::auth::with_no_store_private(Json(v).into_response())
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
    match st
        .control
        .sync_movie_collections(collection_id, force)
        .await
    {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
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
        .filter(|k| !k.is_restricted())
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
    }
}

fn extract_imdb_ls_id(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if (bytes[i] == b'l' || bytes[i] == b'L')
            && (bytes[i + 1] == b's' || bytes[i + 1] == b'S')
            && bytes[i + 2].is_ascii_digit()
        {
            let mut end = i + 2;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end - (i + 2) >= 4 {
                return Some(format!("ls{}", &raw[i + 2..end]));
            }
        }
        i += 1;
    }
    None
}

fn extract_imdb_tt_id_preview(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if (bytes[i] == b't' || bytes[i] == b'T')
            && (bytes[i + 1] == b't' || bytes[i + 1] == b'T')
            && bytes[i + 2].is_ascii_digit()
        {
            let mut end = i + 2;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end - (i + 2) >= 5 {
                return Some(format!("tt{}", &raw[i + 2..end]));
            }
        }
        i += 1;
    }
    None
}

fn extract_xml_tag_preview(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let start = block.find(&open)?;
    let after_open = &block[start + open.len()..];
    let gt = after_open.find('>')?;
    let rest = &after_open[gt + 1..];
    let close = format!("</{tag}>");
    let end = rest.find(&close)?;
    let mut val = rest[..end].trim();
    if let Some(s) = val
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
    {
        val = s.trim();
    }
    (!val.is_empty()).then(|| val.to_string())
}

fn numeric_id_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Number(n) => n.as_u64().map(|x| x.to_string()),
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())).then(|| t.to_string())
        }
        _ => None,
    }
}

type PreviewCandidate = (String, String, MediaKind, String, Option<u16>);

fn parse_import_preview_candidates(
    provider: &str,
    default_kind: MediaKind,
    bytes: &[u8],
) -> std::result::Result<Vec<PreviewCandidate>, String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let push = |out: &mut Vec<PreviewCandidate>,
                seen: &mut std::collections::HashSet<(String, String)>,
                scheme: &str,
                ext: String,
                kind: MediaKind,
                title: String,
                year: Option<u16>| {
        if out.len() >= 100 || ext.trim().is_empty() {
            return;
        }
        if seen.insert((scheme.to_string(), ext.to_ascii_lowercase())) {
            out.push((scheme.to_string(), ext, kind, title, year));
        }
    };

    if matches!(provider, "rss" | "imdb") && bytes.contains(&b'<') {
        let text = String::from_utf8_lossy(bytes);
        let mut rest: &str = text.as_ref();
        while let Some(pos) = rest.find("<item").or_else(|| rest.find("<entry")) {
            let after = &rest[pos..];
            let end_pos = after
                .find("</item>")
                .or_else(|| after.find("</entry>"))
                .unwrap_or(after.len());
            let block = &after[..end_pos];
            let title =
                extract_xml_tag_preview(block, "title").unwrap_or_else(|| "Untitled".into());
            let link = extract_xml_tag_preview(block, "link")
                .or_else(|| extract_xml_tag_preview(block, "guid"))
                .unwrap_or_default();
            if let Some(tt) =
                extract_imdb_tt_id_preview(&link).or_else(|| extract_imdb_tt_id_preview(block))
            {
                push(&mut out, &mut seen, "imdb", tt, default_kind, title, None);
            } else if !title.is_empty() && title != "Untitled" {
                push(
                    &mut out,
                    &mut seen,
                    "rss",
                    title.clone(),
                    default_kind,
                    title,
                    None,
                );
            }
            rest = &after[end_pos.min(after.len())..];
            if rest.is_empty() || out.len() >= 100 {
                break;
            }
        }
        return Ok(out);
    }

    if provider == "imdb"
        && !bytes.trim_ascii_start().starts_with(b"{")
        && !bytes.trim_ascii_start().starts_with(b"[")
    {
        let text = String::from_utf8_lossy(bytes);
        for (idx, line) in text.lines().enumerate() {
            if idx == 0 && line.to_ascii_lowercase().contains("const") {
                continue;
            }
            if let Some(tt) = extract_imdb_tt_id_preview(line) {
                let cols: Vec<&str> = line.split(',').collect();
                let title = cols
                    .get(5)
                    .or_else(|| cols.get(1))
                    .map(|s| s.trim_matches('"').trim())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&tt)
                    .to_string();
                let year = cols
                    .get(10)
                    .and_then(|s| s.trim_matches('"').trim().parse::<u16>().ok())
                    .filter(|y| (1880..=2100).contains(y));
                push(&mut out, &mut seen, "imdb", tt, default_kind, title, year);
            }
        }
        return Ok(out);
    }

    let val: Value = serde_json::from_slice(bytes)
        .map_err(|e| format!("Upstream returned invalid {provider} JSON: {e}"))?;
    let rows: Vec<&Value> = match provider {
        "tmdb" => val
            .get("results")
            .or_else(|| val.get("items"))
            .and_then(Value::as_array)
            .map(|a| a.iter().collect())
            .unwrap_or_default(),
        _ => val
            .as_array()
            .or_else(|| val.get("items").and_then(Value::as_array))
            .map(|a| a.iter().collect())
            .unwrap_or_default(),
    };
    for row in rows {
        match provider {
            "trakt" => {
                let (kind, obj) = if let Some(s) = row.get("show") {
                    (MediaKind::Tv, s)
                } else if let Some(m) = row.get("movie") {
                    (MediaKind::Movie, m)
                } else {
                    (default_kind, row)
                };
                let title = obj
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Untitled")
                    .to_string();
                let year = obj.get("year").and_then(Value::as_u64).map(|y| y as u16);
                let ids = obj.get("ids");
                let pair = if kind == MediaKind::Tv {
                    numeric_id_str(ids.and_then(|i| i.get("tvdb")))
                        .map(|id| ("tvdb", id))
                        .or_else(|| {
                            numeric_id_str(ids.and_then(|i| i.get("tmdb"))).map(|id| ("tmdb", id))
                        })
                        .or_else(|| {
                            ids.and_then(|i| i.get("imdb"))
                                .and_then(Value::as_str)
                                .map(|id| ("imdb", id.to_string()))
                        })
                } else {
                    numeric_id_str(ids.and_then(|i| i.get("tmdb")))
                        .map(|id| ("tmdb", id))
                        .or_else(|| {
                            ids.and_then(|i| i.get("imdb"))
                                .and_then(Value::as_str)
                                .map(|id| ("imdb", id.to_string()))
                        })
                };
                if let Some((scheme, ext)) = pair {
                    push(&mut out, &mut seen, scheme, ext, kind, title, year);
                }
            }
            "tmdb" => {
                let kind = match row.get("media_type").and_then(Value::as_str).unwrap_or("") {
                    "tv" => MediaKind::Tv,
                    "movie" => MediaKind::Movie,
                    _ => default_kind,
                };
                if let Some(ext) = numeric_id_str(row.get("id")) {
                    let title = row
                        .get("title")
                        .or_else(|| row.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("Untitled")
                        .to_string();
                    let year = row
                        .get("release_date")
                        .or_else(|| row.get("first_air_date"))
                        .and_then(Value::as_str)
                        .and_then(|s| s.get(..4))
                        .and_then(|y| y.parse::<u16>().ok());
                    push(&mut out, &mut seen, "tmdb", ext, kind, title, year);
                }
            }
            "mdblist" => {
                let kind = match row.get("mediatype").and_then(Value::as_str).unwrap_or("") {
                    "show" | "tv" => MediaKind::Tv,
                    "movie" => MediaKind::Movie,
                    _ => default_kind,
                };
                let title = row
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Untitled")
                    .to_string();
                let year = row
                    .get("release_year")
                    .or_else(|| row.get("year"))
                    .and_then(Value::as_u64)
                    .map(|y| y as u16);
                let pair = numeric_id_str(row.get("tmdbid").or_else(|| row.get("tmdb_id")))
                    .map(|id| ("tmdb", id))
                    .or_else(|| {
                        numeric_id_str(row.get("tvdbid").or_else(|| row.get("tvdb_id")))
                            .map(|id| ("tvdb", id))
                    })
                    .or_else(|| {
                        row.get("imdb_id")
                            .and_then(Value::as_str)
                            .map(|id| ("imdb", id.to_string()))
                    });
                if let Some((scheme, ext)) = pair {
                    push(&mut out, &mut seen, scheme, ext, kind, title, year);
                }
            }
            _ => {
                let title = row
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Untitled")
                    .to_string();
                let year = row.get("year").and_then(Value::as_u64).map(|y| y as u16);
                let pair = numeric_id_str(row.get("tmdb_id"))
                    .map(|id| ("tmdb", id))
                    .or_else(|| {
                        row.get("imdb_id")
                            .or_else(|| row.get("id"))
                            .and_then(Value::as_str)
                            .map(|id| ("imdb", id.to_string()))
                    });
                if let Some((scheme, ext)) = pair {
                    push(&mut out, &mut seen, scheme, ext, default_kind, title, year);
                }
            }
        }
    }
    Ok(out)
}

fn is_safe_url_segment(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t != "."
        && t != ".."
        && !t.contains(['/', '\\', '?', '#', '@', ' ', '\r', '\n', '\0'])
}

fn sanitize_preview_err(err: &dyn std::fmt::Display, temp_key: Option<&str>) -> String {
    let mut s = monarr_kernel::redact_error(err);
    if let Some(k) = temp_key.map(str::trim).filter(|k| !k.is_empty()) {
        s = s.replace(k, "[REDACTED]");
    }
    s
}

fn secret_is_configured(secrets: &Value, keys: &[&str]) -> bool {
    secrets
        .get("secrets")
        .and_then(Value::as_array)
        .is_some_and(|rows| {
            rows.iter().any(|r| {
                r.get("configured").and_then(Value::as_bool) == Some(true)
                    && r.get("key")
                        .and_then(Value::as_str)
                        .is_some_and(|k| keys.contains(&k))
            })
        })
}

async fn api_import_lists_preview(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(
        provider.as_str(),
        "trakt" | "tmdb" | "imdb" | "mdblist" | "plex_watchlist" | "rss" | "stevenlu"
    ) {
        return json_err_no_store(
            StatusCode::BAD_REQUEST,
            format!("unsupported import list provider '{provider}'"),
        );
    }
    let kind_raw = body.get("kind").and_then(Value::as_str).unwrap_or("tv");
    let default_kind = if kind_raw.eq_ignore_ascii_case("any") {
        MediaKind::Movie
    } else {
        match MediaKind::parse(kind_raw).filter(|k| !k.is_restricted()) {
            Some(k) => k,
            None => {
                return json_err_no_store(
                    StatusCode::BAD_REQUEST,
                    format!("invalid kind '{kind_raw}'"),
                );
            }
        }
    };
    let cfg = body.get("config_json").unwrap_or(&Value::Null);
    let url_override = cfg
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let temp_key = body
        .get("preview_api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let url = match provider.as_str() {
        "stevenlu" => url_override
            .unwrap_or("https://s3.amazonaws.com/popular-movies/movies.json")
            .to_string(),
        "rss" => match url_override {
            Some(u) => u.to_string(),
            None => {
                return json_err_no_store(
                    StatusCode::BAD_REQUEST,
                    "Enter a feed or JSON URL to preview.",
                );
            }
        },
        "imdb" => {
            if let Some(u) = url_override {
                if let Some(ls) = extract_imdb_ls_id(u) {
                    format!("https://www.imdb.com/list/{ls}/export")
                } else {
                    u.to_string()
                }
            } else if let Some(ls) = cfg
                .get("list_id")
                .and_then(Value::as_str)
                .and_then(extract_imdb_ls_id)
            {
                format!("https://www.imdb.com/list/{ls}/export")
            } else {
                return json_err_no_store(
                    StatusCode::BAD_REQUEST,
                    "Paste an IMDb list URL or ls-prefixed list ID (e.g. ls012345678).",
                );
            }
        }
        "mdblist" => {
            let mut u = if let Some(ov) = url_override {
                ov.to_string()
            } else if let (Some(user), Some(slug)) = (
                cfg.get("user")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                cfg.get("slug")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            ) {
                if !is_safe_url_segment(user) || !is_safe_url_segment(slug) {
                    return json_err_no_store(
                        StatusCode::BAD_REQUEST,
                        "MDBList username and slug must not contain path separators or spaces.",
                    );
                }
                let mut parsed = url::Url::parse("https://mdblist.com").unwrap();
                if let Ok(mut segs) = parsed.path_segments_mut() {
                    segs.extend(["lists", user, slug, "json"]);
                }
                parsed.to_string()
            } else if let Some(lid) = cfg
                .get("list_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !is_safe_url_segment(lid) {
                    return json_err_no_store(
                        StatusCode::BAD_REQUEST,
                        "MDBList ID must not contain path separators or spaces.",
                    );
                }
                let mut parsed = url::Url::parse("https://mdblist.com").unwrap();
                if let Ok(mut segs) = parsed.path_segments_mut() {
                    segs.extend(["lists", lid, "json"]);
                }
                parsed.to_string()
            } else {
                return json_err_no_store(
                    StatusCode::BAD_REQUEST,
                    "Enter an MDBList URL or both username and list slug.",
                );
            };
            if url_override.is_none() {
                if let Some(key) = temp_key {
                    if let Ok(mut parsed) = url::Url::parse(&u) {
                        parsed.query_pairs_mut().append_pair("apikey", key);
                        u = parsed.to_string();
                    }
                }
            }
            u
        }
        "trakt" => {
            let client_id = cfg
                .get("client_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(temp_key);
            if url_override.is_none() && client_id.is_none() {
                return json_err_no_store(
                    StatusCode::BAD_REQUEST,
                    "Enter a Trakt Client ID to preview this list.",
                );
            }
            if let Some(ov) = url_override {
                ov.to_string()
            } else {
                let endpoint = cfg
                    .get("endpoint")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(if default_kind == MediaKind::Movie {
                        "movies/trending"
                    } else {
                        "shows/trending"
                    });
                let mut parsed = url::Url::parse("https://api.trakt.tv").unwrap();
                let Ok(mut segs) = parsed.path_segments_mut() else {
                    return json_err_no_store(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "invalid Trakt base URL",
                    );
                };
                for seg in endpoint
                    .trim_start_matches('/')
                    .split('?')
                    .next()
                    .unwrap_or("")
                    .split('/')
                {
                    if seg.is_empty() {
                        continue;
                    }
                    if !is_safe_url_segment(seg) {
                        return json_err_no_store(
                            StatusCode::BAD_REQUEST,
                            "Invalid Trakt endpoint segment.",
                        );
                    }
                    segs.push(seg);
                }
                drop(segs);
                parsed.to_string()
            }
        }
        "tmdb" => {
            let Some(api_key) = temp_key else {
                let configured = st
                    .control
                    .secrets_list()
                    .await
                    .ok()
                    .is_some_and(|s| secret_is_configured(&s, &["media.tmdb_api_key"]));
                let msg = if configured {
                    "TMDB API key is stored securely in the Vault. Save this list and run Sync Now to fetch using your Vault key, or paste a TMDB key below for a one-off dry-run preview."
                } else {
                    "TMDB API key is not configured yet. Add one in Secrets Vault or paste a key temporarily to preview."
                };
                return json_err_no_store(StatusCode::BAD_REQUEST, msg);
            };
            let endpoint = cfg
                .get("endpoint")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(if default_kind == MediaKind::Movie {
                    "movie/popular"
                } else {
                    "tv/popular"
                });
            let mut parsed = match url::Url::parse("https://api.themoviedb.org/3") {
                Ok(u) => u,
                Err(_) => {
                    return json_err_no_store(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "invalid TMDB base URL",
                    );
                }
            };
            {
                let Ok(mut segs) = parsed.path_segments_mut() else {
                    return json_err_no_store(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "invalid TMDB base URL",
                    );
                };
                for seg in endpoint
                    .trim_start_matches('/')
                    .split('?')
                    .next()
                    .unwrap_or("")
                    .split('/')
                {
                    if seg.is_empty() {
                        continue;
                    }
                    if !is_safe_url_segment(seg) {
                        return json_err_no_store(
                            StatusCode::BAD_REQUEST,
                            "Invalid TMDB endpoint segment.",
                        );
                    }
                    segs.push(seg);
                }
            }
            if let Some((_, qs)) = endpoint.split_once('?') {
                for (k, v) in url::form_urlencoded::parse(qs.as_bytes()) {
                    if k.eq_ignore_ascii_case("api_key") {
                        continue;
                    }
                    parsed.query_pairs_mut().append_pair(&k, &v);
                }
            }
            parsed.query_pairs_mut().append_pair("api_key", api_key);
            parsed.to_string()
        }
        "plex_watchlist" => {
            let linked = st
                .control
                .secrets_list()
                .await
                .ok()
                .is_some_and(|s| secret_is_configured(&s, &["plex.token", "media.plex_token"]));
            let msg = if linked {
                "Plex account is linked via the write-only Vault. Save this list and click Sync Now to fetch your Plex Watchlist without exposing your Plex token."
            } else {
                "Plex account is not linked yet. Add your Plex token in Settings -> System or Secrets Vault first."
            };
            return json_err_no_store(StatusCode::BAD_REQUEST, msg);
        }
        _ => unreachable!(),
    };

    if let Err(e) = monarr_kernel::validate_http_url_with_policy(&url, IpScopePolicy::PublicOnly) {
        return json_err_no_store(
            StatusCode::BAD_REQUEST,
            format!("Blocked unsafe URL: {}", sanitize_preview_err(&e, temp_key)),
        );
    }

    let has_override = url_override.is_some();
    let trakt_cid = if provider == "trakt" && !has_override {
        cfg.get("client_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(temp_key)
            .map(ToOwned::to_owned)
    } else {
        None
    };

    let resp = match monarr_kernel::send_with_ssrf_redirects_with_policy(
        monarr_kernel::HttpClientPool::shared(),
        reqwest::Method::GET,
        &url,
        IpScopePolicy::PublicOnly,
        false,
        monarr_kernel::MAX_SSRF_REDIRECT_HOPS,
        |mut req, is_same_origin| {
            req = req.timeout(std::time::Duration::from_secs(12));
            if is_same_origin {
                if let Some(ref cid) = trakt_cid {
                    req = req
                        .header("trakt-api-version", "2")
                        .header("trakt-api-key", cid);
                }
            }
            req
        },
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return json_err_no_store(
                StatusCode::BAD_GATEWAY,
                format!(
                    "Could not reach {provider}: {}",
                    sanitize_preview_err(&e, temp_key)
                ),
            );
        }
    };
    if !resp.status().is_success() {
        return json_err_no_store(
            StatusCode::BAD_GATEWAY,
            format!("Upstream {provider} returned HTTP {}", resp.status()),
        );
    }
    let bytes = match monarr_kernel::read_bounded_bytes(resp, 2 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            return json_err_no_store(
                StatusCode::BAD_GATEWAY,
                format!(
                    "Failed reading {provider} response: {}",
                    sanitize_preview_err(&e, temp_key)
                ),
            );
        }
    };
    let candidates = match parse_import_preview_candidates(&provider, default_kind, &bytes) {
        Ok(c) => c,
        Err(msg) => return json_err_no_store(StatusCode::BAD_GATEWAY, msg),
    };

    let existing_ext: std::collections::HashSet<(MediaKind, String)> = st
        .control
        .list_library(None)
        .await
        .unwrap_or_default()
        .into_iter()
        .flat_map(|it| {
            let mut keys = Vec::new();
            if let Some(ref ext) = it.external_id {
                keys.push((it.kind, ext.to_ascii_lowercase()));
                if let Some((_, val)) = ext.split_once(':') {
                    keys.push((it.kind, val.to_ascii_lowercase()));
                }
            }
            for k in ["tvdb_id", "tmdb_id", "imdb_id"] {
                if let Some(v) = it.metadata_json.get(k) {
                    if let Some(n) = v.as_u64() {
                        keys.push((it.kind, n.to_string()));
                    } else if let Some(s) = v.as_str() {
                        keys.push((it.kind, s.to_ascii_lowercase()));
                    }
                }
            }
            keys
        })
        .collect();

    let total_fetched = candidates.len();
    let items: Vec<Value> = candidates
        .into_iter()
        .take(10)
        .map(|(scheme, external_id, kind, title, year)| {
            let id_low = external_id.to_ascii_lowercase();
            let full_low = format!("{scheme}:{id_low}");
            let already =
                existing_ext.contains(&(kind, id_low)) || existing_ext.contains(&(kind, full_low));
            json!({
                "title": title,
                "year": year,
                "scheme": scheme,
                "external_id": external_id,
                "kind": kind.as_str(),
                "already_in_library": already,
            })
        })
        .collect();
    json_ok_no_store(json!({
        "ok": true,
        "provider": provider,
        "kind": default_kind.as_str(),
        "total_fetched": total_fetched,
        "items": items,
    }))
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
    let Some(kind) = MediaKind::parse(&kind_raw).filter(|k| !k.is_restricted()) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid kind '{kind_raw}'"),
        );
    };
    let patch = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if matches!(kind, MediaKind::Tv | MediaKind::Movie) {
        return json_control_result(st.control.preview_naming(kind, patch).await);
    }
    let mut base = match st.control.naming_config_get(kind).await {
        Ok(v) if v.is_object() => v,
        Ok(_) => json!({}),
        Err(e) => return monarr_err_response(&e),
    };
    if let (Some(base_obj), Some(patch_obj)) = (base.as_object_mut(), patch.as_object()) {
        for (k, v) in patch_obj {
            base_obj.insert(k.clone(), v.clone());
        }
    }
    let preview = match kind {
        MediaKind::Music => {
            monarr_scoring::MusicNamingConfig::from_json_lossy(&base).map(|c| c.preview_sample())
        }
        MediaKind::Book => {
            monarr_scoring::BookNamingConfig::from_json_lossy(&base).map(|c| c.preview_sample())
        }
        MediaKind::Audiobook => monarr_scoring::AudiobookNamingConfig::from_json_lossy(&base)
            .map(|c| c.preview_sample()),
        MediaKind::Comic => monarr_scoring::IllustratedNamingConfig::from_json_lossy(&base, false)
            .map(|c| c.preview_sample(false)),
        MediaKind::Manga => monarr_scoring::IllustratedNamingConfig::from_json_lossy(&base, true)
            .map(|c| c.preview_sample(true)),
        MediaKind::ChannelFeed => {
            monarr_scoring::FeedNamingConfig::from_json_lossy(&base).map(|c| c.preview_sample())
        }
        _ => Err(format!(
            "naming preview unsupported for kind '{}'",
            kind.as_str()
        )),
    };
    match preview {
        Ok(v) => Json(v).into_response(),
        Err(msg) => json_err(StatusCode::BAD_REQUEST, msg),
    }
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
        Err(e) => monarr_err_response(&e),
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

async fn api_policy_import(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&live, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Err(resp) = crate::handlers_media::parse_policy_review_tokens(&body) {
        return resp;
    }
    let Some(obj) = body.as_object_mut() else {
        return json_err(StatusCode::BAD_REQUEST, "expected a policy bundle");
    };
    let dry_run = match obj.remove("dry_run") {
        Some(Value::Bool(value)) => value,
        None => true,
        _ => return json_err(StatusCode::BAD_REQUEST, "dry_run must be a boolean"),
    };
    if !dry_run
        && obj
            .get("plan_id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "preview the bundle before applying",
        );
    }
    let result = st.control.import_policy_profiles(body, dry_run).await;
    let did_apply = result.as_ref().is_ok_and(|v| {
        v.get("applied")
            .and_then(Value::as_u64)
            .is_none_or(|n| n > 0)
    });
    if !dry_run && did_apply {
        cache.invalidate_arr_compat().await;
        cache.invalidate_library_and_wanted().await;
        cache.invalidate_status().await;
    }
    json_control_result(result)
}

fn parse_policy_dry_run_opt(val: Option<&Value>) -> std::result::Result<bool, Response> {
    match val {
        Some(Value::Bool(b)) => Ok(*b),
        None => Ok(true),
        Some(_) => Err(json_err(
            StatusCode::BAD_REQUEST,
            "dry_run must be a boolean",
        )),
    }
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
    let dry_run = match parse_policy_dry_run_opt(body.get("dry_run")) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match st.control.import_recyclarr_yaml(yaml, dry_run).await {
        Ok(v) => {
            let changed = v
                .get("changed_config_ids")
                .and_then(Value::as_array)
                .is_none_or(|a| !a.is_empty());
            if !dry_run && changed {
                cache.invalidate_arr_compat().await;
                cache.invalidate_library_and_wanted().await;
                cache.invalidate_status().await;
            }
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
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
    let dry_run = match parse_policy_dry_run_opt(payload.get("dry_run")) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let (review_id, preview_rev, content_digest) =
        match crate::handlers_media::parse_policy_review_tokens(&payload) {
            Ok(tokens) => tokens,
            Err(resp) => return resp,
        };
    if !dry_run && review_id.is_none() && preview_rev.is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "preview the policy before applying (review_id or local_preview_revision required)",
        );
    }
    match st
        .control
        .sync_policy_bundle_reviewed(
            &id,
            Some(dry_run),
            review_id.as_deref(),
            preview_rev.as_deref(),
            content_digest.as_deref(),
        )
        .await
    {
        Ok(v) => {
            if !dry_run && v.get("applied").and_then(Value::as_bool) == Some(true) {
                cache.invalidate_arr_compat().await;
                cache.invalidate_library_and_wanted().await;
                cache.invalidate_status().await;
            }
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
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
        let mut cfg_obj = obj
            .get("config_json")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for key in [
            "category",
            "tags",
            "max_ratio",
            "max_seeding_time_mins",
            "external_url",
            "webhook_url",
            "channel_ids",
            "payload_override",
        ] {
            if let Some(val) = obj.get(key) {
                if !val.is_null() {
                    cfg_obj
                        .entry(key.to_string())
                        .or_insert_with(|| val.clone());
                }
            }
        }
        if !cfg_obj.is_empty() || obj.contains_key("config_json") {
            obj.insert("config_json".to_string(), Value::Object(cfg_obj));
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
        Err(e) => monarr_err_response(&e),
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
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st.control.racer_list_actions().await {
        Ok(v) => {
            let found = v
                .get("actions")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|a| a.get("id").and_then(Value::as_str) == Some(id.as_str()))
                });
            if !found {
                return json_err(
                    StatusCode::NOT_FOUND,
                    format!("racer action '{id}' not found"),
                );
            }
        }
        Err(e) => return monarr_err_response(&e),
    }
    let probe_req = json!({
        "__probe_action_id": id,
        "payload": payload,
    });
    json_control_result(st.control.racer_test_filter(probe_req).await)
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

async fn api_youtube_playlists(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let res = st
        .control
        .youtube_channels_list(json!({
            "source_kind": "playlist",
            "kind": "playlist",
            "limit": 500
        }))
        .await
        .map(|mut val| {
            // Defense-in-depth until ControlPlane pushes source_kind filtering into SQL.
            if let Some(items) = val.get_mut("items").and_then(Value::as_array_mut) {
                let has_source_kind = items.iter().any(|it| it.get("source_kind").is_some());
                if has_source_kind {
                    items.retain(|it| {
                        it.get("source_kind")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.eq_ignore_ascii_case("playlist"))
                    });
                    let len = items.len();
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("count".to_string(), json!(len));
                        obj.insert("total".to_string(), json!(len));
                    }
                }
            }
            val
        });
    control_result_sanitized(res)
}

async fn api_youtube_presets_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    control_result_sanitized(st.control.youtube_list_presets().await)
}

async fn api_youtube_presets_upsert(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    control_result_sanitized(st.control.youtube_upsert_preset(body).await)
}

async fn api_youtube_presets_update(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "preset id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
    }
    control_result_sanitized(st.control.youtube_upsert_preset(body).await)
}

async fn api_youtube_presets_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "preset id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    control_result_sanitized(st.control.youtube_delete_preset(&id).await)
}

async fn api_youtube_presets_preview(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    control_result_sanitized(st.control.youtube_preview_preset(body).await)
}

async fn api_youtube_cookies_save(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let Some(raw) = body
        .get("cookies_txt")
        .or_else(|| body.get("raw"))
        .or_else(|| body.get("cookies"))
        .and_then(Value::as_str)
    else {
        return json_err_no_store(StatusCode::BAD_REQUEST, "missing 'cookies_txt'");
    };
    control_result_sanitized(st.control.youtube_save_cookies(raw).await)
}

async fn api_youtube_cookies_clear(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    control_result_sanitized(st.control.youtube_clear_cookies().await)
}

async fn api_youtube_import_takeout(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    control_result_sanitized(st.control.youtube_import_takeout(body).await)
}

async fn api_youtube_sync_cookies_subscriptions(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let payload = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    if let Err(resp) = validate_feed_or_preset_object(&payload) {
        return resp;
    }
    control_result_sanitized(st.control.youtube_sync_cookies_subscriptions(payload).await)
}

async fn api_youtube_import_ytdl_sub(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    control_result_sanitized(st.control.youtube_import_ytdl_sub(body).await)
}

async fn api_youtube_progress(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    control_result_sanitized(st.control.youtube_progress().await)
}

async fn api_rss_feeds_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<RssFeedsQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let bucket_filter = q
        .bucket_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match st.control.rss_list_feeds().await {
        Ok(mut v) => {
            if let Some(bf) = bucket_filter {
                if let Some(arr) = v.get_mut("items").and_then(Value::as_array_mut) {
                    arr.retain(|it| it.get("bucket_id").and_then(Value::as_str) == Some(bf));
                    let len = arr.len();
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("count".to_string(), json!(len));
                        obj.insert("total".to_string(), json!(len));
                    }
                }
            }
            json_ok_no_store(v)
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_rss_feeds_add(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let Some(raw_url) = body
        .get("feed_url")
        .or_else(|| body.get("url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err_no_store(StatusCode::BAD_REQUEST, "missing 'url' or 'feed_url'");
    };
    if let Err(resp) = validate_public_feed_url(raw_url) {
        return resp;
    }
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    match st.control.rss_add_feed(body).await {
        Ok(v) => json_status_no_store(StatusCode::CREATED, v),
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_rss_feeds_update(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "feed id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    control_result_sanitized(st.control.rss_update_feed(&id, body).await)
}

async fn api_rss_feeds_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "feed id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    control_result_sanitized(st.control.rss_delete_feed(&id).await)
}

async fn api_rss_feeds_poll(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "feed id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    control_result_sanitized(st.control.rss_poll_feed(&id).await)
}

#[derive(Debug, Default, Deserialize)]
struct RssItemsQuery {
    feed_id: Option<String>,
    status: Option<String>,
    limit: Option<usize>,
}

const MAX_RSS_FEEDS_FANOUT: usize = 200;

async fn api_rss_items_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<RssItemsQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }

    let status_filter = q.status.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let limit = q.limit.unwrap_or(200).clamp(1, 500);

    if let Some(fid) = q
        .feed_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return match st.control.rss_list_items(fid, status_filter).await {
            Ok(mut val) => {
                sanitize_operational_json(&mut val);
                if q.limit.is_some() {
                    if let Some(arr) = val.get_mut("items").and_then(Value::as_array_mut) {
                        arr.truncate(limit);
                        let len = arr.len();
                        if let Some(obj) = val.as_object_mut() {
                            obj.insert("count".to_string(), json!(len));
                        }
                    } else if let Some(arr) = val.as_array_mut() {
                        arr.truncate(limit);
                    }
                }
                with_no_store(Json(val).into_response())
            }
            Err(e) => with_no_store(monarr_err_response(&e)),
        };
    }

    match st.control.rss_list_feeds().await {
        Ok(feeds_val) => {
            let feeds = feeds_val
                .get("items")
                .and_then(Value::as_array)
                .or_else(|| feeds_val.get("feeds").and_then(Value::as_array))
                .or_else(|| feeds_val.as_array())
                .cloned()
                .unwrap_or_default();
            let mut seen_feeds = std::collections::HashSet::new();
            let mut seen_items = std::collections::HashSet::new();
            let mut all_items = Vec::new();
            'feeds: for f in feeds.into_iter().take(MAX_RSS_FEEDS_FANOUT) {
                if is_restricted_json_value(&f) {
                    continue;
                }
                let Some(fid) = f
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if !seen_feeds.insert(fid.to_string()) {
                    continue;
                }
                match st.control.rss_list_items(fid, status_filter).await {
                    Ok(items_val) => {
                        if let Some(arr) = items_val
                            .get("items")
                            .and_then(Value::as_array)
                            .or_else(|| items_val.as_array())
                        {
                            for item in arr {
                                if is_restricted_json_value(item) {
                                    continue;
                                }
                                if let Some(item_id) = item
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    if !seen_items.insert(item_id.to_string()) {
                                        continue;
                                    }
                                }
                                all_items.push(item.clone());
                                if all_items.len() >= limit {
                                    break 'feeds;
                                }
                            }
                        }
                    }
                    Err(e) if matches!(e, MonarrError::Policy(_)) || e.is_module_unavailable() => {
                        return with_no_store(monarr_err_response(&e));
                    }
                    Err(_) => {}
                }
            }
            json_ok_no_store(json!({ "count": all_items.len(), "items": all_items }))
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

pub(crate) fn parse_feed_item_action_payload(
    body: &Value,
) -> std::result::Result<String, Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "action payload must be a JSON object",
        ));
    };
    let Some(action) = obj
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
    else {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "missing 'action'",
        ));
    };

    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "action"
                | "operation"
                | "recycle_operation_id"
                | "occurrence_id"
                | "expected_occurrence_id"
                | "receipt_id"
                | "expected_receipt_id"
        ) {
            return Err(json_err_no_store(
                StatusCode::BAD_REQUEST,
                format!("unexpected field '{key}' in action payload"),
            ));
        }
    }

    let action_lc = action.to_ascii_lowercase();
    if matches!(action_lc.as_str(), "restore_preview" | "restore") {
        let field_str =
            |k1: &str, k2: &str, label: &str| -> std::result::Result<String, Response> {
                obj.get(k1)
                    .or_else(|| obj.get(k2))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| {
                        json_err_no_store(
                            StatusCode::BAD_REQUEST,
                            format!("'{action_lc}' requires non-empty '{label}'"),
                        )
                    })
            };
        let operation = field_str("operation", "recycle_operation_id", "operation")?;
        let occurrence_id = field_str("occurrence_id", "expected_occurrence_id", "occurrence_id")?;
        let receipt_id = field_str("receipt_id", "expected_receipt_id", "receipt_id")?;
        return Ok(json!({
            "action": action_lc,
            "operation": operation,
            "occurrence_id": occurrence_id,
            "receipt_id": receipt_id,
        })
        .to_string());
    }

    if obj.keys().any(|k| k != "action") {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            format!("unexpected restore fields for '{action}' action"),
        ));
    }
    Ok(action.to_string())
}

pub(crate) async fn api_rss_item_action(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "item id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let action_payload = match parse_feed_item_action_payload(&body) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    control_result_sanitized(st.control.rss_item_action(&id, &action_payload).await)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RssOpmlImportReq {
    xml: String,
    #[serde(default)]
    apply: Option<bool>,
}

async fn api_rss_opml_export(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    control_result_sanitized(st.control.rss_export_opml().await)
}

async fn api_rss_opml_import(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let Ok(req) = serde_json::from_slice::<RssOpmlImportReq>(&body) else {
        return json_err_no_store(StatusCode::BAD_REQUEST, "invalid OPML import payload");
    };
    if req.xml.trim().is_empty() {
        return json_err_no_store(StatusCode::BAD_REQUEST, "missing or empty 'xml'");
    }
    if let Err(resp) = validate_opml_xml_safety(&req.xml) {
        return resp;
    }
    let apply = req.apply.unwrap_or(false);
    control_result_sanitized(st.control.rss_import_opml(&req.xml, apply).await)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RssPruneRetentionReq {
    #[serde(default)]
    apply: Option<bool>,
}

pub(crate) async fn api_rss_feeds_prune(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let apply = if body.is_empty() {
        false
    } else {
        match serde_json::from_slice::<RssPruneRetentionReq>(&body) {
            Ok(req) => req.apply.unwrap_or(false),
            Err(_) => {
                return json_err_no_store(
                    StatusCode::BAD_REQUEST,
                    "invalid retention prune payload: expected optional boolean 'apply'",
                );
            }
        }
    };
    control_result_sanitized(st.control.rss_prune_retention(apply).await)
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
        let dry_run = body
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return json_control_result(st.control.crossseed_scan(bytes, dry_run).await);
    }
    json_control_result(st.control.crossseed_webhook(body).await)
}

#[derive(Debug)]
struct MultipartPart {
    name: Option<String>,
    filename: Option<String>,
    data: Vec<u8>,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_header_param(headers_str: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    if let Some(pos) = headers_str.find(&needle) {
        let rest = &headers_str[pos + needle.len()..];
        if let Some(end) = rest.find('"') {
            return Some(rest[..end].to_string());
        }
    }
    None
}

fn parse_multipart_parts(headers: &HeaderMap, body: &[u8]) -> Option<Vec<MultipartPart>> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())?;
    let ct_lower = ct.to_ascii_lowercase();
    if !ct_lower.contains("multipart/form-data") {
        return None;
    }
    let boundary_idx = ct_lower.find("boundary=")?;
    let raw_boundary = ct[boundary_idx + "boundary=".len()..].trim();
    let boundary = raw_boundary
        .split(';')
        .next()?
        .trim()
        .trim_matches('"')
        .trim();
    if boundary.is_empty() {
        return None;
    }
    let delim = format!("--{boundary}").into_bytes();
    let mut parts = Vec::new();
    let mut pos = find_subslice(body, &delim)? + delim.len();
    while pos < body.len() {
        if body[pos..].starts_with(b"--") {
            break;
        }
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if body[pos..].starts_with(b"\n") {
            pos += 1;
        }
        let next_delim = find_subslice(&body[pos..], &delim).map(|i| pos + i)?;
        let part_raw = &body[pos..next_delim];
        let (hdr_bytes, mut payload) = if let Some(sep) = find_subslice(part_raw, b"\r\n\r\n") {
            (&part_raw[..sep], &part_raw[sep + 4..])
        } else if let Some(sep) = find_subslice(part_raw, b"\n\n") {
            (&part_raw[..sep], &part_raw[sep + 2..])
        } else {
            pos = next_delim + delim.len();
            continue;
        };
        if payload.ends_with(b"\r\n") {
            payload = &payload[..payload.len() - 2];
        } else if payload.ends_with(b"\n") {
            payload = &payload[..payload.len() - 1];
        }
        let hdr_str = String::from_utf8_lossy(hdr_bytes);
        parts.push(MultipartPart {
            name: extract_header_param(&hdr_str, "name"),
            filename: extract_header_param(&hdr_str, "filename"),
            data: payload.to_vec(),
        });
        pos = next_delim + delim.len();
    }
    Some(parts)
}

#[derive(Debug, Default, Deserialize)]
struct CrossSeedUploadQuery {
    dry_run: Option<bool>,
}

async fn api_crossseed_upload(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<CrossSeedUploadQuery>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(parts) = parse_multipart_parts(&headers, &body) {
        let mut dry_run_field: Option<bool> = None;
        let mut file_bytes: Option<Vec<u8>> = None;
        for part in parts {
            let pname = part.name.as_deref().unwrap_or("");
            if pname == "dry_run" {
                let s = String::from_utf8_lossy(&part.data)
                    .trim()
                    .to_ascii_lowercase();
                dry_run_field = match s.as_str() {
                    "false" | "0" | "no" => Some(false),
                    "true" | "1" | "yes" => Some(true),
                    _ => None,
                };
            } else if (matches!(pname, "torrent" | "file" | "upload")
                || part.filename.is_some()
                || file_bytes.is_none())
                && !part.data.is_empty()
            {
                file_bytes = Some(part.data);
            }
        }
        let Some(bytes) = file_bytes.filter(|b| !b.is_empty()) else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "missing .torrent file in multipart payload",
            );
        };
        let dry_run = q.dry_run.or(dry_run_field).unwrap_or(true);
        return json_control_result(st.control.crossseed_scan(bytes, dry_run).await);
    }
    if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        let dry_run = q
            .dry_run
            .or_else(|| v.get("dry_run").and_then(Value::as_bool))
            .unwrap_or(true);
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
    let dry_run = q.dry_run.unwrap_or(true);
    json_control_result(st.control.crossseed_scan(body.to_vec(), dry_run).await)
}

#[derive(Debug, Default, Deserialize)]
struct WebhookAuthQuery {
    apikey: Option<String>,
}

enum WebhookAuthVerdict {
    Authorized,
    DelegateSecretCheck(String),
    Forbidden,
    Unauthorized,
}

fn extract_webhook_supplied_token<'a>(
    headers: &'a HeaderMap,
    query_apikey: Option<&'a str>,
) -> Option<&'a str> {
    headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|raw| raw.strip_prefix("Bearer "))
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| query_apikey.map(str::trim).filter(|s| !s.is_empty()))
}

async fn check_crossseed_webhook_auth(
    st: &WebAppState,
    live_cfg: &monarr_core::config::WebConfig,
    principal: Option<&crate::auth::AuthPrincipal>,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> WebhookAuthVerdict {
    let has_auth_token = live_cfg
        .auth_token
        .as_ref()
        .is_some_and(|t| !t.expose_secret().trim().is_empty());
    if has_auth_token && check_auth(live_cfg, headers) {
        return WebhookAuthVerdict::Authorized;
    }
    let supplied = extract_webhook_supplied_token(headers, query_apikey);
    if let (Some(supplied_key), Some(ref expected)) = (supplied, &live_cfg.auth_token) {
        if !expected.expose_secret().trim().is_empty()
            && SecretString::new(supplied_key.to_string()) == *expected
        {
            return WebhookAuthVerdict::Authorized;
        }
    }
    let has_secret = st
        .control
        .get_redacted_config()
        .await
        .ok()
        .and_then(|c| c.get("crossseed")?.get("webhook_secret").cloned())
        .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
    if has_secret {
        if let Some(tok) = supplied {
            return WebhookAuthVerdict::DelegateSecretCheck(tok.to_string());
        }
    }
    if let Some(p) = principal {
        if p.is_admin {
            return WebhookAuthVerdict::Authorized;
        }
        return WebhookAuthVerdict::Forbidden;
    }
    WebhookAuthVerdict::Unauthorized
}

fn map_webhook_result(res: monarr_core::Result<Value>) -> Response {
    match res {
        Ok(v) => Json(v).into_response(),
        Err(MonarrError::Policy(msg))
            if msg.to_ascii_lowercase().contains("unauthorized")
                || msg.to_ascii_lowercase().contains("webhook") =>
        {
            json_err(StatusCode::UNAUTHORIZED, msg)
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_crossseed_webhook(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<WebhookAuthQuery>,
    Json(body): Json<Value>,
) -> Response {
    let live_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let principal = maybe_principal.and_then(|Extension(p)| p);
    let payload = match check_crossseed_webhook_auth(
        &st,
        live_cfg,
        principal.as_ref(),
        &headers,
        q.apikey.as_deref(),
    )
    .await
    {
        WebhookAuthVerdict::Authorized => body,
        WebhookAuthVerdict::DelegateSecretCheck(tok) => {
            json!({ "_auth_token": tok, "payload": body })
        }
        WebhookAuthVerdict::Forbidden => {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: admin role or valid webhook secret required",
            );
        }
        WebhookAuthVerdict::Unauthorized => {
            return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
        }
    };
    map_webhook_result(st.control.crossseed_webhook(payload).await)
}

async fn api_crossseed_announce(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<WebhookAuthQuery>,
    Json(body): Json<Value>,
) -> Response {
    let live_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let principal = maybe_principal.and_then(|Extension(p)| p);
    let payload = match check_crossseed_webhook_auth(
        &st,
        live_cfg,
        principal.as_ref(),
        &headers,
        q.apikey.as_deref(),
    )
    .await
    {
        WebhookAuthVerdict::Authorized => body,
        WebhookAuthVerdict::DelegateSecretCheck(tok) => {
            json!({ "_auth_token": tok, "payload": body })
        }
        WebhookAuthVerdict::Forbidden => {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: admin role or valid webhook secret required",
            );
        }
        WebhookAuthVerdict::Unauthorized => {
            return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
        }
    };
    map_webhook_result(st.control.crossseed_announce(payload).await)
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
                .or_else(|| v.get("candidates"))
                .cloned()
                .unwrap_or_else(|| json!([]));
            let total = v
                .get("total")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| cands.as_array().map_or(0, |a| a.len() as u64));
            Json(json!({
                "total": total,
                "candidates": cands,
                "matches": cands,
            }))
            .into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn normalize_season_pack_req(mut body: Value, default_dry_run: bool) -> Value {
    if let Some(obj) = body.as_object_mut() {
        if !obj.contains_key("torrent_base64") {
            if let Some(b64) = obj.get("torrent_b64").cloned() {
                obj.insert("torrent_base64".to_string(), b64);
            }
        }
        if !obj.contains_key("info_hash") {
            if let Some(ih) = obj.get("hash").or_else(|| obj.get("infoHash")).cloned() {
                obj.insert("info_hash".to_string(), ih);
            }
        }
        if !obj.contains_key("dry_run") {
            obj.insert("dry_run".to_string(), json!(default_dry_run));
        }
    }
    body
}

async fn api_crossseed_season_packs_plan(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = normalize_season_pack_req(body, true);
    json_control_result(st.control.crossseed_plan_season_pack(req).await)
}

async fn api_crossseed_season_packs_migrate(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = normalize_season_pack_req(body, false);
    json_control_result(st.control.crossseed_plan_season_pack(req).await)
}

async fn api_crossseed_config_get(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.get_redacted_config().await {
        Ok(cfg) => Json(cfg.get("crossseed").cloned().unwrap_or_else(|| json!({}))).into_response(),
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
    cache: Option<Extension<Arc<WebReadCache>>>,
    headers: HeaderMap,
    AxumPath(kind): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let norm = normalize_guardian_rule_kind(&kind);
    match st.control.guardian_upsert_rule(norm, body).await {
        Ok(val) => {
            if let Some(Extension(cache)) = cache {
                cache.invalidate_guardian_and_transfers().await;
            }
            Json(val).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_guardian_rules_update(
    State(st): State<WebAppState>,
    cache: Option<Extension<Arc<WebReadCache>>>,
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
    match st.control.guardian_upsert_rule(norm, body).await {
        Ok(val) => {
            if let Some(Extension(cache)) = cache {
                cache.invalidate_guardian_and_transfers().await;
            }
            Json(val).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_guardian_rules_delete(
    State(st): State<WebAppState>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    headers: HeaderMap,
    AxumPath((kind, id)): AxumPath<(String, String)>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let norm = normalize_guardian_rule_kind(&kind);
    match st.control.guardian_delete_rule(norm, &id).await {
        Ok(val) => {
            if let Some(Extension(cache)) = cache {
                cache.invalidate_guardian_and_transfers().await;
            }
            Json(val).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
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
    limit: Option<usize>,
    offset: Option<usize>,
    refresh: Option<bool>,
}

fn ensure_orphan_items_field(v: &mut Value) {
    if let Some(obj) = v.as_object_mut() {
        if !obj.contains_key("items") {
            if let Some(orphans) = obj.get("orphans").cloned() {
                obj.insert("items".to_string(), orphans);
            }
        }
    }
}

fn format_scan_orphans_response(mut v: Value, want_state: Option<&str>) -> Response {
    if let Some(want) = want_state {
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
                        .is_some_and(|s| s.eq_ignore_ascii_case(want))
                })
                .collect();
            let count = filtered.len();
            return Json(json!({ "total": count, "items": filtered })).into_response();
        }
    }
    ensure_orphan_items_field(&mut v);
    Json(v).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplacementQuery {
    source: String,
    alternate: String,
}

async fn api_guardian_replacement(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ReplacementQuery>,
) -> Response {
    if !check_auth(&live, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .guardian_review_replacement(&q.source, &q.alternate)
            .await,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DuplicateReviewQuery {
    catalog_item_id: Option<String>,
    limit: Option<usize>,
    after: Option<String>,
}

async fn api_guardian_duplicates(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<DuplicateReviewQuery>,
) -> Response {
    if !check_auth(&live, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = q.limit.unwrap_or(10);
    let item = q.catalog_item_id.as_deref();
    let after = q.after.as_deref();
    if limit == 0
        || (item.is_some() && after.is_some())
        || [item, after]
            .into_iter()
            .flatten()
            .any(|v| v.trim().is_empty())
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid duplicate review selection",
        );
    }
    json_control_result(
        st.control
            .guardian_review_duplicates(item, limit, after)
            .await,
    )
}

async fn api_guardian_orphans_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<OrphansQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let want_state = q
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if q.refresh == Some(true) {
        return match st.control.guardian_scan_orphans().await {
            Ok(v) => format_scan_orphans_response(v, want_state.as_deref()),
            Err(e) => monarr_err_response(&e),
        };
    }
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let offset = q.offset.unwrap_or(0);
    match st
        .control
        .guardian_list_orphans(want_state, limit, offset)
        .await
    {
        Ok(mut v) => {
            ensure_orphan_items_field(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_guardian_orphans_scan(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.guardian_scan_orphans().await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrphanStageBody {
    #[serde(default)]
    ids: Vec<String>,
    dry_run: Option<bool>,
    review_digest: Option<String>,
    policy_digest: Option<String>,
    #[serde(default)]
    purge_expired: bool,
}

async fn reviewed_orphan_stage(
    st: WebAppState,
    cache: Arc<WebReadCache>,
    headers: HeaderMap,
    body: Bytes,
    allow_purge_preview: bool,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Ok(request) = serde_json::from_slice::<OrphanStageBody>(&body) else {
        return json_err(StatusCode::BAD_REQUEST, "invalid orphan staging request");
    };
    if request.purge_expired {
        if !allow_purge_preview || !request.ids.is_empty() {
            return json_err(StatusCode::BAD_REQUEST, "cannot combine purge and staging");
        }
        return json_control_result(st.control.guardian_purge_orphans(Some(true)).await);
    }
    if request.ids.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "select at least one orphan");
    }
    let dry_run = request.dry_run.unwrap_or(true);
    let principal = crate::handlers_transfers::derive_web_principal(&st.cfg, &headers);
    match st
        .control
        .guardian_stage_orphans_reviewed(
            request.ids,
            dry_run,
            &principal,
            request.review_digest.as_deref(),
            request.policy_digest.as_deref(),
        )
        .await
    {
        Ok(report) => {
            if !dry_run {
                cache.invalidate_guardian_and_transfers().await;
            }
            with_no_store(Json(report).into_response())
        }
        Err(error) => crate::handlers_transfers::review_conflict_or_err(&error),
    }
}

async fn api_guardian_orphans_stage(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    reviewed_orphan_stage(st, cache, headers, body, false).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrphanPathBody {
    path: String,
}

async fn api_guardian_orphans_ignore(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Ok(req) = serde_json::from_slice::<OrphanPathBody>(&body) else {
        return json_err(StatusCode::BAD_REQUEST, "invalid orphan ignore request");
    };
    match st.control.guardian_ignore_orphan_path(&req.path).await {
        Ok(v) => {
            cache.invalidate_guardian_and_transfers().await;
            with_no_store(Json(v).into_response())
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_guardian_orphans_unignore(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Ok(req) = serde_json::from_slice::<OrphanPathBody>(&body) else {
        return json_err(StatusCode::BAD_REQUEST, "invalid orphan unignore request");
    };
    match st.control.guardian_unignore_orphan_path(&req.path).await {
        Ok(v) => {
            cache.invalidate_guardian_and_transfers().await;
            with_no_store(Json(v).into_response())
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_guardian_orphans_purge(
    State(st): State<WebAppState>,
    cache_ext: Option<Extension<Arc<WebReadCache>>>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let live_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(live_cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let dry_run = match payload.get("dry_run") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return json_err_no_store(StatusCode::BAD_REQUEST, "'dry_run' must be a boolean");
        }
    };
    let ids: Option<Vec<String>> = match payload.get("ids") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return json_err_no_store(
                        StatusCode::BAD_REQUEST,
                        "'ids' entries must be strings",
                    );
                };
                out.push(s.to_string());
            }
            Some(out)
        }
        Some(_) => {
            return json_err_no_store(StatusCode::BAD_REQUEST, "'ids' must be an array of strings");
        }
    };
    let principal = crate::handlers_transfers::derive_web_principal(live_cfg, &headers);
    if dry_run {
        return match st
            .control
            .guardian_purge_orphans_reviewed(ids, true, &principal, None, None)
            .await
        {
            Ok(mut v) => {
                let existing_rd = v
                    .get("review_digest")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned);
                let digest =
                    existing_rd.unwrap_or_else(|| orphan_purge_review_digest(&principal, &v));
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("dry_run".to_string(), json!(true));
                    obj.insert("confirmation_required".to_string(), json!(true));
                    obj.insert("review_digest".to_string(), json!(digest));
                    obj.insert("confirm_token".to_string(), json!(digest));
                }
                json_ok_no_store(v)
            }
            Err(e) => with_no_store(monarr_err_response(&e)),
        };
    }
    let Some(supplied_digest) = payload
        .get("review_digest")
        .or_else(|| payload.get("confirm_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err_no_store(
            StatusCode::BAD_REQUEST,
            "preview orphan purge first with dry_run=true and pass review_digest",
        );
    };
    let supplied_policy = payload
        .get("policy_digest")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match st
        .control
        .guardian_purge_orphans_reviewed(
            ids,
            false,
            &principal,
            Some(supplied_digest),
            supplied_policy,
        )
        .await
    {
        Ok(v) => {
            if let Some(Extension(cache)) = cache_ext {
                cache.invalidate_guardian_and_transfers().await;
            }
            json_ok_no_store(v)
        }
        Err(e) => with_no_store(crate::handlers_transfers::review_conflict_or_err(&e)),
    }
}

async fn api_guardian_orphans_clean(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    reviewed_orphan_stage(st, cache, headers, body, true).await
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

async fn api_hygiene_rules_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    match st.control.get_redacted_config().await {
        Ok(cfg) => {
            let cleanuperr = cfg
                .pointer("/guardian/cleanuperr")
                .cloned()
                .unwrap_or_else(|| json!({}));
            json_ok_no_store(json!({
                "rules": cleanuperr.get("rules").cloned().unwrap_or_else(|| json!([])),
                "config": cleanuperr,
            }))
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_hygiene_rules_upsert(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if !body.is_object() {
        return json_err_no_store(StatusCode::BAD_REQUEST, "expected JSON object");
    }
    match st
        .control
        .patch_config(json!({ "guardian": { "cleanuperr": body.clone() } }))
        .await
    {
        Ok(_) => json_ok_no_store(json!({ "ok": true, "rule": body })),
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

#[derive(Debug, Default, Deserialize)]
struct HygieneHistoryQuery {
    limit: Option<usize>,
}

async fn api_hygiene_history(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<HygieneHistoryQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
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
            json_ok_no_store(v)
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_hygiene_execute(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return with_no_store(resp),
    };
    let dry_run = payload.get("dry_run").and_then(Value::as_bool);
    control_result_sanitized(st.control.cleanuperr_execute(dry_run).await)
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
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<SubtitlesWantedQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let kind = match parse_optional_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(r) => return with_no_store(r),
    };
    let offset = q.offset.unwrap_or(0);
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let wanted_key = match kind {
        Some(k) => format!("__wanted__:{}?offset={offset}&limit={limit}", k.as_str()),
        None => format!("__wanted__?offset={offset}&limit={limit}"),
    };
    let res = match st.control.subtitles_item_tracks(&wanted_key).await {
        Ok(v)
            if v.get("items").and_then(Value::as_array).is_some()
                || v.get("wanted").and_then(Value::as_array).is_some() =>
        {
            Ok(v)
        }
        Ok(_) => st.control.wanted_missing(kind).await,
        Err(e) if e.is_module_unavailable() => st.control.wanted_missing(kind).await,
        Err(e) => Err(e),
    };
    match res {
        Ok(v) => {
            let raw_items = v
                .get("items")
                .or_else(|| v.get("wanted"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let raw_len = raw_items.len();
            let items: Vec<Value> = raw_items
                .into_iter()
                .filter(|item| !is_restricted_json_value(item))
                .collect();
            let removed = raw_len.saturating_sub(items.len());
            let already_paginated = v.get("paginated").and_then(Value::as_bool).unwrap_or(false);
            let total = v
                .get("total")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).saturating_sub(removed))
                .unwrap_or(items.len());
            let page: Vec<Value> = if already_paginated {
                items.into_iter().take(limit).collect()
            } else {
                items.into_iter().skip(offset).take(limit).collect()
            };
            json_ok_no_store(json!({
                "total": total,
                "items": page,
                "offset": offset,
                "limit": limit,
            }))
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

#[cfg(test)]
mod subtitles_wanted_tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::to_bytes;
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, Result};
    use monarr_kernel::ControlPlane;
    use std::sync::Mutex;

    struct WantedTestControl {
        last_item_id: Mutex<Option<String>>,
        paginated_response: bool,
    }

    #[async_trait]
    impl ControlPlane for WantedTestControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::ModuleUnavailable("test".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn subtitles_item_tracks(&self, item_id: &str) -> Result<Value> {
            *self.last_item_id.lock().unwrap() = Some(item_id.to_string());
            if self.paginated_response {
                Ok(json!({
                    "total": 42,
                    "paginated": true,
                    "items": [
                        { "catalog_item_id": "item-10", "lang": "en" },
                        { "catalog_item_id": "item-11", "lang": "es" },
                    ]
                }))
            } else {
                Ok(json!({
                    "total": 3,
                    "items": [
                        { "catalog_item_id": "item-0", "lang": "en" },
                        { "catalog_item_id": "item-1", "lang": "es" },
                        { "catalog_item_id": "item-2", "lang": "fr" },
                    ]
                }))
            }
        }
    }

    fn test_state(paginated_response: bool) -> (WebAppState, Arc<WantedTestControl>) {
        let ctrl = Arc::new(WantedTestControl {
            last_item_id: Mutex::new(None),
            paginated_response,
        });
        let st = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("adm-tok")),
                ..WebConfig::default()
            },
            control: Arc::clone(&ctrl) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        };
        (st, ctrl)
    }

    fn admin_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer adm-tok"),
        );
        h
    }

    #[tokio::test]
    async fn api_subtitles_wanted_forwards_pagination_and_handles_both_modes() {
        let (st_p, ctrl_p) = test_state(true);
        let resp = api_subtitles_wanted(
            State(st_p),
            None,
            None,
            admin_headers(),
            Query(SubtitlesWantedQuery {
                offset: Some(10),
                limit: Some(25),
                kind: Some("tv".into()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            ctrl_p.last_item_id.lock().unwrap().as_deref(),
            Some("__wanted__:tv?offset=10&limit=25")
        );
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(body["total"], 42);
        assert_eq!(body["offset"], 10);
        assert_eq!(body["limit"], 25);
        assert_eq!(body["items"].as_array().unwrap().len(), 2);
        assert_eq!(body["items"][0]["catalog_item_id"], "item-10");

        let (st_u, _) = test_state(false);
        let resp_u = api_subtitles_wanted(
            State(st_u),
            None,
            None,
            admin_headers(),
            Query(SubtitlesWantedQuery {
                offset: Some(1),
                limit: Some(1),
                kind: None,
            }),
        )
        .await;
        assert_eq!(resp_u.status(), StatusCode::OK);
        let body_u: Value =
            serde_json::from_slice(&to_bytes(resp_u.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(body_u["total"], 3);
        assert_eq!(body_u["items"].as_array().unwrap().len(), 1);
        assert_eq!(body_u["items"][0]["catalog_item_id"], "item-1");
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
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    control_result_sanitized(st.control.subtitles_list_profiles().await)
}

async fn api_subtitles_profiles_upsert(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let req = normalize_subtitle_profile(body, None);
    control_result_sanitized(st.control.subtitles_upsert_profile(req).await)
}

async fn api_subtitles_profiles_update(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "profile id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let req = normalize_subtitle_profile(body, Some(&id));
    control_result_sanitized(st.control.subtitles_upsert_profile(req).await)
}

async fn api_subtitles_profiles_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "profile id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    control_result_sanitized(st.control.subtitles_delete_profile(&id).await)
}

async fn api_subtitles_providers(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let (secrets, cfg) = tokio::join!(st.control.secrets_list(), st.control.get_redacted_config(),);
    let secrets = secrets.unwrap_or_else(|_| json!({}));
    let cfg = cfg.unwrap_or_else(|_| json!({}));
    let credential = |key: &str| {
        secrets["secrets"]
            .as_array()
            .and_then(|rows| rows.iter().find(|s| s["key"] == key))
            .unwrap_or(&Value::Null)
    };
    let application = credential("media.opensubtitles_api_key");
    let account = credential("media.opensubtitles_username");
    let os_configured = application["configured"] == true;
    let subdl_configured = credential("media.subdl_api_key")["configured"] == true;
    let sub_cfg = cfg.pointer("/arr/subtitles");
    let provider_enabled = |id: &str, default_enabled: bool| {
        if let Some(enabled) = secrets["subtitle_providers"][id].as_bool() {
            return enabled;
        }
        sub_cfg
            .and_then(|s| s.get("providers"))
            .and_then(|p| {
                if let Some(arr) = p.as_array() {
                    arr.iter()
                        .find(|entry| {
                            entry
                                .get("id")
                                .and_then(Value::as_str)
                                .is_some_and(|s| s.eq_ignore_ascii_case(id))
                        })
                        .and_then(|entry| entry.get("enabled"))
                        .and_then(Value::as_bool)
                } else {
                    p.get(id)
                        .and_then(|entry| entry.get("enabled"))
                        .and_then(Value::as_bool)
                }
            })
            .unwrap_or(default_enabled)
    };
    json_ok_no_store(json!({
        "providers": [
            {
                "provider": "opensubtitles",
                "name": "OpenSubtitles v1",
                "enabled": provider_enabled("opensubtitles", os_configured),
                "configured": os_configured,
                "api_plan": application["api_plan"],
                "consumer_vip": application["consumer_vip"],
                "account_vip": account["account_vip"],
                "allowed_downloads": account["allowed_downloads"],
            },
            {
                "provider": "subdl",
                "name": "SubDL",
                "enabled": provider_enabled("subdl", subdl_configured),
                "configured": subdl_configured,
            },
            {
                "provider": "podnapisi",
                "name": "Podnapisi",
                "enabled": provider_enabled("podnapisi", true),
                "configured": true,
            },
            {
                "provider": "gestdown",
                "name": "Gestdown (Addic7ed)",
                "enabled": provider_enabled("gestdown", true),
                "configured": true,
            },
        ]
    }))
}

async fn api_subtitles_provider_update(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let provider = id.trim().to_ascii_lowercase();
    if !matches!(
        provider.as_str(),
        "opensubtitles" | "subdl" | "podnapisi" | "gestdown"
    ) {
        return json_err_no_store(
            StatusCode::NOT_FOUND,
            format!("unknown subtitle provider '{id}'"),
        );
    }
    if let Some(obj) = body.as_object_mut() {
        if let Some(api_key) = obj
            .remove("api_key")
            .and_then(|v| v.as_str().map(ToOwned::to_owned))
            .filter(|s| !s.trim().is_empty())
        {
            let secret_key = match provider.as_str() {
                "opensubtitles" => Some("media.opensubtitles_api_key"),
                "subdl" => Some("media.subdl_api_key"),
                _ => None,
            };
            if let Some(sk) = secret_key {
                if let Err(e) = st
                    .control
                    .secrets_set(sk, json!({ "value": api_key }))
                    .await
                {
                    return with_no_store(monarr_err_response(&e));
                }
            }
        }
        if provider == "opensubtitles" {
            if let Some(u) = obj
                .remove("username")
                .and_then(|v| v.as_str().map(ToOwned::to_owned))
                .filter(|s| !s.trim().is_empty())
            {
                if let Err(e) = st
                    .control
                    .secrets_set("media.opensubtitles_username", json!({ "value": u }))
                    .await
                {
                    return with_no_store(monarr_err_response(&e));
                }
            }
            if let Some(p) = obj
                .remove("password")
                .and_then(|v| v.as_str().map(ToOwned::to_owned))
                .filter(|s| !s.trim().is_empty())
            {
                if let Err(e) = st
                    .control
                    .secrets_set("media.opensubtitles_password", json!({ "value": p }))
                    .await
                {
                    return with_no_store(monarr_err_response(&e));
                }
            }
        }
    }
    let explicit_enabled = match body.get("enabled") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return json_err_no_store(StatusCode::BAD_REQUEST, "'enabled' must be a boolean");
        }
    };
    let explicit_priority = match body.get("priority") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_i64().and_then(|n| i32::try_from(n).ok()) {
            Some(p) => Some(p),
            None => {
                return json_err_no_store(
                    StatusCode::BAD_REQUEST,
                    "'priority' must be a 32-bit integer",
                );
            }
        },
    };
    let should_patch_cfg = explicit_enabled.is_some() || explicit_priority.is_some();
    let patch_body = if should_patch_cfg {
        let current_cfg = match st.control.get_redacted_config().await {
            Ok(c) => c,
            Err(e) if e.is_module_unavailable() => json!({}),
            Err(e) => return with_no_store(monarr_err_response(&e)),
        };
        let mut providers: Vec<Value> = current_cfg
            .pointer("/arr/subtitles/providers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(existing) = providers.iter_mut().find(|entry| {
            entry
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case(&provider))
        }) {
            if let Some(obj) = existing.as_object_mut() {
                obj.insert("id".to_string(), json!(provider));
                if let Some(en) = explicit_enabled {
                    obj.insert("enabled".to_string(), json!(en));
                }
                if let Some(pr) = explicit_priority {
                    obj.insert("priority".to_string(), json!(pr));
                }
            }
        } else {
            providers.push(json!({
                "id": provider,
                "enabled": explicit_enabled.unwrap_or(true),
                "priority": explicit_priority.unwrap_or(50),
            }));
        }
        Some(json!({ "arr": { "subtitles": { "providers": providers } } }))
    } else {
        None
    };
    let req = json!({
        "action": "upsert_provider",
        "provider": provider,
        "enabled": explicit_enabled,
        "config": body,
    });
    match st.control.subtitles_download(req).await {
        Ok(v) => {
            if let Some(pb) = patch_body {
                if let Err(e) = st.control.patch_config(pb).await {
                    return with_no_store(monarr_err_response(&e));
                }
            }
            json_ok_no_store(json!({ "ok": true, "provider": provider, "result": v }))
        }
        Err(e) if e.is_module_unavailable() => {
            if let Some(pb) = patch_body {
                control_result_sanitized(st.control.patch_config(pb).await)
            } else {
                with_no_store(monarr_err_response(&e))
            }
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_subtitles_provider_test(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let provider = id.trim().to_ascii_lowercase();
    if !matches!(
        provider.as_str(),
        "opensubtitles" | "subdl" | "podnapisi" | "gestdown"
    ) {
        return json_err_no_store(
            StatusCode::NOT_FOUND,
            format!("unknown subtitle provider '{id}'"),
        );
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return with_no_store(resp),
    };
    control_result_sanitized(
        st.control
            .subtitles_download(json!({
                "action": "test_provider",
                "provider": provider,
                "config": payload,
            }))
            .await,
    )
}

async fn api_subtitles_item_profile(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "item id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let profile_id_opt = body
        .get("profile_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let disabled_opt = body.get("disabled").and_then(Value::as_bool);
    let encoded_arg = if disabled_opt.is_some() || profile_id_opt.is_none() {
        json!({
            "profile_id": profile_id_opt,
            "disabled": disabled_opt,
        })
        .to_string()
    } else {
        profile_id_opt.unwrap_or_default()
    };
    control_result_sanitized(
        st.control
            .subtitles_set_item_profile(&id, &encoded_arg)
            .await,
    )
}

async fn api_subtitles_item_tracks(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "item id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    control_result_sanitized(st.control.subtitles_item_tracks(&id).await)
}

async fn api_subtitles_item_search(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "item id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return with_no_store(resp),
    };
    let file_id = payload.get("file_id").and_then(Value::as_str);
    control_result_sanitized(st.control.subtitles_search_item(&id, file_id).await)
}

async fn api_subtitles_file_search(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(file_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let file_id = match validate_safe_id(&file_id, "file id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return with_no_store(resp),
    };
    let item_id = payload
        .get("catalog_item_id")
        .or_else(|| payload.get("item_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    control_result_sanitized(
        st.control
            .subtitles_search_item(item_id, Some(&file_id))
            .await,
    )
}

fn subtitle_action_result(result: monarr_core::Result<Value>) -> Response {
    if let Err(MonarrError::Policy(message)) = &result {
        if let Some(message) = message.strip_prefix("conflict: ") {
            return json_err_no_store(StatusCode::CONFLICT, message.to_owned());
        }
    }
    control_result_sanitized(result)
}

async fn api_subtitles_download(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    subtitle_action_result(st.control.subtitles_download(body).await)
}

async fn api_subtitles_file_download(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(file_id): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let file_id = match validate_safe_id(&file_id, "file id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    if let Some(obj) = body.as_object_mut() {
        obj.entry("media_file_id".to_string())
            .or_insert_with(|| json!(file_id));
    }
    subtitle_action_result(st.control.subtitles_download(body).await)
}

#[derive(Debug, Default, Deserialize)]
struct SubtitleUploadQuery {
    lang: Option<String>,
    language: Option<String>,
    forced: Option<bool>,
    hi: Option<bool>,
    filename: Option<String>,
}

async fn api_subtitles_file_upload(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(file_id): AxumPath<String>,
    Query(q): Query<SubtitleUploadQuery>,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let file_id = match validate_safe_id(&file_id, "file id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let mut lang = q.lang.or(q.language);
    let mut forced = q.forced;
    let mut hi = q.hi;
    let mut filename = q.filename;
    let raw_bytes: Vec<u8> = if let Some(parts) = parse_multipart_parts(&headers, &body) {
        let mut sub_data: Option<Vec<u8>> = None;
        for part in parts {
            let pname = part.name.as_deref().unwrap_or("");
            let parse_bool_field = |data: &[u8]| {
                let s = String::from_utf8_lossy(data).trim().to_ascii_lowercase();
                matches!(s.as_str(), "true" | "1" | "yes")
            };
            match pname {
                "lang" | "language" => {
                    let s = String::from_utf8_lossy(&part.data).trim().to_string();
                    if !s.is_empty() {
                        lang = Some(s);
                    }
                }
                "forced" => {
                    forced = Some(parse_bool_field(&part.data));
                }
                "hi" | "hearing_impaired" => {
                    hi = Some(parse_bool_field(&part.data));
                }
                _ if matches!(pname, "file" | "subtitle" | "subtitles")
                    || part.filename.is_some()
                    || sub_data.is_none() =>
                {
                    if part.filename.is_some() {
                        filename = part.filename;
                    }
                    if !part.data.is_empty() {
                        sub_data = Some(part.data);
                    }
                }
                _ => {}
            }
        }
        let Some(bytes) = sub_data.filter(|b| !b.is_empty()) else {
            return json_err_no_store(
                StatusCode::BAD_REQUEST,
                "missing subtitle file in multipart payload",
            );
        };
        bytes
    } else if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        if lang.is_none() {
            lang = v
                .get("lang")
                .or_else(|| v.get("language"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
        }
        if forced.is_none() {
            forced = v.get("forced").and_then(Value::as_bool);
        }
        if hi.is_none() {
            hi = v
                .get("hi")
                .or_else(|| v.get("hearing_impaired"))
                .and_then(Value::as_bool);
        }
        if filename.is_none() {
            filename = v
                .get("filename")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
        }
        if let Some(b64) = v
            .get("content_base64")
            .or_else(|| v.get("data_base64"))
            .and_then(Value::as_str)
        {
            match base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                Ok(b) => b,
                Err(_) => {
                    return json_err_no_store(
                        StatusCode::BAD_REQUEST,
                        "invalid base64 subtitle payload",
                    )
                }
            }
        } else if let Some(txt) = v
            .get("content")
            .or_else(|| v.get("subtitle_text"))
            .and_then(Value::as_str)
        {
            txt.as_bytes().to_vec()
        } else {
            return json_err_no_store(StatusCode::BAD_REQUEST, "missing subtitle content");
        }
    } else {
        body.to_vec()
    };
    if raw_bytes.is_empty() {
        return json_err_no_store(StatusCode::BAD_REQUEST, "empty subtitle payload");
    }
    let safe_filename = match filename {
        Some(raw) => match validate_safe_single_filename(&raw) {
            Ok(name) => name,
            Err(resp) => return resp,
        },
        None => "uploaded.srt".to_string(),
    };
    let content_base64 = base64::engine::general_purpose::STANDARD.encode(&raw_bytes);
    let req = json!({
        "action": "manual_upload",
        "source": "manual_upload",
        "media_file_id": file_id,
        "filename": safe_filename,
        "lang": lang.unwrap_or_else(|| "en".to_string()),
        "forced": forced.unwrap_or(false),
        "hi": hi.unwrap_or(false),
        "content_base64": content_base64,
        "upload_size_bytes": raw_bytes.len(),
    });
    subtitle_action_result(st.control.subtitles_download(req).await)
}

async fn api_subtitles_sync(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    control_result_sanitized(st.control.subtitles_sync(body).await)
}

fn subtitle_track_request(id: String, body: &Bytes) -> std::result::Result<Value, Response> {
    let mut payload = parse_optional_json_body(body).map_err(with_no_store)?;
    let fields = payload.as_object_mut().ok_or_else(|| {
        json_err_no_store(
            StatusCode::BAD_REQUEST,
            "Expected a subtitle action object.",
        )
    })?;
    if ["track_id", "id"].iter().any(|key| {
        fields
            .get(*key)
            .is_some_and(|v| v.as_str() != Some(id.as_str()))
    }) {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "The subtitle track does not match the URL.",
        ));
    }
    if fields.get("dry_run").is_some_and(|v| v.as_bool().is_none()) {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "dry_run must be true or false.",
        ));
    }
    fields.insert("track_id".to_string(), json!(id));
    Ok(payload)
}

async fn api_subtitles_track_sync(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "track id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let payload = match subtitle_track_request(id, &body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    subtitle_action_result(st.control.subtitles_sync(payload).await)
}

#[derive(Debug, Default, Deserialize)]
struct SubBlacklistQuery {
    item_id: Option<String>,
}

async fn api_subtitles_blacklist_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<SubBlacklistQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    control_result_sanitized(st.control.subtitles_blacklist(q.item_id.as_deref()).await)
}

async fn api_subtitles_unblock_download(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "subtitle block id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    subtitle_action_result(
        st.control
            .subtitles_download(json!({
                "action": "unblock_track",
                "block_id": id,
            }))
            .await,
    )
}

async fn api_subtitles_track_blacklist(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "track id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return with_no_store(resp),
    };
    subtitle_action_result(
        st.control
            .subtitles_download(json!({
                "action": "blacklist_track",
                "track_id": id,
                "options": payload,
            }))
            .await,
    )
}

async fn api_subtitles_track_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "track id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let mut payload = match subtitle_track_request(id, &body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    payload["action"] = json!("delete_track");
    subtitle_action_result(st.control.subtitles_download(payload).await)
}

#[derive(Debug, Default, Deserialize)]
struct LimitQuery {
    limit: Option<usize>,
    status: Option<String>,
}

async fn api_subtitles_history(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<LimitQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    control_result_sanitized(st.control.subtitles_history(limit).await)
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
        Err(e) => monarr_err_response(&e),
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
        obj.entry("name".to_string()).or_insert_with(|| json!(""));
        obj.entry("rule_kind".to_string())
            .or_insert_with(|| json!("collection"));
        obj.entry("media_kind".to_string())
            .or_insert_with(|| json!("movie"));
        obj.entry("enabled".to_string())
            .or_insert_with(|| json!(false));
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
            let cfg = obj.get("filter_json").cloned().unwrap_or_else(|| json!({}));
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

async fn api_kometa_rules_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    control_result_sanitized(st.control.kometa_list_rules().await)
}

async fn api_kometa_rules_upsert(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    if body
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return json_err_no_store(
            StatusCode::BAD_REQUEST,
            "Use the existing rule's update action.",
        );
    }
    let req = normalize_kometa_rule(body, None);
    control_result_sanitized(st.control.kometa_upsert_rule(req).await)
}

fn find_kometa_rule_by_id(list_val: &Value, id: &str) -> Option<Value> {
    let rules = list_val
        .get("rules")
        .and_then(Value::as_array)
        .or_else(|| list_val.as_array())?;
    rules
        .iter()
        .find(|r| r.get("id").and_then(Value::as_str) == Some(id))
        .cloned()
}

fn merge_kometa_rule_update(existing: Option<Value>, patch: Value, id: &str) -> Value {
    let merged = match (existing, patch) {
        (Some(Value::Object(mut base)), Value::Object(updates)) => {
            let caller_set_updated_at = updates.contains_key("updated_at");
            for (k, v) in updates {
                base.insert(k, v);
            }
            if !caller_set_updated_at {
                base.insert(
                    "updated_at".to_string(),
                    json!(chrono::Utc::now().to_rfc3339()),
                );
            }
            Value::Object(base)
        }
        (_, patch) => patch,
    };
    normalize_kometa_rule(merged, Some(id))
}

async fn api_kometa_rules_update(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "rule id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if !body.is_object() {
        return json_err_no_store(StatusCode::BAD_REQUEST, "expected JSON object");
    }
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    let existing = match st.control.kometa_list_rules().await {
        Ok(val) => find_kometa_rule_by_id(&val, &id),
        Err(e) => return with_no_store(monarr_err_response(&e)),
    };
    if existing.is_none() {
        return json_err_no_store(StatusCode::NOT_FOUND, "Collection rule not found");
    }
    let req = merge_kometa_rule_update(existing, body, &id);
    if let Err(resp) = validate_feed_or_preset_object(&req) {
        return resp;
    }
    control_result_sanitized(st.control.kometa_upsert_rule(req).await)
}

async fn api_kometa_rules_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "rule id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    control_result_sanitized(st.control.kometa_delete_rule(&id).await)
}

async fn api_kometa_import_yaml(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let Some(yaml) = body.get("yaml").and_then(Value::as_str) else {
        return json_err_no_store(StatusCode::BAD_REQUEST, "missing 'yaml'");
    };
    let dry_run = body.get("dry_run").and_then(Value::as_bool).unwrap_or(true);
    control_result_sanitized(st.control.kometa_import_yaml(yaml, dry_run).await)
}

async fn api_kometa_dry_run(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return with_no_store(resp),
    };
    let rule_ids: Option<Vec<String>> =
        payload.get("rule_ids").and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        });
    control_result_sanitized(st.control.kometa_dry_run(rule_ids).await)
}

async fn api_kometa_sync(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return with_no_store(resp),
    };
    if let Err(resp) = validate_feed_or_preset_object(&payload) {
        return resp;
    }
    let dry_run = payload.get("dry_run").and_then(Value::as_bool);
    if dry_run == Some(true) {
        let rule_ids: Option<Vec<String>> =
            payload.get("rule_ids").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            });
        match st.control.kometa_dry_run(rule_ids).await {
            Ok(v) => return json_ok_no_store(v),
            Err(e) if e.is_module_unavailable() => {}
            Err(e) => return with_no_store(monarr_err_response(&e)),
        }
    }
    control_result_sanitized(st.control.kometa_sync_plex(payload).await)
}

async fn api_kometa_overlay_status(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    control_result_sanitized(st.control.kometa_overlay_status().await)
}

async fn api_kometa_overlay_preview_body(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    let Some(raw_item_id) = body
        .get("item_id")
        .or_else(|| body.get("catalog_item_id"))
        .and_then(Value::as_str)
    else {
        return json_err_no_store(StatusCode::BAD_REQUEST, "missing 'item_id'");
    };
    let item_id = match validate_safe_id(raw_item_id, "item_id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    control_result_sanitized(st.control.kometa_overlay_preview(&item_id, body).await)
}

async fn api_kometa_overlay_preview_id(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "item id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return with_no_store(resp),
    };
    if let Err(resp) = validate_feed_or_preset_object(&payload) {
        return resp;
    }
    control_result_sanitized(st.control.kometa_overlay_preview(&id, payload).await)
}

#[derive(Debug, Default, Deserialize)]
struct PosterQuery {
    overlay_preview: Option<u8>,
    original: Option<String>,
}

fn is_truthy_param(val: Option<&str>) -> bool {
    val.map(str::trim)
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

async fn api_kometa_poster_get(
    State(st): State<WebAppState>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<PosterQuery>,
) -> Response {
    let principal = maybe_principal.and_then(|Extension(p)| p);
    if let Err(r) = crate::auth::require_authenticated(&st, &headers, principal.as_ref()) {
        return with_no_store(r);
    }
    let id = match validate_safe_id(&id, "poster id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if is_truthy_param(q.original.as_deref()) {
        if let Ok(v) = st
            .control
            .kometa_overlay_preview(&id, json!({ "__fetch_original": true }))
            .await
        {
            if let Some(b64) = v
                .get("bytes_base64")
                .or_else(|| v.get("image_base64"))
                .or_else(|| v.get("jpeg_base64"))
                .and_then(Value::as_str)
            {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    let ct = v
                        .get("content_type")
                        .and_then(Value::as_str)
                        .unwrap_or("image/jpeg")
                        .to_string();
                    return with_no_store(
                        (StatusCode::OK, [(header::CONTENT_TYPE, ct)], bytes).into_response(),
                    );
                }
            }
        }
        return json_err_no_store(StatusCode::NOT_FOUND, "Verified poster backup unavailable");
    }
    if q.overlay_preview == Some(1) {
        if let Ok(v) = st
            .control
            .kometa_overlay_preview(
                &id,
                json!({"show_resolution":true,"show_hdr":true,"show_audio":true}),
            )
            .await
        {
            if let Some(b64) = v.get("jpeg_base64").and_then(Value::as_str) {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    return with_no_store(
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "image/jpeg")],
                            bytes,
                        )
                            .into_response(),
                    );
                }
            }
        }
    }
    match st
        .control
        .artwork_signed(&id, "poster", -1, None, 0, "")
        .await
    {
        Ok((bytes, ct)) => {
            with_no_store((StatusCode::OK, [(header::CONTENT_TYPE, ct)], bytes).into_response())
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_kometa_overlay_apply(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return with_no_store(resp),
    };
    if let Err(resp) = validate_feed_or_preset_object(&payload) {
        return resp;
    }
    if let Some(raw_item_id) = payload.get("item_id").and_then(Value::as_str) {
        if let Err(resp) = validate_safe_id(raw_item_id, "item_id") {
            return resp;
        }
    }
    control_result_sanitized(st.control.kometa_overlay_apply(payload).await)
}

async fn api_kometa_overlay_reset(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return with_no_store(resp),
    };
    let item_id = match payload.get("item_id").and_then(Value::as_str) {
        Some(raw) => match validate_safe_id(raw, "item_id") {
            Ok(id) => Some(id),
            Err(resp) => return resp,
        },
        None => None,
    };
    control_result_sanitized(st.control.kometa_overlay_reset(item_id.as_deref()).await)
}

async fn api_retention_item_exempt(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if let Err(resp) = validate_safe_id(&id, "item id") {
        return resp;
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return with_no_store(resp),
    };
    let Some(exempt) = payload.get("exempt").and_then(Value::as_bool) else {
        return json_err_no_store(StatusCode::BAD_REQUEST, "'exempt' must be a boolean");
    };
    if let Err(e) = st.control.require_module_enabled(ModuleId::Retention).await {
        return with_no_store(monarr_err_response(&e));
    }
    control_result_sanitized(st.control.retention_item_exempt(&id, exempt).await)
}

// ---------------------------------------------------------------------------
// Operational Compat Handlers: Bazarr (/bazarr/api/...) & Tautulli (/tautulli/api/v2)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct BazarrCompatQuery {
    apikey: Option<String>,
    start: Option<usize>,
    length: Option<usize>,
}

async fn bazarr_system_status(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<BazarrCompatQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        q.apikey.as_deref(),
    ) {
        return resp;
    }
    match st.control.status_json().await {
        Ok(mut status) => {
            sanitize_operational_json(&mut status);
            strip_internal_paths_and_pii_for_compat(&mut status, 0);
            json_ok_no_store(json!({
                "data": {
                    "bazarr_version": "monarr-compat",
                    "status": status,
                }
            }))
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn bazarr_language_profiles(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<BazarrCompatQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        q.apikey.as_deref(),
    ) {
        return resp;
    }
    match st.control.subtitles_list_profiles().await {
        Ok(mut profiles) => {
            sanitize_operational_json(&mut profiles);
            strip_internal_paths_and_pii_for_compat(&mut profiles, 0);
            json_ok_no_store(json!({ "data": profiles }))
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn bazarr_wanted_by_kind(
    st: &WebAppState,
    eff_cfg_ext: Option<&Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<&Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: &HeaderMap,
    q: BazarrCompatQuery,
    kind: MediaKind,
) -> Response {
    if let Err(resp) = require_parity_admin(
        st,
        eff_cfg_ext,
        maybe_principal,
        headers,
        q.apikey.as_deref(),
    ) {
        return resp;
    }
    let offset = q.start.unwrap_or(0);
    let limit = q.length.unwrap_or(50).clamp(1, 200);
    let wanted_key = format!("__wanted__:{}?offset={offset}&limit={limit}", kind.as_str());
    let res = match st.control.subtitles_item_tracks(&wanted_key).await {
        Ok(v)
            if v.get("items").and_then(Value::as_array).is_some()
                || v.get("wanted").and_then(Value::as_array).is_some() =>
        {
            Ok(v)
        }
        Ok(_) => st.control.wanted_missing(Some(kind)).await,
        Err(e) if e.is_module_unavailable() => st.control.wanted_missing(Some(kind)).await,
        Err(e) => Err(e),
    };
    match res {
        Ok(v) => {
            let raw_items = v
                .get("items")
                .or_else(|| v.get("wanted"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let raw_len = raw_items.len();
            let items: Vec<Value> = raw_items
                .into_iter()
                .filter(|item| !is_restricted_json_value(item))
                .collect();
            let removed = raw_len.saturating_sub(items.len());
            let already_paginated = v.get("paginated").and_then(Value::as_bool).unwrap_or(false);
            let total = v
                .get("total")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).saturating_sub(removed))
                .unwrap_or(items.len());
            let mut page: Value = Value::Array(if already_paginated {
                items.into_iter().take(limit).collect()
            } else {
                items.into_iter().skip(offset).take(limit).collect()
            });
            sanitize_operational_json(&mut page);
            strip_internal_paths_and_pii_for_compat(&mut page, 0);
            json_ok_no_store(json!({
                "data": page,
                "total": total,
            }))
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn bazarr_episodes_wanted(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<BazarrCompatQuery>,
) -> Response {
    bazarr_wanted_by_kind(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        q,
        MediaKind::Tv,
    )
    .await
}

async fn bazarr_movies_wanted(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<BazarrCompatQuery>,
) -> Response {
    bazarr_wanted_by_kind(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        q,
        MediaKind::Movie,
    )
    .await
}

async fn bazarr_history_by_kind(
    st: &WebAppState,
    eff_cfg_ext: Option<&Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<&Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: &HeaderMap,
    q: BazarrCompatQuery,
    expected_kind: MediaKind,
) -> Response {
    if let Err(resp) = require_parity_admin(
        st,
        eff_cfg_ext,
        maybe_principal,
        headers,
        q.apikey.as_deref(),
    ) {
        return resp;
    }
    let limit = q.length.unwrap_or(100).clamp(1, 500);
    match st.control.subtitles_history(limit).await {
        Ok(v) => {
            let raw_items = v
                .get("items")
                .or_else(|| v.get("data"))
                .and_then(Value::as_array)
                .or_else(|| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut filtered: Vec<Value> = raw_items
                .into_iter()
                .filter(|item| !is_restricted_json_value(item))
                .filter(|item| {
                    let kind_str = item
                        .get("kind")
                        .or_else(|| item.get("media_kind"))
                        .and_then(Value::as_str);
                    match kind_str {
                        Some(k) => MediaKind::parse(k) == Some(expected_kind),
                        None => true,
                    }
                })
                .collect();
            let total = filtered.len();
            let mut data = Value::Array(std::mem::take(&mut filtered));
            sanitize_operational_json(&mut data);
            strip_internal_paths_and_pii_for_compat(&mut data, 0);
            json_ok_no_store(json!({
                "data": data,
                "total": total,
            }))
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn bazarr_history_episodes(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<BazarrCompatQuery>,
) -> Response {
    bazarr_history_by_kind(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        q,
        MediaKind::Tv,
    )
    .await
}

async fn bazarr_history_movies(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<BazarrCompatQuery>,
) -> Response {
    bazarr_history_by_kind(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        q,
        MediaKind::Movie,
    )
    .await
}

async fn bazarr_subtitles_download(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<BazarrCompatQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        q.apikey.as_deref(),
    ) {
        return resp;
    }
    if !body.is_object() {
        return json_err_no_store(StatusCode::BAD_REQUEST, "expected JSON object");
    }
    if let Err(resp) = validate_feed_or_preset_object(&body) {
        return resp;
    }
    let Some(target_id) = body
        .get("id")
        .or_else(|| body.get("media_file_id"))
        .or_else(|| body.get("sonarrEpisodeId"))
        .or_else(|| body.get("radarrId"))
        .and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
    else {
        return json_err_no_store(
            StatusCode::BAD_REQUEST,
            "missing subtitle target identifier",
        );
    };
    if let Err(resp) = validate_safe_id(&target_id, "subtitle target id") {
        return resp;
    }
    if let Some(fname) = body.get("filename").and_then(Value::as_str) {
        if let Err(resp) = validate_safe_single_filename(fname) {
            return resp;
        }
    }
    match st.control.subtitles_download(body).await {
        Ok(mut res) => {
            sanitize_operational_json(&mut res);
            strip_internal_paths_and_pii_for_compat(&mut res, 0);
            json_ok_no_store(json!({ "data": res }))
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

#[derive(Debug, Default, Deserialize)]
struct TautulliQuery {
    cmd: Option<String>,
    apikey: Option<String>,
    account_id: Option<String>,
    section_key: Option<String>,
    user_id: Option<String>,
    length: Option<usize>,
}

fn tautulli_error(status: StatusCode, msg: &str) -> Response {
    with_no_store(
        (
            status,
            Json(json!({
                "response": {
                    "result": "error",
                    "message": msg,
                }
            })),
        )
            .into_response(),
    )
}

fn tautulli_ok(mut data: Value) -> Response {
    sanitize_operational_json(&mut data);
    strip_internal_paths_and_pii_for_compat(&mut data, 0);
    with_no_store(
        Json(json!({
            "response": {
                "result": "success",
                "message": null,
                "data": data,
            }
        }))
        .into_response(),
    )
}

async fn tautulli_api_v2(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<TautulliQuery>,
) -> Response {
    let caller = match require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        q.apikey.as_deref(),
    ) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let cmd = q
        .cmd
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    if cmd.is_empty() {
        return tautulli_error(StatusCode::BAD_REQUEST, "missing required 'cmd' parameter");
    }

    let requested_user = match q
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match validate_safe_id(raw, "user_id") {
            Ok(id) => Some(id),
            Err(_) => return tautulli_error(StatusCode::BAD_REQUEST, "invalid 'user_id'"),
        },
        None => None,
    };

    match cmd.as_str() {
        "arnold" | "status" | "get_server_info" => {
            let res = match st.control.plex_status().await {
                Ok(v) => Ok(v),
                Err(e) if e.is_module_unavailable() => st.control.status_json().await,
                Err(e) => Err(e),
            };
            match res {
                Ok(v) => tautulli_ok(v),
                Err(e) => with_no_store(monarr_err_response(&e)),
            }
        }
        "get_activity" => match st.control.plex_sessions().await {
            Ok(mut v) => {
                let mut allowed: Vec<&str> = Vec::new();
                if caller.is_session_user {
                    allowed.push(caller.principal_id.as_str());
                    if let Some(ref uname) = caller.username {
                        allowed.push(uname.as_str());
                    }
                } else if let Some(ref uid) = requested_user {
                    allowed.push(uid.as_str());
                }
                filter_foreign_user_activity(&mut v, &allowed, 0);
                tautulli_ok(v)
            }
            Err(e) => with_no_store(monarr_err_response(&e)),
        },
        "get_history" => {
            let acct_opt = q
                .account_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let sec_opt = q
                .section_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if acct_opt.is_some() || sec_opt.is_some() {
                let (Some(raw_acct), Some(raw_sec)) = (acct_opt, sec_opt) else {
                    return tautulli_error(
                        StatusCode::BAD_REQUEST,
                        "both 'account_id' and 'section_key' are required for scoped history",
                    );
                };
                let Ok(acct) = validate_safe_id(raw_acct, "account_id") else {
                    return tautulli_error(StatusCode::BAD_REQUEST, "invalid 'account_id'");
                };
                let Ok(sec) = validate_safe_id(raw_sec, "section_key") else {
                    return tautulli_error(StatusCode::BAD_REQUEST, "invalid 'section_key'");
                };
                if caller.is_session_user
                    && !acct.eq_ignore_ascii_case(&caller.principal_id)
                    && caller
                        .username
                        .as_deref()
                        .is_none_or(|u| !acct.eq_ignore_ascii_case(u))
                {
                    return tautulli_error(
                        StatusCode::FORBIDDEN,
                        "forbidden: cannot query foreign user history",
                    );
                }
                match st
                    .control
                    .plex_history_aggregate(&caller.principal_id, &acct, &sec)
                    .await
                {
                    Ok(mut v) => {
                        filter_foreign_user_activity(&mut v, &[acct.as_str()], 0);
                        if let Some(limit) = q.length.map(|n| n.clamp(1, 500)) {
                            for key in ["items", "data", "history", "records"] {
                                if let Some(arr) = v.get_mut(key).and_then(Value::as_array_mut) {
                                    arr.truncate(limit);
                                }
                            }
                        }
                        tautulli_ok(v)
                    }
                    Err(e) => with_no_store(monarr_err_response(&e)),
                }
            } else {
                match st.control.telemetry_summary().await {
                    Ok(mut v) => {
                        let mut allowed: Vec<&str> = Vec::new();
                        if caller.is_session_user {
                            allowed.push(caller.principal_id.as_str());
                            if let Some(ref uname) = caller.username {
                                allowed.push(uname.as_str());
                            }
                        } else if let Some(ref uid) = requested_user {
                            allowed.push(uid.as_str());
                        }
                        filter_foreign_user_activity(&mut v, &allowed, 0);
                        tautulli_ok(v)
                    }
                    Err(e) => with_no_store(monarr_err_response(&e)),
                }
            }
        }
        "get_libraries" => match st.control.plex_library_enrichment().await {
            Ok(v) => tautulli_ok(v),
            Err(e) => with_no_store(monarr_err_response(&e)),
        },
        _ => tautulli_error(StatusCode::BAD_REQUEST, "unsupported Tautulli command"),
    }
}

// ---------------------------------------------------------------------------
// Wave 1.8 Native Media Files, Release Parser, Filters, Music & Offline Import
// ---------------------------------------------------------------------------

fn scrub_arr_field_secrets_inner(val: &mut Value, depth: usize) {
    if depth > 32 {
        return;
    }
    match val {
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                scrub_arr_field_secrets_inner(item, depth + 1);
            }
        }
        Value::Object(map) => {
            let is_secret_field = map.get("name").and_then(Value::as_str).is_some_and(|n| {
                let norm: String = n
                    .chars()
                    .filter(|c| *c != '_' && *c != '-' && !c.is_whitespace())
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                [
                    "password",
                    "passkey",
                    "apikey",
                    "secret",
                    "token",
                    "cookie",
                    "auth",
                    "credential",
                    "pin",
                    "privatekey",
                    "accesskey",
                ]
                .iter()
                .any(|kw| norm.contains(kw))
            }) || map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("password"))
                || map.get("privacy").and_then(Value::as_str).is_some_and(|p| {
                    p.eq_ignore_ascii_case("password") || p.eq_ignore_ascii_case("apikey")
                });
            if is_secret_field {
                for vkey in ["value", "defaultValue"] {
                    if let Some(slot) = map.get_mut(vkey) {
                        if !slot.is_null() {
                            *slot = Value::String("***REDACTED***".to_string());
                        }
                    }
                }
            }
            for v in map.values_mut() {
                scrub_arr_field_secrets_inner(v, depth + 1);
            }
        }
        _ => {}
    }
}

fn scrub_arr_field_secrets(val: &mut Value) {
    sanitize_operational_json(val);
    scrub_arr_field_secrets_inner(val, 0);
}

fn normalize_native_file_domain(
    raw: Option<&str>,
) -> std::result::Result<Option<String>, Response> {
    let Some(d) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = d.to_ascii_lowercase();
    match lower.as_str() {
        "tv" | "series" => Ok(Some("tv".to_string())),
        "movie" | "movies" => Ok(Some("movie".to_string())),
        "music" | "audio" => Ok(Some("music".to_string())),
        _ => Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            format!("unsupported media file domain '{d}'"),
        )),
    }
}

fn validate_native_file_edit_patch(patch: &Value) -> std::result::Result<(), Response> {
    if is_restricted_json_value(patch) {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "restricted media kind is not permitted on this endpoint",
        ));
    }
    let Some(obj) = patch.as_object() else {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "file metadata update must be a JSON object",
        ));
    };
    for forbidden in [
        "path",
        "relativePath",
        "relative_path",
        "originalFilePath",
        "original_file_path",
        "file_path",
        "size",
        "size_bytes",
    ] {
        if obj.contains_key(forbidden) {
            return Err(json_err_no_store(
                StatusCode::BAD_REQUEST,
                format!("mutating immutable field '{forbidden}' is not allowed"),
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
struct NativeFilesQuery {
    domain: Option<String>,
}

async fn api_native_library_item_files_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<NativeFilesQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "catalog item id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let domain = match normalize_native_file_domain(q.domain.as_deref()) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    control_result_sanitized(
        st.control
            .native_library_files_list(Some(&id), domain.as_deref())
            .await,
    )
}

async fn api_native_library_item_file_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath((id, file_id)): AxumPath<(String, String)>,
    Query(q): Query<NativeFilesQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "catalog item id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let file_id = match validate_safe_id(&file_id, "file id") {
        Ok(fid) => fid,
        Err(resp) => return resp,
    };
    let domain = match normalize_native_file_domain(q.domain.as_deref()) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    match st
        .control
        .native_library_files_list(Some(&id), domain.as_deref())
        .await
    {
        Ok(val) => {
            let files = val
                .get("files")
                .or_else(|| val.get("items"))
                .and_then(Value::as_array)
                .or_else(|| val.as_array());
            let matched = files.and_then(|arr| {
                arr.iter().find(|entry| {
                    !is_restricted_json_value(entry)
                        && ["id", "file_id", "compat_id"].iter().any(|k| {
                            entry.get(*k).is_some_and(|v| match v {
                                Value::String(s) => s == &file_id,
                                Value::Number(n) => n.to_string() == file_id,
                                _ => false,
                            })
                        })
                })
            });
            match matched {
                Some(entry) => json_ok_no_store(entry.clone()),
                None => json_err_no_store(
                    StatusCode::NOT_FOUND,
                    format!("file '{file_id}' not found on catalog item '{id}'"),
                ),
            }
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

type ParityAdminExtensions = (
    Option<Extension<crate::EffectiveWebConfig>>,
    Option<Extension<Option<crate::auth::AuthPrincipal>>>,
);

async fn api_native_library_item_file_edit(
    State(st): State<WebAppState>,
    (eff_cfg_ext, maybe_principal): ParityAdminExtensions,
    cache: Option<Extension<Arc<WebReadCache>>>,
    headers: HeaderMap,
    AxumPath((id, file_id)): AxumPath<(String, String)>,
    Query(q): Query<NativeFilesQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "catalog item id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let fid: u64 = match file_id.trim().parse::<u64>().ok().filter(|&n| n > 0) {
        Some(n) => n,
        None => {
            return json_err_no_store(
                StatusCode::BAD_REQUEST,
                "file_id must be a positive integer",
            );
        }
    };
    let domain = match normalize_native_file_domain(
        q.domain
            .as_deref()
            .or_else(|| body.get("domain").and_then(Value::as_str)),
    ) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_native_file_edit_patch(&body) {
        return resp;
    }
    match st
        .control
        .native_library_files_edit(Some(&id), domain.as_deref(), vec![(fid, body)])
        .await
    {
        Ok(v) => {
            if let Some(Extension(cache)) = cache {
                cache.invalidate_library_and_wanted().await;
            }
            json_ok_no_store(v)
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_native_library_files_bulk_edit(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    headers: HeaderMap,
    Query(q): Query<NativeFilesQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let catalog_item_id = match body
        .get("catalog_item_id")
        .or_else(|| body.get("item_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match validate_safe_id(raw, "catalog_item_id") {
            Ok(id) => Some(id),
            Err(resp) => return resp,
        },
        None => None,
    };
    let domain = match normalize_native_file_domain(
        q.domain
            .as_deref()
            .or_else(|| body.get("domain").and_then(Value::as_str)),
    ) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let raw_list = body
        .get("updates")
        .or_else(|| body.get("files"))
        .and_then(Value::as_array)
        .or_else(|| body.as_array());
    let Some(entries) = raw_list else {
        return json_err_no_store(
            StatusCode::BAD_REQUEST,
            "missing 'updates' array for bulk file metadata edit",
        );
    };
    if entries.is_empty() || entries.len() > 200 {
        return json_err_no_store(
            StatusCode::BAD_REQUEST,
            "bulk file edit requires between 1 and 200 entries",
        );
    }
    let mut updates: Vec<(u64, Value)> = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Err(resp) = validate_native_file_edit_patch(entry) {
            return resp;
        }
        let fid = entry
            .get("id")
            .or_else(|| entry.get("file_id"))
            .and_then(|v| match v {
                Value::Number(n) => n.as_u64(),
                Value::String(s) => s.trim().parse::<u64>().ok(),
                _ => None,
            })
            .filter(|&n| n > 0);
        let Some(fid) = fid else {
            return json_err_no_store(
                StatusCode::BAD_REQUEST,
                "each file edit entry requires a positive integer 'id'",
            );
        };
        updates.push((fid, entry.clone()));
    }
    match st
        .control
        .native_library_files_edit(catalog_item_id.as_deref(), domain.as_deref(), updates)
        .await
    {
        Ok(v) => {
            if let Some(Extension(cache)) = cache {
                cache.invalidate_library_and_wanted().await;
            }
            json_ok_no_store(v)
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_native_library_file_verify_audio(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath((id, file_id)): AxumPath<(String, String)>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id = match validate_safe_id(&id, "catalog item id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let file_id = match validate_safe_id(&file_id, "file id") {
        Ok(fid) => fid,
        Err(resp) => return resp,
    };
    control_result_sanitized(st.control.native_verify_audio_file(&id, &file_id).await)
}

#[derive(Debug, Default, Deserialize)]
struct ParseReleaseQuery {
    title: Option<String>,
}

fn render_parsed_release_response(raw_title: &str) -> Response {
    let trimmed = raw_title.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 || trimmed.chars().any(char::is_control) {
        return json_err_no_store(StatusCode::BAD_REQUEST, "invalid or empty 'title'");
    }
    let parsed = monarr_scoring::parse_release(trimmed);
    let mut custom_formats: Vec<String> = Vec::new();
    if parsed.is_proper {
        custom_formats.push("Proper".to_string());
    }
    if parsed.is_repack {
        custom_formats.push("Repack".to_string());
    }
    if parsed.is_lossless_audio {
        custom_formats.push("Lossless Audio".to_string());
    }
    if let Some(ref ed) = parsed.edition {
        if !ed.trim().is_empty() {
            custom_formats.push(ed.clone());
        }
    }
    if let Some(ref ft) = parsed.format_tag {
        if !ft.trim().is_empty() {
            custom_formats.push(ft.clone());
        }
    }
    json_ok_no_store(json!({
        "title": parsed.clean_title,
        "quality": parsed.quality_label,
        "languages": parsed.languages,
        "custom_formats": custom_formats,
        "parsed": parsed,
    }))
}

async fn api_native_library_parse_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<ParseReleaseQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let Some(title) = q.title.as_deref() else {
        return json_err_no_store(StatusCode::BAD_REQUEST, "missing 'title' query parameter");
    };
    render_parsed_release_response(title)
}

async fn api_native_library_parse_post(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let Some(title) = body
        .get("title")
        .or_else(|| body.get("release_title"))
        .and_then(Value::as_str)
    else {
        return json_err_no_store(StatusCode::BAD_REQUEST, "missing 'title'");
    };
    render_parsed_release_response(title)
}

#[derive(Debug, Default, Deserialize)]
struct NativeFiltersQuery {
    domain: Option<String>,
}

enum NativeFilterBackend {
    Arr(&'static str),
    Indexers,
}

fn resolve_native_filter_backend(
    raw: Option<&str>,
) -> std::result::Result<NativeFilterBackend, Response> {
    let dom = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tv")
        .to_ascii_lowercase();
    match dom.as_str() {
        "tv" | "series" | "sonarr" => Ok(NativeFilterBackend::Arr("sonarr")),
        "movie" | "movies" | "radarr" => Ok(NativeFilterBackend::Arr("radarr")),
        "music" | "lidarr" => Ok(NativeFilterBackend::Arr("lidarr")),
        "indexer" | "indexers" | "prowlarr" => Ok(NativeFilterBackend::Indexers),
        _ => Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            format!("unsupported filter domain '{dom}'"),
        )),
    }
}

async fn api_native_filters_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<NativeFiltersQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let backend = match resolve_native_filter_backend(q.domain.as_deref()) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let res = match backend {
        NativeFilterBackend::Arr(arr_domain) => {
            st.control
                .arr_compat_custom_filters(arr_domain, "native", json!({ "action": "list" }))
                .await
        }
        NativeFilterBackend::Indexers => st.control.prowlarr_custom_filters_list("native").await,
    };
    match res {
        Ok(mut val) => {
            scrub_arr_field_secrets(&mut val);
            with_no_store(Json(val).into_response())
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_native_filters_create(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<NativeFiltersQuery>,
    Json(mut body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if !body.is_object() {
        return json_err_no_store(StatusCode::BAD_REQUEST, "expected JSON object");
    }
    if is_restricted_json_value(&body) {
        return json_err_no_store(
            StatusCode::BAD_REQUEST,
            "restricted media kind is not permitted on this endpoint",
        );
    }
    let raw_domain = q
        .domain
        .as_deref()
        .or_else(|| body.get("domain").and_then(Value::as_str))
        .map(ToOwned::to_owned);
    let backend = match resolve_native_filter_backend(raw_domain.as_deref()) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    scrub_arr_field_secrets(&mut body);
    let res = match backend {
        NativeFilterBackend::Arr(arr_domain) => {
            st.control
                .arr_compat_custom_filters(
                    arr_domain,
                    "native",
                    json!({ "action": "upsert", "filter": body }),
                )
                .await
        }
        NativeFilterBackend::Indexers => {
            st.control
                .prowlarr_custom_filter_upsert("native", None, body)
                .await
        }
    };
    match res {
        Ok(mut val) => {
            scrub_arr_field_secrets(&mut val);
            with_no_store((StatusCode::CREATED, Json(val)).into_response())
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_native_filters_update(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<NativeFiltersQuery>,
    Json(mut body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id_num: i64 = match id.trim().parse::<i64>().ok().filter(|&n| n > 0) {
        Some(n) => n,
        None => {
            return json_err_no_store(
                StatusCode::BAD_REQUEST,
                "filter id must be a positive integer",
            );
        }
    };
    if !body.is_object() {
        return json_err_no_store(StatusCode::BAD_REQUEST, "expected JSON object");
    }
    if is_restricted_json_value(&body) {
        return json_err_no_store(
            StatusCode::BAD_REQUEST,
            "restricted media kind is not permitted on this endpoint",
        );
    }
    let raw_domain = q
        .domain
        .as_deref()
        .or_else(|| body.get("domain").and_then(Value::as_str))
        .map(ToOwned::to_owned);
    let backend = match resolve_native_filter_backend(raw_domain.as_deref()) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    scrub_arr_field_secrets(&mut body);
    let res = match backend {
        NativeFilterBackend::Arr(arr_domain) => {
            st.control
                .arr_compat_custom_filters(
                    arr_domain,
                    "native",
                    json!({ "action": "upsert", "id": id_num, "filter": body }),
                )
                .await
        }
        NativeFilterBackend::Indexers => {
            st.control
                .prowlarr_custom_filter_upsert("native", Some(id_num), body)
                .await
        }
    };
    match res {
        Ok(mut val) => {
            scrub_arr_field_secrets(&mut val);
            with_no_store(Json(val).into_response())
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_native_filters_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<NativeFiltersQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let id_num: i64 = match id.trim().parse::<i64>().ok().filter(|&n| n > 0) {
        Some(n) => n,
        None => {
            return json_err_no_store(
                StatusCode::BAD_REQUEST,
                "filter id must be a positive integer",
            );
        }
    };
    let backend = match resolve_native_filter_backend(q.domain.as_deref()) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    match backend {
        NativeFilterBackend::Arr(arr_domain) => control_result_sanitized(
            st.control
                .arr_compat_custom_filters(
                    arr_domain,
                    "native",
                    json!({ "action": "delete", "id": id_num }),
                )
                .await,
        ),
        NativeFilterBackend::Indexers => match st
            .control
            .prowlarr_custom_filter_delete("native", id_num)
            .await
        {
            Ok(deleted) => json_ok_no_store(json!({ "deleted": deleted, "id": id_num })),
            Err(e) => with_no_store(monarr_err_response(&e)),
        },
    }
}

#[derive(Debug, Default, Deserialize)]
struct MusicAlbumsQuery {
    artist_id: Option<u64>,
}

async fn api_native_music_artists_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    match st.control.music_catalog_snapshot(None).await {
        Ok(v) => {
            let artists = v.get("artists").cloned().unwrap_or_else(|| v.clone());
            json_ok_no_store(json!({ "artists": artists }))
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_native_music_artist_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let artist_id: u64 = match id.trim().parse::<u64>().ok().filter(|&n| n > 0) {
        Some(n) => n,
        None => {
            return json_err_no_store(
                StatusCode::BAD_REQUEST,
                "artist id must be a positive integer",
            );
        }
    };
    control_result_sanitized(st.control.music_catalog_snapshot(Some(artist_id)).await)
}

async fn api_native_music_albums_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<MusicAlbumsQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    match st.control.music_catalog_snapshot(q.artist_id).await {
        Ok(v) => {
            let albums = v.get("albums").cloned().unwrap_or_else(|| json!([]));
            json_ok_no_store(json!({ "albums": albums }))
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_native_music_albums_monitor(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let Some(raw_ids) = body
        .get("album_ids")
        .or_else(|| body.get("albumIds"))
        .and_then(Value::as_array)
    else {
        return json_err_no_store(StatusCode::BAD_REQUEST, "missing 'album_ids' array");
    };
    let Some(monitored) = body.get("monitored").and_then(Value::as_bool) else {
        return json_err_no_store(StatusCode::BAD_REQUEST, "missing 'monitored' boolean");
    };
    if raw_ids.is_empty() || raw_ids.len() > 250 {
        return json_err_no_store(
            StatusCode::BAD_REQUEST,
            "album_ids must contain between 1 and 250 items",
        );
    }
    let mut album_ids = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        let s = match raw {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => {
                return json_err_no_store(
                    StatusCode::BAD_REQUEST,
                    "album_ids entries must be strings or integers",
                );
            }
        };
        let safe = match validate_safe_id(&s, "album_id") {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        album_ids.push(safe);
    }
    match st.control.music_albums_monitor(album_ids, monitored).await {
        Ok(v) => {
            if let Some(Extension(cache)) = cache {
                cache.invalidate_library_and_wanted().await;
            }
            json_ok_no_store(v)
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

#[derive(Debug, Default, Deserialize)]
struct MusicRetagQuery {
    artist_id: Option<String>,
    album_id: Option<String>,
}

async fn api_native_music_retag_preview(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<MusicRetagQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let artist_id = match q
        .artist_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match validate_safe_id(raw, "artist_id") {
            Ok(id) => Some(id),
            Err(resp) => return resp,
        },
        None => None,
    };
    let album_id = match q
        .album_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match validate_safe_id(raw, "album_id") {
            Ok(id) => Some(id),
            Err(resp) => return resp,
        },
        None => None,
    };
    control_result_sanitized(
        st.control
            .music_retag_preview(artist_id.as_deref(), album_id.as_deref())
            .await,
    )
}

#[derive(Debug, Default, Deserialize)]
struct MusicHistoryQuery {
    artist_id: Option<u64>,
    album_id: Option<u64>,
    page: Option<u32>,
    page_size: Option<u32>,
    ascending: Option<bool>,
}

async fn api_native_music_history(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<MusicHistoryQuery>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let query = monarr_core::LidarrHistoryQuery {
        since: None,
        artist_ids: q.artist_id.into_iter().collect(),
        album_id: q.album_id,
        download_id: None,
        event_types: Vec::new(),
        include_artist: true,
        include_album: true,
        include_track: true,
        ascending: q.ascending.unwrap_or(false),
        page: q.page,
        page_size: q.page_size.unwrap_or(50).clamp(1, 200),
    };
    control_result_sanitized(st.control.lidarr_history(query).await)
}

async fn api_native_music_rss_sync(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let idem = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    control_result_sanitized(
        st.control
            .lidarr_command_execute(json!({ "name": "RssSync" }), idem)
            .await,
    )
}

async fn api_native_music_refresh_metadata(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return with_no_store(resp),
    };
    let mut cmd = json!({ "name": "RefreshArtist" });
    if let Some(aid) = payload
        .get("artist_id")
        .or_else(|| payload.get("artistId"))
        .and_then(Value::as_u64)
    {
        if let Some(obj) = cmd.as_object_mut() {
            obj.insert("artistId".to_string(), json!(aid));
        }
    }
    let idem = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    control_result_sanitized(st.control.lidarr_command_execute(cmd, idem).await)
}

fn validate_offline_import_payload(
    body: &Value,
    allowed_apps: &[&str],
) -> std::result::Result<(), Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "expected JSON object",
        ));
    };
    if is_restricted_json_value(body) {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "restricted media kind is not permitted on this endpoint",
        ));
    }
    let Some(app) = obj
        .get("app")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(json_err_no_store(StatusCode::BAD_REQUEST, "missing 'app'"));
    };
    if !allowed_apps.iter().any(|a| app.eq_ignore_ascii_case(a)) {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            format!("unsupported offline import app '{app}'"),
        ));
    }
    let Some(snap) = obj
        .get("snapshot_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(json_err_no_store(
            StatusCode::BAD_REQUEST,
            "missing 'snapshot_path'",
        ));
    };
    validate_safe_path_or_template(snap, "snapshot_path")?;
    Ok(())
}

async fn api_native_transition_import_books(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if let Err(resp) = validate_offline_import_payload(&body, &["readarr", "chaptarr", "listenarr"])
    {
        return resp;
    }
    let mutating = body
        .get("stage_shadow")
        .or_else(|| body.get("stage"))
        .or_else(|| body.get("apply"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match st.control.transition_import_books(body).await {
        Ok(v) => {
            if mutating {
                if let Some(Extension(cache)) = cache {
                    cache.invalidate_library_and_wanted().await;
                }
            }
            json_ok_no_store(v)
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_native_transition_import_comics(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if let Err(resp) =
        validate_offline_import_payload(&body, &["kapowarr", "mylar3", "suwayomi", "kaizoku"])
    {
        return resp;
    }
    let mutating = body
        .get("stage_shadow")
        .or_else(|| body.get("stage"))
        .or_else(|| body.get("apply"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match st.control.transition_import_comics(body).await {
        Ok(v) => {
            if mutating {
                if let Some(Extension(cache)) = cache {
                    cache.invalidate_library_and_wanted().await;
                }
            }
            json_ok_no_store(v)
        }
        Err(e) => with_no_store(monarr_err_response(&e)),
    }
}

async fn api_native_books_variants_evaluate(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<crate::EffectiveWebConfig>>,
    maybe_principal: Option<Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = require_parity_admin(
        &st,
        eff_cfg_ext.as_ref(),
        maybe_principal.as_ref(),
        &headers,
        None,
    ) {
        return resp;
    }
    if !body.is_object() {
        return json_err_no_store(StatusCode::BAD_REQUEST, "expected JSON object");
    }
    if is_restricted_json_value(&body) {
        return json_err_no_store(
            StatusCode::BAD_REQUEST,
            "restricted media kind is not permitted on this endpoint",
        );
    }
    control_result_sanitized(st.control.books_evaluate_variants(body).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthPrincipal;
    use async_trait::async_trait;
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Request, StatusCode};
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, Result, SecretString};
    use monarr_kernel::ControlPlane;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tower::ServiceExt;

    struct RssMockControl {
        feeds_payload: Value,
        items_by_feed: HashMap<String, Vec<Value>>,
        recorded_calls: Mutex<Vec<(String, Option<String>)>>,
    }

    impl RssMockControl {
        fn new(feeds_payload: Value, items_by_feed: HashMap<String, Vec<Value>>) -> Self {
            Self {
                feeds_payload,
                items_by_feed,
                recorded_calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(String, Option<String>)> {
            self.recorded_calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ControlPlane for RssMockControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("not implemented in mock".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            Ok(patch)
        }
        async fn rss_list_feeds(&self) -> Result<Value> {
            Ok(self.feeds_payload.clone())
        }
        async fn rss_list_items(&self, feed_id: &str, status: Option<&str>) -> Result<Value> {
            self.recorded_calls
                .lock()
                .unwrap()
                .push((feed_id.to_string(), status.map(str::to_string)));
            let mut items = self.items_by_feed.get(feed_id).cloned().unwrap_or_default();
            if let Some(st) = status.map(str::trim).filter(|s| !s.is_empty()) {
                items.retain(|it| {
                    it.get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.eq_ignore_ascii_case(st))
                });
            }
            Ok(json!({ "total": items.len(), "count": items.len(), "items": items }))
        }
    }

    fn make_state(control: Arc<dyn ControlPlane>, token: Option<&str>) -> WebAppState {
        WebAppState {
            cfg: WebConfig {
                auth_token: token.map(|t| SecretString::new(t.to_string())),
                auth_bypass_local_lan: false,
                ..Default::default()
            },
            control,
            mcp: None,
            events: EventBus::default(),
        }
    }

    async fn get_json(app: &Router, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
        let mut builder = Request::builder().method("GET").uri(uri);
        if let Some(tok) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let resp = app
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    fn make_principal(is_admin: bool) -> AuthPrincipal {
        AuthPrincipal {
            kind: "session".to_string(),
            user_id: Some(if is_admin { "u-admin" } else { "u-viewer" }.to_string()),
            username: if is_admin { "admin" } else { "viewer" }.to_string(),
            role: if is_admin { "admin" } else { "viewer" }.to_string(),
            is_admin,
            movie_quota_limit: None,
            tv_quota_limit: None,
            raw_user: None,
        }
    }

    fn sample_items_by_feed() -> HashMap<String, Vec<Value>> {
        HashMap::from([
            (
                "rss-1".to_string(),
                vec![
                    json!({ "id": "item-1", "feed_id": "rss-1", "status": "downloaded" }),
                    json!({ "id": "item-2", "feed_id": "rss-1", "status": "queued" }),
                ],
            ),
            (
                "rss-2".to_string(),
                vec![json!({ "id": "item-3", "feed_id": "rss-2", "status": "downloaded" })],
            ),
        ])
    }

    #[tokio::test]
    async fn rss_items_combined_listing_maps_real_and_legacy_shapes_and_preserves_filters() {
        let by_feed = sample_items_by_feed();

        // Real engine shape: { total, count, items: [...] }, skipping empty/blank/duplicate ids.
        let real_ctrl = Arc::new(RssMockControl::new(
            json!({
                "total": 6,
                "count": 6,
                "items": [
                    { "id": "rss-1", "title": "Feed 1" },
                    { "id": "", "title": "Empty" },
                    { "id": "   ", "title": "Blank" },
                    { "title": "Missing ID" },
                    { "id": "rss-2", "title": "Feed 2" },
                    { "id": "rss-1", "title": "Duplicate Feed 1" }
                ]
            }),
            by_feed.clone(),
        ));
        let app = crate::build_router(make_state(real_ctrl.clone(), Some("adm-tok")), None);

        let (status, body) = get_json(&app, "/api/v1/feeds/rss/items", Some("adm-tok")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["count"], 3);
        assert_eq!(body["items"].as_array().unwrap().len(), 3);
        assert_eq!(
            real_ctrl.calls(),
            vec![("rss-1".to_string(), None), ("rss-2".to_string(), None)]
        );

        let (status, body) = get_json(
            &app,
            "/api/v1/feeds/rss/items?status=downloaded",
            Some("adm-tok"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["count"], 2);
        assert!(body["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|it| it["status"] == "downloaded"));

        // Specific feed_id preserves baseline { total, count, items } response shape and bounded limit.
        let (status, body) = get_json(
            &app,
            "/api/v1/feeds/rss/items?feed_id=rss-1",
            Some("adm-tok"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 2);
        assert_eq!(body["count"], 2);
        assert_eq!(body["items"].as_array().unwrap().len(), 2);

        let (status, body) = get_json(
            &app,
            "/api/v1/feeds/rss/items?feed_id=rss-1&limit=1",
            Some("adm-tok"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 2);
        assert_eq!(body["count"], 1);
        assert_eq!(body["items"].as_array().unwrap().len(), 1);

        // Legacy { "feeds": [...] } shape.
        let legacy_ctrl = Arc::new(RssMockControl::new(
            json!({ "feeds": [{ "id": "rss-2" }] }),
            by_feed,
        ));
        let legacy_app = crate::build_router(make_state(legacy_ctrl, Some("adm-tok")), None);
        let (status, body) =
            get_json(&legacy_app, "/api/v1/feeds/rss/items", Some("adm-tok")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["count"], 1);
        assert_eq!(body["items"][0]["id"], "item-3");

        // Empty result from real-shaped list_feeds.
        let empty_ctrl = Arc::new(RssMockControl::new(
            json!({ "total": 0, "count": 0, "items": [] }),
            HashMap::new(),
        ));
        let empty_app = crate::build_router(make_state(empty_ctrl, Some("adm-tok")), None);
        let (status, body) = get_json(&empty_app, "/api/v1/feeds/rss/items", Some("adm-tok")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "count": 0, "items": [] }));
    }

    #[tokio::test]
    async fn rss_items_listing_enforces_admin_auth_forbidden_and_bounded_limit() {
        let ctrl = Arc::new(RssMockControl::new(
            json!({ "total": 2, "count": 2, "items": [{ "id": "rss-1" }, { "id": "rss-2" }] }),
            sample_items_by_feed(),
        ));

        // Unauthenticated request (even with auth_token = None and no principal) must fail closed.
        let unauth_app = router().with_state(make_state(ctrl.clone(), None));
        let (status, _) = get_json(&unauth_app, "/api/v1/feeds/rss/items", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(ctrl.calls().is_empty());

        // Non-admin viewer principal is forbidden and never invokes control-plane listing.
        let viewer_app = router()
            .layer(Extension(Some(make_principal(false))))
            .with_state(make_state(ctrl.clone(), None));
        let (status, _) = get_json(&viewer_app, "/api/v1/feeds/rss/items", None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(ctrl.calls().is_empty());

        // Admin principal is authorized and respects bounded limit.
        let admin_app = router()
            .layer(Extension(Some(make_principal(true))))
            .with_state(make_state(ctrl, None));
        let (status, body) = get_json(&admin_app, "/api/v1/feeds/rss/items?limit=2", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["count"], 2);
        assert_eq!(body["items"].as_array().unwrap().len(), 2);
    }

    struct OperationalParityMockControl {
        calls: Mutex<Vec<String>>,
        fail_restore_not_found: bool,
        fail_patch_parse: bool,
    }

    impl OperationalParityMockControl {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                fail_restore_not_found: false,
                fail_patch_parse: false,
            }
        }

        fn record(&self, name: &str) {
            self.calls.lock().unwrap().push(name.to_string());
        }

        fn recorded(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ControlPlane for OperationalParityMockControl {
        async fn status_json(&self) -> Result<Value> {
            self.record("status_json");
            Ok(json!({
                "ok": true,
                "version": "1.0.0",
                "db_path": "/var/lib/monarr/monarr.db",
                "api_key": "super-secret-key"
            }))
        }
        async fn retention_item_exempt(&self, id: &str, _exempt: bool) -> Result<Value> {
            Err(MonarrError::NotFound(id.to_owned()))
        }
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("not implemented".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            self.record("patch_config");
            if self.fail_patch_parse {
                return Err(MonarrError::Parse("invalid hygiene rule schema".into()));
            }
            Ok(patch)
        }
        async fn list_catalog_wall_items(&self, kind: MediaKind) -> Result<Value> {
            if kind == MediaKind::Movie {
                Ok(json!({
                    "total": 2,
                    "count": 2,
                    "items": [
                        { "id": "mv-1", "title": "The Matrix", "kind": "movie" },
                        { "id": "ad-1", "title": "Secret Adult Film", "kind": "adult" }
                    ]
                }))
            } else {
                Ok(json!({ "total": 0, "count": 0, "items": [] }))
            }
        }
        async fn subtitles_list_profiles(&self) -> Result<Value> {
            self.record("subtitles_list_profiles");
            Ok(json!([{ "id": "sp-en", "name": "English", "api_key": "leaked-key" }]))
        }
        async fn subtitles_item_tracks(&self, item_id: &str) -> Result<Value> {
            self.record(&format!("subtitles_item_tracks:{item_id}"));
            Ok(json!({
                "total": 2,
                "items": [
                    {
                        "id": "w-1",
                        "title": "Public Episode",
                        "kind": "tv",
                        "file_path": "/mnt/storage/tv/Show/S01E01.mkv",
                        "path": "/mnt/storage/tv/Show/S01E01.en.srt",
                        "download_url": "https://sub.example.com/dl?passkey=topsecret99"
                    },
                    {
                        "id": "w-2",
                        "title": "Hidden Adult Clip",
                        "monarr_restricted_kind": "adult",
                        "file_path": "/mnt/restricted/clip.mkv"
                    }
                ]
            }))
        }
        async fn subtitles_history(&self, limit: usize) -> Result<Value> {
            self.record(&format!("subtitles_history:{limit}"));
            Ok(json!({
                "items": [
                    {
                        "id": "h-1",
                        "kind": "tv",
                        "title": "Show S01E01",
                        "file_path": "/mnt/tv/Show.S01E01.mkv",
                        "passkey": "secret-passkey"
                    },
                    {
                        "id": "h-2",
                        "kind": "adult",
                        "title": "Restricted Title"
                    },
                    {
                        "id": "h-3",
                        "kind": "movie",
                        "title": "The Matrix"
                    }
                ]
            }))
        }
        async fn subtitles_download(&self, req: Value) -> Result<Value> {
            self.record("subtitles_download");
            Ok(json!({
                "downloaded": true,
                "req": req,
                "file_path": "/mnt/tv/Show.en.srt"
            }))
        }
        async fn plex_status(&self) -> Result<Value> {
            self.record("plex_status");
            Ok(json!({
                "connected": true,
                "server_name": "LivingRoomPlex",
                "plex_token": "secret-plex-tok",
                "db_path": "/var/lib/plex/com.plexapp.plugins.library.db"
            }))
        }
        async fn plex_sessions(&self) -> Result<Value> {
            self.record("plex_sessions");
            Ok(json!({
                "stream_count": 3,
                "sessions": [
                    {
                        "session_id": "s-admin",
                        "title": "The Matrix",
                        "kind": "movie",
                        "user_id": "u-admin",
                        "username": "admin",
                        "file_path": "/mnt/movies/Matrix.mkv",
                        "ip_address": "10.0.0.5"
                    },
                    {
                        "session_id": "s-foreign",
                        "title": "Bob Private Movie",
                        "kind": "movie",
                        "user_id": "u-bob",
                        "username": "bob",
                        "ip_address": "203.0.113.99"
                    },
                    {
                        "session_id": "s-restricted",
                        "title": "Restricted Adult Stream",
                        "kind": "adult",
                        "user_id": "u-admin",
                        "username": "admin"
                    }
                ]
            }))
        }
        async fn plex_history_aggregate(
            &self,
            principal_id: &str,
            account_id: &str,
            section_key: &str,
        ) -> Result<Value> {
            self.record(&format!(
                "plex_history_aggregate:{principal_id}:{account_id}:{section_key}"
            ));
            Ok(json!({
                "items": [
                    {
                        "title": "Dune",
                        "account_id": account_id,
                        "kind": "movie",
                        "file_path": "/mnt/movies/Dune.mkv"
                    },
                    {
                        "title": "Foreign Watch",
                        "account_id": "u-other",
                        "kind": "movie"
                    },
                    {
                        "title": "Adult History Leak",
                        "account_id": account_id,
                        "monarr_restricted_kind": "adult"
                    }
                ]
            }))
        }
        async fn plex_library_enrichment(&self) -> Result<Value> {
            self.record("plex_library_enrichment");
            Ok(json!({
                "libraries": [
                    { "key": "1", "title": "Movies", "kind": "movie", "mount_path": "/mnt/movies" },
                    { "key": "9", "title": "Adult Vault", "kind": "adult", "mount_path": "/mnt/vault" }
                ]
            }))
        }
        async fn telemetry_summary(&self) -> Result<Value> {
            self.record("telemetry_summary");
            Ok(json!({ "requests": 10 }))
        }
        async fn guardian_restore_orphan(&self, id: &str) -> Result<Value> {
            self.record(&format!("guardian_restore_orphan:{id}"));
            if self.fail_restore_not_found {
                return Err(MonarrError::NotFound(format!("item '{id}' not found")));
            }
            Ok(json!({ "restored": id }))
        }
        async fn rss_add_feed(&self, req: Value) -> Result<Value> {
            self.record("rss_add_feed");
            Ok(json!({
                "id": "rss-new",
                "url": req.get("url").or_else(|| req.get("feed_url")).cloned().unwrap_or(Value::Null),
                "passkey_url": "https://tracker.example.com/rss?passkey=rawsecret123"
            }))
        }
        async fn rss_import_opml(&self, _xml: &str, apply: bool) -> Result<Value> {
            self.record(&format!("rss_import_opml:{apply}"));
            Ok(json!({ "dry_run": !apply, "count": 1 }))
        }
        async fn youtube_upsert_preset(&self, req: Value) -> Result<Value> {
            self.record("youtube_upsert_preset");
            Ok(req)
        }
        async fn kometa_upsert_rule(&self, req: Value) -> Result<Value> {
            self.record("kometa_upsert_rule");
            Ok(req)
        }
    }

    async fn send_req(
        app: &Router,
        method: &str,
        uri: &str,
        headers_extra: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        for (k, v) in headers_extra {
            builder = builder.header(*k, *v);
        }
        let req = if let Some(b) = body {
            builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(b.to_string()))
                .unwrap()
        } else {
            builder.body(Body::empty()).unwrap()
        };
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let hdrs = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let parsed = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, hdrs, parsed)
    }

    #[tokio::test]
    async fn p09_bazarr_compat_enforces_admin_rbac_filters_restricted_validates_inputs_and_delegates_control_plane(
    ) {
        let ctrl = Arc::new(OperationalParityMockControl::new());

        // 1. Fail-closed 401 when unauthenticated (even if auth_token = None).
        let unauth_app = router().with_state(make_state(ctrl.clone(), None));
        let (st, hdrs, _) =
            send_req(&unauth_app, "GET", "/bazarr/api/system/status", &[], None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");

        // 2. Non-admin viewer principal gets 403 and never touches ControlPlane.
        let viewer_app = router()
            .layer(Extension(Some(make_principal(false))))
            .with_state(make_state(ctrl.clone(), Some("adm-key")));
        let (st, hdrs, _) = send_req(
            &viewer_app,
            "GET",
            "/bazarr/api/episodes/wanted",
            &[("x-api-key", "adm-key")],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert!(ctrl.recorded().is_empty());

        // 3. Duplicate X-API-KEY header rejected with 401.
        let app = router().with_state(make_state(ctrl.clone(), Some("adm-key")));
        let (st, _, _) = send_req(
            &app,
            "GET",
            "/bazarr/api/system/status",
            &[("x-api-key", "adm-key"), ("x-api-key", "adm-key")],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        // 4. Valid X-API-KEY delegates to ControlPlane, strips internal paths/secrets & restricted items.
        let (st, hdrs, body) = send_req(
            &app,
            "GET",
            "/bazarr/api/system/status",
            &[("x-api-key", "adm-key")],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(body["data"]["bazarr_version"], "monarr-compat");
        let status_s = body.to_string();
        assert!(!status_s.contains("/var/lib/monarr"));
        assert!(!status_s.contains("super-secret-key"));

        let (st, _, body) = send_req(
            &app,
            "GET",
            "/bazarr/api/episodes/wanted?start=0&length=10",
            &[("x-api-key", "adm-key")],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["total"], 1);
        assert_eq!(body["data"].as_array().unwrap().len(), 1);
        assert_eq!(body["data"][0]["title"], "Public Episode");
        assert_eq!(body["data"][0]["path"], "S01E01.en.srt");
        let wanted_s = body.to_string();
        assert!(!wanted_s.contains("Hidden Adult Clip"));
        assert!(!wanted_s.contains("/mnt/storage"));
        assert!(!wanted_s.contains("topsecret99"));

        let (st, _, body) = send_req(
            &app,
            "GET",
            "/bazarr/api/history/episodes",
            &[("x-api-key", "adm-key")],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["total"], 1);
        assert_eq!(body["data"][0]["id"], "h-1");
        assert!(!body.to_string().contains("Restricted Title"));
        assert!(!body.to_string().contains("secret-passkey"));

        // 5. Path-traversal filename / restricted kind rejected on Bazarr & REST upload.
        let (st, _, _) = send_req(
            &app,
            "POST",
            "/bazarr/api/subtitles",
            &[("x-api-key", "adm-key")],
            Some(json!({ "id": "ep-1", "filename": "../../etc/passwd.srt" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _, _) = send_req(
            &app,
            "POST",
            "/bazarr/api/subtitles",
            &[("x-api-key", "adm-key")],
            Some(json!({ "id": "ep-1", "kind": "adult" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _, _) = send_req(
            &app,
            "POST",
            "/api/v1/subtitles/files/mf-1/upload",
            &[("authorization", "Bearer adm-key")],
            Some(json!({ "filename": "../escape.srt", "content": "1\n00:00:01,000 --> 00:00:02,000\nHi" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _, body) = send_req(
            &app,
            "POST",
            "/bazarr/api/subtitles",
            &[("x-api-key", "adm-key")],
            Some(json!({ "id": "ep-1", "filename": "show.en.srt" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["data"]["downloaded"], true);
        assert!(!body.to_string().contains("/mnt/tv"));
    }

    #[tokio::test]
    async fn p16_tautulli_compat_enforces_admin_rbac_rejects_unknown_cmd_isolates_foreign_users_and_delegates_control_plane(
    ) {
        let ctrl = Arc::new(OperationalParityMockControl::new());

        // 1. Unauthenticated -> 401 no-store.
        let app = router().with_state(make_state(ctrl.clone(), Some("tau-key")));
        let (st, hdrs, _) = send_req(
            &app,
            "GET",
            "/tautulli/api/v2?cmd=get_server_info",
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");

        // 2. Non-admin viewer -> 403 no-store.
        let viewer_app = router()
            .layer(Extension(Some(make_principal(false))))
            .with_state(make_state(ctrl.clone(), Some("tau-key")));
        let (st, hdrs, _) = send_req(
            &viewer_app,
            "GET",
            "/tautulli/api/v2?cmd=get_activity&apikey=tau-key",
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert!(ctrl.recorded().is_empty());

        // 3. Unknown or missing command fails closed with 400 (zero stubbed 200 {}).
        let (st, hdrs, body) = send_req(
            &app,
            "GET",
            "/tautulli/api/v2?cmd=unknown_cmd&apikey=tau-key",
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(body["response"]["result"], "error");

        // 4. get_server_info delegates to plex_status() and redacts secrets & internal paths.
        let (st, _, body) = send_req(
            &app,
            "GET",
            "/tautulli/api/v2?cmd=get_server_info&apikey=tau-key",
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["response"]["result"], "success");
        assert_eq!(body["response"]["data"]["server_name"], "LivingRoomPlex");
        assert!(!body.to_string().contains("secret-plex-tok"));
        assert!(!body.to_string().contains("/var/lib/plex"));

        // 5. get_activity for admin session keeps own public session, strips foreign user & restricted session.
        let admin_app = router()
            .layer(Extension(Some(make_principal(true))))
            .with_state(make_state(ctrl.clone(), Some("tau-key")));
        let (st, hdrs, body) = send_req(
            &admin_app,
            "GET",
            "/tautulli/api/v2?cmd=get_activity",
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");
        let sessions = body["response"]["data"]["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["session_id"], "s-admin");
        assert_eq!(body["response"]["data"]["stream_count"], 1);
        let act_s = body.to_string();
        assert!(!act_s.contains("Bob Private Movie"));
        assert!(!act_s.contains("203.0.113.99"));
        assert!(!act_s.contains("Restricted Adult Stream"));
        assert!(!act_s.contains("/mnt/movies"));

        // 6. get_history forbids foreign account_id for admin session, rejects partial params,
        //    and delegates scoped self-history to plex_history_aggregate().
        let (st, _, _) = send_req(
            &admin_app,
            "GET",
            "/tautulli/api/v2?cmd=get_history&account_id=u-bob&section_key=1",
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let (st, _, _) = send_req(
            &admin_app,
            "GET",
            "/tautulli/api/v2?cmd=get_history&account_id=u-admin",
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _, body) = send_req(
            &admin_app,
            "GET",
            "/tautulli/api/v2?cmd=get_history&account_id=u-admin&section_key=1",
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let items = body["response"]["data"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["title"], "Dune");
        assert!(!body.to_string().contains("Foreign Watch"));
        assert!(!body.to_string().contains("Adult History Leak"));
        assert!(ctrl
            .recorded()
            .iter()
            .any(|c| c == "plex_history_aggregate:u-admin:u-admin:1"));

        // 7. get_libraries delegates to plex_library_enrichment() and strips restricted libraries & mount paths.
        let (st, _, body) = send_req(
            &admin_app,
            "GET",
            "/tautulli/api/v2?cmd=get_libraries",
            &[],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let libs = body["response"]["data"]["libraries"].as_array().unwrap();
        assert_eq!(libs.len(), 1);
        assert_eq!(libs[0]["title"], "Movies");
        assert!(!body.to_string().contains("Adult Vault"));
        assert!(!body.to_string().contains("/mnt/movies"));
    }

    #[tokio::test]
    async fn p14_p16_feeds_kometa_maintainerr_hygiene_enforce_ssrf_path_safety_restricted_isolation_and_zero_stub_errors(
    ) {
        let mut ctrl_inner = OperationalParityMockControl::new();
        ctrl_inner.fail_restore_not_found = true;
        ctrl_inner.fail_patch_parse = true;
        let ctrl = Arc::new(ctrl_inner);
        let app = router().with_state(make_state(ctrl.clone(), Some("adm-tok")));
        let auth = &[("authorization", "Bearer adm-tok")];

        // Missing titles must never report successful protection.
        let (st, hdrs, _) = send_req(
            &app,
            "POST",
            "/api/v1/retention/items/mv-missing/exempt",
            auth,
            Some(json!({ "exempt": true })),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");

        // 2. Hygiene rules upsert fails closed on Parse error (ZERO fabricated 200 ok:true).
        let (st, hdrs, _) = send_req(
            &app,
            "POST",
            "/api/v1/hygiene/rules",
            auth,
            Some(json!({ "name": "bad-rule" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");

        // 3. Feeds SSRF fails closed with 403 Policy; malformed URLs, credentials-in-URL, path traversal, and restricted kind fail with 400.
        for ssrf_payload in [
            json!({ "url": "http://169.254.169.254/latest/meta-data/" }),
            json!({ "url": "http://127.0.0.1:8080/internal" }),
            json!({ "url": "file:///etc/passwd" }),
        ] {
            let (st, hdrs, err_body) =
                send_req(&app, "POST", "/api/v1/feeds/rss", auth, Some(ssrf_payload)).await;
            assert_eq!(st, StatusCode::FORBIDDEN);
            assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");
            assert!(err_body
                .to_string()
                .to_ascii_lowercase()
                .contains("unsafe feed url"));
        }
        for bad_payload in [
            json!({ "url": "not a valid url" }),
            json!({ "url": "https://user:pass@feeds.example.com/rss" }),
            json!({ "url": "https://feeds.example.com/rss", "output_root": "../escape" }),
            json!({ "url": "https://feeds.example.com/rss", "kind": "adult" }),
        ] {
            let (st, hdrs, _) =
                send_req(&app, "POST", "/api/v1/feeds/rss", auth, Some(bad_payload)).await;
            assert_eq!(st, StatusCode::BAD_REQUEST);
            assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");
        }

        // Valid public feed succeeds and redacts embedded passkey URLs in response.
        let (st, hdrs, body) = send_req(
            &app,
            "POST",
            "/api/v1/feeds/rss",
            auth,
            Some(json!({ "url": "https://feeds.example.com/rss" })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert!(!body.to_string().contains("rawsecret123"));

        // 4. OPML import blocks XXE and SSRF xmlUrl without echoing the secret URL.
        let (st, _, err_body) = send_req(
            &app,
            "POST",
            "/api/v1/feeds/rss/opml",
            auth,
            Some(json!({ "xml": "<!DOCTYPE foo [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]><opml/>" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(!err_body.to_string().contains("/etc/passwd"));

        let (st, _, err_body) = send_req(
            &app,
            "POST",
            "/api/v1/feeds/rss/opml",
            auth,
            Some(json!({ "xml": "<opml><body><outline xmlUrl=\"http://127.0.0.1/secret-rss\"/></body></opml>" })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert!(!err_body.to_string().contains("secret-rss"));

        // An unquoted non-ASCII attribute value must not abort the server.
        let (st, _, _) = send_req(
            &app,
            "POST",
            "/api/v1/feeds/rss/opml",
            auth,
            Some(json!({ "xml": "<opml><outline xmlUrl=\u{e9}/><outline xmlUrl=\"http://127.0.0.1/x\"/></opml>" })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // 5. YouTube presets & Kometa rules reject path traversal and restricted media kinds.
        let (st, _, _) = send_req(
            &app,
            "POST",
            "/api/v1/youtube/presets",
            auth,
            Some(json!({ "name": "bad", "folder_template": "../../etc" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _, _) = send_req(
            &app,
            "POST",
            "/api/v1/collections/rules",
            auth,
            Some(json!({ "name": "Bad Adult Collection", "media_kind": "adult" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _, _) = send_req(
            &app,
            "POST",
            "/api/v1/collections/rules",
            auth,
            Some(json!({ "name": "Traversal Overlay", "overlay_path": "../secret.png" })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 6. Library wall strips restricted items even if leaked by backend.
        let (st, hdrs, body) = send_req(&app, "GET", "/api/v1/library/wall", auth, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(body["total"], 1);
        assert_eq!(body["items"][0]["title"], "The Matrix");
        assert!(!body.to_string().contains("Secret Adult Film"));
    }

    struct NativeWave18MockControl {
        calls: Mutex<Vec<String>>,
        saved_filters: Mutex<Vec<Value>>,
    }

    impl NativeWave18MockControl {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                saved_filters: Mutex::new(Vec::new()),
            }
        }

        fn record(&self, tag: impl Into<String>) {
            self.calls.lock().unwrap().push(tag.into());
        }

        fn recorded(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ControlPlane for NativeWave18MockControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("not implemented".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            Ok(patch)
        }
        async fn native_library_files_list(
            &self,
            catalog_item_id: Option<&str>,
            domain: Option<&str>,
        ) -> Result<Value> {
            self.record(format!(
                "native_library_files_list:{catalog_item_id:?}:{domain:?}"
            ));
            Ok(json!({
                "catalog_item_id": catalog_item_id,
                "files": [
                    { "id": 101, "quality": "WEBDL-2160p", "releaseGroup": "NTb" },
                    { "id": 102, "quality": "Bluray-1080p", "monarr_restricted_kind": "adult" }
                ]
            }))
        }
        async fn native_library_files_edit(
            &self,
            catalog_item_id: Option<&str>,
            domain: Option<&str>,
            updates: Vec<(u64, Value)>,
        ) -> Result<Value> {
            self.record(format!(
                "native_library_files_edit:{:?}:{:?}:{}",
                catalog_item_id,
                domain,
                updates.len()
            ));
            Ok(
                json!({ "updated": updates.len(), "files": updates.into_iter().map(|(id, v)| json!({ "id": id, "patch": v })).collect::<Vec<_>>() }),
            )
        }
        async fn native_verify_audio_file(
            &self,
            catalog_item_id: &str,
            file_id: &str,
        ) -> Result<Value> {
            self.record(format!(
                "native_verify_audio_file:{catalog_item_id}:{file_id}"
            ));
            Ok(json!({
                "codec": "flac",
                "file_len": 42000000,
                "audio_start_offset": 8192,
                "verified_offset": 21000000,
                "consecutive_frames_verified": 3
            }))
        }
        async fn arr_compat_custom_filters(
            &self,
            domain: &str,
            principal: &str,
            op: Value,
        ) -> Result<Value> {
            self.record(format!("arr_compat_custom_filters:{domain}:{principal}"));
            if op.get("action").and_then(Value::as_str) == Some("upsert") {
                if let Some(f) = op.get("filter") {
                    self.saved_filters.lock().unwrap().push(f.clone());
                }
                return Ok(
                    json!({ "id": 1, "filter": op.get("filter").cloned().unwrap_or(Value::Null) }),
                );
            }
            if op.get("action").and_then(Value::as_str) == Some("delete") {
                return Ok(json!({ "deleted": true, "id": op.get("id") }));
            }
            Ok(Value::Array(self.saved_filters.lock().unwrap().clone()))
        }
        async fn prowlarr_custom_filters_list(&self, principal_key: &str) -> Result<Value> {
            self.record(format!("prowlarr_custom_filters_list:{principal_key}"));
            Ok(json!([{ "id": 7, "label": "Fast Indexers" }]))
        }
        async fn music_catalog_snapshot(&self, artist_id: Option<u64>) -> Result<Value> {
            self.record(format!("music_catalog_snapshot:{artist_id:?}"));
            Ok(json!({
                "artists": [{ "id": 11, "name": "Boards of Canada" }],
                "albums": [{ "id": 22, "artist_id": 11, "title": "Geogaddi", "monitored": true }]
            }))
        }
        async fn music_albums_monitor(
            &self,
            album_ids: Vec<String>,
            monitored: bool,
        ) -> Result<Value> {
            self.record(format!(
                "music_albums_monitor:{}:{monitored}",
                album_ids.join(",")
            ));
            Ok(json!({ "updated": album_ids.len(), "monitored": monitored }))
        }
        async fn music_retag_preview(
            &self,
            artist_id: Option<&str>,
            album_id: Option<&str>,
        ) -> Result<Value> {
            self.record(format!("music_retag_preview:{artist_id:?}:{album_id:?}"));
            Ok(json!({ "changes": [{ "track_id": "t-1", "field": "album", "after": "Geogaddi" }] }))
        }
        async fn lidarr_history(&self, query: monarr_core::LidarrHistoryQuery) -> Result<Value> {
            self.record(format!("lidarr_history:page_size={}", query.page_size));
            Ok(json!({ "totalRecords": 1, "records": [{ "id": 1, "eventType": "grabbed" }] }))
        }
        async fn lidarr_command_execute(
            &self,
            body: Value,
            _idempotency_key: Option<String>,
        ) -> Result<Value> {
            let cname = body.get("name").and_then(Value::as_str).unwrap_or("");
            self.record(format!("lidarr_command_execute:{cname}"));
            Ok(json!({ "id": 99, "name": cname, "status": "completed" }))
        }
        async fn transition_import_books(&self, req: Value) -> Result<Value> {
            self.record(format!(
                "transition_import_books:{}",
                req.get("app").and_then(Value::as_str).unwrap_or("")
            ));
            Ok(json!({ "files_moved": 0, "preview": true }))
        }
        async fn transition_import_comics(&self, req: Value) -> Result<Value> {
            self.record(format!(
                "transition_import_comics:{}",
                req.get("app").and_then(Value::as_str).unwrap_or("")
            ));
            Ok(json!({ "files_moved": 0, "preview": true }))
        }
        async fn books_evaluate_variants(&self, _req: Value) -> Result<Value> {
            self.record("books_evaluate_variants");
            Ok(json!({ "satisfied": true, "matched_variants": ["epub"] }))
        }
    }

    #[tokio::test]
    async fn p18_native_library_files_parse_filters_music_and_offline_transition_work_with_compat_disabled(
    ) {
        let ctrl = Arc::new(NativeWave18MockControl::new());
        // All compat shims disabled!
        let mut st = make_state(ctrl.clone(), Some("native-tok"));
        st.cfg.enable_sonarr_compat = false;
        st.cfg.enable_radarr_compat = false;
        st.cfg.enable_lidarr_compat = false;
        st.cfg.enable_seerr_compat = false;
        let app = router().with_state(st);
        let auth = &[("authorization", "Bearer native-tok")];

        // 1. Auth fail-closed (401) across native routes.
        let (code, hdrs, _) = send_req(&app, "GET", "/api/v1/library/tv-1/files", &[], None).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert!(ctrl.recorded().is_empty());

        // 2. Native library files list, single get (strips restricted), single edit, bulk edit, audio verify.
        let (code, _, body) = send_req(
            &app,
            "GET",
            "/api/v1/library/tv-1/files?domain=tv",
            auth,
            None,
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["files"].as_array().unwrap().len(), 1);
        assert_eq!(body["files"][0]["id"], 101);

        let (code, _, body) =
            send_req(&app, "GET", "/api/v1/library/tv-1/files/101", auth, None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["releaseGroup"], "NTb");

        // Restricted or absent file on item returns 404.
        let (code, _, _) =
            send_req(&app, "GET", "/api/v1/library/tv-1/files/102", auth, None).await;
        assert_eq!(code, StatusCode::NOT_FOUND);

        // Immutable field mutation (`path`/`size`) fails closed with 400.
        let (code, _, _) = send_req(
            &app,
            "PATCH",
            "/api/v1/library/tv-1/files/101",
            auth,
            Some(json!({ "path": "/etc/passwd" })),
        )
        .await;
        assert_eq!(code, StatusCode::BAD_REQUEST);

        let (code, _, _) = send_req(
            &app,
            "PATCH",
            "/api/v1/library/files",
            auth,
            Some(json!({ "domain": "movie", "updates": [{ "id": 101, "size": 999 }] })),
        )
        .await;
        assert_eq!(code, StatusCode::BAD_REQUEST);

        // Valid single + bulk edits and audio verify succeed.
        let (code, _, body) = send_req(
            &app,
            "PATCH",
            "/api/v1/library/tv-1/files/101",
            auth,
            Some(json!({ "releaseGroup": "FLUX" })),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["updated"], 1);

        let (code, _, body) = send_req(
            &app,
            "PUT",
            "/api/v1/library/files",
            auth,
            Some(json!({ "domain": "tv", "updates": [{ "id": 101, "releaseGroup": "NTb" }] })),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["updated"], 1);

        let (code, _, body) = send_req(
            &app,
            "POST",
            "/api/v1/library/mus-1/files/55/verify-audio",
            auth,
            None,
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["codec"], "flac");
        assert_eq!(body["consecutive_frames_verified"], 3);

        // 3. Native release parser (GET & POST).
        let (code, _, body) = send_req(
            &app,
            "POST",
            "/api/v1/library/parse",
            auth,
            Some(json!({ "title": "Severance.S02E01.2160p.WEB-DL.DDP5.1.Atmos.DV.H.265-NTb" })),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["title"], "Severance");
        assert!(body["parsed"].is_object());

        // 4. Native saved filters scrub nested *arr secret fields before persisting & returning.
        let (code, _, body) = send_req(
            &app,
            "POST",
            "/api/v1/filters?domain=tv",
            auth,
            Some(json!({
                "label": "4K HDR",
                "fields": [{ "name": "api_key", "value": "FILTER-SECRET-CANARY-991" }]
            })),
        )
        .await;
        assert_eq!(code, StatusCode::CREATED);
        assert!(!body.to_string().contains("FILTER-SECRET-CANARY-991"));
        assert!(!ctrl.saved_filters.lock().unwrap()[0]
            .to_string()
            .contains("FILTER-SECRET-CANARY-991"));

        let (code, _, body) =
            send_req(&app, "GET", "/api/v1/filters?domain=indexers", auth, None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body[0]["label"], "Fast Indexers");

        // 5. Native Music routes work with enable_lidarr_compat = false.
        let (code, _, body) = send_req(&app, "GET", "/api/v1/music/artists", auth, None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["artists"][0]["name"], "Boards of Canada");

        let (code, _, body) = send_req(&app, "GET", "/api/v1/music/albums", auth, None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["albums"][0]["title"], "Geogaddi");

        let (code, _, body) = send_req(
            &app,
            "POST",
            "/api/v1/music/albums/monitor",
            auth,
            Some(json!({ "album_ids": ["22"], "monitored": true })),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["updated"], 1);

        let (code, _, body) = send_req(
            &app,
            "GET",
            "/api/v1/music/retag-preview?artist_id=11",
            auth,
            None,
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["changes"][0]["after"], "Geogaddi");

        let (code, _, body) = send_req(
            &app,
            "GET",
            "/api/v1/music/history?page_size=25",
            auth,
            None,
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["totalRecords"], 1);

        let (code, _, body) = send_req(&app, "POST", "/api/v1/music/rss-sync", auth, None).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["name"], "RssSync");

        let (code, _, body) = send_req(
            &app,
            "POST",
            "/api/v1/music/refresh-metadata",
            auth,
            Some(json!({ "artist_id": 11 })),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["name"], "RefreshArtist");

        // 6. Offline Books/Comics migration rejects traversal/unknown app and delegates safely + variant evaluator.
        let (code, _, _) = send_req(
            &app,
            "POST",
            "/api/v1/transition/import/books",
            auth,
            Some(json!({ "app": "readarr", "snapshot_path": "/tmp/../etc/passwd" })),
        )
        .await;
        assert_eq!(code, StatusCode::BAD_REQUEST);

        let (code, _, body) = send_req(
            &app,
            "POST",
            "/api/v1/transition/import/books",
            auth,
            Some(json!({ "app": "chaptarr", "snapshot_path": "/backups/chaptarr.db" })),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["files_moved"], 0);

        let (code, _, body) = send_req(
            &app,
            "POST",
            "/api/v1/transition/import/comics",
            auth,
            Some(json!({ "app": "kapowarr", "snapshot_path": "/backups/kapowarr.db" })),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["files_moved"], 0);

        let (code, _, body) = send_req(
            &app,
            "POST",
            "/api/v1/books/variants/evaluate",
            auth,
            Some(json!({ "requested": "ebook", "available": ["epub"] })),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["satisfied"], true);
    }

    struct RssPruneMockControl {
        calls: std::sync::Mutex<Vec<bool>>,
    }

    impl RssPruneMockControl {
        fn new() -> Self {
            Self {
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl monarr_kernel::ControlPlane for RssPruneMockControl {
        async fn status_json(&self) -> monarr_core::Result<Value> {
            Ok(json!({ "status": "ok" }))
        }
        async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(
            &self,
            id: monarr_core::ModuleId,
            _enabled: bool,
        ) -> monarr_core::Result<monarr_core::ModuleDescriptor> {
            Err(monarr_core::MonarrError::ModuleNotCompiled(id))
        }
        async fn get_redacted_config(&self) -> monarr_core::Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> monarr_core::Result<Value> {
            Ok(json!({}))
        }
        async fn rss_prune_retention(&self, apply: bool) -> monarr_core::Result<Value> {
            self.calls.lock().unwrap().push(apply);
            if apply {
                Ok(json!({
                    "applied": true,
                    "eligible_count": 3,
                    "pruned_count": 2,
                    "skipped_count": 1,
                }))
            } else {
                Ok(json!({
                    "applied": false,
                    "eligible_count": 3,
                    "pruned_count": 0,
                    "candidates": [{ "feed_id": "f-1", "item_id": "i-1" }],
                }))
            }
        }
    }

    #[tokio::test]
    async fn api_rss_feeds_prune_enforces_admin_auth_defaults_to_preview_and_applies_explicitly() {
        let ctrl = Arc::new(RssPruneMockControl::new());
        let cfg = monarr_core::config::WebConfig {
            auth_token: Some(monarr_core::SecretString::new("prune-admin-tok")),
            ..Default::default()
        };
        let st = WebAppState {
            cfg,
            control: Arc::clone(&ctrl) as Arc<dyn monarr_kernel::ControlPlane>,
            mcp: None,
            events: monarr_core::EventBus::default(),
        };

        // 1. Unauthenticated request fails closed with 401.
        let unauth = api_rss_feeds_prune(
            State(st.clone()),
            None,
            None,
            HeaderMap::new(),
            Bytes::from_static(b"{}"),
        )
        .await;
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. Non-admin session principal fails closed with 403.
        let non_admin = crate::auth::AuthPrincipal {
            kind: "session".into(),
            user_id: Some("u-2".into()),
            username: "viewer".into(),
            role: "requester".into(),
            is_admin: false,
            movie_quota_limit: None,
            tv_quota_limit: None,
            raw_user: None,
        };
        let forbidden = api_rss_feeds_prune(
            State(st.clone()),
            None,
            Some(Extension(Some(non_admin))),
            HeaderMap::new(),
            Bytes::from_static(br#"{"apply":true}"#),
        )
        .await;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
        assert!(ctrl.calls.lock().unwrap().is_empty());

        // 3. Authorized admin with empty body defaults safely to apply=false (dry-run preview).
        let mut admin_headers = HeaderMap::new();
        admin_headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer prune-admin-tok".parse().unwrap(),
        );
        let preview_resp = api_rss_feeds_prune(
            State(st.clone()),
            None,
            None,
            admin_headers.clone(),
            Bytes::new(),
        )
        .await;
        assert_eq!(preview_resp.status(), StatusCode::OK);
        let preview_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(preview_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(preview_json["applied"], json!(false));
        assert_eq!(preview_json["eligible_count"], json!(3));
        assert_eq!(preview_json["pruned_count"], json!(0));

        // 4. Malformed/unknown field body rejected with 400 before invoking ControlPlane.
        let bad_resp = api_rss_feeds_prune(
            State(st.clone()),
            None,
            None,
            admin_headers.clone(),
            Bytes::from_static(br#"{"apply":true,"unexpected":1}"#),
        )
        .await;
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

        // 5. Explicit apply=true invokes ControlPlane::rss_prune_retention(true).
        let apply_resp = api_rss_feeds_prune(
            State(st),
            None,
            None,
            admin_headers,
            Bytes::from_static(br#"{"apply":true}"#),
        )
        .await;
        assert_eq!(apply_resp.status(), StatusCode::OK);
        let apply_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(apply_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(apply_json["applied"], json!(true));
        assert_eq!(apply_json["pruned_count"], json!(2));
        assert_eq!(ctrl.calls.lock().unwrap().as_slice(), &[false, true]);
    }

    #[test]
    fn import_list_preview_helpers_extract_ids_parse_formats_and_block_bad_segments() {
        assert_eq!(
            extract_imdb_ls_id("https://www.imdb.com/list/ls012345678/?view=grid"),
            Some("ls012345678".to_string())
        );
        assert_eq!(extract_imdb_ls_id("ls12"), None);
        assert!(is_safe_url_segment("top-movies"));
        assert!(!is_safe_url_segment("../admin"));
        assert!(!is_safe_url_segment("a/b"));
        assert!(!is_safe_url_segment("a?apikey=x"));
        assert!(secret_is_configured(
            &json!({"secrets": [{"key": "media.tmdb_api_key", "configured": true}]}),
            &["media.tmdb_api_key"]
        ));
        assert!(!secret_is_configured(
            &json!({"secrets": [{"key": "media.tmdb_api_key", "configured": false}]}),
            &["media.tmdb_api_key"]
        ));

        let trakt =
            br#"[{"show":{"title":"Severance","year":2022,"ids":{"tvdb":371980,"tmdb":95396}}}]"#;
        let parsed = parse_import_preview_candidates("trakt", MediaKind::Tv, trakt).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "tvdb");
        assert_eq!(parsed[0].1, "371980");
        assert_eq!(parsed[0].3, "Severance");

        let tmdb =
            br#"{"results":[{"id":693134,"title":"Dune: Part Two","release_date":"2024-03-01"}]}"#;
        let parsed = parse_import_preview_candidates("tmdb", MediaKind::Movie, tmdb).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "tmdb");
        assert_eq!(parsed[0].1, "693134");
        assert_eq!(parsed[0].4, Some(2024));

        let mdblist = br#"[{"title":"Arrival","year":2016,"tmdbid":329865,"mediatype":"movie"}]"#;
        let parsed = parse_import_preview_candidates("mdblist", MediaKind::Movie, mdblist).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].1, "329865");

        let rss = br#"<rss><channel><item><title>Sample</title><link>https://www.imdb.com/title/tt1234567/</link></item></channel></rss>"#;
        let parsed = parse_import_preview_candidates("rss", MediaKind::Movie, rss).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "imdb");
        assert_eq!(parsed[0].1, "tt1234567");

        let fake_key = "tmdb_super_secret_98765";
        let err_url = format!("error sending request for url (https://api.themoviedb.org/3/movie/popular?api_key={fake_key})");
        let redacted = sanitize_preview_err(&err_url, Some(fake_key));
        assert!(
            !redacted.contains(fake_key),
            "secret leaked in redacted error: {redacted}"
        );
        let err_echo = format!("upstream rejected token {fake_key}");
        let redacted_echo = sanitize_preview_err(&err_echo, Some(fake_key));
        assert!(
            !redacted_echo.contains(fake_key),
            "literal temp_key leaked in redacted error: {redacted_echo}"
        );
    }
}

#[cfg(test)]
mod orphan_route_tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockOrphanControl {
        ignored: Mutex<Vec<String>>,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl monarr_kernel::ControlPlane for MockOrphanControl {
        async fn status_json(&self) -> monarr_core::Result<Value> {
            Ok(json!({ "status": "ok" }))
        }
        async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(
            &self,
            id: monarr_core::ModuleId,
            _enabled: bool,
        ) -> monarr_core::Result<monarr_core::ModuleDescriptor> {
            Err(MonarrError::ModuleNotCompiled(id))
        }
        async fn get_redacted_config(&self) -> monarr_core::Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> monarr_core::Result<Value> {
            Ok(json!({}))
        }
        async fn guardian_ignore_orphan_path(&self, path: &str) -> monarr_core::Result<Value> {
            if path.contains("..") {
                return Err(MonarrError::Policy("traversal rejected".into()));
            }
            let mut list = self.ignored.lock().unwrap();
            list.push(path.to_string());
            self.calls.lock().unwrap().push(format!("ignore:{path}"));
            Ok(json!({ "ok": true, "ignored_paths": list.clone() }))
        }
        async fn guardian_unignore_orphan_path(&self, path: &str) -> monarr_core::Result<Value> {
            let mut list = self.ignored.lock().unwrap();
            list.retain(|p| p != path);
            self.calls.lock().unwrap().push(format!("unignore:{path}"));
            Ok(json!({ "ok": true, "ignored_paths": list.clone() }))
        }
        async fn guardian_purge_orphans_reviewed(
            &self,
            ids: Option<Vec<String>>,
            dry_run: bool,
            _principal: &str,
            review_digest: Option<&str>,
            policy_digest: Option<&str>,
        ) -> monarr_core::Result<Value> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("purge:{dry_run}:{ids:?}"));
            if dry_run {
                return Ok(json!({
                    "dry_run": true,
                    "purged": [],
                    "skipped": [],
                    "total_bytes": 42,
                    "files": [],
                    "review_digest": "rd-real",
                    "policy_digest": "pd-real",
                }));
            }
            if review_digest != Some("rd-real") || policy_digest != Some("pd-real") {
                return Err(MonarrError::Policy("stale review_digest".into()));
            }
            Ok(json!({
                "dry_run": false,
                "purged": ["/data/.RecycleBin/.monarr-orphans/orp-1/a.mkv"],
                "skipped": [],
                "total_bytes": 42,
            }))
        }
    }

    #[tokio::test]
    async fn orphan_ignore_unignore_and_reviewed_purge_routes_enforce_auth_and_digests() {
        let ctrl = Arc::new(MockOrphanControl::default());
        let cfg = monarr_core::config::WebConfig {
            auth_token: Some(SecretString::new("orp-tok")),
            ..Default::default()
        };
        let st = WebAppState {
            cfg,
            control: Arc::clone(&ctrl) as Arc<dyn monarr_kernel::ControlPlane>,
            mcp: None,
            events: monarr_core::EventBus::default(),
        };
        let cache = Arc::new(WebReadCache::new());
        let mut h = HeaderMap::new();
        h.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer orp-tok".parse().unwrap(),
        );

        let r_unauth = api_guardian_orphans_ignore(
            State(st.clone()),
            Extension(cache.clone()),
            HeaderMap::new(),
            Bytes::from_static(br#"{"path":"/dl/a"}"#),
        )
        .await;
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        let r_bad = api_guardian_orphans_ignore(
            State(st.clone()),
            Extension(cache.clone()),
            h.clone(),
            Bytes::from_static(br#"{"path":"/dl/../secret"}"#),
        )
        .await;
        assert_eq!(r_bad.status(), StatusCode::FORBIDDEN);

        let r_ign = api_guardian_orphans_ignore(
            State(st.clone()),
            Extension(cache.clone()),
            h.clone(),
            Bytes::from_static(br#"{"path":"/dl/a"}"#),
        )
        .await;
        assert_eq!(r_ign.status(), StatusCode::OK);

        let r_unign = api_guardian_orphans_unignore(
            State(st.clone()),
            Extension(cache.clone()),
            h.clone(),
            Bytes::from_static(br#"{"path":"/dl/a"}"#),
        )
        .await;
        assert_eq!(r_unign.status(), StatusCode::OK);

        // Dry-run preserves real review_digest and policy_digest.
        let r_pre = api_guardian_orphans_purge(
            State(st.clone()),
            Some(Extension(cache.clone())),
            None,
            h.clone(),
            Bytes::from_static(br#"{"dry_run":true,"ids":["orp-1"]}"#),
        )
        .await;
        assert_eq!(r_pre.status(), StatusCode::OK);
        let pre_j: Value = serde_json::from_slice(
            &axum::body::to_bytes(r_pre.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(pre_j["review_digest"], json!("rd-real"));
        assert_eq!(pre_j["policy_digest"], json!("pd-real"));

        // Live purge rejects missing digest and wrong digest.
        let r_miss = api_guardian_orphans_purge(
            State(st.clone()),
            Some(Extension(cache.clone())),
            None,
            h.clone(),
            Bytes::from_static(br#"{"dry_run":false}"#),
        )
        .await;
        assert_eq!(r_miss.status(), StatusCode::BAD_REQUEST);

        let r_wrong = api_guardian_orphans_purge(
            State(st.clone()),
            Some(Extension(cache.clone())),
            None,
            h.clone(),
            Bytes::from_static(
                br#"{"dry_run":false,"ids":["orp-1"],"review_digest":"bad","policy_digest":"pd-real"}"#,
            ),
        )
        .await;
        assert_eq!(r_wrong.status(), StatusCode::CONFLICT);

        let r_ok = api_guardian_orphans_purge(
            State(st),
            Some(Extension(cache)),
            None,
            h,
            Bytes::from_static(
                br#"{"dry_run":false,"ids":["orp-1"],"review_digest":"rd-real","policy_digest":"pd-real"}"#,
            ),
        )
        .await;
        assert_eq!(r_ok.status(), StatusCode::OK);
    }
}
