//! Read-only Lidarr v1 REST compatibility shim mounted under `/lidarr`
//! when `web.enable_lidarr_compat = true`.

use crate::{json_err, monarr_err_response, WebAppState};
use axum::body::Bytes;
use axum::extract::{OriginalUri, Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashSet;
use uuid::Uuid;

mod calendar;
mod catalog_ops;
mod extended;
mod history;
mod lookup;
mod missing;
mod system_ops;

const MAX_FILTER_IDS: usize = 1024;
const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

pub fn router() -> Router<WebAppState> {
    Router::new()
        .route("/ping", get(system_ops::ping).head(system_ops::ping))
        .route("/api", get(system_ops::api_versions))
        .route(
            "/feed/v1/calendar/Lidarr.ics",
            get(system_ops::calendar_ics),
        )
        .route(
            "/feed/v1/calendar/lidarr.ics",
            get(system_ops::calendar_ics),
        )
        .route(
            "/api/v1/artist",
            get(artist_list).post(catalog_ops::artist_create),
        )
        .route(
            "/api/v1/artist/editor",
            put(extended::artist_editor).delete(catalog_ops::artist_editor_delete),
        )
        .route("/api/v1/artist/lookup", get(lookup::artists))
        .route(
            "/api/v1/artist/{id}",
            get(artist_get)
                .put(catalog_ops::artist_update)
                .delete(catalog_ops::artist_delete),
        )
        .route(
            "/api/v1/album",
            get(album_list).post(catalog_ops::album_create),
        )
        .route("/api/v1/album/lookup", get(lookup::albums))
        .route("/api/v1/album/monitor", put(catalog_ops::album_monitor))
        .route(
            "/api/v1/album/{id}",
            get(album_get)
                .put(extended::album_update)
                .delete(catalog_ops::album_delete),
        )
        .route("/api/v1/albumstudio", post(catalog_ops::album_studio))
        .route("/api/v1/calendar", get(calendar::list))
        .route("/api/v1/calendar/{id}", get(calendar::detail))
        .route("/api/v1/wanted/missing", get(missing::list))
        .route("/api/v1/wanted/missing/{id}", get(missing::detail))
        .route("/api/v1/wanted/cutoff", get(extended::wanted_cutoff_list))
        .route(
            "/api/v1/wanted/cutoff/{id}",
            get(extended::wanted_cutoff_detail),
        )
        .route("/api/v1/history", get(history::list))
        .route("/api/v1/history/since", get(history::since))
        .route("/api/v1/history/artist", get(history::artist))
        .route(
            "/api/v1/history/failed/{id}",
            post(catalog_ops::history_mark_failed),
        )
        .route("/api/v1/blocklist", get(catalog_ops::blocklist_list))
        .route(
            "/api/v1/blocklist/{id}",
            delete(catalog_ops::blocklist_delete),
        )
        .route(
            "/api/v1/blocklist/bulk",
            delete(catalog_ops::blocklist_bulk_delete),
        )
        .route("/api/v1/queue", get(extended::queue_list))
        .route("/api/v1/queue/details", get(extended::queue_details))
        .route("/api/v1/queue/status", get(extended::queue_status))
        .route("/api/v1/queue/{id}", delete(extended::queue_delete))
        .route("/api/v1/queue/bulk", delete(catalog_ops::queue_bulk_delete))
        .route("/api/v1/queue/grab/{id}", post(catalog_ops::queue_grab_one))
        .route(
            "/api/v1/queue/grab/bulk",
            post(catalog_ops::queue_grab_bulk),
        )
        .route("/api/v1/track", get(track_list))
        .route("/api/v1/track/{id}", get(track_get))
        .route("/api/v1/trackfile", get(trackfile_list))
        .route(
            "/api/v1/trackfile/{id}",
            get(trackfile_get)
                .put(extended::trackfile_update)
                .delete(extended::trackfile_delete),
        )
        .route("/api/v1/trackfile/editor", put(extended::trackfile_editor))
        .route(
            "/api/v1/trackfile/bulk",
            put(extended::trackfile_bulk_update).delete(extended::trackfile_bulk_delete),
        )
        .route("/api/v1/rename", get(extended::rename_list))
        .route("/api/v1/retag", get(extended::retag_list))
        .route(
            "/api/v1/manualimport",
            get(extended::manual_import_list).post(extended::manual_import_execute),
        )
        .route(
            "/api/v1/qualityprofile",
            get(extended::quality_profile_list).post(extended::quality_profile_create),
        )
        .route(
            "/api/v1/qualityprofile/{id}",
            get(extended::quality_profile_get)
                .put(extended::quality_profile_update)
                .delete(extended::quality_profile_delete),
        )
        .route(
            "/api/v1/qualityprofile/schema",
            get(catalog_ops::quality_profile_schema),
        )
        .route(
            "/api/v1/metadataprofile",
            get(extended::metadata_profile_list).post(catalog_ops::metadata_profile_create),
        )
        .route(
            "/api/v1/metadataprofile/{id}",
            get(extended::metadata_profile_get)
                .put(catalog_ops::metadata_profile_update)
                .delete(catalog_ops::metadata_profile_delete),
        )
        .route(
            "/api/v1/metadataprofile/schema",
            get(catalog_ops::metadata_profile_schema),
        )
        .route(
            "/api/v1/releaseprofile",
            get(extended::release_profile_list).post(extended::release_profile_create),
        )
        .route(
            "/api/v1/releaseprofile/{id}",
            get(extended::release_profile_get)
                .put(extended::release_profile_update)
                .delete(extended::release_profile_delete),
        )
        .route(
            "/api/v1/customformat",
            get(catalog_ops::custom_format_list).post(catalog_ops::custom_format_create),
        )
        .route(
            "/api/v1/customformat/{id}",
            get(catalog_ops::custom_format_get)
                .put(catalog_ops::custom_format_update)
                .delete(catalog_ops::custom_format_delete),
        )
        .route(
            "/api/v1/customformat/bulk",
            put(catalog_ops::custom_format_bulk_update)
                .delete(catalog_ops::custom_format_bulk_delete),
        )
        .route(
            "/api/v1/customformat/schema",
            get(catalog_ops::custom_format_schema),
        )
        .route(
            "/api/v1/autotagging",
            get(catalog_ops::autotagging_list).post(catalog_ops::autotagging_create),
        )
        .route(
            "/api/v1/autotagging/{id}",
            get(catalog_ops::autotagging_get)
                .put(catalog_ops::autotagging_update)
                .delete(catalog_ops::autotagging_delete),
        )
        .route(
            "/api/v1/autotagging/schema",
            get(catalog_ops::autotagging_schema),
        )
        .route(
            "/api/v1/customfilter",
            get(catalog_ops::custom_filter_list).post(catalog_ops::custom_filter_create),
        )
        .route(
            "/api/v1/customfilter/{id}",
            get(catalog_ops::custom_filter_get)
                .put(catalog_ops::custom_filter_update)
                .delete(catalog_ops::custom_filter_delete),
        )
        .route(
            "/api/v1/delayprofile",
            get(catalog_ops::delay_profile_list).post(catalog_ops::delay_profile_create),
        )
        .route(
            "/api/v1/delayprofile/{id}",
            get(catalog_ops::delay_profile_get)
                .put(catalog_ops::delay_profile_update)
                .delete(catalog_ops::delay_profile_delete),
        )
        .route(
            "/api/v1/delayprofile/reorder/{id}",
            put(catalog_ops::delay_profile_reorder),
        )
        .route(
            "/api/v1/qualitydefinition",
            get(catalog_ops::quality_definition_list),
        )
        .route(
            "/api/v1/qualitydefinition/{id}",
            get(catalog_ops::quality_definition_get).put(catalog_ops::quality_definition_update),
        )
        .route(
            "/api/v1/qualitydefinition/update",
            put(catalog_ops::quality_definition_bulk_update),
        )
        .route(
            "/api/v1/qualitydefinition/limits",
            get(catalog_ops::quality_definition_limits),
        )
        .route(
            "/api/v1/rootfolder",
            get(extended::root_folder_list).post(catalog_ops::root_folder_create),
        )
        .route(
            "/api/v1/rootfolder/{id}",
            get(extended::root_folder_get)
                .put(catalog_ops::root_folder_update)
                .delete(catalog_ops::root_folder_delete),
        )
        .route(
            "/api/v1/importlistexclusion",
            get(catalog_ops::import_list_exclusion_list)
                .post(catalog_ops::import_list_exclusion_create),
        )
        .route(
            "/api/v1/importlistexclusion/{id}",
            get(catalog_ops::import_list_exclusion_get)
                .put(catalog_ops::import_list_exclusion_update)
                .delete(catalog_ops::import_list_exclusion_delete),
        )
        .route(
            "/api/v1/remotepathmapping",
            get(catalog_ops::remote_path_mapping_list)
                .post(catalog_ops::remote_path_mapping_create),
        )
        .route(
            "/api/v1/remotepathmapping/{id}",
            get(catalog_ops::remote_path_mapping_get)
                .put(catalog_ops::remote_path_mapping_update)
                .delete(catalog_ops::remote_path_mapping_delete),
        )
        .route(
            "/api/v1/release",
            get(catalog_ops::release_list).post(catalog_ops::release_grab),
        )
        .route("/api/v1/release/push", post(catalog_ops::release_push))
        .route("/api/v1/search", get(catalog_ops::search_music))
        .route(
            "/api/v1/importlist",
            get(system_ops::import_list_list).post(system_ops::import_list_create),
        )
        .route(
            "/api/v1/importlist/{id}",
            get(system_ops::import_list_get)
                .put(system_ops::import_list_update)
                .delete(system_ops::import_list_delete),
        )
        .route(
            "/api/v1/importlist/bulk",
            put(system_ops::import_list_bulk_update).delete(system_ops::import_list_bulk_delete),
        )
        .route(
            "/api/v1/importlist/schema",
            get(system_ops::import_list_schema),
        )
        .route(
            "/api/v1/importlist/test",
            post(system_ops::import_list_test),
        )
        .route(
            "/api/v1/importlist/testall",
            post(system_ops::import_list_testall),
        )
        .route(
            "/api/v1/importlist/action/{name}",
            post(system_ops::import_list_action),
        )
        .route(
            "/api/v1/indexer",
            get(system_ops::indexer_list).post(system_ops::indexer_create),
        )
        .route(
            "/api/v1/indexer/{id}",
            get(system_ops::indexer_get)
                .put(system_ops::indexer_update)
                .delete(system_ops::indexer_delete),
        )
        .route(
            "/api/v1/indexer/bulk",
            put(system_ops::indexer_bulk_update).delete(system_ops::indexer_bulk_delete),
        )
        .route("/api/v1/indexer/schema", get(system_ops::indexer_schema))
        .route("/api/v1/indexer/test", post(system_ops::indexer_test))
        .route("/api/v1/indexer/testall", post(system_ops::indexer_testall))
        .route(
            "/api/v1/indexer/action/{name}",
            post(system_ops::indexer_action),
        )
        .route("/api/v1/indexerflag", get(system_ops::indexer_flag_list))
        .route(
            "/api/v1/downloadclient",
            get(system_ops::download_client_list).post(system_ops::download_client_create),
        )
        .route(
            "/api/v1/downloadclient/{id}",
            get(system_ops::download_client_get)
                .put(system_ops::download_client_update)
                .delete(system_ops::download_client_delete),
        )
        .route(
            "/api/v1/downloadclient/bulk",
            put(system_ops::download_client_bulk_update)
                .delete(system_ops::download_client_bulk_delete),
        )
        .route(
            "/api/v1/downloadclient/schema",
            get(system_ops::download_client_schema),
        )
        .route(
            "/api/v1/downloadclient/test",
            post(system_ops::download_client_test),
        )
        .route(
            "/api/v1/downloadclient/testall",
            post(system_ops::download_client_testall),
        )
        .route(
            "/api/v1/downloadclient/action/{name}",
            post(system_ops::download_client_action),
        )
        .route(
            "/api/v1/notification",
            get(system_ops::notification_list).post(system_ops::notification_create),
        )
        .route(
            "/api/v1/notification/{id}",
            get(system_ops::notification_get)
                .put(system_ops::notification_update)
                .delete(system_ops::notification_delete),
        )
        .route(
            "/api/v1/notification/schema",
            get(system_ops::notification_schema),
        )
        .route(
            "/api/v1/notification/test",
            post(system_ops::notification_test),
        )
        .route(
            "/api/v1/notification/testall",
            post(system_ops::notification_testall),
        )
        .route(
            "/api/v1/notification/action/{name}",
            post(system_ops::notification_action),
        )
        .route(
            "/api/v1/metadata",
            get(system_ops::metadata_list).post(system_ops::metadata_create),
        )
        .route(
            "/api/v1/metadata/{id}",
            get(system_ops::metadata_get)
                .put(system_ops::metadata_update)
                .delete(system_ops::metadata_delete),
        )
        .route("/api/v1/metadata/schema", get(system_ops::metadata_schema))
        .route("/api/v1/metadata/test", post(system_ops::metadata_test))
        .route(
            "/api/v1/metadata/testall",
            post(system_ops::metadata_testall),
        )
        .route(
            "/api/v1/metadata/action/{name}",
            post(system_ops::metadata_action),
        )
        .route("/api/v1/filesystem", get(system_ops::filesystem_browse))
        .route("/api/v1/filesystem/type", get(system_ops::filesystem_type))
        .route(
            "/api/v1/filesystem/mediafiles",
            get(system_ops::filesystem_mediafiles),
        )
        .route("/api/v1/log", get(system_ops::log_list))
        .route("/api/v1/log/file", get(system_ops::log_files_list))
        .route(
            "/api/v1/log/file/{filename}",
            get(system_ops::log_file_read),
        )
        .route("/api/v1/log/file/update", get(system_ops::log_files_list))
        .route(
            "/api/v1/log/file/update/{filename}",
            get(system_ops::log_file_read),
        )
        .route("/api/v1/config/host", get(system_ops::config_host_get))
        .route(
            "/api/v1/config/host/{id}",
            get(system_ops::config_host_get_id).put(system_ops::config_host_put_id),
        )
        .route("/api/v1/config/naming", get(system_ops::config_naming_get))
        .route(
            "/api/v1/config/naming/{id}",
            get(system_ops::config_naming_get_id).put(system_ops::config_naming_put_id),
        )
        .route(
            "/api/v1/config/naming/examples",
            get(system_ops::config_naming_examples),
        )
        .route(
            "/api/v1/config/mediamanagement",
            get(system_ops::config_mediamanagement_get),
        )
        .route(
            "/api/v1/config/mediamanagement/{id}",
            get(system_ops::config_mediamanagement_get_id)
                .put(system_ops::config_mediamanagement_put_id),
        )
        .route(
            "/api/v1/config/metadata",
            get(system_ops::config_metadata_get),
        )
        .route(
            "/api/v1/config/metadata/{id}",
            get(system_ops::config_metadata_get_id).put(system_ops::config_metadata_put_id),
        )
        .route(
            "/api/v1/config/metadataprovider",
            get(system_ops::config_metadataprovider_get),
        )
        .route(
            "/api/v1/config/metadataprovider/{id}",
            get(system_ops::config_metadataprovider_get_id)
                .put(system_ops::config_metadataprovider_put_id),
        )
        .route(
            "/api/v1/config/downloadclient",
            get(system_ops::config_downloadclient_get),
        )
        .route(
            "/api/v1/config/downloadclient/{id}",
            get(system_ops::config_downloadclient_get_id)
                .put(system_ops::config_downloadclient_put_id),
        )
        .route(
            "/api/v1/config/indexer",
            get(system_ops::config_indexer_get),
        )
        .route(
            "/api/v1/config/indexer/{id}",
            get(system_ops::config_indexer_get_id).put(system_ops::config_indexer_put_id),
        )
        .route(
            "/api/v1/config/importlist",
            get(system_ops::config_importlist_get),
        )
        .route(
            "/api/v1/config/importlist/{id}",
            get(system_ops::config_importlist_get_id).put(system_ops::config_importlist_put_id),
        )
        .route("/api/v1/config/ui", get(system_ops::config_ui_get))
        .route(
            "/api/v1/config/ui/{id}",
            get(system_ops::config_ui_get_id).put(system_ops::config_ui_put_id),
        )
        .route("/api/v1/system/status", get(system_ops::system_status))
        .route("/api/v1/system/task", get(system_ops::system_task_list))
        .route("/api/v1/system/task/{id}", get(system_ops::system_task_get))
        .route("/api/v1/system/backup", get(system_ops::system_backup_list))
        .route(
            "/api/v1/system/backup/{id}",
            delete(system_ops::system_backup_delete),
        )
        .route("/api/v1/system/routes", get(system_ops::system_routes))
        .route(
            "/api/v1/system/routes/duplicate",
            get(system_ops::system_routes_duplicate),
        )
        .route("/api/v1/health", get(system_ops::health_list))
        .route("/api/v1/diskspace", get(system_ops::diskspace_list))
        .route("/api/v1/language", get(system_ops::language_list))
        .route("/api/v1/language/{id}", get(system_ops::language_get))
        .route(
            "/api/v1/localization",
            get(system_ops::localization_strings),
        )
        .route("/api/v1/parse", get(system_ops::parse_music_title))
        .route("/api/v1/update", get(system_ops::update_list))
        .route(
            "/api/v1/mediacover/{artistId}/{filename}",
            get(system_ops::mediacover_artist_flat),
        )
        .route(
            "/api/v1/mediacover/artist/{artistId}/{filename}",
            get(system_ops::mediacover_artist),
        )
        .route(
            "/api/v1/mediacover/album/{albumId}/{filename}",
            get(system_ops::mediacover_album),
        )
        .route(
            "/api/v1/tag",
            get(extended::tag_list).post(extended::tag_create),
        )
        .route(
            "/api/v1/tag/{id}",
            get(extended::tag_get)
                .put(extended::tag_update)
                .delete(extended::tag_delete),
        )
        .route("/api/v1/tag/detail", get(extended::tag_detail_list))
        .route("/api/v1/tag/detail/{id}", get(extended::tag_detail_get))
        .route("/api/v1/command", get(command_list).post(command_execute))
        .route(
            "/api/v1/command/{id}",
            get(command_get).delete(catalog_ops::command_delete),
        )
}

fn parse_positive_i32_exact(raw: &str, label: &str) -> Result<u64, Response> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label} '{raw}': expected positive int32"),
        ));
    }
    let parsed = raw.parse::<i32>().map_err(|_| {
        json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label} '{raw}': expected positive int32"),
        )
    })?;
    if parsed <= 0 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label} '{raw}': expected positive int32"),
        ));
    }
    Ok(parsed as u64)
}

fn parse_bool_exact(raw: &str, label: &str) -> Result<bool, Response> {
    if raw.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if raw.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label} '{raw}': expected boolean"),
        ))
    }
}

fn parse_id_array_value(
    set: &mut Option<HashSet<u64>>,
    raw: &str,
    label: &str,
) -> Result<(), Response> {
    if raw.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: empty ID value"),
        ));
    }
    let target = set.get_or_insert_with(HashSet::new);
    for part in raw.split(',') {
        let id = parse_positive_i32_exact(part, label)?;
        if target.len() >= MAX_FILTER_IDS && !target.contains(&id) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("too many {label} values (max {MAX_FILTER_IDS})"),
            ));
        }
        target.insert(id);
    }
    Ok(())
}

fn reject_duplicate_param<T>(slot: &Option<T>, label: &str) -> Result<(), Response> {
    if slot.is_some() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("duplicate query parameter '{label}'"),
        ));
    }
    Ok(())
}

fn reject_detail_query(uri: &OriginalUri) -> Result<(), Response> {
    if let Some(q) = uri.0.query() {
        if !q.is_empty() {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "query parameters are not supported on detail endpoints",
            ));
        }
    }
    Ok(())
}

fn take_snapshot_array(snapshot: &mut Value, key: &str) -> Result<Vec<Value>, Response> {
    snapshot
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .ok_or_else(|| {
            json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("invalid music catalog snapshot: missing '{key}' array"),
            )
        })
}

fn strip_internal_track_fields(track: &mut Value) {
    if let Some(obj) = track.as_object_mut() {
        obj.remove("albumReleaseId");
    }
}

async fn artist_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let mut mb_id: Option<Uuid> = None;
    for (k, v) in url::form_urlencoded::parse(uri.0.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "mbId" => {
                if let Err(resp) = reject_duplicate_param(&mb_id, "mbId") {
                    return resp;
                }
                let trimmed = v.trim();
                let parsed = match Uuid::parse_str(trimmed) {
                    Ok(u) => u,
                    Err(_) => {
                        return json_err(
                            StatusCode::BAD_REQUEST,
                            format!("invalid mbId '{trimmed}': expected UUID"),
                        );
                    }
                };
                mb_id = Some(parsed);
            }
            other => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported query parameter '{other}'"),
                );
            }
        }
    }

    let mut snapshot = match st.control.music_catalog_snapshot(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let mut artists = match take_snapshot_array(&mut snapshot, "artists") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Some(target_mb_id) = mb_id {
        artists.retain(|a| {
            a.get("mbId")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s.trim()).ok())
                == Some(target_mb_id)
        });
    }
    Json(artists).into_response()
}

async fn artist_get(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let mut snapshot = match st.control.music_catalog_snapshot(Some(id)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let artists = match take_snapshot_array(&mut snapshot, "artists") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match artists
        .into_iter()
        .find(|a| a.get("id").and_then(Value::as_u64) == Some(id))
    {
        Some(artist) => Json(artist).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("artist {id} not found")),
    }
}

async fn album_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let mut artist_id: Option<u64> = None;
    let mut album_ids: Option<HashSet<u64>> = None;
    let mut foreign_album_id: Option<String> = None;
    let mut include_all_artist_albums: Option<bool> = None;

    for (k, v) in url::form_urlencoded::parse(uri.0.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "artistId" => {
                if let Err(resp) = reject_duplicate_param(&artist_id, "artistId") {
                    return resp;
                }
                match parse_positive_i32_exact(&v, "artistId") {
                    Ok(id) => artist_id = Some(id),
                    Err(resp) => return resp,
                }
            }
            "albumIds" => {
                if let Err(resp) = parse_id_array_value(&mut album_ids, &v, "albumIds") {
                    return resp;
                }
            }
            "foreignAlbumId" => {
                if let Err(resp) = reject_duplicate_param(&foreign_album_id, "foreignAlbumId") {
                    return resp;
                }
                if v.trim().is_empty() {
                    return json_err(
                        StatusCode::BAD_REQUEST,
                        "invalid foreignAlbumId: must be non-empty",
                    );
                }
                foreign_album_id = Some(v.into_owned());
            }
            "includeAllArtistAlbums" => {
                if let Err(resp) =
                    reject_duplicate_param(&include_all_artist_albums, "includeAllArtistAlbums")
                {
                    return resp;
                }
                match parse_bool_exact(&v, "includeAllArtistAlbums") {
                    Ok(b) => include_all_artist_albums = Some(b),
                    Err(resp) => return resp,
                }
            }
            other => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported query parameter '{other}'"),
                );
            }
        }
    }

    let selector_count = usize::from(artist_id.is_some())
        + usize::from(album_ids.is_some())
        + usize::from(foreign_album_id.is_some());
    if selector_count > 1 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "unsupported filter combination: specify at most one of artistId, albumIds, or foreignAlbumId",
        );
    }
    if include_all_artist_albums == Some(true) && artist_id.is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "unsupported filter combination: includeAllArtistAlbums=true requires artistId",
        );
    }

    let mut snapshot = match st.control.music_catalog_snapshot(artist_id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let mut albums = match take_snapshot_array(&mut snapshot, "albums") {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    if let Some(target_artist_id) = artist_id {
        albums.retain(|a| a.get("artistId").and_then(Value::as_u64) == Some(target_artist_id));
    } else if let Some(ref ids) = album_ids {
        albums.retain(|a| {
            a.get("id")
                .and_then(Value::as_u64)
                .is_some_and(|id| ids.contains(&id))
        });
    } else if let Some(ref fid) = foreign_album_id {
        albums.retain(|a| a.get("foreignAlbumId").and_then(Value::as_str) == Some(fid.as_str()));
    }

    Json(albums).into_response()
}

async fn album_get(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let mut snapshot = match st.control.music_catalog_snapshot(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let albums = match take_snapshot_array(&mut snapshot, "albums") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match albums
        .into_iter()
        .find(|a| a.get("id").and_then(Value::as_u64) == Some(id))
    {
        Some(album) => Json(album).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("album {id} not found")),
    }
}

async fn track_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let mut artist_id: Option<u64> = None;
    let mut album_id: Option<u64> = None;
    let mut album_release_id: Option<u64> = None;
    let mut track_ids: Option<HashSet<u64>> = None;

    for (k, v) in url::form_urlencoded::parse(uri.0.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "artistId" => {
                if let Err(resp) = reject_duplicate_param(&artist_id, "artistId") {
                    return resp;
                }
                match parse_positive_i32_exact(&v, "artistId") {
                    Ok(id) => artist_id = Some(id),
                    Err(resp) => return resp,
                }
            }
            "albumId" => {
                if let Err(resp) = reject_duplicate_param(&album_id, "albumId") {
                    return resp;
                }
                match parse_positive_i32_exact(&v, "albumId") {
                    Ok(id) => album_id = Some(id),
                    Err(resp) => return resp,
                }
            }
            "albumReleaseId" => {
                if let Err(resp) = reject_duplicate_param(&album_release_id, "albumReleaseId") {
                    return resp;
                }
                match parse_positive_i32_exact(&v, "albumReleaseId") {
                    Ok(id) => album_release_id = Some(id),
                    Err(resp) => return resp,
                }
            }
            "trackIds" => {
                if let Err(resp) = parse_id_array_value(&mut track_ids, &v, "trackIds") {
                    return resp;
                }
            }
            other => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported query parameter '{other}'"),
                );
            }
        }
    }

    if track_ids.is_some()
        && (artist_id.is_some() || album_id.is_some() || album_release_id.is_some())
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "unsupported filter combination: trackIds cannot be combined with artistId, albumId, or albumReleaseId",
        );
    }

    let mut snapshot = match st.control.music_catalog_snapshot(artist_id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let mut tracks = match take_snapshot_array(&mut snapshot, "tracks") {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    tracks.retain(|t| {
        if let Some(target) = artist_id {
            if t.get("artistId").and_then(Value::as_u64) != Some(target) {
                return false;
            }
        }
        if let Some(target) = album_id {
            if t.get("albumId").and_then(Value::as_u64) != Some(target) {
                return false;
            }
        }
        if let Some(target) = album_release_id {
            if t.get("albumReleaseId").and_then(Value::as_u64) != Some(target) {
                return false;
            }
        }
        if let Some(ref ids) = track_ids {
            if !t
                .get("id")
                .and_then(Value::as_u64)
                .is_some_and(|id| ids.contains(&id))
            {
                return false;
            }
        }
        true
    });

    for t in &mut tracks {
        strip_internal_track_fields(t);
    }

    Json(tracks).into_response()
}

async fn track_get(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let mut snapshot = match st.control.music_catalog_snapshot(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let tracks = match take_snapshot_array(&mut snapshot, "tracks") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match tracks
        .into_iter()
        .find(|t| t.get("id").and_then(Value::as_u64) == Some(id))
    {
        Some(mut track) => {
            strip_internal_track_fields(&mut track);
            Json(track).into_response()
        }
        None => json_err(StatusCode::NOT_FOUND, format!("track {id} not found")),
    }
}

async fn trackfile_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let mut artist_id: Option<u64> = None;
    let mut track_file_ids: Option<HashSet<u64>> = None;
    let mut album_ids: Option<HashSet<u64>> = None;
    let mut unmapped: Option<bool> = None;

    for (k, v) in url::form_urlencoded::parse(uri.0.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "artistId" => {
                if let Err(resp) = reject_duplicate_param(&artist_id, "artistId") {
                    return resp;
                }
                match parse_positive_i32_exact(&v, "artistId") {
                    Ok(id) => artist_id = Some(id),
                    Err(resp) => return resp,
                }
            }
            "trackFileIds" => {
                if let Err(resp) = parse_id_array_value(&mut track_file_ids, &v, "trackFileIds") {
                    return resp;
                }
            }
            "albumId" => {
                if let Err(resp) = parse_id_array_value(&mut album_ids, &v, "albumId") {
                    return resp;
                }
            }
            "unmapped" => {
                if let Err(resp) = reject_duplicate_param(&unmapped, "unmapped") {
                    return resp;
                }
                match parse_bool_exact(&v, "unmapped") {
                    Ok(b) => unmapped = Some(b),
                    Err(resp) => return resp,
                }
            }
            other => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported query parameter '{other}'"),
                );
            }
        }
    }

    if track_file_ids.is_some()
        && (artist_id.is_some() || album_ids.is_some() || unmapped.is_some())
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "unsupported filter combination: trackFileIds cannot be combined with artistId, albumId, or unmapped",
        );
    }
    if unmapped == Some(true) && (artist_id.is_some() || album_ids.is_some()) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "unsupported filter combination: unmapped=true cannot be combined with artistId or albumId",
        );
    }

    let mut snapshot = match st.control.music_catalog_snapshot(artist_id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let mut track_files = match take_snapshot_array(&mut snapshot, "trackFiles") {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    track_files.retain(|tf| {
        if let Some(target) = artist_id {
            if tf.get("artistId").and_then(Value::as_u64) != Some(target) {
                return false;
            }
        }
        if let Some(ref ids) = album_ids {
            if !tf
                .get("albumId")
                .and_then(Value::as_u64)
                .is_some_and(|id| ids.contains(&id))
            {
                return false;
            }
        }
        if let Some(ref ids) = track_file_ids {
            if !tf
                .get("id")
                .and_then(Value::as_u64)
                .is_some_and(|id| ids.contains(&id))
            {
                return false;
            }
        }
        if let Some(want_unmapped) = unmapped {
            let is_unmapped = tf.get("albumId").and_then(Value::as_u64).unwrap_or(0) == 0;
            if is_unmapped != want_unmapped {
                return false;
            }
        }
        true
    });

    Json(track_files).into_response()
}

async fn trackfile_get(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let mut snapshot = match st.control.music_catalog_snapshot(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let track_files = match take_snapshot_array(&mut snapshot, "trackFiles") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match track_files
        .into_iter()
        .find(|tf| tf.get("id").and_then(Value::as_u64) == Some(id))
    {
        Some(tf) => Json(tf).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("trackfile {id} not found")),
    }
}

struct ParsedRescanCommand {
    artist_id: u64,
    folder: Option<String>,
}

fn reject_command_query(uri: &OriginalUri) -> Result<(), Response> {
    if let Some(q) = uri.0.query().filter(|q| !q.is_empty()) {
        if let Some((other, _)) = url::form_urlencoded::parse(q.as_bytes()).next() {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("unsupported query parameter '{other}'"),
            ));
        }
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "query parameters are not supported on command endpoints",
        ));
    }
    Ok(())
}

fn parse_idempotency_key(headers: &HeaderMap) -> Result<Option<String>, Response> {
    let mut values = headers.get_all("idempotency-key").iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "duplicate Idempotency-Key header",
        ));
    }
    let raw = first.to_str().map_err(|_| {
        json_err(
            StatusCode::BAD_REQUEST,
            "invalid Idempotency-Key header: must be 1-128 printable ASCII characters with no whitespace",
        )
    })?;
    if raw.is_empty()
        || raw.len() > MAX_IDEMPOTENCY_KEY_LEN
        || !raw.bytes().all(|b| (0x21..=0x7E).contains(&b))
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid Idempotency-Key header: must be 1-128 printable ASCII characters with no whitespace",
        ));
    }
    Ok(Some(raw.to_string()))
}

fn parse_positive_i32_json(val: &Value, label: &str) -> Result<u64, Response> {
    let Some(n) = val.as_i64() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: expected positive int32"),
        ));
    };
    if !(1..=i64::from(i32::MAX)).contains(&n) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: expected positive int32"),
        ));
    }
    Ok(n as u64)
}

fn parse_rescan_command_body(raw: &[u8]) -> Result<ParsedRescanCommand, Response> {
    if raw.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        ));
    }
    let val: Value = serde_json::from_slice(raw)
        .map_err(|e| json_err(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")))?;
    let Some(obj) = val.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        ));
    };

    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "name" | "artistIds" | "folders" | "filter" | "addNewArtists"
        ) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("unsupported command field '{key}'"),
            ));
        }
    }

    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| json_err(StatusCode::BAD_REQUEST, "missing or invalid command 'name'"))?;
    if name != "RescanFolders" {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "unsupported command: only 'RescanFolders' is supported",
        ));
    }

    let artist_ids = obj
        .get("artistIds")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "missing or invalid 'artistIds': expected single-element positive int32 array",
            )
        })?;
    if artist_ids.len() != 1 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid 'artistIds': expected exactly one artist ID",
        ));
    }
    let artist_id = parse_positive_i32_json(&artist_ids[0], "artistIds[0]")?;

    let folder = if let Some(folders_val) = obj.get("folders") {
        let arr = folders_val.as_array().ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'folders': expected single-element string array",
            )
        })?;
        if arr.len() != 1 {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'folders': expected exactly one folder path",
            ));
        }
        let path_str = arr[0].as_str().ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'folders[0]': expected non-empty string",
            )
        })?;
        if path_str.is_empty() {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'folders[0]': expected non-empty string",
            ));
        }
        Some(path_str.to_string())
    } else {
        None
    };

    if let Some(filter_val) = obj.get("filter") {
        let Some(filter_str) = filter_val.as_str() else {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'filter': only 'known' is supported",
            ));
        };
        if filter_str != "known" {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "unsupported 'filter': only 'known' is supported",
            ));
        }
    }

    if let Some(add_new_val) = obj.get("addNewArtists") {
        if add_new_val.as_bool() != Some(false) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "unsupported 'addNewArtists': must be false if present",
            ));
        }
    }

    Ok(ParsedRescanCommand { artist_id, folder })
}

async fn command_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_command_query(&uri) {
        return resp;
    }
    match st.control.lidarr_command_list().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn command_get(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match st.control.lidarr_command_get(id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn command_execute(
    State(st): State<WebAppState>,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = reject_command_query(&uri) {
        return resp;
    }
    let idempotency_key = match parse_idempotency_key(&headers) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    let parsed = match parse_rescan_command_body(&body) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    if let Some(ref requested_folder) = parsed.folder {
        let mut snapshot = match st
            .control
            .music_catalog_snapshot(Some(parsed.artist_id))
            .await
        {
            Ok(v) => v,
            Err(e) => return monarr_err_response(&e),
        };
        let artists = match take_snapshot_array(&mut snapshot, "artists") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let Some(artist) = artists
            .into_iter()
            .find(|a| a.get("id").and_then(Value::as_u64) == Some(parsed.artist_id))
        else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("artist {} not found", parsed.artist_id),
            );
        };
        let projected_path = artist.get("path").and_then(Value::as_str);
        if projected_path != Some(requested_folder.as_str()) {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'folders[0]': must exactly match projected artist path",
            );
        }
    }

    let canonical_body = match parsed.folder {
        Some(folder) => json!({
            "name": "RescanFolders",
            "artistIds": [parsed.artist_id],
            "folders": [folder],
        }),
        None => json!({
            "name": "RescanFolders",
            "artistIds": [parsed.artist_id],
        }),
    };
    match st
        .control
        .lidarr_command_execute(canonical_body, idempotency_key)
        .await
    {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod command_tests {
    use super::{
        parse_idempotency_key, parse_rescan_command_body, reject_command_query,
        MAX_IDEMPOTENCY_KEY_LEN,
    };
    use axum::extract::OriginalUri;
    use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};

    #[test]
    fn idempotency_key_validation_bounds_and_no_echo() {
        let headers = HeaderMap::new();
        assert_eq!(parse_idempotency_key(&headers).unwrap(), None);

        let mut ok_headers = HeaderMap::new();
        let max_key = "a".repeat(MAX_IDEMPOTENCY_KEY_LEN);
        ok_headers.insert("idempotency-key", HeaderValue::from_str(&max_key).unwrap());
        assert_eq!(
            parse_idempotency_key(&ok_headers).unwrap().as_deref(),
            Some(max_key.as_str())
        );

        for bad in [
            "",
            "has space",
            "has\ttab",
            &"b".repeat(MAX_IDEMPOTENCY_KEY_LEN + 1),
        ] {
            let mut h = HeaderMap::new();
            if let Ok(hv) = HeaderValue::from_str(bad) {
                h.insert("idempotency-key", hv);
                let resp = parse_idempotency_key(&h).err().unwrap();
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            }
        }

        let mut dup = HeaderMap::new();
        dup.append("idempotency-key", HeaderValue::from_static("k1"));
        dup.append("idempotency-key", HeaderValue::from_static("k2"));
        let dup_resp = parse_idempotency_key(&dup).err().unwrap();
        assert_eq!(dup_resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn rescan_command_body_validation_enforces_strict_contract() {
        let ok = parse_rescan_command_body(br#"{"name":"RescanFolders","artistIds":[10]}"#)
            .ok()
            .unwrap();
        assert_eq!(ok.artist_id, 10);
        assert_eq!(ok.folder, None);

        let ok_full = parse_rescan_command_body(
            br#"{"name":"RescanFolders","artistIds":[10],"folders":["/music/Boards of Canada"],"filter":"known","addNewArtists":false}"#,
        )
        .ok()
        .unwrap();
        assert_eq!(ok_full.artist_id, 10);
        assert_eq!(ok_full.folder.as_deref(), Some("/music/Boards of Canada"));

        for bad in [
            b"".as_slice(),
            b"[]",
            br#"{"name":"RescanArtist","artistIds":[10]}"#,
            br#"{"name":"RescanFolders","artistIds":[]}"#,
            br#"{"name":"RescanFolders","artistIds":[10,20]}"#,
            br#"{"name":"RescanFolders","artistIds":[0]}"#,
            br#"{"name":"RescanFolders","artistIds":[-1]}"#,
            br#"{"name":"RescanFolders","artistIds":[2147483648]}"#,
            br#"{"name":"RescanFolders","artistIds":[10],"unknown":1}"#,
            br#"{"name":"RescanFolders","artistIds":[10],"folders":[]}"#,
            br#"{"name":"RescanFolders","artistIds":[10],"folders":["/a","/b"]}"#,
            br#"{"name":"RescanFolders","artistIds":[10],"folders":[""]}"#,
            br#"{"name":"RescanFolders","artistIds":[10],"filter":"all"}"#,
            br#"{"name":"RescanFolders","artistIds":[10],"addNewArtists":true}"#,
        ] {
            let err = parse_rescan_command_body(bad).err().unwrap();
            assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn command_query_rejects_unsupported_parameters() {
        let ok_uri = OriginalUri("/lidarr/api/v1/command".parse::<Uri>().unwrap());
        assert!(reject_command_query(&ok_uri).is_ok());

        let bad_uri = OriginalUri("/lidarr/api/v1/command?foo=bar".parse::<Uri>().unwrap());
        let resp = reject_command_query(&bad_uri).err().unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}
