//! Temporary, isolated Radarr v3/v5 REST compatibility shim mounted under `/radarr`
//! when `web.enable_radarr_compat = true`.

use crate::arr_compat::{
    self, check_arr_auth, derive_authentication_mode, derive_url_base, normalize_paging,
    paginate_arr_response, parse_csv_u64, unauth_response, ApiKeyQuery, ArrCompatDomain,
    ManualImportQuery, PagingQuery, QueueDetailsQuery,
};
use crate::{
    bytes_json_response, check_auth, json_err, monarr_err_response, EffectiveWebConfig,
    WebAppState, WebReadCache,
};
use axum::body::Bytes;
use axum::extract::{Extension, OriginalUri, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use monarr_core::{
    redact_url_secrets, secret::redact_json_secrets, DeletePolicy, MediaKind, TransferAction,
    TransferState,
};
use monarr_scoring::{
    calculate_matching_custom_formats, canonical_title_matches, parse_movie_title,
    ArrQualityProfile, CustomFormatInput, IndexerFlags, QualityModifier, QualitySource,
    ReleaseType,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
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
    unmonitored: Option<bool>,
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

#[derive(Debug, Default, Deserialize)]
struct ParseQuery {
    title: Option<String>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ReorderQuery {
    after: Option<u64>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct FilesystemQuery {
    path: Option<String>,
    #[serde(rename = "includeFiles")]
    include_files: Option<bool>,
    #[serde(rename = "allowFoldersWithoutTrailingSlashes")]
    allow_folders_without_trailing_slashes: Option<bool>,
    apikey: Option<String>,
}

pub fn router() -> Router<WebAppState> {
    Router::new()
        .route("/ping", get(ping).head(ping))
        .route("/api", get(api_versions))
        .route("/api/system/status", get(system_status))
        .route("/api/v3/system/status", get(system_status))
        .route("/feed/v3/calendar/Radarr.ics", get(radarr_calendar_ics))
        .route("/feed/v3/calendar/radarr.ics", get(radarr_calendar_ics))
        .route("/api/v3/system/backup", get(system_backup_list))
        .route("/api/v3/system/task", get(system_tasks_list))
        .route("/api/v3/system/task/{id}", get(system_task_get))
        .route("/api/v3/system/routes", get(system_routes_list))
        .route(
            "/api/v3/system/routes/duplicate",
            get(system_routes_duplicate),
        )
        .route(
            "/api/v3/config/naming",
            get(config_naming_get).put(config_naming_put),
        )
        .route(
            "/api/v3/config/naming/examples",
            get(config_naming_examples),
        )
        .route(
            "/api/v3/config/naming/{id}",
            get(config_naming_get_by_id).put(config_naming_put_by_id),
        )
        .route("/api/v3/config/host", get(config_host_get))
        .route(
            "/api/v3/config/host/{id}",
            get(config_host_get_by_id).put(config_host_put),
        )
        .route(
            "/api/v3/config/mediamanagement",
            get(config_mediamanagement_get),
        )
        .route(
            "/api/v3/config/mediaManagement",
            get(config_mediamanagement_get),
        )
        .route(
            "/api/v3/config/mediamanagement/{id}",
            get(config_mediamanagement_get_by_id).put(config_mediamanagement_put),
        )
        .route(
            "/api/v3/config/mediaManagement/{id}",
            get(config_mediamanagement_get_by_id).put(config_mediamanagement_put),
        )
        .route(
            "/api/v3/config/downloadclient",
            get(config_downloadclient_get),
        )
        .route(
            "/api/v3/config/downloadClient",
            get(config_downloadclient_get),
        )
        .route(
            "/api/v3/config/downloadclient/{id}",
            get(config_downloadclient_get_by_id).put(config_downloadclient_put),
        )
        .route(
            "/api/v3/config/downloadClient/{id}",
            get(config_downloadclient_get_by_id).put(config_downloadclient_put),
        )
        .route("/api/v3/config/importlist", get(config_importlist_get))
        .route("/api/v3/config/importList", get(config_importlist_get))
        .route(
            "/api/v3/config/importlist/{id}",
            get(config_importlist_get_by_id).put(config_importlist_put),
        )
        .route(
            "/api/v3/config/importList/{id}",
            get(config_importlist_get_by_id).put(config_importlist_put),
        )
        .route("/api/v3/config/indexer", get(config_indexer_get))
        .route(
            "/api/v3/config/indexer/{id}",
            get(config_indexer_get_by_id).put(config_indexer_put),
        )
        .route("/api/v3/config/metadata", get(config_metadata_get))
        .route(
            "/api/v3/config/metadata/{id}",
            get(config_metadata_get_by_id).put(config_metadata_put),
        )
        .route("/api/v3/config/ui", get(config_ui_get))
        .route(
            "/api/v3/config/ui/{id}",
            get(config_ui_get_by_id).put(config_ui_put),
        )
        .route(
            "/api/v3/downloadclient",
            get(download_clients_list).post(download_client_create),
        )
        .route(
            "/api/v3/downloadClient",
            get(download_clients_list).post(download_client_create),
        )
        .route("/api/v3/downloadclient/schema", get(download_client_schema))
        .route("/api/v3/downloadClient/schema", get(download_client_schema))
        .route("/api/v3/downloadclient/test", post(download_client_test))
        .route("/api/v3/downloadClient/test", post(download_client_test))
        .route(
            "/api/v3/downloadclient/testall",
            post(download_client_testall),
        )
        .route(
            "/api/v3/downloadClient/testall",
            post(download_client_testall),
        )
        .route(
            "/api/v3/downloadclient/bulk",
            put(download_client_bulk_update).delete(download_client_bulk_delete),
        )
        .route(
            "/api/v3/downloadClient/bulk",
            put(download_client_bulk_update).delete(download_client_bulk_delete),
        )
        .route(
            "/api/v3/downloadclient/action/{name}",
            post(download_client_action),
        )
        .route(
            "/api/v3/downloadClient/action/{name}",
            post(download_client_action),
        )
        .route(
            "/api/v3/downloadclient/{id}",
            get(download_client_get)
                .put(download_client_update)
                .delete(download_client_delete),
        )
        .route(
            "/api/v3/downloadClient/{id}",
            get(download_client_get)
                .put(download_client_update)
                .delete(download_client_delete),
        )
        .route("/api/v3/indexer", get(indexer_list).post(indexer_create))
        .route("/api/v3/indexer/schema", get(indexer_schema))
        .route("/api/v3/indexer/test", post(indexer_test))
        .route("/api/v3/indexer/testall", post(indexer_testall))
        .route(
            "/api/v3/indexer/bulk",
            put(indexer_bulk_update).delete(indexer_bulk_delete),
        )
        .route("/api/v3/indexer/action/{name}", post(indexer_action))
        .route(
            "/api/v3/indexer/{id}",
            get(indexer_get).put(indexer_update).delete(indexer_delete),
        )
        .route("/api/v3/indexerflag", get(indexer_flags_list))
        .route("/api/v3/metadata", get(metadata_list).post(metadata_create))
        .route("/api/v3/metadata/schema", get(metadata_schema))
        .route("/api/v3/metadata/test", post(metadata_test))
        .route("/api/v3/metadata/testall", post(metadata_testall))
        .route("/api/v3/metadata/action/{name}", post(metadata_action))
        .route(
            "/api/v3/metadata/{id}",
            get(metadata_get)
                .put(metadata_update)
                .delete(metadata_delete),
        )
        .route(
            "/api/v3/autotagging",
            get(autotagging_list).post(autotagging_create),
        )
        .route("/api/v3/autotagging/schema", get(autotagging_schema))
        .route(
            "/api/v3/autotagging/{id}",
            get(autotagging_get)
                .put(autotagging_update)
                .delete(autotagging_delete),
        )
        .route(
            "/api/v3/customfilter",
            get(customfilter_list).post(customfilter_create),
        )
        .route(
            "/api/v3/customfilter/{id}",
            get(customfilter_get)
                .put(customfilter_update)
                .delete(customfilter_delete),
        )
        .route("/api/v3/alttitle", get(alttitle_list))
        .route("/api/v3/alttitle/{id}", get(alttitle_get))
        .route("/api/v3/filesystem", get(filesystem_list))
        .route("/api/v3/filesystem/type", get(filesystem_type))
        .route("/api/v3/filesystem/mediafiles", get(filesystem_mediafiles))
        .route(
            "/api/v3/mediacover/{movieId}/{filename}",
            get(mediacover_get),
        )
        .route("/api/v3/localization", get(localization_get))
        .route(
            "/api/v3/localization/language",
            get(localization_language_get),
        )
        .route("/api/v3/language", get(language_list))
        .route("/api/v3/language/{id}", get(language_get))
        .route(
            "/api/v3/notification",
            get(notifications_list).post(notification_create),
        )
        .route("/api/v3/notification/schema", get(notification_schema))
        .route("/api/v3/notification/test", post(notification_test))
        .route("/api/v3/notification/testall", post(notification_testall))
        .route(
            "/api/v3/notification/action/{name}",
            post(notification_action),
        )
        .route(
            "/api/v3/notification/{id}",
            get(notification_get)
                .put(notification_update)
                .delete(notification_delete),
        )
        .route(
            "/api/v3/rootfolder",
            get(root_folders).post(root_folder_create),
        )
        .route(
            "/api/v3/rootFolder",
            get(root_folders).post(root_folder_create),
        )
        .route(
            "/api/v3/rootfolder/{id}",
            get(root_folder_get).delete(root_folder_delete),
        )
        .route(
            "/api/v3/rootFolder/{id}",
            get(root_folder_get).delete(root_folder_delete),
        )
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
        .route("/api/v3/qualityprofile/schema", get(quality_profile_schema))
        .route("/api/v3/qualityProfile/schema", get(quality_profile_schema))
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
            "/api/v3/qualitydefinition/limits",
            get(quality_definition_limits),
        )
        .route(
            "/api/v3/qualityDefinition/limits",
            get(quality_definition_limits),
        )
        .route(
            "/api/v3/qualitydefinition/update",
            put(quality_definition_bulk_update),
        )
        .route(
            "/api/v3/qualityDefinition/update",
            put(quality_definition_bulk_update),
        )
        .route(
            "/api/v3/qualitydefinition/{id}",
            get(quality_definition_get).put(quality_definition_update),
        )
        .route(
            "/api/v3/qualityDefinition/{id}",
            get(quality_definition_get).put(quality_definition_update),
        )
        .route(
            "/api/v3/customformat",
            get(custom_formats).post(custom_format_create),
        )
        .route(
            "/api/v3/customFormat",
            get(custom_formats).post(custom_format_create),
        )
        .route("/api/v3/customformat/schema", get(custom_format_schema))
        .route("/api/v3/customFormat/schema", get(custom_format_schema))
        .route(
            "/api/v3/customformat/bulk",
            put(custom_format_bulk_update).delete(custom_format_bulk_delete),
        )
        .route(
            "/api/v3/customFormat/bulk",
            put(custom_format_bulk_update).delete(custom_format_bulk_delete),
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
            get(delay_profile_list).post(delay_profile_create),
        )
        .route(
            "/api/v3/delayProfile",
            get(delay_profile_list).post(delay_profile_create),
        )
        .route(
            "/api/v3/delayprofile/reorder/{id}",
            put(delay_profile_reorder),
        )
        .route(
            "/api/v3/delayProfile/reorder/{id}",
            put(delay_profile_reorder),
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
            get(release_profile_list).post(release_profile_create),
        )
        .route(
            "/api/v3/releaseProfile",
            get(release_profile_list).post(release_profile_create),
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
        .route("/api/v3/tag", get(tags_list).post(tags_create))
        .route("/api/v3/tag/detail", get(tags_detail_list))
        .route("/api/v3/tag/detail/{id}", get(tags_detail_get))
        .route(
            "/api/v3/tag/{id}",
            get(tags_get).put(tags_update).delete(tags_delete),
        )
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
        .route("/api/v3/movie/import", post(movie_import_bulk))
        .route("/api/v3/movie/lookup", get(movie_lookup))
        .route("/api/v3/movie/lookup/tmdb", get(movie_lookup_tmdb))
        .route("/api/v3/movie/lookup/imdb", get(movie_lookup_imdb))
        .route(
            "/api/v3/movie/{id}",
            get(movie_get).put(movie_update).delete(movie_delete),
        )
        .route("/api/v3/movie/{id}/folder", get(movie_folder_get))
        .route("/api/v3/moviefile", get(movie_file_list))
        .route("/api/v3/movieFile", get(movie_file_list))
        .route("/api/v3/moviefile/editor", put(movie_file_editor_put))
        .route("/api/v3/movieFile/editor", put(movie_file_editor_put))
        .route(
            "/api/v3/moviefile/bulk",
            put(movie_file_bulk_put).delete(movie_file_bulk_delete),
        )
        .route(
            "/api/v3/movieFile/bulk",
            put(movie_file_bulk_put).delete(movie_file_bulk_delete),
        )
        .route(
            "/api/v3/moviefile/{id}",
            get(movie_file_get)
                .put(movie_file_update)
                .delete(movie_file_delete),
        )
        .route(
            "/api/v3/movieFile/{id}",
            get(movie_file_get)
                .put(movie_file_update)
                .delete(movie_file_delete),
        )
        .route("/api/v3/credit", get(credit_list))
        .route("/api/v3/credit/{id}", get(credit_get))
        .route("/api/v3/extrafile", get(extrafile_list))
        .route("/api/v3/extraFile", get(extrafile_list))
        .route(
            "/api/v3/collection",
            get(collection_list).put(collection_bulk_update),
        )
        .route(
            "/api/v3/collection/{id}",
            get(collection_get).put(collection_update),
        )
        .route(
            "/api/v3/exclusions",
            get(exclusions_list).post(exclusion_add),
        )
        .route("/api/v3/exclusions/paged", get(exclusions_paged))
        .route("/api/v3/exclusions/import", post(exclusions_bulk_add))
        .route(
            "/api/v3/exclusions/bulk",
            post(exclusions_bulk_add).delete(exclusions_bulk_delete),
        )
        .route(
            "/api/v3/exclusions/{id}",
            get(exclusion_get)
                .put(exclusion_update)
                .delete(exclusion_delete),
        )
        .route(
            "/api/v3/importlist",
            get(importlist_list).post(importlist_create),
        )
        .route(
            "/api/v3/importList",
            get(importlist_list).post(importlist_create),
        )
        .route("/api/v3/importlist/schema", get(importlist_schema))
        .route("/api/v3/importList/schema", get(importlist_schema))
        .route("/api/v3/importlist/test", post(importlist_test))
        .route("/api/v3/importList/test", post(importlist_test))
        .route("/api/v3/importlist/testall", post(importlist_testall))
        .route("/api/v3/importList/testall", post(importlist_testall))
        .route(
            "/api/v3/importlist/bulk",
            put(importlist_bulk_update).delete(importlist_bulk_delete),
        )
        .route(
            "/api/v3/importList/bulk",
            put(importlist_bulk_update).delete(importlist_bulk_delete),
        )
        .route("/api/v3/importlist/action/{name}", post(importlist_action))
        .route("/api/v3/importList/action/{name}", post(importlist_action))
        .route(
            "/api/v3/importlist/movie",
            get(importlist_movie_list).post(importlist_movie_add),
        )
        .route(
            "/api/v3/importList/movie",
            get(importlist_movie_list).post(importlist_movie_add),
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
        .route("/api/v3/command", get(command_list).post(command_post))
        .route(
            "/api/v3/command/{id}",
            get(command_get).delete(command_delete),
        )
        .route("/api/v3/release", get(release_search).post(release_grab))
        .route("/api/v3/release/push", post(release_push))
        .route("/api/v3/parse", get(parse_title))
        .route("/api/v3/rename", get(rename_preview))
        .route("/api/v3/queue", get(queue_list))
        .route("/api/v3/queue/details", get(queue_details))
        .route("/api/v3/queue/grab/bulk", post(queue_grab_bulk))
        .route("/api/v3/queue/grab/{id}", post(queue_grab))
        .route("/api/v3/queue/status", get(queue_status))
        .route("/api/v3/queue/bulk", delete(queue_bulk_delete))
        .route("/api/v3/queue/{id}", delete(queue_delete))
        .route("/api/v3/blocklist", get(blocklist_list))
        .route("/api/v3/blocklist/movie", get(blocklist_movie))
        .route("/api/v3/blocklist/bulk", delete(blocklist_bulk_delete))
        .route("/api/v3/blocklist/{id}", delete(blocklist_delete))
        .route("/api/v3/history", get(history_list))
        .route("/api/v3/history/since", get(history_since))
        .route("/api/v3/history/movie", get(history_movie))
        .route("/api/v3/history/failed/{id}", post(history_failed_post))
        .route("/api/v3/wanted/missing", get(wanted_missing))
        .route("/api/v3/wanted/cutoff", get(wanted_cutoff))
        .route("/api/v3/calendar", get(calendar_list))
        .route(
            "/api/v3/manualimport",
            get(manual_import_get).post(manual_import_post),
        )
        .route("/api/v3/health", get(health_list))
        .route("/api/v3/log", get(log_list))
        .route("/api/v3/log/file", get(log_file_list))
        .route("/api/v3/log/file/{filename}", get(log_file_get))
        .route(
            "/api/v3/remotepathmapping",
            get(remote_path_mappings_list).post(remote_path_mapping_create),
        )
        .route(
            "/api/v3/remotePathMapping",
            get(remote_path_mappings_list).post(remote_path_mapping_create),
        )
        .route(
            "/api/v3/remotepathmapping/{id}",
            get(remote_path_mapping_get)
                .put(remote_path_mapping_update)
                .delete(remote_path_mapping_delete),
        )
        .route(
            "/api/v3/remotePathMapping/{id}",
            get(remote_path_mapping_get)
                .put(remote_path_mapping_update)
                .delete(remote_path_mapping_delete),
        )
}

pub(crate) fn native_transfer_path_mappings_router() -> Router<WebAppState> {
    Router::new()
        .route(
            "/api/v1/transfers/path-mappings",
            get(native_transfer_path_mappings_list).post(native_transfer_path_mapping_create),
        )
        .route(
            "/api/v1/transfers/path-mappings/{id}",
            get(native_transfer_path_mapping_get)
                .put(native_transfer_path_mapping_update)
                .delete(native_transfer_path_mapping_delete),
        )
}

async fn ping() -> Response {
    Json(json!({ "status": "OK" })).into_response()
}

fn escape_ics_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\r' => {}
            '\n' => out.push_str("\\n"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

async fn radarr_calendar_ics(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<CalendarQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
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

    let dtstamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut ics = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Monarr//Radarr Compat//EN\r\nCALSCALE:GREGORIAN\r\nX-WR-CALNAME:Monarr Movie Schedule\r\n",
    );
    if let Some(items) = cal.get("items").and_then(Value::as_array) {
        for (idx, it) in items.iter().enumerate() {
            let kind = it.get("kind").and_then(Value::as_str);
            let event_type = it.get("event_type").and_then(Value::as_str);
            let is_movie = kind == Some("movie")
                || (kind.is_none()
                    && event_type.is_some_and(|et| {
                        et.contains("movie")
                            || et.contains("cinema")
                            || et.contains("digital")
                            || et.contains("physical")
                    }));
            if !is_movie {
                continue;
            }
            let movie_id = it
                .get("movie_compat_id")
                .or_else(|| it.get("tmdb_id"))
                .or_else(|| it.get("id"))
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .unwrap_or(idx as u64 + 1);
            let title = it.get("title").and_then(Value::as_str).unwrap_or("Movie");
            let summary = escape_ics_text(title);
            let dtstart = it
                .get("release_date_utc")
                .or_else(|| it.get("air_date_utc"))
                .and_then(Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| {
                    format!(
                        "DTSTART:{}",
                        dt.with_timezone(&chrono::Utc).format("%Y%m%dT%H%M%SZ")
                    )
                })
                .or_else(|| {
                    it.get("release_date")
                        .or_else(|| it.get("digital_release"))
                        .or_else(|| it.get("in_cinemas"))
                        .and_then(Value::as_str)
                        .and_then(|d| {
                            chrono::NaiveDate::parse_from_str(d.get(..10).unwrap_or(d), "%Y-%m-%d")
                                .ok()
                        })
                        .map(|d| format!("DTSTART;VALUE=DATE:{}", d.format("%Y%m%d")))
                })
                .unwrap_or_else(|| format!("DTSTART:{dtstamp}"));
            ics.push_str("BEGIN:VEVENT\r\n");
            ics.push_str(&format!("UID:monarr-radarr-movie-{movie_id}@monarr\r\n"));
            ics.push_str(&format!("DTSTAMP:{dtstamp}\r\n"));
            ics.push_str(&dtstart);
            ics.push_str("\r\n");
            ics.push_str(&format!("SUMMARY:{summary}\r\n"));
            ics.push_str("END:VEVENT\r\n");
        }
    }
    ics.push_str("END:VCALENDAR\r\n");
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/calendar; charset=utf-8")],
        ics,
    )
        .into_response()
}

async fn check_runtime_mutations_locked(
    st: &WebAppState,
    _cache: &WebReadCache,
) -> std::result::Result<(), Response> {
    if let Ok(status_val) = st.control.status_json().await {
        if status_val
            .get("runtime_mutations_locked")
            .and_then(Value::as_bool)
            == Some(true)
        {
            return Err(json_err(
                StatusCode::FORBIDDEN,
                "runtime mutations are currently locked",
            ));
        }
    }
    Ok(())
}

async fn check_runtime_mutations_locked_opt(
    st: &WebAppState,
    cache: Option<&WebReadCache>,
) -> std::result::Result<(), Response> {
    if let Some(cache) = cache {
        return check_runtime_mutations_locked(st, cache).await;
    }
    if let Ok(status_val) = st.control.status_json().await {
        if status_val
            .get("runtime_mutations_locked")
            .and_then(Value::as_bool)
            == Some(true)
        {
            return Err(json_err(
                StatusCode::FORBIDDEN,
                "runtime mutations are currently locked",
            ));
        }
    }
    Ok(())
}

async fn load_redacted_config_obj(st: &WebAppState) -> std::result::Result<Value, Response> {
    let cfg = match st.control.get_redacted_config().await {
        Ok(v) => v,
        Err(e) => return Err(monarr_err_response(&e)),
    };
    if !cfg.is_object() {
        return Err(json_err(
            StatusCode::BAD_GATEWAY,
            "redacted config response was not a JSON object",
        ));
    }
    Ok(cfg)
}

fn extract_optional_config_array(
    cfg: &Value,
    ptr: &str,
) -> std::result::Result<Vec<Value>, Response> {
    match cfg.pointer(ptr) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => Ok(arr.clone()),
        Some(_) => Err(json_err(
            StatusCode::BAD_GATEWAY,
            format!("corrupted non-array configuration value at '{ptr}'"),
        )),
    }
}

fn readback_reconciliation_err() -> Response {
    json_err(
        StatusCode::BAD_GATEWAY,
        "persisted change could not be confirmed by authoritative readback; reconcile before retrying",
    )
}

const ARR_SECRET_FIELD_TOKENS: &[&str] = &[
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
];

fn arr_field_name_is_secret(raw_name: &str) -> bool {
    let normalized: String = raw_name
        .chars()
        .filter(|c| *c != '_' && *c != '-' && !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    ARR_SECRET_FIELD_TOKENS
        .iter()
        .any(|tok| normalized.contains(tok))
}

fn scrub_arr_field_secrets_inner(val: &mut Value) {
    match val {
        Value::Object(map) => {
            let is_secret_type = map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("password"))
                || map.get("privacy").and_then(Value::as_str).is_some_and(|p| {
                    p.eq_ignore_ascii_case("password") || p.eq_ignore_ascii_case("apikey")
                });
            let is_secret_field_name = map
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(arr_field_name_is_secret);
            let looks_like_field_tuple =
                map.contains_key("value") || map.contains_key("defaultValue");
            if looks_like_field_tuple && (is_secret_type || is_secret_field_name) {
                for key in ["value", "defaultValue"] {
                    if let Some(slot) = map.get_mut(key) {
                        let should_mask = match slot {
                            Value::Null => false,
                            Value::String(s) => !s.is_empty(),
                            _ => true,
                        };
                        if should_mask {
                            *slot = json!("***REDACTED***");
                        }
                    }
                }
            }
            for (_, v) in map.iter_mut() {
                scrub_arr_field_secrets_inner(v);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                scrub_arr_field_secrets_inner(item);
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let redacted = redact_url_secrets(trimmed);
                if redacted != *s {
                    *s = redacted;
                }
            }
        }
        _ => {}
    }
}

fn scrub_arr_field_secrets(val: &mut Value) {
    redact_json_secrets(val);
    scrub_arr_field_secrets_inner(val);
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
        Err(e) => monarr_err_response(&e),
    }
}

async fn root_folder_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_root_folders().await {
        Ok(Value::Array(roots)) => {
            if let Some(found) = roots
                .into_iter()
                .find(|r| r.get("id").and_then(Value::as_u64) == Some(id))
            {
                Json(found).into_response()
            } else {
                json_err(StatusCode::NOT_FOUND, format!("rootfolder {id} not found"))
            }
        }
        Ok(_) => json_err(StatusCode::NOT_FOUND, format!("rootfolder {id} not found")),
        Err(e) => monarr_err_response(&e),
    }
}

fn is_forbidden_root_folder_path(path: &Path, data_dir: Option<&Path>) -> bool {
    if path.parent().is_none() {
        return true;
    }
    const FORBIDDEN_PREFIXES: &[&str] = &[
        "/etc", "/proc", "/sys", "/dev", "/root", "/boot", "/usr", "/bin", "/sbin",
    ];
    if FORBIDDEN_PREFIXES
        .iter()
        .any(|p| path.starts_with(Path::new(p)))
    {
        return true;
    }
    if let Some(dd) = data_dir {
        if path.starts_with(dd) {
            return true;
        }
    }
    false
}

fn canonicalize_if_possible_or_ancestor(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for part in suffix.into_iter().rev() {
                base.push(part);
            }
            return base;
        }
        cur = parent;
    }
    path.to_path_buf()
}

fn ensure_root_folder_confined(
    clean_path: &str,
    cfg_val: &Value,
) -> std::result::Result<(), Response> {
    let data_dir = cfg_val
        .pointer("/general/data_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| canonicalize_if_possible_or_ancestor(Path::new(s)));
    let candidate = canonicalize_if_possible_or_ancestor(Path::new(clean_path));
    if is_forbidden_root_folder_path(Path::new(clean_path), data_dir.as_deref())
        || is_forbidden_root_folder_path(&candidate, data_dir.as_deref())
    {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "rootfolder path is forbidden",
        ));
    }
    let mut allowed: Vec<PathBuf> = Vec::new();
    for ptr in [
        "/media/movie_root",
        "/media/tv_root",
        "/media/music_root",
        "/media/book_root",
    ] {
        if let Some(p) = cfg_val
            .pointer(ptr)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let c = canonicalize_if_possible_or_ancestor(Path::new(p));
            if !is_forbidden_root_folder_path(&c, data_dir.as_deref()) {
                allowed.push(c);
            }
        }
    }
    for ptr in [
        "/storage/media_roots",
        "/storage/download_roots",
        "/media/movie_extra_roots",
        "/media/discovery_roots",
    ] {
        if let Some(arr) = cfg_val.pointer(ptr).and_then(Value::as_array) {
            for item in arr {
                if let Some(p) = item
                    .as_str()
                    .or_else(|| item.get("path").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let c = canonicalize_if_possible_or_ancestor(Path::new(p));
                    if !is_forbidden_root_folder_path(&c, data_dir.as_deref()) {
                        allowed.push(c);
                    }
                }
            }
        }
    }
    if allowed.is_empty() || !allowed.iter().any(|r| candidate.starts_with(r)) {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "rootfolder path must reside within configured media or download roots",
        ));
    }
    Ok(())
}

async fn root_folder_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let Some(raw_path) = body.get("path").and_then(Value::as_str) else {
        return json_err(StatusCode::BAD_REQUEST, "rootfolder missing 'path'");
    };
    let clean_path = match validate_canonical_abs_path(raw_path, "path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let cfg_val = match load_redacted_config_obj(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_root_folder_confined(&clean_path, &cfg_val) {
        return resp;
    }
    let existing = match st.control.radarr_compat_root_folders().await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "root folders response was not a JSON array",
            );
        }
        Err(e) => return monarr_err_response(&e),
    };
    if existing.iter().any(|r| {
        r.get("path")
            .and_then(Value::as_str)
            .is_some_and(|p| p.trim_end_matches('/') == clean_path.trim_end_matches('/'))
    }) {
        return json_err(
            StatusCode::CONFLICT,
            format!("rootfolder '{clean_path}' already exists"),
        );
    }
    let primary_root = match cfg_val.pointer("/media/movie_root") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        }
        Some(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "corrupted non-string configuration value at '/media/movie_root'",
            );
        }
    };
    let patch = if primary_root.is_none() {
        json!({ "media": { "movie_root": clean_path } })
    } else {
        let extra_raw = match extract_optional_config_array(&cfg_val, "/media/movie_extra_roots") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let mut extra: Vec<String> = Vec::with_capacity(extra_raw.len() + 1);
        for item in extra_raw {
            let Some(s) = item.as_str() else {
                return json_err(
                    StatusCode::BAD_GATEWAY,
                    "corrupted non-string entry inside '/media/movie_extra_roots'",
                );
            };
            extra.push(s.to_string());
        }
        if !extra
            .iter()
            .any(|p| p.trim_end_matches('/') == clean_path.trim_end_matches('/'))
        {
            extra.push(clean_path.clone());
        }
        json!({ "media": { "movie_extra_roots": extra } })
    };
    if let Err(e) = st.control.patch_config(patch).await {
        return monarr_err_response(&e);
    }
    cache.invalidate_all().await;
    match st.control.radarr_compat_root_folders().await {
        Ok(Value::Array(updated)) => {
            if let Some(created) = updated.into_iter().find(|r| {
                r.get("path")
                    .and_then(Value::as_str)
                    .is_some_and(|p| p.trim_end_matches('/') == clean_path.trim_end_matches('/'))
            }) {
                (StatusCode::CREATED, Json(created)).into_response()
            } else {
                readback_reconciliation_err()
            }
        }
        Ok(_) | Err(_) => readback_reconciliation_err(),
    }
}

async fn root_folder_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let existing = match st.control.radarr_compat_root_folders().await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "root folders response was not a JSON array",
            );
        }
        Err(e) => return monarr_err_response(&e),
    };
    let Some(target) = existing
        .iter()
        .find(|r| r.get("id").and_then(Value::as_u64) == Some(id))
    else {
        return json_err(StatusCode::NOT_FOUND, format!("rootfolder {id} not found"));
    };
    let target_path = target
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim_end_matches('/');
    let cfg_val = match load_redacted_config_obj(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let primary_root = match cfg_val.pointer("/media/movie_root") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.trim().trim_end_matches('/')),
        Some(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "corrupted non-string configuration value at '/media/movie_root'",
            );
        }
    };
    if primary_root == Some(target_path) || existing.len() <= 1 {
        return json_err(
            StatusCode::CONFLICT,
            format!("cannot delete active primary movie root folder '{target_path}'"),
        );
    }
    let extra_raw = match extract_optional_config_array(&cfg_val, "/media/movie_extra_roots") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut extra: Vec<String> = Vec::with_capacity(extra_raw.len());
    for item in extra_raw {
        let Some(s) = item.as_str() else {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "corrupted non-string entry inside '/media/movie_extra_roots'",
            );
        };
        if s.trim_end_matches('/') != target_path {
            extra.push(s.to_string());
        }
    }
    if let Err(e) = st
        .control
        .patch_config(json!({ "media": { "movie_extra_roots": extra } }))
        .await
    {
        return monarr_err_response(&e);
    }
    cache.invalidate_all().await;
    Json(json!({ "deleted": true, "id": id, "path": target_path })).into_response()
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

async fn tags_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.arr_compat_tags(DOMAIN.as_str()).await {
        Ok(Value::Array(tags)) => {
            if let Some(found) = tags
                .into_iter()
                .find(|t| t.get("id").and_then(Value::as_u64) == Some(id))
            {
                Json(found).into_response()
            } else {
                json_err(StatusCode::NOT_FOUND, format!("tag {id} not found"))
            }
        }
        Ok(_) => json_err(StatusCode::NOT_FOUND, format!("tag {id} not found")),
        Err(e) => monarr_err_response(&e),
    }
}

fn value_has_tag(tags_val: Option<&Value>, tag_id: u64, tag_label: &str) -> bool {
    let Some(arr) = tags_val.and_then(Value::as_array) else {
        return false;
    };
    arr.iter().any(|entry| {
        entry.as_u64() == Some(tag_id)
            || entry
                .as_str()
                .is_some_and(|s| s == tag_id.to_string() || s.eq_ignore_ascii_case(tag_label))
    })
}

async fn build_tag_details(st: &WebAppState) -> std::result::Result<Vec<Value>, Response> {
    let tags = match st.control.arr_compat_tags(DOMAIN.as_str()).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return Err(monarr_err_response(&e)),
    };
    let movies = st
        .control
        .radarr_compat_movie_list(None)
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let delay_profiles = st
        .control
        .delay_profiles_list(Some(MediaKind::Movie))
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let import_lists = st
        .control
        .list_import_lists(Some(MediaKind::Movie))
        .await
        .ok()
        .and_then(|v| {
            v.get("items")
                .and_then(Value::as_array)
                .or_else(|| v.as_array())
                .cloned()
        })
        .unwrap_or_default();
    let notifications = st
        .control
        .notification_list_channels()
        .await
        .ok()
        .and_then(|v| {
            v.get("channels")
                .and_then(Value::as_array)
                .or_else(|| v.as_array())
                .cloned()
        })
        .unwrap_or_default();

    let mut out = Vec::with_capacity(tags.len());
    for t in tags {
        let Some(tid) = t.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let label = t
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let movie_ids: Vec<u64> = movies
            .iter()
            .filter(|m| value_has_tag(m.get("tags"), tid, &label))
            .filter_map(|m| m.get("id").and_then(Value::as_u64))
            .collect();
        let delay_ids: Vec<u64> = delay_profiles
            .iter()
            .enumerate()
            .filter(|(_, dp)| {
                let pj = dp.get("profile_json").unwrap_or(dp);
                value_has_tag(pj.get("tags"), tid, &label)
            })
            .map(|(idx, dp)| {
                let raw = dp.get("id").and_then(Value::as_str).unwrap_or_default();
                radarr_stable_id(raw, idx as u64 + 1)
            })
            .collect();
        let import_list_ids: Vec<u64> = import_lists
            .iter()
            .enumerate()
            .filter(|(_, il)| value_has_tag(il.get("tags"), tid, &label))
            .map(|(idx, il)| {
                let raw = il.get("id").and_then(Value::as_str).unwrap_or_default();
                radarr_stable_id(raw, idx as u64 + 1)
            })
            .collect();
        let notification_ids: Vec<u64> = notifications
            .iter()
            .enumerate()
            .filter(|(_, ch)| {
                value_has_tag(
                    ch.get("include_tags").or_else(|| ch.get("tags")),
                    tid,
                    &label,
                )
            })
            .map(|(idx, ch)| {
                let raw = ch.get("id").and_then(Value::as_str).unwrap_or_default();
                radarr_stable_id(raw, idx as u64 + 1)
            })
            .collect();
        out.push(json!({
            "id": tid,
            "label": label,
            "movieIds": movie_ids,
            "delayProfileIds": delay_ids,
            "importListIds": import_list_ids,
            "notificationIds": notification_ids,
            "downloadClientIds": [],
            "indexerIds": [],
            "autoTagIds": [],
        }));
    }
    Ok(out)
}

async fn tags_detail_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match build_tag_details(&st).await {
        Ok(details) => Json(Value::Array(details)).into_response(),
        Err(resp) => resp,
    }
}

async fn tags_detail_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match build_tag_details(&st).await {
        Ok(details) => {
            if let Some(found) = details
                .into_iter()
                .find(|t| t.get("id").and_then(Value::as_u64) == Some(id))
            {
                Json(found).into_response()
            } else {
                json_err(StatusCode::NOT_FOUND, format!("tag {id} not found"))
            }
        }
        Err(resp) => resp,
    }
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
            Err(e) => monarr_err_response(&e),
        };
    }
    match st.control.radarr_compat_movie_list(q.tmdb_id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
    }
}

/// Validate an absolute, canonical filesystem path (fail-closed):
/// rejects empty strings, NUL/control bytes, relative paths, and any `..` traversal components.
fn validate_canonical_abs_path(raw: &str, field: &str) -> std::result::Result<String, Response> {
    arr_compat::validate_canonical_abs_path(raw, field)
}

/// Validate a safe relative path (no traversal, no absolute prefix, no control characters).
fn sanitize_relative_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return None;
    }
    let p = Path::new(&trimmed);
    let mut parts = Vec::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Validate a strict list of 1..=200 distinct positive u64 IDs from `body[field]`.
fn parse_distinct_positive_ids(
    body: &Value,
    field: &str,
) -> std::result::Result<Vec<u64>, Response> {
    let Some(arr) = body.get(field).and_then(Value::as_array) else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("missing or invalid '{field}' array"),
        ));
    };
    if arr.is_empty() || arr.len() > 200 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' must contain 1 to 200 distinct positive IDs"),
        ));
    }
    let mut seen = HashSet::with_capacity(arr.len());
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(id) = entry.as_u64().filter(|&n| n > 0) else {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' entries must be positive integers"),
            ));
        };
        if !seen.insert(id) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' must not contain duplicate ID {id}"),
            ));
        }
        out.push(id);
    }
    Ok(out)
}

fn parse_optional_json_bytes(bytes: &Bytes) -> std::result::Result<Value, Response> {
    let trimmed = bytes
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .collect::<Vec<u8>>();
    if trimmed.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&trimmed).map_err(|e| {
        json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid JSON request body: {e}"),
        )
    })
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
    if term.trim().is_empty()
        && q.tmdb_id.is_none()
        && q.imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "movie/lookup requires 'term', 'tmdbId', or 'imdbId'",
        );
    }
    match st
        .control
        .radarr_compat_lookup(&term, q.tmdb_id, q.imdb_id.as_deref())
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn movie_lookup_tmdb(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<MovieLookupQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(tmdb_id) = q.tmdb_id.filter(|&id| id > 0) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "movie/lookup/tmdb requires positive 'tmdbId'",
        );
    };
    match st
        .control
        .radarr_compat_lookup("", Some(tmdb_id), None)
        .await
    {
        Ok(Value::Array(mut arr)) => match arr.drain(..).next() {
            Some(first) => Json(first).into_response(),
            None => json_err(
                StatusCode::NOT_FOUND,
                format!("movie with tmdbId {tmdb_id} not found"),
            ),
        },
        Ok(v) if !v.is_null() => Json(v).into_response(),
        Ok(_) => json_err(
            StatusCode::NOT_FOUND,
            format!("movie with tmdbId {tmdb_id} not found"),
        ),
        Err(e) => monarr_err_response(&e),
    }
}

async fn movie_lookup_imdb(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<MovieLookupQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(imdb_id) = q
        .imdb_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "movie/lookup/imdb requires 'imdbId'",
        );
    };
    match st
        .control
        .radarr_compat_lookup("", None, Some(imdb_id))
        .await
    {
        Ok(Value::Array(mut arr)) => match arr.drain(..).next() {
            Some(first) => Json(first).into_response(),
            None => json_err(
                StatusCode::NOT_FOUND,
                format!("movie with imdbId '{imdb_id}' not found"),
            ),
        },
        Ok(v) if !v.is_null() => Json(v).into_response(),
        Ok(_) => json_err(
            StatusCode::NOT_FOUND,
            format!("movie with imdbId '{imdb_id}' not found"),
        ),
        Err(e) => monarr_err_response(&e),
    }
}

async fn movie_import_bulk(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(entries) = body.as_array() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "movie/import expects a JSON array of movies",
        );
    };
    if entries.is_empty() || entries.len() > 200 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "movie/import expects 1 to 200 movies",
        );
    }
    for (idx, item) in entries.iter().enumerate() {
        if !item.is_object() {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("movie/import entry {idx} must be a JSON object"),
            );
        }
        if let Some(root) = item
            .get("rootFolderPath")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            if let Err(resp) = validate_canonical_abs_path(root, "rootFolderPath") {
                return resp;
            }
        }
        if let Some(path) = item
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            if let Err(resp) = validate_canonical_abs_path(path, "path") {
                return resp;
            }
        }
    }
    let mut created = Vec::with_capacity(entries.len());
    for item in entries {
        match st.control.radarr_compat_movie_add(item.clone()).await {
            Ok(v) => created.push(v),
            Err(e) => {
                if !created.is_empty() {
                    cache.invalidate_library_and_wanted().await;
                }
                return monarr_err_response(&e);
            }
        }
    }
    cache.invalidate_library_and_wanted().await;
    (StatusCode::CREATED, Json(Value::Array(created))).into_response()
}

async fn movie_folder_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let movie = match st.control.radarr_compat_movie_get(id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let folder = if let Some(raw_path) = movie
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match validate_canonical_abs_path(raw_path, "path") {
            Ok(clean) => Path::new(&clean)
                .file_name()
                .and_then(|n| n.to_str())
                .map(ToOwned::to_owned)
                .unwrap_or(clean),
            Err(resp) => return resp,
        }
    } else if let Some(folder_name) = movie
        .get("folderName")
        .and_then(Value::as_str)
        .and_then(sanitize_relative_path)
    {
        folder_name
    } else {
        let title = movie
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Movie")
            .trim();
        let year = movie.get("year").and_then(Value::as_u64).unwrap_or(0);
        if year > 0 {
            format!("{title} ({year})")
        } else {
            title.to_string()
        }
    };
    Json(json!({ "folder": folder })).into_response()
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
    }
}

const FORBIDDEN_MOVIE_FILE_MUTATION_FIELDS: &[&str] = &[
    "path",
    "relativePath",
    "originalFilePath",
    "size",
    "movieId",
    "mediaInfo",
];

fn validate_movie_file_update_payload(
    id: u64,
    body: &Value,
    existing: Option<&Value>,
) -> std::result::Result<(), Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "moviefile update expects a JSON object",
        ));
    };
    if let Some(body_id) = obj.get("id").and_then(Value::as_u64) {
        if body_id != 0 && body_id != id {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("moviefile body id {body_id} does not match target id {id}"),
            ));
        }
    }
    for &field in FORBIDDEN_MOVIE_FILE_MUTATION_FIELDS {
        let Some(incoming) = obj.get(field) else {
            continue;
        };
        if incoming.is_null() {
            continue;
        }
        let unchanged = existing
            .and_then(|cur| cur.get(field))
            .is_some_and(|cur_val| cur_val == incoming);
        if !unchanged {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("moviefile field '{field}' cannot be modified via metadata PUT"),
            ));
        }
    }
    for (field, max_len) in [
        ("releaseGroup", 128usize),
        ("edition", 128),
        ("sceneName", 256),
    ] {
        if let Some(s) = obj.get(field).and_then(Value::as_str) {
            if s.len() > max_len
                || s.contains("..")
                || s.contains('/')
                || s.contains('\\')
                || s.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
            {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("moviefile field '{field}' contains invalid characters or length"),
                ));
            }
        }
    }
    Ok(())
}

async fn dispatch_movie_file_update_batch(
    st: &WebAppState,
    cache: &WebReadCache,
    updates: Vec<(u64, Value)>,
) -> std::result::Result<Vec<Value>, Response> {
    if updates.is_empty() || updates.len() > 200 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "moviefile update batch expects 1 to 200 distinct positive IDs",
        ));
    }
    let ids: Vec<u64> = updates.iter().map(|(id, _)| *id).collect();
    let existing_by_id: HashMap<u64, Value> =
        match st.control.radarr_compat_movie_files(None, Some(ids)).await {
            Ok(Value::Array(arr)) => arr
                .into_iter()
                .filter_map(|v| v.get("id").and_then(Value::as_u64).map(|fid| (fid, v)))
                .collect(),
            Ok(_) => HashMap::new(),
            Err(e) => return Err(monarr_err_response(&e)),
        };
    for (id, body) in &updates {
        if *id == 0 {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "moviefile id must be positive",
            ));
        }
        let existing = existing_by_id.get(id);
        validate_movie_file_update_payload(*id, body, existing)?;
    }
    match st
        .control
        .radarr_compat_movie_file_update_batch(updates)
        .await
    {
        Ok(Value::Array(arr)) => {
            cache.invalidate_library_and_wanted().await;
            Ok(arr)
        }
        Ok(single) => {
            cache.invalidate_library_and_wanted().await;
            Ok(vec![single])
        }
        Err(e) => Err(monarr_err_response(&e)),
    }
}

async fn movie_file_update(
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
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "moviefile id must be positive");
    }
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "moviefile update expects a JSON object",
        );
    }
    match dispatch_movie_file_update_batch(&st, &cache, vec![(id, body)]).await {
        Ok(mut rows) => match rows.drain(..).next() {
            Some(updated) => Json(updated).into_response(),
            None => json_err(StatusCode::NOT_FOUND, format!("moviefile {id} not found")),
        },
        Err(resp) => resp,
    }
}

async fn movie_file_editor_put(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids = match parse_distinct_positive_ids(&body, "movieFileIds") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    let mut patch = body.clone();
    if let Some(obj) = patch.as_object_mut() {
        obj.remove("movieFileIds");
    }
    let updates: Vec<(u64, Value)> = ids.into_iter().map(|id| (id, patch.clone())).collect();
    match dispatch_movie_file_update_batch(&st, &cache, updates).await {
        Ok(updated) => Json(Value::Array(updated)).into_response(),
        Err(resp) => resp,
    }
}

async fn movie_file_bulk_put(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if body.is_object() {
        let ids = match parse_distinct_positive_ids(&body, "movieFileIds") {
            Ok(ids) => ids,
            Err(resp) => return resp,
        };
        let mut patch = body.clone();
        if let Some(obj) = patch.as_object_mut() {
            obj.remove("movieFileIds");
        }
        let updates: Vec<(u64, Value)> = ids.into_iter().map(|id| (id, patch.clone())).collect();
        return match dispatch_movie_file_update_batch(&st, &cache, updates).await {
            Ok(updated) => Json(Value::Array(updated)).into_response(),
            Err(resp) => resp,
        };
    }
    let Some(entries) = body.as_array() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "moviefile/bulk PUT expects a JSON array or editor object",
        );
    };
    if entries.is_empty() || entries.len() > 200 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "moviefile/bulk PUT expects 1 to 200 items",
        );
    }
    let mut seen = HashSet::with_capacity(entries.len());
    let mut updates = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(id) = entry.get("id").and_then(Value::as_u64).filter(|&n| n > 0) else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "moviefile/bulk PUT entries must include positive integer 'id'",
            );
        };
        if !seen.insert(id) {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("moviefile/bulk PUT contains duplicate id {id}"),
            );
        }
        updates.push((id, entry.clone()));
    }
    match dispatch_movie_file_update_batch(&st, &cache, updates).await {
        Ok(updated) => Json(Value::Array(updated)).into_response(),
        Err(resp) => resp,
    }
}

async fn movie_file_bulk_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let field = if body.get("movieFileIds").is_some() {
        "movieFileIds"
    } else {
        "ids"
    };
    let ids = match parse_distinct_positive_ids(&body, field) {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    for &id in &ids {
        if let Err(e) = st.control.radarr_compat_movie_file_delete(id).await {
            cache.invalidate_library_and_wanted().await;
            return monarr_err_response(&e);
        }
    }
    cache.invalidate_library_and_wanted().await;
    Json(json!({ "deleted": ids.len(), "movieFileIds": ids })).into_response()
}

fn extract_credits_from_movie_detail(
    movie_id: u64,
    movie_val: &Value,
    detail: &Value,
) -> Vec<Value> {
    let mut out = Vec::new();
    let credits_root = detail
        .pointer("/movie_meta/credits")
        .or_else(|| detail.pointer("/item/metadata_json/credits"))
        .or_else(|| detail.get("credits"))
        .or_else(|| movie_val.get("credits"));

    let mut push_person = |entry: &Value, kind: &str, idx: usize| {
        let name = entry
            .get("personName")
            .or_else(|| entry.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(person_name) = name else {
            return;
        };
        let person_tmdb_id = entry
            .get("personTmdbId")
            .or_else(|| entry.get("tmdb_id"))
            .or_else(|| entry.get("id"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let credit_key = format!("{movie_id}:{kind}:{person_tmdb_id}:{person_name}:{idx}");
        let credit_id = radarr_stable_id(&credit_key, idx as u64 + 1);
        let images = entry
            .get("images")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| {
                entry
                    .get("profile_path")
                    .or_else(|| entry.get("profilePath"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(|p| vec![json!({ "coverType": "headshot", "remoteUrl": p })])
                    .unwrap_or_default()
            });
        out.push(json!({
            "id": credit_id,
            "movieId": movie_id,
            "movieMetadataId": movie_id,
            "personName": person_name,
            "creditTmdbId": entry.get("credit_id").or_else(|| entry.get("creditTmdbId")).cloned().unwrap_or_else(|| json!(format!("{credit_id}"))),
            "personTmdbId": person_tmdb_id,
            "images": images,
            "department": entry.get("department").and_then(Value::as_str).unwrap_or(if kind == "cast" { "Acting" } else { "Production" }),
            "job": entry.get("job").and_then(Value::as_str).unwrap_or(if kind == "cast" { "Actor" } else { "Crew" }),
            "character": entry.get("character").and_then(Value::as_str).unwrap_or(""),
            "order": entry.get("order").and_then(Value::as_u64).unwrap_or(idx as u64),
            "type": kind,
        }));
    };

    if let Some(arr) = credits_root.and_then(Value::as_array) {
        for (idx, entry) in arr.iter().take(200).enumerate() {
            let kind = entry.get("type").and_then(Value::as_str).unwrap_or("cast");
            push_person(entry, kind, idx);
        }
        return out;
    }
    if let Some(cast) = credits_root
        .and_then(|c| c.get("cast"))
        .and_then(Value::as_array)
        .or_else(|| detail.pointer("/movie_meta/cast").and_then(Value::as_array))
        .or_else(|| detail.get("cast").and_then(Value::as_array))
    {
        for (idx, entry) in cast.iter().take(100).enumerate() {
            push_person(entry, "cast", idx);
        }
    }
    if let Some(crew) = credits_root
        .and_then(|c| c.get("crew"))
        .and_then(Value::as_array)
        .or_else(|| detail.pointer("/movie_meta/crew").and_then(Value::as_array))
        .or_else(|| detail.get("crew").and_then(Value::as_array))
    {
        for (idx, entry) in crew.iter().take(100).enumerate() {
            push_person(entry, "crew", idx);
        }
    }
    out
}

async fn credit_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<MovieIdQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(movie_id) = q.movie_id.filter(|&id| id > 0) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "GET /credit requires positive 'movieId'",
        );
    };
    let movie_val = match st.control.radarr_compat_movie_get(movie_id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let item_id = resolve_monarr_movie_id(&movie_val, movie_id);
    let detail = st
        .control
        .movie_detail(&item_id)
        .await
        .unwrap_or(Value::Null);
    let credits = extract_credits_from_movie_detail(movie_id, &movie_val, &detail);
    Json(Value::Array(credits)).into_response()
}

async fn credit_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let movies = match st.control.radarr_compat_movie_list(None).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) if e.is_module_unavailable() => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    for m in movies.into_iter().take(200) {
        let Some(mid) = m.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let item_id = resolve_monarr_movie_id(&m, mid);
        let detail = st
            .control
            .movie_detail(&item_id)
            .await
            .unwrap_or(Value::Null);
        if let Some(found) = extract_credits_from_movie_detail(mid, &m, &detail)
            .into_iter()
            .find(|c| c.get("id").and_then(Value::as_u64) == Some(id))
        {
            return Json(found).into_response();
        }
    }
    json_err(StatusCode::NOT_FOUND, format!("credit {id} not found"))
}

fn classify_extra_file_type(ext: &str) -> &'static str {
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx" | "sup" => "subtitle",
        "nfo" | "jpg" | "jpeg" | "png" | "tbn" | "webp" | "xml" => "metadata",
        _ => "other",
    }
}

async fn extrafile_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<MovieIdQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(movie_id) = q.movie_id.filter(|&id| id > 0) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "GET /extrafile requires positive 'movieId'",
        );
    };
    let movie_val = match st.control.radarr_compat_movie_get(movie_id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let item_id = resolve_monarr_movie_id(&movie_val, movie_id);
    let movie_dir = movie_val.get("path").and_then(Value::as_str).map(Path::new);
    let compat_files = st
        .control
        .radarr_compat_movie_files(Some(movie_id), None)
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    let tracks_val = match st.control.subtitles_item_tracks(&item_id).await {
        Ok(v) => v,
        Err(e) if e.is_module_unavailable() => Value::Null,
        Err(e) => return monarr_err_response(&e),
    };

    let mut out = Vec::new();
    let mut seen_rel = HashSet::new();
    if let Some(files) = tracks_val.get("files").and_then(Value::as_array) {
        for f in files {
            let mf_path = f.get("path").and_then(Value::as_str).unwrap_or_default();
            let movie_file_id = compat_files
                .iter()
                .find(|cf| cf.get("path").and_then(Value::as_str) == Some(mf_path))
                .and_then(|cf| cf.get("id").and_then(Value::as_u64))
                .unwrap_or(0);
            let mut push_sidecar = |raw_path: &str, lang: Option<&str>, title: Option<&str>| {
                let rel = if let Some(dir) = movie_dir {
                    Path::new(raw_path)
                        .strip_prefix(dir)
                        .ok()
                        .and_then(|p| p.to_str())
                        .and_then(sanitize_relative_path)
                        .or_else(|| {
                            Path::new(raw_path)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .and_then(sanitize_relative_path)
                        })
                } else {
                    Path::new(raw_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(sanitize_relative_path)
                };
                let Some(rel_path) = rel else {
                    return;
                };
                if !seen_rel.insert(rel_path.clone()) {
                    return;
                }
                let ext = Path::new(&rel_path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| format!(".{e}"))
                    .unwrap_or_default();
                let extra_type = classify_extra_file_type(&ext);
                let extra_id =
                    radarr_stable_id(&format!("{movie_id}:{rel_path}"), out.len() as u64 + 1);
                let language_tags: Vec<String> = lang
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| vec![s.to_string()])
                    .unwrap_or_default();
                out.push(json!({
                    "id": extra_id,
                    "movieId": movie_id,
                    "movieFileId": movie_file_id,
                    "relativePath": rel_path,
                    "extension": ext,
                    "languageTags": language_tags,
                    "title": title.unwrap_or(""),
                    "type": extra_type,
                }));
            };

            for sc in f
                .get("sidecars")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(p) = sc
                    .get("path")
                    .and_then(Value::as_str)
                    .or_else(|| sc.as_str())
                {
                    let lang = sc.get("language").and_then(Value::as_str);
                    let title = sc.get("title").and_then(Value::as_str);
                    push_sidecar(p, lang, title);
                }
            }
            for tr in f
                .get("sidecar_tracks")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(p) = tr
                    .get("file_path")
                    .or_else(|| tr.get("path"))
                    .and_then(Value::as_str)
                {
                    let lang = tr.get("language").and_then(Value::as_str);
                    let title = tr.get("title").and_then(Value::as_str);
                    push_sidecar(p, lang, title);
                }
            }
        }
    }
    Json(Value::Array(out)).into_response()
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
        Err(e) => monarr_err_response(&e),
    }
}

async fn collection_bulk_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids = match parse_distinct_positive_ids(&body, "collectionIds") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    if let Some(root) = body
        .get("rootFolderPath")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        if let Err(resp) = validate_canonical_abs_path(root, "rootFolderPath") {
            return resp;
        }
    }
    let mut patch = serde_json::Map::new();
    for k in [
        "monitored",
        "monitor",
        "qualityProfileId",
        "rootFolderPath",
        "minimumAvailability",
        "searchOnAdd",
    ] {
        if let Some(v) = body.get(k) {
            patch.insert(k.to_string(), v.clone());
        }
    }
    let patch_val = Value::Object(patch);
    let mut updated = Vec::with_capacity(ids.len());
    for id in ids {
        match st
            .control
            .radarr_compat_collection_update(id, patch_val.clone())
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
    cache.invalidate_library_and_wanted().await;
    Json(Value::Array(updated)).into_response()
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
    }
}

async fn exclusions_paged(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
    let rows = match st.control.radarr_compat_exclusions_list().await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let total = rows.len();
    let offset = (page - 1).saturating_mul(page_size);
    let records: Vec<Value> = rows.into_iter().skip(offset).take(page_size).collect();
    Json(json!({
        "page": page,
        "pageSize": page_size,
        "sortKey": "id",
        "sortDirection": "ascending",
        "totalRecords": total,
        "records": records,
    }))
    .into_response()
}

async fn exclusion_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.radarr_compat_exclusions_list().await {
        Ok(Value::Array(rows)) => {
            if let Some(found) = rows.into_iter().find(|r| {
                r.get("id").and_then(Value::as_u64) == Some(id)
                    || r.get("tmdbId").and_then(Value::as_u64) == Some(id)
            }) {
                Json(found).into_response()
            } else {
                json_err(StatusCode::NOT_FOUND, format!("exclusion {id} not found"))
            }
        }
        Ok(_) => json_err(StatusCode::NOT_FOUND, format!("exclusion {id} not found")),
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
    }
}

async fn exclusion_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if body
        .get("tmdbId")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .is_none()
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "exclusion update requires positive 'tmdbId'",
        );
    }
    let exists = match st.control.radarr_compat_exclusions_list().await {
        Ok(Value::Array(rows)) => rows.iter().any(|r| {
            r.get("id").and_then(Value::as_u64) == Some(id)
                || r.get("tmdbId").and_then(Value::as_u64) == Some(id)
        }),
        Ok(_) => false,
        Err(e) => return monarr_err_response(&e),
    };
    if !exists {
        return json_err(StatusCode::NOT_FOUND, format!("exclusion {id} not found"));
    }
    if let Err(e) = st.control.radarr_compat_exclusion_delete(id).await {
        return monarr_err_response(&e);
    }
    match st.control.radarr_compat_exclusion_add(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn exclusions_bulk_add(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(entries) = body.as_array() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "exclusions bulk import expects a JSON array",
        );
    };
    if entries.is_empty() || entries.len() > 200 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "exclusions bulk import expects 1 to 200 items",
        );
    }
    for (idx, item) in entries.iter().enumerate() {
        if item
            .get("tmdbId")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .is_none()
        {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("exclusion entry {idx} missing positive 'tmdbId'"),
            );
        }
    }
    let mut created = Vec::with_capacity(entries.len());
    for item in entries {
        match st.control.radarr_compat_exclusion_add(item.clone()).await {
            Ok(v) => created.push(v),
            Err(e) => return monarr_err_response(&e),
        }
    }
    (StatusCode::CREATED, Json(Value::Array(created))).into_response()
}

async fn exclusions_bulk_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids = match parse_distinct_positive_ids(&body, "ids") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    for &id in &ids {
        if let Err(e) = st.control.radarr_compat_exclusion_delete(id).await {
            return monarr_err_response(&e);
        }
    }
    Json(json!({ "deleted": ids.len(), "ids": ids })).into_response()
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

async fn command_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "command id must be positive");
    }
    let existing = match st.control.arr_compat_command_get(DOMAIN.as_str(), id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let status = existing
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        status.as_str(),
        "completed" | "failed" | "aborted" | "cancelled"
    ) {
        return json_err(
            StatusCode::CONFLICT,
            format!("command {id} is already '{status}' and cannot be cancelled"),
        );
    }
    match st
        .control
        .arr_compat_command_execute(
            DOMAIN.as_str(),
            json!({
                "name": "CancelCommand",
                "commandId": id,
            }),
        )
        .await
    {
        Ok(v) => Json(json!({ "id": id, "cancelled": true, "command": v })).into_response(),
        Err(e) => monarr_err_response(&e),
    }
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
        Err(e) => monarr_err_response(&e),
    }
}

fn quality_source_arr_str(src: QualitySource) -> &'static str {
    match src {
        QualitySource::Unknown => "unknown",
        QualitySource::Television | QualitySource::TelevisionRaw => "television",
        QualitySource::Web => "webdl",
        QualitySource::WebRip => "webrip",
        QualitySource::Dvd => "dvd",
        QualitySource::Bluray | QualitySource::BlurayRaw => "bluray",
        QualitySource::Workprint => "workprint",
        QualitySource::Cam => "cam",
        QualitySource::Telesync => "telesync",
        QualitySource::Telecine => "telecine",
    }
}

fn quality_modifier_arr_str(m: QualityModifier) -> &'static str {
    match m {
        QualityModifier::None => "none",
        QualityModifier::Regional => "regional",
        QualityModifier::Screener => "screener",
        QualityModifier::RawHd => "rawhd",
        QualityModifier::BrDisk => "brdisk",
        QualityModifier::Remux => "remux",
    }
}

async fn parse_title(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ParseQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(title) = q.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_err(StatusCode::BAD_REQUEST, "GET /parse requires 'title'");
    };
    let parsed = parse_movie_title(title);
    let movies = st
        .control
        .radarr_compat_movie_list(None)
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    let matched_movie = movies.into_iter().find(|m| {
        if let (Some(pt), Some(mt)) = (parsed.tmdb_id, m.get("tmdbId").and_then(Value::as_u64)) {
            if pt == mt {
                return true;
            }
        }
        if let (Some(pi), Some(mi)) = (
            parsed.imdb_id.as_deref(),
            m.get("imdbId").and_then(Value::as_str),
        ) {
            if pi.eq_ignore_ascii_case(mi) {
                return true;
            }
        }
        let m_title = m.get("title").and_then(Value::as_str).unwrap_or_default();
        if m_title.is_empty() || !canonical_title_matches(&parsed.primary_movie_title, m_title, &[])
        {
            return false;
        }
        match (
            parsed.year,
            m.get("year")
                .and_then(Value::as_u64)
                .and_then(|y| u16::try_from(y).ok()),
        ) {
            (Some(py), Some(my)) if my > 0 => py == my,
            _ => true,
        }
    });

    let cfs = crate::sonarr_compat::load_parsed_cfs(&st, MediaKind::Movie).await;
    let cf_input = CustomFormatInput {
        release_title: parsed.release_title.clone(),
        release_group: parsed.release_group.clone(),
        quality: parsed.quality.clone(),
        edition: parsed.edition.clone(),
        languages: parsed.languages.clone(),
        original_language: None,
        indexer_flags: IndexerFlags::default(),
        size_bytes: 0,
        release_type: ReleaseType::Unknown,
        year: parsed.year,
    };
    let all_cf_models: Vec<monarr_scoring::CustomFormat> =
        cfs.iter().map(|(_, cf)| cf.clone()).collect();
    let matched_cf_names: HashSet<&str> =
        calculate_matching_custom_formats(&all_cf_models, &cf_input)
            .into_iter()
            .map(|cf| cf.name.as_str())
            .collect();
    let matched_cfs: Vec<Value> = cfs
        .iter()
        .filter(|(_, cf)| matched_cf_names.contains(cf.name.as_str()))
        .map(|(cid, cf)| cf.to_arr_v3_json_for_kind(*cid, MediaKind::Movie))
        .collect();

    let languages_json: Vec<Value> = parsed
        .languages
        .iter()
        .map(|l| {
            json!({
                "id": l.to_arr_id(),
                "name": l.arr_name(),
            })
        })
        .collect();
    let q_enum = parsed.quality.quality;
    let parsed_movie_info = json!({
        "movieTitles": parsed.movie_titles,
        "primaryMovieTitle": parsed.primary_movie_title,
        "originalTitle": parsed.release_title,
        "releaseTitle": parsed.release_title,
        "simpleReleaseTitle": parsed.clean_title,
        "quality": {
            "quality": {
                "id": q_enum.radarr_id(),
                "name": q_enum.title(),
                "source": quality_source_arr_str(q_enum.source()),
                "resolution": q_enum.resolution_px(),
                "modifier": quality_modifier_arr_str(q_enum.modifier()),
            },
            "revision": {
                "version": parsed.quality.revision.version,
                "real": parsed.quality.revision.real,
                "isRepack": parsed.quality.revision.is_repack,
            },
        },
        "languages": languages_json,
        "releaseGroup": parsed.release_group,
        "releaseHash": parsed.release_hash.unwrap_or_default(),
        "edition": parsed.edition.unwrap_or_default(),
        "year": parsed.year.unwrap_or(0),
        "imdbId": parsed.imdb_id.unwrap_or_default(),
        "tmdbId": parsed.tmdb_id.unwrap_or(0),
        "hardcodedSubs": parsed.hardcoded_subs,
        "is3d": parsed.is_3d,
    });

    let mut out = json!({
        "title": title,
        "parsedMovieInfo": parsed_movie_info,
        "customFormats": matched_cfs,
        "customFormatScore": 0,
    });
    if let Some(movie) = matched_movie {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("movie".to_string(), movie);
        }
    }
    Json(out).into_response()
}

/// Normalize a Radarr queue record so held/blocked/error transfers explicitly surface
/// `trackedDownloadState` (`importBlocked` when held/blocked), `trackedDownloadStatus`,
/// and structured `statusMessages`.
fn enrich_queue_record_hold_status(rec: &mut Value) {
    let Some(obj) = rec.as_object_mut() else {
        return;
    };
    let status_lower = obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let state_lower = obj
        .get("trackedDownloadState")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let held_flag = obj
        .get("held")
        .or_else(|| obj.get("importBlocked"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let hold_reason = obj
        .get("holdReason")
        .or_else(|| obj.get("hold_reason"))
        .or_else(|| obj.get("errorMessage"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let is_blocked = held_flag
        || state_lower == "importblocked"
        || state_lower == "held"
        || status_lower == "held"
        || status_lower == "blocked"
        || hold_reason.is_some();

    if is_blocked {
        obj.insert("trackedDownloadState".to_string(), json!("importBlocked"));
        let cur_tds = obj
            .get("trackedDownloadStatus")
            .and_then(Value::as_str)
            .unwrap_or("ok");
        if cur_tds.eq_ignore_ascii_case("ok") {
            obj.insert("trackedDownloadStatus".to_string(), json!("warning"));
        }
        let has_messages = obj
            .get("statusMessages")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if !has_messages {
            let msg = hold_reason.unwrap_or_else(|| {
                "Import is blocked pending operator review or manual import".to_string()
            });
            obj.insert(
                "statusMessages".to_string(),
                json!([{
                    "title": obj.get("title").and_then(Value::as_str).unwrap_or("Transfer"),
                    "messages": [msg],
                }]),
            );
        }
    } else if status_lower == "failed" || status_lower == "error" {
        obj.insert("trackedDownloadStatus".to_string(), json!("error"));
        if !obj.contains_key("statusMessages") {
            obj.insert("statusMessages".to_string(), json!([]));
        }
    } else if !obj.contains_key("statusMessages") {
        obj.insert("statusMessages".to_string(), json!([]));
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
        Ok(v) => {
            let mut val = (*v).clone();
            if let Some(records) = val.get_mut("records").and_then(Value::as_array_mut) {
                for rec in records {
                    enrich_queue_record_hold_status(rec);
                }
            }
            Json(paginate_arr_response(val, page, page_size)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn queue_details(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<QueueDetailsQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let queue_val = match cache.get_radarr_queue(&st).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let records = queue_val
        .get("records")
        .and_then(Value::as_array)
        .or_else(|| queue_val.as_array())
        .cloned()
        .unwrap_or_default();
    let mut filtered: Vec<Value> = records
        .into_iter()
        .filter(|rec| {
            if let Some(mid) = q.movie_id {
                if rec.get("movieId").and_then(Value::as_u64) != Some(mid) {
                    return false;
                }
            }
            true
        })
        .collect();
    for rec in &mut filtered {
        enrich_queue_record_hold_status(rec);
    }
    Json(Value::Array(filtered)).into_response()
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

async fn queue_grab_bulk(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(ids) = arr_compat::queue_delete_ids(&body) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "expected 1 to 200 distinct queue IDs",
        );
    };
    if let Ok(status_val) = cache.get_status_value(&st).await {
        if status_val
            .get("runtime_mutations_locked")
            .and_then(Value::as_bool)
            == Some(true)
        {
            return json_err(
                StatusCode::FORBIDDEN,
                "runtime mutations are currently locked",
            );
        }
    }
    let queue = match st.control.radarr_compat_queue().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let all_records = queue
        .get("records")
        .unwrap_or(&queue)
        .as_array()
        .cloned()
        .unwrap_or_default();

    // Validate all requested IDs exist uniquely before dispatching any grab/resume.
    let mut resolved: Vec<(u64, Option<String>)> = Vec::with_capacity(ids.len());
    for &id in &ids {
        let mut matches = all_records
            .iter()
            .filter(|row| row.get("id").and_then(Value::as_u64) == Some(id));
        let Some(matched) = matches.next() else {
            return json_err(StatusCode::NOT_FOUND, format!("queue item {id} not found"));
        };
        if matches.next().is_some() {
            return json_err(StatusCode::CONFLICT, format!("queue ID {id} is ambiguous"));
        }
        let download_id = matched
            .get("downloadId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        resolved.push((id, download_id));
    }

    let mut results = Vec::with_capacity(resolved.len());
    for (id, download_id) in resolved {
        if let Some(ref hash) = download_id {
            match st
                .control
                .control_transfer(hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
                .await
            {
                Ok(()) => {
                    results.push(json!({ "id": id, "downloadId": hash, "grabbed": true }));
                    continue;
                }
                Err(e) if e.is_module_unavailable() => {}
                Err(e) => {
                    cache.invalidate_transfers().await;
                    return monarr_err_response(&e);
                }
            }
        }
        match st
            .control
            .arr_compat_command_execute(
                DOMAIN.as_str(),
                json!({
                    "name": "QueueGrab",
                    "queueId": id,
                    "downloadId": download_id,
                }),
            )
            .await
        {
            Ok(cmd) => results.push(cmd),
            Err(e) => {
                cache.invalidate_transfers().await;
                return monarr_err_response(&e);
            }
        }
    }
    cache.invalidate_transfers().await;
    Json(Value::Array(results)).into_response()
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
    live: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    arr_compat::config_host_get_with_cfg(&st, cfg, DOMAIN, headers, q).await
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
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match collect_radarr_download_clients(&st, &cache).await {
        Ok(clients) => Json(Value::Array(clients)).into_response(),
        Err(resp) => resp,
    }
}

fn parse_radarr_field_str<'a>(body: &'a Value, name: &str) -> Option<&'a str> {
    body.get("fields")
        .and_then(Value::as_array)
        .and_then(|fields| {
            fields.iter().find_map(|f| {
                f.get("name")
                    .and_then(Value::as_str)
                    .filter(|n| n.eq_ignore_ascii_case(name))
                    .and_then(|_| f.get("value"))
                    .and_then(Value::as_str)
            })
        })
        .or_else(|| body.get(name).and_then(Value::as_str))
}

fn parse_radarr_field_u64(body: &Value, name: &str) -> Option<u64> {
    body.get("fields")
        .and_then(Value::as_array)
        .and_then(|fields| {
            fields.iter().find_map(|f| {
                f.get("name")
                    .and_then(Value::as_str)
                    .filter(|n| n.eq_ignore_ascii_case(name))
                    .and_then(|_| f.get("value"))
                    .and_then(|v| {
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                    })
            })
        })
        .or_else(|| body.get(name).and_then(Value::as_u64))
}

fn parse_radarr_field_bool(body: &Value, name: &str) -> Option<bool> {
    body.get("fields")
        .and_then(Value::as_array)
        .and_then(|fields| {
            fields.iter().find_map(|f| {
                f.get("name")
                    .and_then(Value::as_str)
                    .filter(|n| n.eq_ignore_ascii_case(name))
                    .and_then(|_| f.get("value"))
                    .and_then(Value::as_bool)
            })
        })
        .or_else(|| body.get(name).and_then(Value::as_bool))
}

async fn collect_radarr_download_clients(
    st: &WebAppState,
    cache: &WebReadCache,
) -> std::result::Result<Vec<Value>, Response> {
    let cfg_val = load_redacted_config_obj(st).await?;
    let _ = extract_optional_config_array(&cfg_val, "/clients/qbittorrent_instances")?;
    let resp = arr_compat::download_clients_list(
        st.clone(),
        cache,
        DOMAIN,
        HeaderMap::new(),
        ApiKeyQuery {
            apikey: st
                .cfg
                .radarr_compat_api_key
                .as_ref()
                .or(st.cfg.auth_token.as_ref())
                .map(|s| s.expose_secret().to_string()),
        },
    )
    .await;
    if !resp.status().is_success() {
        return Err(resp);
    }
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .map_err(|_| {
            json_err(
                StatusCode::BAD_GATEWAY,
                "failed to read download clients response",
            )
        })?;
    let mut parsed = serde_json::from_slice::<Value>(&bytes).map_err(|_| {
        json_err(
            StatusCode::BAD_GATEWAY,
            "invalid download clients JSON payload",
        )
    })?;
    scrub_arr_field_secrets(&mut parsed);
    match parsed {
        Value::Array(arr) => Ok(arr),
        _ => Err(json_err(
            StatusCode::BAD_GATEWAY,
            "download clients response was not a JSON array",
        )),
    }
}

async fn download_client_get(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let clients = match collect_radarr_download_clients(&st, &cache).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match clients
        .into_iter()
        .find(|c| c.get("id").and_then(Value::as_u64) == Some(id))
    {
        Some(mut found) => {
            scrub_arr_field_secrets(&mut found);
            Json(found).into_response()
        }
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("downloadclient {id} not found"),
        ),
    }
}

async fn download_client_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "enable": true,
            "protocol": "torrent",
            "priority": 1,
            "removeCompletedDownloads": false,
            "removeFailedDownloads": true,
            "name": "qBittorrent",
            "implementationName": "qBittorrent",
            "implementation": "QBittorrent",
            "configContract": "QBittorrentSettings",
            "fields": [
                { "name": "host", "label": "Host", "type": "textbox", "value": "localhost" },
                { "name": "port", "label": "Port", "type": "number", "value": 8080 },
                { "name": "useSsl", "label": "Use SSL", "type": "checkbox", "value": false },
                { "name": "urlBase", "label": "URL Base", "type": "textbox", "value": "" },
                { "name": "username", "label": "Username", "type": "textbox", "value": "" },
                { "name": "password", "label": "Password", "type": "password", "value": "" },
                { "name": "movieCategory", "label": "Category", "type": "textbox", "value": "radarr" }
            ],
            "tags": []
        },
        {
            "enable": true,
            "protocol": "usenet",
            "priority": 1,
            "removeCompletedDownloads": false,
            "removeFailedDownloads": true,
            "name": "Monarr Usenet",
            "implementationName": "Monarr Usenet",
            "implementation": "MonarrUsenet",
            "configContract": "MonarrUsenetSettings",
            "fields": [
                { "name": "host", "label": "Host", "type": "textbox", "value": "" },
                { "name": "port", "label": "Port", "type": "number", "value": 563 },
                { "name": "useSsl", "label": "Use SSL", "type": "checkbox", "value": true },
                { "name": "username", "label": "Username", "type": "textbox", "value": "" },
                { "name": "password", "label": "Password", "type": "password", "value": "" },
                { "name": "movieCategory", "label": "Category", "type": "textbox", "value": "radarr" }
            ],
            "tags": []
        }
    ]))
    .into_response()
}

fn build_qbit_test_request(body: &Value) -> std::result::Result<Value, Response> {
    if let Some(raw_url) = parse_radarr_field_str(body, "url")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(json!({
            "url": raw_url,
            "username": parse_radarr_field_str(body, "username").unwrap_or("admin"),
            "password": parse_radarr_field_str(body, "password").unwrap_or(""),
        }));
    }
    if let Some(host) = parse_radarr_field_str(body, "host")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let raw_base = parse_radarr_field_str(body, "urlBase").unwrap_or("");
        let clean_base = arr_compat::validate_download_client_host_and_base(host, raw_base)?;
        let use_ssl = parse_radarr_field_bool(body, "useSsl").unwrap_or(false);
        let default_port = if use_ssl { 443 } else { 8080 };
        let port = parse_radarr_field_u64(body, "port").unwrap_or(default_port);
        if port == 0 || port > 65535 {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "downloadclient port must be between 1 and 65535",
            ));
        }
        let scheme = if use_ssl { "https" } else { "http" };
        let url = format!("{scheme}://{host}:{port}{clean_base}");
        let mut req = json!({
            "url": url,
            "username": parse_radarr_field_str(body, "username").unwrap_or("admin"),
        });
        if let Some(pw) = parse_radarr_field_str(body, "password") {
            if pw != "[REDACTED]" && !pw.is_empty() {
                if let Some(obj) = req.as_object_mut() {
                    obj.insert("password".to_string(), json!(pw));
                }
            }
        }
        return Ok(req);
    }
    if let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(json!({ "instance_id": name }));
    }
    Err(json_err(
        StatusCode::BAD_REQUEST,
        "downloadclient/test requires 'host', 'url', or 'name'",
    ))
}

async fn download_client_test(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let protocol = body
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("torrent");
    let implementation = body
        .get("implementation")
        .and_then(Value::as_str)
        .unwrap_or("QBittorrent");
    if protocol.eq_ignore_ascii_case("usenet")
        || implementation.to_ascii_lowercase().contains("usenet")
    {
        let status = cache.get_status_value(&st).await.unwrap_or(Value::Null);
        let reachable = status
            .get("clients")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|c| {
                    c.get("kind")
                        .and_then(Value::as_str)
                        .is_some_and(|k| k.eq_ignore_ascii_case("usenet"))
                        && c.get("reachable").and_then(Value::as_bool).unwrap_or(true)
                })
            });
        return if reachable {
            Json(json!({ "isValid": true, "validationFailures": [] })).into_response()
        } else {
            (
                StatusCode::BAD_REQUEST,
                Json(json!([{
                    "propertyName": "host",
                    "errorMessage": "Usenet client is not configured or unreachable",
                    "severity": "error"
                }])),
            )
                .into_response()
        };
    }
    let req = match build_qbit_test_request(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match st.control.qbit_instance_test(req).await {
        Ok(mut res) => {
            scrub_arr_field_secrets(&mut res);
            let ok = res
                .get("ok")
                .or_else(|| res.get("reachable"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if ok {
                Json(json!({ "isValid": true, "validationFailures": [], "result": res }))
                    .into_response()
            } else {
                let err_msg = res
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("qBittorrent connection test failed");
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!([{
                        "propertyName": "host",
                        "errorMessage": redact_url_secrets(err_msg),
                        "severity": "error"
                    }])),
                )
                    .into_response()
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn download_client_testall(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let clients = match collect_radarr_download_clients(&st, &cache).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let status = cache.get_status_value(&st).await.unwrap_or(Value::Null);
    let mut results = Vec::with_capacity(clients.len());
    for c in clients {
        let id = c.get("id").and_then(Value::as_u64).unwrap_or(0);
        let name = c.get("name").and_then(Value::as_str).unwrap_or("default");
        let protocol = c
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("torrent");
        if protocol.eq_ignore_ascii_case("usenet") {
            let reachable = status
                .get("clients")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter().any(|sc| {
                        sc.get("kind")
                            .and_then(Value::as_str)
                            .is_some_and(|k| k.eq_ignore_ascii_case("usenet"))
                            && sc.get("reachable").and_then(Value::as_bool).unwrap_or(true)
                    })
                });
            let failures = if reachable {
                json!([])
            } else {
                json!([{ "propertyName": "host", "errorMessage": "Usenet client unreachable", "severity": "error" }])
            };
            results.push(json!({
                "id": id,
                "isValid": reachable,
                "validationFailures": failures,
            }));
        } else {
            match st
                .control
                .qbit_instance_test(json!({ "instance_id": name }))
                .await
            {
                Ok(res) => {
                    let ok = res
                        .get("ok")
                        .or_else(|| res.get("reachable"))
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let failures = if ok {
                        json!([])
                    } else {
                        json!([{
                            "propertyName": "host",
                            "errorMessage": res.get("error").and_then(Value::as_str).unwrap_or("connection test failed"),
                            "severity": "error"
                        }])
                    };
                    results.push(json!({
                        "id": id,
                        "isValid": ok,
                        "validationFailures": failures,
                    }));
                }
                Err(e) => {
                    results.push(json!({
                        "id": id,
                        "isValid": false,
                        "validationFailures": [{
                            "propertyName": "host",
                            "errorMessage": e.to_string(),
                            "severity": "error"
                        }],
                    }));
                }
            }
        }
    }
    Json(Value::Array(results)).into_response()
}

async fn download_client_action(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(action): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
    body_bytes: Bytes,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let body = match parse_optional_json_bytes(&body_bytes) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let act = action.trim().to_ascii_lowercase();
    match act.as_str() {
        "getcategories" => {
            let cfg_val = match load_redacted_config_obj(&st).await {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            let cat = cfg_val
                .pointer("/media/movie_download_category")
                .and_then(Value::as_str)
                .unwrap_or("radarr");
            Json(json!({ "options": [{ "value": cat, "name": cat }] })).into_response()
        }
        "test" => {
            download_client_test(State(st), Extension(cache), headers, Query(q), Json(body)).await
        }
        _ => json_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported downloadclient action '{action}'"),
        ),
    }
}

fn db_notification_channel_to_radarr(idx: usize, ch: &Value) -> Value {
    let raw_id = ch.get("id").and_then(Value::as_str).unwrap_or_default();
    let id = radarr_stable_id(raw_id, idx as u64 + 1);
    let name = ch
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Notification");
    let kind = ch.get("kind").and_then(Value::as_str).unwrap_or("webhook");
    let enabled = ch.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let raw_target = ch.get("target").and_then(Value::as_str).unwrap_or("");
    let safe_target =
        if raw_target.trim().starts_with("http://") || raw_target.trim().starts_with("https://") {
            redact_url_secrets(raw_target.trim())
        } else {
            raw_target.trim().to_string()
        };
    let mut fields = vec![
        json!({ "name": "url", "value": safe_target }),
        json!({ "name": "channelType", "value": kind }),
    ];
    let has_secret = ch
        .get("has_secret")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || ch
            .get("secret")
            .or_else(|| ch.get("webhook_secret"))
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
    if has_secret {
        fields.push(json!({ "name": "webhookSecret", "value": "[REDACTED]" }));
    }
    let events: HashSet<String> = ch
        .get("events")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let event_on = |keys: &[&str]| -> bool {
        if !enabled {
            return false;
        }
        events.is_empty() || keys.iter().any(|k| events.contains(*k))
    };
    let mut dto = json!({
        "id": id,
        "monarrId": raw_id,
        "name": name,
        "fields": fields,
        "implementationName": kind,
        "implementation": if kind.eq_ignore_ascii_case("webhook") { "Webhook" } else { kind },
        "configContract": "WebhookSettings",
        "onGrab": event_on(&["grab", "ongrab", "release_grabbed"]),
        "onDownload": event_on(&["download", "ondownload", "import", "imported"]),
        "onUpgrade": event_on(&["upgrade", "onupgrade"]),
        "onRename": event_on(&["rename", "onrename"]),
        "onMovieDelete": event_on(&["moviedelete", "onmoviedelete", "delete"]),
        "onMovieFileDelete": event_on(&["moviefiledelete", "onmoviefiledelete", "file_delete"]),
        "onHealthIssue": event_on(&["health", "onhealthissue", "health_issue"]),
        "supportsOnGrab": true,
        "supportsOnDownload": true,
        "supportsOnUpgrade": true,
        "supportsOnRename": true,
        "supportsOnMovieDelete": true,
        "supportsOnMovieFileDelete": true,
        "supportsOnHealthIssue": true,
        "tags": ch.get("include_tags").and_then(Value::as_array).cloned().unwrap_or_default(),
    });
    scrub_arr_field_secrets(&mut dto);
    dto
}

fn radarr_notification_body_to_upsert(
    body: &Value,
    id_override: Option<String>,
) -> std::result::Result<Value, Response> {
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "notification missing 'name'",
        ));
    };
    let kind = parse_radarr_field_str(body, "channelType")
        .or_else(|| body.get("kind").and_then(Value::as_str))
        .or_else(|| body.get("implementation").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("webhook")
        .to_ascii_lowercase();
    let target = parse_radarr_field_str(body, "url")
        .or_else(|| body.get("target").and_then(Value::as_str))
        .map(str::trim)
        .unwrap_or_default();
    if target.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "notification missing target 'url' field",
        ));
    }
    if target.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "notification target contains invalid control characters",
        ));
    }
    if (kind == "webhook" || kind == "discord" || kind == "slack")
        && !url::Url::parse(target).is_ok_and(|u| {
            u.scheme().eq_ignore_ascii_case("http") || u.scheme().eq_ignore_ascii_case("https")
        })
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "webhook notification target must be a valid http(s) URL",
        ));
    }
    let mut events = Vec::new();
    for (flag, ev) in [
        ("onGrab", "grab"),
        ("onDownload", "download"),
        ("onUpgrade", "upgrade"),
        ("onRename", "rename"),
        ("onMovieDelete", "movieDelete"),
        ("onMovieFileDelete", "movieFileDelete"),
        ("onHealthIssue", "health"),
    ] {
        if body.get(flag).and_then(Value::as_bool).unwrap_or(false) {
            events.push(ev.to_string());
        }
    }
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let secret = parse_radarr_field_str(body, "webhookSecret")
        .or_else(|| parse_radarr_field_str(body, "secret"))
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "[REDACTED]")
        .map(ToOwned::to_owned);
    let include_tags: Vec<String> = body
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    t.as_str()
                        .map(ToOwned::to_owned)
                        .or_else(|| t.as_u64().map(|n| n.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();

    let mut req = json!({
        "name": name,
        "kind": kind,
        "target": target,
        "enabled": enabled,
        "events": events,
        "include_tags": include_tags,
    });
    if let Some(sec) = secret {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("secret".to_string(), json!(sec));
        }
    }
    if let Some(rid) = id_override {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("id".to_string(), json!(rid));
        }
    }
    Ok(req)
}

async fn load_radarr_notifications(
    st: &WebAppState,
) -> std::result::Result<Vec<(String, Value)>, Response> {
    if let Ok(val) = st.control.notification_list_channels().await {
        let arr = val
            .get("channels")
            .and_then(Value::as_array)
            .or_else(|| val.as_array())
            .cloned()
            .unwrap_or_default();
        if !arr.is_empty() {
            return Ok(arr
                .iter()
                .enumerate()
                .map(|(idx, ch)| {
                    let raw_id = ch
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    (raw_id, db_notification_channel_to_radarr(idx, ch))
                })
                .collect());
        }
    }
    let cfg_val = load_redacted_config_obj(st).await?;
    let channels = extract_optional_config_array(&cfg_val, "/arr/notifications/channels")?;
    Ok(channels
        .iter()
        .enumerate()
        .map(|(idx, ch)| {
            let raw_id = ch
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("cfg:{}", idx + 1));
            let mut dto = db_notification_channel_to_radarr(idx, ch);
            if let Some(obj) = dto.as_object_mut() {
                obj.insert("id".to_string(), json!(idx as u64 + 1));
            }
            (raw_id, dto)
        })
        .collect())
}

async fn notifications_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match load_radarr_notifications(&st).await {
        Ok(items) => {
            let mut out = Value::Array(items.into_iter().map(|(_, dto)| dto).collect());
            scrub_arr_field_secrets(&mut out);
            Json(out).into_response()
        }
        Err(resp) => resp,
    }
}

async fn notification_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let items = match load_radarr_notifications(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match items
        .into_iter()
        .map(|(_, dto)| dto)
        .find(|d| d.get("id").and_then(Value::as_u64) == Some(id))
    {
        Some(mut found) => {
            scrub_arr_field_secrets(&mut found);
            Json(found).into_response()
        }
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("notification {id} not found"),
        ),
    }
}

async fn notification_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let req = match radarr_notification_body_to_upsert(&body, None) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match st.control.notification_upsert_channel(req).await {
        Ok(saved) => {
            let mut dto = db_notification_channel_to_radarr(0, &saved);
            scrub_arr_field_secrets(&mut dto);
            (StatusCode::CREATED, Json(dto)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn notification_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let items = match load_radarr_notifications(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some((raw_id, _)) = items
        .into_iter()
        .find(|(_, d)| d.get("id").and_then(Value::as_u64) == Some(id))
    else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("notification {id} not found"),
        );
    };
    let req = match radarr_notification_body_to_upsert(&body, Some(raw_id)) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match st.control.notification_upsert_channel(req).await {
        Ok(saved) => {
            let mut dto = db_notification_channel_to_radarr(0, &saved);
            scrub_arr_field_secrets(&mut dto);
            Json(dto).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn notification_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let items = match load_radarr_notifications(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some((raw_id, _)) = items
        .into_iter()
        .find(|(_, d)| d.get("id").and_then(Value::as_u64) == Some(id))
    else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("notification {id} not found"),
        );
    };
    match st.control.notification_delete_channel(&raw_id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn notification_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "name": "Webhook",
            "implementationName": "Webhook",
            "implementation": "Webhook",
            "configContract": "WebhookSettings",
            "onGrab": true,
            "onDownload": true,
            "onUpgrade": true,
            "onRename": false,
            "onMovieDelete": true,
            "onMovieFileDelete": true,
            "onHealthIssue": true,
            "supportsOnGrab": true,
            "supportsOnDownload": true,
            "supportsOnUpgrade": true,
            "supportsOnRename": true,
            "supportsOnMovieDelete": true,
            "supportsOnMovieFileDelete": true,
            "supportsOnHealthIssue": true,
            "fields": [
                { "name": "url", "label": "URL", "type": "textbox", "value": "" },
                { "name": "channelType", "label": "Channel Type", "type": "textbox", "value": "webhook" },
                { "name": "webhookSecret", "label": "Webhook Secret", "type": "password", "value": "" }
            ],
            "tags": []
        },
        {
            "name": "Discord",
            "implementationName": "Discord",
            "implementation": "Discord",
            "configContract": "DiscordSettings",
            "onGrab": true,
            "onDownload": true,
            "onUpgrade": true,
            "onRename": false,
            "onMovieDelete": true,
            "onMovieFileDelete": true,
            "onHealthIssue": true,
            "supportsOnGrab": true,
            "supportsOnDownload": true,
            "supportsOnUpgrade": true,
            "supportsOnRename": true,
            "supportsOnMovieDelete": true,
            "supportsOnMovieFileDelete": true,
            "supportsOnHealthIssue": true,
            "fields": [
                { "name": "url", "label": "Webhook URL", "type": "textbox", "value": "" },
                { "name": "channelType", "label": "Channel Type", "type": "textbox", "value": "discord" }
            ],
            "tags": []
        }
    ]))
    .into_response()
}

async fn notification_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Some(id) = body.get("id").and_then(Value::as_u64).filter(|&n| n > 0) {
        let items = match load_radarr_notifications(&st).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if let Some((raw_id, _)) = items
            .into_iter()
            .find(|(_, d)| d.get("id").and_then(Value::as_u64) == Some(id))
        {
            return match st.control.notification_test_channel(&raw_id).await {
                Ok(mut v) => {
                    scrub_arr_field_secrets(&mut v);
                    Json(json!({ "isValid": true, "validationFailures": [], "result": v }))
                        .into_response()
                }
                Err(e) => monarr_err_response(&e),
            };
        }
    }
    let req = match radarr_notification_body_to_upsert(&body, None) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let test_req = json!({
        "channel": req.get("name").cloned().unwrap_or_else(|| json!("radarr-test")),
        "kind": req.get("kind").cloned().unwrap_or_else(|| json!("webhook")),
        "target": req.get("target").cloned().unwrap_or_else(|| json!("")),
        "title": "Radarr Compat Test Notification",
        "message": "Verification test from Monarr Radarr compatibility endpoint",
    });
    match st.control.send_test_notification(test_req).await {
        Ok(mut v) => {
            scrub_arr_field_secrets(&mut v);
            Json(json!({ "isValid": true, "validationFailures": [], "result": v })).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn notification_testall(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let items = match load_radarr_notifications(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut results = Vec::with_capacity(items.len());
    for (raw_id, dto) in items {
        let id = dto.get("id").and_then(Value::as_u64).unwrap_or(0);
        match st.control.notification_test_channel(&raw_id).await {
            Ok(_) => results.push(json!({
                "id": id,
                "isValid": true,
                "validationFailures": [],
            })),
            Err(e) => results.push(json!({
                "id": id,
                "isValid": false,
                "validationFailures": [{
                    "propertyName": "url",
                    "errorMessage": e.to_string(),
                    "severity": "error"
                }],
            })),
        }
    }
    Json(Value::Array(results)).into_response()
}

async fn notification_action(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(action): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
    body_bytes: Bytes,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let body = match parse_optional_json_bytes(&body_bytes) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if action.trim().eq_ignore_ascii_case("test") {
        return notification_test(State(st), headers, Query(q), Json(body)).await;
    }
    json_err(
        StatusCode::BAD_REQUEST,
        format!("unsupported notification action '{action}'"),
    )
}

async fn system_backup_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    arr_compat::system_backup_list(st, DOMAIN, headers, q).await
}

async fn build_radarr_system_tasks(st: &WebAppState) -> Vec<Value> {
    let cmds = st
        .control
        .arr_compat_commands_list(DOMAIN.as_str())
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let mut last_by_name: HashMap<String, &Value> = HashMap::new();
    for cmd in &cmds {
        if let Some(name) = cmd
            .get("name")
            .or_else(|| cmd.get("commandName"))
            .and_then(Value::as_str)
        {
            last_by_name.entry(name.to_ascii_lowercase()).or_insert(cmd);
        }
    }
    let definitions: &[(u64, &str, &str, u64)] = &[
        (1, "RssSync", "RSS Sync", 15),
        (
            2,
            "RefreshMovie",
            "Refresh Monitored Downloads & Movies",
            720,
        ),
        (3, "CheckHealth", "Health Check", 360),
        (4, "Backup", "Backup", 10080),
        (5, "ImportListSync", "Import List Sync", 360),
        (6, "Housekeeping", "Housekeeping", 1440),
        (
            7,
            "RefreshMonitoredDownloads",
            "Check For Finished Download",
            1,
        ),
    ];
    let now_rfc = chrono::Utc::now().to_rfc3339();
    definitions
        .iter()
        .map(|(id, task_name, display_name, interval)| {
            let last_cmd = last_by_name.get(&task_name.to_ascii_lowercase()).copied();
            let last_start = last_cmd
                .and_then(|c| c.get("started").or_else(|| c.get("queued")))
                .and_then(Value::as_str)
                .unwrap_or(&now_rfc);
            let last_exec = last_cmd
                .and_then(|c| c.get("ended").or_else(|| c.get("started")))
                .and_then(Value::as_str)
                .unwrap_or(&now_rfc);
            let duration = last_cmd
                .and_then(|c| c.get("duration"))
                .and_then(Value::as_str)
                .unwrap_or("00:00:00");
            let next_exec =
                (chrono::Utc::now() + chrono::Duration::minutes(*interval as i64)).to_rfc3339();
            json!({
                "id": id,
                "name": display_name,
                "taskName": task_name,
                "interval": interval,
                "lastExecution": last_exec,
                "lastStartTime": last_start,
                "nextExecution": next_exec,
                "lastDuration": duration,
            })
        })
        .collect()
}

async fn system_tasks_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(Value::Array(build_radarr_system_tasks(&st).await)).into_response()
}

async fn system_task_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let tasks = build_radarr_system_tasks(&st).await;
    match tasks
        .into_iter()
        .find(|t| t.get("id").and_then(Value::as_u64) == Some(id))
    {
        Some(task) => Json(task).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("system task {id} not found")),
    }
}

fn validate_log_filename(filename: &str) -> std::result::Result<&str, Response> {
    let trimmed = filename.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(json_err(StatusCode::BAD_REQUEST, "invalid log filename"));
    }
    if trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "log filename must be a plain basename without traversal",
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "log filename contains disallowed characters",
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.ends_with(".log") || lower.ends_with(".txt")) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "log filename must end with .log or .txt",
        ));
    }
    Ok(trimmed)
}

async fn resolve_radarr_log_dir(st: &WebAppState) -> Option<PathBuf> {
    let cfg_val = st.control.get_redacted_config().await.ok()?;
    let data_dir = cfg_val
        .pointer("/general/data_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let clean_dir = validate_canonical_abs_path(data_dir, "data_dir").ok()?;
    let log_dir = PathBuf::from(clean_dir).join("logs");
    std::fs::canonicalize(log_dir).ok().filter(|p| p.is_dir())
}

fn redact_log_text(raw: &str) -> String {
    arr_compat::redact_multiline_log_text(raw)
}

async fn log_file_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(log_dir) = resolve_radarr_log_dir(&st).await else {
        return Json(json!([])).into_response();
    };
    let files: Vec<(String, String)> = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(&log_dir) else {
            return out;
        };
        for entry in rd.flatten() {
            let Ok(fname_os) = entry.file_name().into_string() else {
                continue;
            };
            if validate_log_filename(&fname_os).is_err() {
                continue;
            }
            let entry_path = entry.path();
            let Ok(sym_meta) = std::fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if !sym_meta.file_type().is_file() {
                continue;
            }
            let Ok(canon) = std::fs::canonicalize(&entry_path) else {
                continue;
            };
            if !canon.starts_with(&log_dir) || !canon.is_file() {
                continue;
            }
            let modified = sym_meta
                .modified()
                .ok()
                .map(chrono::DateTime::<chrono::Utc>::from)
                .unwrap_or_else(chrono::Utc::now)
                .to_rfc3339();
            out.push((fname_os, modified));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    })
    .await
    .unwrap_or_default();
    let out: Vec<Value> = files
        .into_iter()
        .enumerate()
        .map(|(idx, (fname, modified))| {
            json!({
                "id": idx as u64 + 1,
                "filename": fname,
                "lastWriteTime": modified,
                "contentsUrl": format!("/radarr/api/v3/log/file/{fname}"),
                "downloadUrl": format!("/radarr/api/v3/log/file/{fname}"),
            })
        })
        .collect();
    Json(Value::Array(out)).into_response()
}

async fn log_file_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(filename): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let safe_name = match validate_log_filename(&filename) {
        Ok(name) => name,
        Err(resp) => return resp,
    };
    let Some(log_dir) = resolve_radarr_log_dir(&st).await else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("log file '{safe_name}' not found"),
        );
    };
    let candidate = log_dir.join(safe_name);
    let Ok(sym_meta) = std::fs::symlink_metadata(&candidate) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("log file '{safe_name}' not found"),
        );
    };
    if !sym_meta.file_type().is_file() {
        return json_err(StatusCode::FORBIDDEN, "log file must be a regular file");
    }
    let Ok(canon) = std::fs::canonicalize(&candidate) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("log file '{safe_name}' not found"),
        );
    };
    if !canon.starts_with(&log_dir) || !canon.is_file() {
        return json_err(StatusCode::BAD_REQUEST, "log file escapes log directory");
    }
    const MAX_LOG_BYTES: usize = 256 * 1024;
    match arr_compat::read_log_tail_bounded(canon, MAX_LOG_BYTES).await {
        Ok(raw_bytes) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            redact_log_text(&String::from_utf8_lossy(&raw_bytes)),
        )
            .into_response(),
        Err(_) => json_err(
            StatusCode::NOT_FOUND,
            format!("log file '{safe_name}' could not be read"),
        ),
    }
}

async fn queue_status(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let mut total: u64 = 0;
    let mut has_errors = false;
    let mut has_warnings = false;
    if let Ok(transfers) = cache.get_transfers(&st).await {
        for t in transfers.iter() {
            let cat_matches = t.category.as_deref().is_some_and(|cat| {
                cat.eq_ignore_ascii_case("movies")
                    || cat.eq_ignore_ascii_case("movie")
                    || cat.eq_ignore_ascii_case("radarr")
                    || cat.eq_ignore_ascii_case("movies-radarr")
            });
            if !cat_matches {
                continue;
            }
            if t.progress >= 1.0
                || matches!(t.state, TransferState::Seeding | TransferState::Completed)
            {
                continue;
            }
            total += 1;
            if t.state == TransferState::Error {
                has_errors = true;
            } else if matches!(t.state, TransferState::Paused | TransferState::Checking) {
                has_warnings = true;
            }
        }
    }
    Json(json!({
        "id": 1,
        "totalCount": total,
        "count": total,
        "unknownCount": 0,
        "errors": has_errors,
        "warnings": has_warnings,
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
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
    let fetch_limit = page.saturating_mul(page_size).min(5000);
    match st.control.radarr_compat_history(fetch_limit).await {
        Ok(v) => Json(paginate_arr_response(v, page, page_size)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn history_since(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Response {
    arr_compat::video_history::history_since(st, DOMAIN, headers, raw_query).await
}

async fn history_movie(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Response {
    arr_compat::video_history::history_movie(st, headers, raw_query).await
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
    let include_unmonitored = q.unmonitored.unwrap_or(false);
    match st.control.radarr_compat_calendar(q.start, q.end).await {
        Ok(Value::Array(items)) if !include_unmonitored => {
            let filtered = items
                .into_iter()
                .filter(|item| {
                    item.get("monitored")
                        .and_then(Value::as_bool)
                        .unwrap_or(true)
                })
                .collect();
            Json(Value::Array(filtered)).into_response()
        }
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn manual_import_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(mut q): Query<ManualImportQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Some(raw_folder) = q.folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        match validate_canonical_abs_path(raw_folder, "folder") {
            Ok(clean) => q.folder = Some(clean),
            Err(resp) => return resp,
        }
    }
    arr_compat::manual_import_get(st, DOMAIN, headers, q).await
}

async fn manual_import_post(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = arr_compat::validate_manual_import_paths(&body) {
        return resp;
    }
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
        Err(e) => monarr_err_response(&e),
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
        Ok(_) => Ok(if fallback_prefix {
            format!("radarr:{id}")
        } else {
            id.to_string()
        }),
        Err(e) if e.is_module_unavailable() => Ok(if fallback_prefix {
            format!("radarr:{id}")
        } else {
            id.to_string()
        }),
        Err(e) => Err(monarr_err_response(&e)),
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

async fn quality_profile_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cfs = crate::sonarr_compat::load_parsed_cfs(&st, MediaKind::Movie).await;
    let cf_refs: Vec<(u64, &monarr_scoring::CustomFormat)> =
        cfs.iter().map(|(cid, cf)| (*cid, cf)).collect();
    let qp = ArrQualityProfile::preset("hd-1080p", MediaKind::Movie);
    let mut dto = qp.to_arr_v3_json(0, &cf_refs);
    if let Some(obj) = dto.as_object_mut() {
        obj.insert("id".to_string(), json!(0));
        obj.insert("name".to_string(), json!(""));
    }
    Json(dto).into_response()
}

async fn quality_definition_limits(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!({ "min": 0, "max": 2000 })).into_response()
}

async fn quality_definition_get(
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
        .arr_compat_quality_definitions(MediaKind::Movie)
        .await
    {
        Ok(Value::Array(arr)) => {
            let found = arr.into_iter().find(|d| {
                d.get("id").and_then(Value::as_u64) == Some(id)
                    || d.pointer("/quality/id").and_then(Value::as_u64) == Some(id)
            });
            match found {
                Some(def) => Json(def).into_response(),
                None => json_err(
                    StatusCode::NOT_FOUND,
                    format!("qualitydefinition {id} not found"),
                ),
            }
        }
        Ok(_) => json_err(
            StatusCode::NOT_FOUND,
            format!("qualitydefinition {id} not found"),
        ),
        Err(e) => monarr_err_response(&e),
    }
}

async fn quality_definition_bulk_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(entries) = body.as_array() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "qualitydefinition/update expects a JSON array",
        );
    };
    if entries.is_empty() || entries.len() > 200 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "qualitydefinition/update expects 1 to 200 definitions",
        );
    }
    for (idx, item) in entries.iter().enumerate() {
        if !item.is_object() {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("qualitydefinition/update entry {idx} must be a JSON object"),
            );
        }
    }
    let mut updated = Vec::with_capacity(entries.len());
    for item in entries {
        let mut req = item.clone();
        if let Some(obj) = req.as_object_mut() {
            obj.insert("kind".to_string(), json!("movie"));
        }
        match st.control.quality_definition_upsert(req).await {
            Ok(v) => updated.push(v),
            Err(e) => {
                if !updated.is_empty() {
                    cache.invalidate_arr_compat().await;
                }
                return monarr_err_response(&e);
            }
        }
    }
    cache.invalidate_arr_compat().await;
    Json(Value::Array(updated)).into_response()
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
        Err(e) => monarr_err_response(&e),
    }
}

async fn custom_format_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "name": "Release Title",
            "implementation": "ReleaseTitleSpecification",
            "implementationName": "Release Title",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Regular Expression", "type": "textbox", "value": "" }]
        },
        {
            "name": "Release Group",
            "implementation": "ReleaseGroupSpecification",
            "implementationName": "Release Group",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Regular Expression", "type": "textbox", "value": "" }]
        },
        {
            "name": "Edition",
            "implementation": "EditionSpecification",
            "implementationName": "Edition",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Regular Expression", "type": "textbox", "value": "" }]
        },
        {
            "name": "Source",
            "implementation": "SourceSpecification",
            "implementationName": "Source",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Source", "type": "select", "value": 0 }]
        },
        {
            "name": "Resolution",
            "implementation": "ResolutionSpecification",
            "implementationName": "Resolution",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Resolution", "type": "select", "value": 1080 }]
        },
        {
            "name": "Language",
            "implementation": "LanguageSpecification",
            "implementationName": "Language",
            "negate": false,
            "required": false,
            "fields": [
                { "name": "value", "label": "Language", "type": "select", "value": 1 },
                { "name": "exceptLanguage", "label": "Except Language", "type": "checkbox", "value": false }
            ]
        },
        {
            "name": "Indexer Flag",
            "implementation": "IndexerFlagSpecification",
            "implementationName": "Indexer Flag",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Flag", "type": "select", "value": 0 }]
        },
        {
            "name": "Size",
            "implementation": "SizeSpecification",
            "implementationName": "Size",
            "negate": false,
            "required": false,
            "fields": [
                { "name": "min", "label": "Minimum Size (GB)", "type": "number", "value": 0 },
                { "name": "max", "label": "Maximum Size (GB)", "type": "number", "value": 100 }
            ]
        },
        {
            "name": "Quality Modifier",
            "implementation": "QualityModifierSpecification",
            "implementationName": "Quality Modifier",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Modifier", "type": "select", "value": 0 }]
        }
    ]))
    .into_response()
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
    }
}

async fn custom_format_bulk_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids = match parse_distinct_positive_ids(&body, "ids") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    let include_opt = body
        .get("includeCustomFormatWhenRenaming")
        .or_else(|| body.get("include_when_renaming"))
        .and_then(Value::as_bool);
    let existing = match st.control.arr_compat_custom_formats(MediaKind::Movie).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let mut targets = Vec::with_capacity(ids.len());
    for &id in &ids {
        let rid =
            match crate::sonarr_compat::resolve_custom_format_id(&st, MediaKind::Movie, id).await {
                Ok(r) => r,
                Err(resp) => return resp,
            };
        let norm = existing
            .iter()
            .enumerate()
            .map(|(idx, cf)| {
                crate::sonarr_compat::normalize_custom_format_dto(
                    cf,
                    idx as u64 + 1,
                    MediaKind::Movie,
                )
            })
            .find(|cf| cf.get("id").and_then(Value::as_u64) == Some(id));
        let Some(cf) = norm else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("customformat {id} not found"),
            );
        };
        targets.push((id, rid, cf));
    }
    let mut updated = Vec::with_capacity(targets.len());
    for (id, rid, cf) in targets {
        let req = json!({
            "id": rid,
            "kind": "movie",
            "name": cf.get("name").and_then(Value::as_str).unwrap_or("Custom Format"),
            "include_when_renaming": include_opt.unwrap_or_else(|| {
                cf.get("includeCustomFormatWhenRenaming")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            }),
            "specifications": cf.get("specifications").cloned().unwrap_or_else(|| json!([])),
        });
        match st.control.custom_format_upsert(req).await {
            Ok(v) => updated.push(crate::sonarr_compat::normalize_custom_format_dto(
                &v,
                id,
                MediaKind::Movie,
            )),
            Err(e) => {
                if !updated.is_empty() {
                    cache.invalidate_arr_compat().await;
                }
                return monarr_err_response(&e);
            }
        }
    }
    cache.invalidate_arr_compat().await;
    Json(Value::Array(updated)).into_response()
}

async fn custom_format_bulk_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids = match parse_distinct_positive_ids(&body, "ids") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    let mut resolved = Vec::with_capacity(ids.len());
    for &id in &ids {
        match crate::sonarr_compat::resolve_custom_format_id(&st, MediaKind::Movie, id).await {
            Ok(rid) => resolved.push(rid),
            Err(resp) => return resp,
        }
    }
    for rid in &resolved {
        if let Err(e) = st.control.delete_custom_format(rid).await {
            cache.invalidate_arr_compat().await;
            return monarr_err_response(&e);
        }
    }
    cache.invalidate_arr_compat().await;
    Json(json!({ "deleted": resolved.len(), "ids": ids })).into_response()
}

fn delay_profile_row_to_radarr(idx: usize, row: &Value) -> Value {
    let raw_id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    let id = radarr_stable_id(raw_id, idx as u64 + 1);
    let pj = row.get("profile_json").unwrap_or(row);
    let order = row
        .get("order_index")
        .or_else(|| pj.get("order"))
        .and_then(Value::as_i64)
        .unwrap_or(idx as i64 + 1);
    json!({
        "id": id,
        "monarrId": raw_id,
        "enableUsenet": pj.get("enableUsenet").or_else(|| pj.get("enable_usenet")).and_then(Value::as_bool).unwrap_or(true),
        "enableTorrent": pj.get("enableTorrent").or_else(|| pj.get("enable_torrent")).and_then(Value::as_bool).unwrap_or(true),
        "preferredProtocol": pj.get("preferredProtocol").or_else(|| pj.get("preferred_protocol")).and_then(Value::as_str).unwrap_or("usenet"),
        "usenetDelay": pj.get("usenetDelay").or_else(|| pj.get("usenet_delay_mins")).and_then(Value::as_u64).unwrap_or(0),
        "torrentDelay": pj.get("torrentDelay").or_else(|| pj.get("torrent_delay_mins")).and_then(Value::as_u64).unwrap_or(0),
        "bypassIfHighestQuality": pj.get("bypassIfHighestQuality").or_else(|| pj.get("bypass_if_highest_quality")).and_then(Value::as_bool).unwrap_or(false),
        "bypassIfAboveCustomFormatScore": pj.get("bypassIfAboveCustomFormatScore").or_else(|| pj.get("bypass_if_above_custom_format_score")).and_then(Value::as_bool).unwrap_or(false),
        "minimumCustomFormatScore": pj.get("minimumCustomFormatScore").or_else(|| pj.get("minimum_custom_format_score")).and_then(Value::as_i64).unwrap_or(0),
        "order": order,
        "tags": pj.get("tags").and_then(Value::as_array).cloned().unwrap_or_default(),
    })
}

fn delay_profile_body_to_req(
    body: &Value,
    id_override: Option<String>,
    order_override: Option<i64>,
) -> Value {
    let order_index = order_override
        .or_else(|| {
            body.get("order")
                .or_else(|| body.get("order_index"))
                .and_then(Value::as_i64)
        })
        .unwrap_or(1);
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Delay Profile");
    let mut profile_json = body.clone();
    if let Some(obj) = profile_json.as_object_mut() {
        obj.insert("order".to_string(), json!(order_index));
    }
    let mut req = json!({
        "kind": "movie",
        "name": name,
        "order_index": order_index,
        "profile_json": profile_json,
    });
    if let Some(rid) = id_override {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("id".to_string(), json!(rid));
        }
    }
    req
}

async fn resolve_delay_profile_row(
    st: &WebAppState,
    id: u64,
) -> std::result::Result<Option<(usize, Value)>, Response> {
    let rows = match st.control.delay_profiles_list(Some(MediaKind::Movie)).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return Err(monarr_err_response(&e)),
    };
    Ok(rows.into_iter().enumerate().find(|(idx, r)| {
        let raw = r.get("id").and_then(Value::as_str).unwrap_or_default();
        radarr_stable_id(raw, *idx as u64 + 1) == id || raw == id.to_string()
    }))
}

async fn delay_profile_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.delay_profiles_list(Some(MediaKind::Movie)).await {
        Ok(Value::Array(mut rows)) => {
            rows.sort_by_key(|r| {
                r.get("order_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(i64::MAX)
            });
            let mapped: Vec<Value> = rows
                .iter()
                .enumerate()
                .map(|(idx, r)| delay_profile_row_to_radarr(idx, r))
                .collect();
            Json(Value::Array(mapped)).into_response()
        }
        Ok(_) => Json(json!([])).into_response(),
        Err(e) if e.is_module_unavailable() => Json(json!([])).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn delay_profile_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match resolve_delay_profile_row(&st, id).await {
        Ok(Some((idx, row))) => Json(delay_profile_row_to_radarr(idx, &row)).into_response(),
        Ok(None) => json_err(
            StatusCode::NOT_FOUND,
            format!("delayprofile {id} not found"),
        ),
        Err(resp) => resp,
    }
}

async fn delay_profile_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "delayprofile expects a JSON object",
        );
    }
    let req = delay_profile_body_to_req(&body, None, None);
    match st.control.upsert_delay_profile(req).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            (
                StatusCode::CREATED,
                Json(delay_profile_row_to_radarr(0, &v)),
            )
                .into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn delay_profile_update(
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
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "delayprofile expects a JSON object",
        );
    }
    let existing = match resolve_delay_profile_row(&st, id).await {
        Ok(Some((idx, row))) => (idx, row),
        Ok(None) => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("delayprofile {id} not found"),
            );
        }
        Err(resp) => return resp,
    };
    let raw_id = existing
        .1
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let req = delay_profile_body_to_req(&body, Some(raw_id), None);
    match st.control.upsert_delay_profile(req).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(delay_profile_row_to_radarr(existing.0, &v)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn delay_profile_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let existing = match resolve_delay_profile_row(&st, id).await {
        Ok(Some((_, row))) => row,
        Ok(None) => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("delayprofile {id} not found"),
            );
        }
        Err(resp) => return resp,
    };
    let raw_id = existing
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match st.control.delete_delay_profile(raw_id).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn delay_profile_reorder(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ReorderQuery>,
    body_bytes: Bytes,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let body = match parse_optional_json_bytes(&body_bytes) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let after_id = q
        .after
        .or_else(|| body.get("after").and_then(Value::as_u64));
    let mut rows = match st.control.delay_profiles_list(Some(MediaKind::Movie)).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    rows.sort_by_key(|r| {
        r.get("order_index")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX)
    });
    let Some(pos) = rows.iter().enumerate().position(|(idx, r)| {
        let raw = r.get("id").and_then(Value::as_str).unwrap_or_default();
        radarr_stable_id(raw, idx as u64 + 1) == id || raw == id.to_string()
    }) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("delayprofile {id} not found"),
        );
    };
    let moved = rows.remove(pos);
    let insert_idx = match after_id {
        Some(target) if target > 0 => rows
            .iter()
            .enumerate()
            .position(|(idx, r)| {
                let raw = r.get("id").and_then(Value::as_str).unwrap_or_default();
                radarr_stable_id(raw, idx as u64 + 1) == target || raw == target.to_string()
            })
            .map(|p| p + 1)
            .unwrap_or(rows.len()),
        _ => 0,
    };
    rows.insert(insert_idx, moved);

    let mut out = Vec::with_capacity(rows.len());
    for (new_idx, row) in rows.iter().enumerate() {
        let raw_id = row
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let pj = row.get("profile_json").unwrap_or(row);
        let req = delay_profile_body_to_req(pj, Some(raw_id), Some((new_idx + 1) as i64));
        match st.control.upsert_delay_profile(req).await {
            Ok(saved) => out.push(delay_profile_row_to_radarr(new_idx, &saved)),
            Err(e) => return monarr_err_response(&e),
        }
    }
    cache.invalidate_arr_compat().await;
    Json(Value::Array(out)).into_response()
}

fn release_profile_row_to_radarr(idx: usize, row: &Value) -> Value {
    let raw_id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    let id = radarr_stable_id(raw_id, idx as u64 + 1);
    let pj = row.get("profile_json").unwrap_or(row);
    json!({
        "id": id,
        "monarrId": raw_id,
        "name": row.get("name").or_else(|| pj.get("name")).and_then(Value::as_str).unwrap_or("Release Profile"),
        "enabled": row.get("enabled").or_else(|| pj.get("enabled")).and_then(Value::as_bool).unwrap_or(true),
        "required": pj.get("required").cloned().unwrap_or_else(|| json!([])),
        "ignored": pj.get("ignored").cloned().unwrap_or_else(|| json!([])),
        "indexerId": pj.get("indexerId").or_else(|| pj.get("indexer_id")).and_then(Value::as_u64).unwrap_or(0),
        "tags": pj.get("tags").and_then(Value::as_array).cloned().unwrap_or_default(),
    })
}

fn release_profile_body_to_req(body: &Value, id_override: Option<String>) -> Value {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Release Profile");
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let mut req = json!({
        "kind": "movie",
        "name": name,
        "enabled": enabled,
        "profile_json": body,
    });
    if let Some(rid) = id_override {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("id".to_string(), json!(rid));
        }
    }
    req
}

async fn resolve_release_profile_row(
    st: &WebAppState,
    id: u64,
) -> std::result::Result<Option<(usize, Value)>, Response> {
    let rows = match st
        .control
        .release_profiles_list(Some(MediaKind::Movie))
        .await
    {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return Err(monarr_err_response(&e)),
    };
    Ok(rows.into_iter().enumerate().find(|(idx, r)| {
        let raw = r.get("id").and_then(Value::as_str).unwrap_or_default();
        radarr_stable_id(raw, *idx as u64 + 1) == id || raw == id.to_string()
    }))
}

async fn release_profile_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st
        .control
        .release_profiles_list(Some(MediaKind::Movie))
        .await
    {
        Ok(Value::Array(rows)) => {
            let mapped: Vec<Value> = rows
                .iter()
                .enumerate()
                .map(|(idx, r)| release_profile_row_to_radarr(idx, r))
                .collect();
            Json(Value::Array(mapped)).into_response()
        }
        Ok(_) => Json(json!([])).into_response(),
        Err(e) if e.is_module_unavailable() => Json(json!([])).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn release_profile_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match resolve_release_profile_row(&st, id).await {
        Ok(Some((idx, row))) => Json(release_profile_row_to_radarr(idx, &row)).into_response(),
        Ok(None) => json_err(
            StatusCode::NOT_FOUND,
            format!("releaseprofile {id} not found"),
        ),
        Err(resp) => resp,
    }
}

async fn release_profile_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "releaseprofile expects a JSON object",
        );
    }
    let req = release_profile_body_to_req(&body, None);
    match st.control.upsert_release_profile(req).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            (
                StatusCode::CREATED,
                Json(release_profile_row_to_radarr(0, &v)),
            )
                .into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn release_profile_update(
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
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "releaseprofile expects a JSON object",
        );
    }
    let existing = match resolve_release_profile_row(&st, id).await {
        Ok(Some((idx, row))) => (idx, row),
        Ok(None) => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("releaseprofile {id} not found"),
            );
        }
        Err(resp) => return resp,
    };
    let raw_id = existing
        .1
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let req = release_profile_body_to_req(&body, Some(raw_id));
    match st.control.upsert_release_profile(req).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(release_profile_row_to_radarr(existing.0, &v)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn release_profile_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let existing = match resolve_release_profile_row(&st, id).await {
        Ok(Some((_, row))) => row,
        Ok(None) => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("releaseprofile {id} not found"),
            );
        }
        Err(resp) => return resp,
    };
    let raw_id = existing
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match st.control.delete_release_profile(raw_id).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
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
    let ids = match parse_distinct_positive_ids(&body, "movieIds") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    if let Some(root) = body
        .get("rootFolderPath")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        if let Err(resp) = validate_canonical_abs_path(root, "rootFolderPath") {
            return resp;
        }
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
            Err(e) => return monarr_err_response(&e),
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
    let ids = match parse_distinct_positive_ids(&body, "movieIds") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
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
            return monarr_err_response(&e);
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
        Err(e) => monarr_err_response(&e),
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
    let mut dto = json!({
        "id": id,
        "monarrId": raw_id,
        "name": row.get("name").cloned().unwrap_or_else(|| json!("Import List")),
        "enabled": row.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        "enableAuto": row.get("enable_auto_add").and_then(Value::as_bool).unwrap_or(true),
        "searchOnAdd": row.get("search_on_add").and_then(Value::as_bool).unwrap_or(false),
        "implementation": row.get("provider").cloned().unwrap_or_else(|| json!("rss_feed")),
        "rootFolderPath": row.get("root_path").cloned().unwrap_or_else(|| json!("/media/movies")),
        "fields": [],
    });
    scrub_arr_field_secrets(&mut dto);
    dto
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
        Err(e) if e.is_module_unavailable() => Json(json!([])).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn importlist_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let req = radarr_import_list_body_to_req(&body, None);
    match st.control.upsert_import_list(req).await {
        Ok(v) => (StatusCode::CREATED, Json(import_list_row_to_radarr(0, &v))).into_response(),
        Err(e) => monarr_err_response(&e),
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
        Err(e) => monarr_err_response(&e),
    }
}

async fn importlist_update(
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
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let resolved = resolve_radarr_import_list_id(&st, id)
        .await
        .unwrap_or_else(|| id.to_string());
    let req = radarr_import_list_body_to_req(&body, Some(resolved));
    match st.control.upsert_import_list(req).await {
        Ok(v) => Json(import_list_row_to_radarr(0, &v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn importlist_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let Some(resolved) = resolve_radarr_import_list_id(&st, id).await else {
        return json_err(StatusCode::NOT_FOUND, format!("importlist {id} not found"));
    };
    match st.control.delete_import_list(&resolved).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn importlist_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "name": "TMDb List",
            "implementationName": "TMDb List",
            "implementation": "TMDbListImport",
            "configContract": "TMDbListSettings",
            "listType": "tmdb",
            "enabled": true,
            "enableAuto": true,
            "searchOnAdd": false,
            "minimumAvailability": "released",
            "minRefreshInterval": "12:00:00",
            "fields": [
                { "name": "listId", "label": "List ID", "type": "textbox", "value": "" }
            ],
            "tags": []
        },
        {
            "name": "Trakt List",
            "implementationName": "Trakt List",
            "implementation": "TraktListImport",
            "configContract": "TraktListSettings",
            "listType": "trakt",
            "enabled": true,
            "enableAuto": true,
            "searchOnAdd": false,
            "minimumAvailability": "released",
            "minRefreshInterval": "12:00:00",
            "fields": [
                { "name": "username", "label": "Username", "type": "textbox", "value": "" },
                { "name": "listname", "label": "List Name", "type": "textbox", "value": "" }
            ],
            "tags": []
        },
        {
            "name": "IMDb List",
            "implementationName": "IMDb List",
            "implementation": "IMDbListImport",
            "configContract": "IMDbListSettings",
            "listType": "imdb",
            "enabled": true,
            "enableAuto": true,
            "searchOnAdd": false,
            "minimumAvailability": "released",
            "minRefreshInterval": "12:00:00",
            "fields": [
                { "name": "listId", "label": "List ID", "type": "textbox", "value": "" }
            ],
            "tags": []
        },
        {
            "name": "RSS List",
            "implementationName": "RSS List",
            "implementation": "RSSImport",
            "configContract": "RSSImportSettings",
            "listType": "other",
            "enabled": true,
            "enableAuto": true,
            "searchOnAdd": false,
            "minimumAvailability": "released",
            "minRefreshInterval": "06:00:00",
            "fields": [
                { "name": "link", "label": "RSS URL", "type": "textbox", "value": "" }
            ],
            "tags": []
        }
    ]))
    .into_response()
}

fn validate_import_list_payload(body: &Value) -> Vec<Value> {
    let mut failures = Vec::new();
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if name.is_empty() {
        failures.push(json!({
            "propertyName": "name",
            "errorMessage": "Import list name must not be empty",
            "severity": "error"
        }));
    }
    let provider = body
        .get("provider")
        .or_else(|| body.get("implementation"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if provider.is_empty() {
        failures.push(json!({
            "propertyName": "implementation",
            "errorMessage": "Import list implementation/provider is required",
            "severity": "error"
        }));
    }
    if let Some(root) = body
        .get("rootFolderPath")
        .or_else(|| body.get("root_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if validate_canonical_abs_path(root, "rootFolderPath").is_err() {
            failures.push(json!({
                "propertyName": "rootFolderPath",
                "errorMessage": "Root folder path must be a canonical absolute path",
                "severity": "error"
            }));
        }
    }
    if let Some(fields) = body.get("fields").and_then(Value::as_array) {
        for f in fields {
            let fname = f.get("name").and_then(Value::as_str).unwrap_or_default();
            if fname.eq_ignore_ascii_case("link") || fname.eq_ignore_ascii_case("url") {
                if let Some(raw_url) = f.get("value").and_then(Value::as_str).map(str::trim) {
                    if !raw_url.is_empty() {
                        let ok = url::Url::parse(raw_url).is_ok_and(|u| {
                            u.scheme().eq_ignore_ascii_case("http")
                                || u.scheme().eq_ignore_ascii_case("https")
                        });
                        if !ok {
                            failures.push(json!({
                                "propertyName": fname,
                                "errorMessage": "URL must be a valid http(s) URL",
                                "severity": "error"
                            }));
                        }
                    }
                }
            }
        }
    }
    failures
}

async fn importlist_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let failures = validate_import_list_payload(&body);
    if !failures.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(Value::Array(failures))).into_response();
    }
    // Verify the import lists subsystem is enabled and reachable.
    if let Err(e) = st.control.list_import_lists(Some(MediaKind::Movie)).await {
        return monarr_err_response(&e);
    }
    Json(json!({ "isValid": true, "validationFailures": [] })).into_response()
}

async fn importlist_testall(
    State(st): State<WebAppState>,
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
        Err(e) => return monarr_err_response(&e),
    };
    let mut results = Vec::with_capacity(lists.len());
    for (idx, row) in lists.iter().enumerate() {
        let dto = import_list_row_to_radarr(idx, row);
        let id = dto
            .get("id")
            .and_then(Value::as_u64)
            .unwrap_or(idx as u64 + 1);
        let failures = validate_import_list_payload(&dto);
        results.push(json!({
            "id": id,
            "isValid": failures.is_empty(),
            "validationFailures": failures,
        }));
    }
    Json(Value::Array(results)).into_response()
}

async fn importlist_action(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(action): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
    body_bytes: Bytes,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let body = match parse_optional_json_bytes(&body_bytes) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let action_norm = action.trim().to_ascii_lowercase();
    if action_norm != "sync" && action_norm != "importlistsync" {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported importlist action '{action}'"),
        );
    }
    if let Some(target_id) = body.get("id").and_then(Value::as_u64).filter(|&n| n > 0) {
        let Some(resolved) = resolve_radarr_import_list_id(&st, target_id).await else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("importlist {target_id} not found"),
            );
        };
        return match st.control.sync_import_list(&resolved).await {
            Ok(rep) => {
                cache.invalidate_library_and_wanted().await;
                Json(json!({ "synced": 1, "reports": [rep] })).into_response()
            }
            Err(e) => monarr_err_response(&e),
        };
    }
    let lists = match st.control.list_import_lists(Some(MediaKind::Movie)).await {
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

async fn importlist_bulk_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let ids = match parse_distinct_positive_ids(&body, "ids") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    if let Some(root) = body
        .get("rootFolderPath")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        if let Err(resp) = validate_canonical_abs_path(root, "rootFolderPath") {
            return resp;
        }
    }
    let existing = match st.control.list_import_lists(Some(MediaKind::Movie)).await {
        Ok(v) => v
            .get("items")
            .and_then(Value::as_array)
            .or_else(|| v.as_array())
            .cloned()
            .unwrap_or_default(),
        Err(e) => return monarr_err_response(&e),
    };
    let mut resolved_rows = Vec::with_capacity(ids.len());
    for &id in &ids {
        let matched = existing.iter().enumerate().find(|(idx, r)| {
            r.get("id").and_then(Value::as_str).is_some_and(|raw| {
                radarr_stable_id(raw, *idx as u64 + 1) == id || raw == id.to_string()
            })
        });
        let Some((idx, row)) = matched else {
            return json_err(StatusCode::NOT_FOUND, format!("importlist {id} not found"));
        };
        resolved_rows.push((idx, row.clone()));
    }
    let mut updated = Vec::with_capacity(resolved_rows.len());
    for (idx, row) in resolved_rows {
        let raw_id = row
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut merged = import_list_row_to_radarr(idx, &row);
        if let Some(obj) = merged.as_object_mut() {
            for k in [
                "enabled",
                "enable",
                "enableAuto",
                "searchOnAdd",
                "rootFolderPath",
                "qualityProfileId",
                "tags",
            ] {
                if let Some(val) = body.get(k) {
                    obj.insert(k.to_string(), val.clone());
                }
            }
        }
        let req = radarr_import_list_body_to_req(&merged, Some(raw_id));
        match st.control.upsert_import_list(req).await {
            Ok(v) => updated.push(import_list_row_to_radarr(idx, &v)),
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(Value::Array(updated)).into_response()
}

async fn importlist_bulk_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let ids = match parse_distinct_positive_ids(&body, "ids") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    let mut resolved = Vec::with_capacity(ids.len());
    for &id in &ids {
        let Some(rid) = resolve_radarr_import_list_id(&st, id).await else {
            return json_err(StatusCode::NOT_FOUND, format!("importlist {id} not found"));
        };
        resolved.push(rid);
    }
    for rid in &resolved {
        if let Err(e) = st.control.delete_import_list(rid).await {
            return monarr_err_response(&e);
        }
    }
    Json(json!({ "deleted": resolved.len(), "ids": ids })).into_response()
}

async fn importlist_movie_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    use crate::auth::tracking::{filter_feed, Source};
    let mut v = match st.control.movie_discover_recommendations().await {
        Ok(v) => v,
        Err(e) if e.is_module_unavailable() => return Json(json!([])).into_response(),
        Err(e) => return monarr_err_response(&e),
    };
    if let Err(resp) = filter_feed(&st, &mut v, "movie", Source::Raw).await {
        return resp;
    }
    match v {
        Value::Array(items) => {
            let mapped: Vec<Value> = items
                .into_iter()
                .map(|it| {
                    let tmdb_id = it.get("tmdbId").and_then(Value::as_u64).unwrap_or(0);
                    let title = it.get("title").and_then(Value::as_str).unwrap_or("");
                    let year = it.get("year").and_then(Value::as_u64).unwrap_or(0);
                    json!({
                        "tmdbId": tmdb_id,
                        "title": title,
                        "year": year,
                        "isExcluded": false,
                        "isExisting": it.get("inLibrary").and_then(Value::as_bool).unwrap_or(false),
                        "isRecommendation": true,
                        "lists": [],
                    })
                })
                .collect();
            crate::auth::with_no_store_private(Json(Value::Array(mapped)).into_response())
        }
        v => crate::auth::with_no_store_private(Json(v).into_response()),
    }
}

async fn importlist_movie_add(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    movie_import_bulk(State(st), Extension(cache), headers, Query(q), Json(body)).await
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
        Err(e) => return monarr_err_response(&e),
    };
    let item_id = resolve_monarr_movie_id(&movie_val, movie_id);
    let rep = match st
        .control
        .interactive_search(&item_id, json!({ "user_invoked": true }))
        .await
    {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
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
        let handle = arr_compat::store_candidate_handle(DOMAIN, &item_id, cand.clone());
        let redacted_cand = arr_compat::redact_candidate_for_response(&cand, &handle);
        let title = cand
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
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
            "downloadUrl": "[REDACTED]",
            "candidateHandle": handle,
            "infoHash": cand.get("info_hash").cloned().unwrap_or(Value::Null),
            "protocol": cand.get("protocol").and_then(Value::as_str).unwrap_or("torrent"),
            "seeders": cand.get("seeders").cloned().unwrap_or(Value::Null),
            "leechers": cand.get("leechers").cloned().unwrap_or(Value::Null),
            "movieId": movie_id,
            "candidate": redacted_cand,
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
        Err(e) => return monarr_err_response(&e),
    };
    let item_id = resolve_monarr_movie_id(&movie_val, movie_id);
    let cand = if let Some(handle) = arr_compat::extract_candidate_handle(&body) {
        let Some(resolved) = arr_compat::resolve_candidate_handle(&handle, DOMAIN, &item_id) else {
            return json_err(
                StatusCode::NOT_FOUND,
                "release candidate handle is expired or does not match movie",
            );
        };
        resolved
    } else if let Some(c) = body.get("candidate") {
        if c.get("download_url")
            .and_then(Value::as_str)
            .is_some_and(|u| u.trim() == "[REDACTED]")
        {
            return json_err(
                StatusCode::BAD_REQUEST,
                "redacted release candidate requires a valid candidateHandle",
            );
        }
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
        Err(e) => monarr_err_response(&e),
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
        Err(e) => return monarr_err_response(&e),
    };
    let item_id = resolve_monarr_movie_id(&movie_val, movie_id);
    let preview = match st.control.rename_preview(&item_id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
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

async fn remove_owned_queue_record(
    st: &WebAppState,
    id: u64,
    q: &QueueDeleteQuery,
) -> monarr_core::Result<Value> {
    st.control
        .arr_compat_queue_delete(
            MediaKind::Movie,
            id,
            q.remove_from_client.unwrap_or(true),
            q.blocklist.unwrap_or(false),
            q.skip_redownload.unwrap_or(false),
        )
        .await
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
    let result = remove_owned_queue_record(&st, id, &q).await;
    cache.invalidate_transfers().await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => monarr_err_response(&error),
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
    let Some(ids) = arr_compat::queue_delete_ids(&body) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "expected 1 to 200 distinct queue IDs",
        );
    };
    let mut results = Vec::with_capacity(ids.len());
    for &id in &ids {
        match remove_owned_queue_record(&st, id, &q).await {
            Ok(value) => results.push(value),
            Err(error) => {
                cache.invalidate_transfers().await;
                return monarr_err_response(&error);
            }
        }
    }
    cache.invalidate_transfers().await;
    Json(Value::Array(results)).into_response()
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
        Err(e) => return monarr_err_response(&e),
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

async fn blocklist_movie(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<MovieIdQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(movie_id) = q.movie_id.filter(|&id| id > 0) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "GET /blocklist/movie requires positive 'movieId'",
        );
    };
    let movie_val = match st.control.radarr_compat_movie_get(movie_id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let item_id = resolve_monarr_movie_id(&movie_val, movie_id);
    let rows = match st.control.blocklist_list(Some(&item_id)).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let mapped: Vec<Value> = rows
        .iter()
        .map(|row| {
            let mut dto = map_blocklist_row_to_radarr(row);
            if let Some(obj) = dto.as_object_mut() {
                obj.insert("movieId".to_string(), json!(movie_id));
            }
            dto
        })
        .collect();
    Json(Value::Array(mapped)).into_response()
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
        Err(e) => return monarr_err_response(&e),
    };
    let Some(uuid) = resolve_blocklist_uuid(&rows, &id) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("blocklist entry '{id}' not found"),
        );
    };
    match st.control.blocklist_remove(&uuid).await {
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
        Err(e) => return monarr_err_response(&e),
    };
    let mut deleted = 0usize;
    for raw in ids {
        if let Some(uuid) = resolve_blocklist_uuid(&rows, &raw) {
            if let Err(e) = st.control.blocklist_remove(&uuid).await {
                return monarr_err_response(&e);
            }
            deleted += 1;
        }
    }
    Json(json!({ "deleted": deleted })).into_response()
}

fn radarr_principal_key(
    cfg: &monarr_core::config::WebConfig,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> String {
    let raw_key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| query_apikey.map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            cfg.radarr_compat_api_key
                .as_ref()
                .map(|s| s.expose_secret().trim())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("local");
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in raw_key.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("p{hash:016x}")
}

async fn collect_confined_fs_roots(st: &WebAppState) -> Vec<PathBuf> {
    let mut raw_roots: Vec<String> = Vec::new();
    let mut data_dir: Option<PathBuf> = None;
    if let Ok(Value::Array(roots)) = st.control.radarr_compat_root_folders().await {
        for r in roots {
            if let Some(p) = r.get("path").and_then(Value::as_str) {
                raw_roots.push(p.to_string());
            }
        }
    }
    if let Ok(cfg) = st.control.get_redacted_config().await {
        data_dir = cfg
            .pointer("/general/data_dir")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| std::fs::canonicalize(s).ok());
        for ptr in [
            "/media/movie_root",
            "/media/tv_root",
            "/media/music_root",
            "/media/book_root",
        ] {
            if let Some(p) = cfg.pointer(ptr).and_then(Value::as_str) {
                raw_roots.push(p.to_string());
            }
        }
        for ptr in [
            "/media/movie_extra_roots",
            "/media/discovery_roots",
            "/storage/download_roots",
            "/storage/media_roots",
        ] {
            if let Some(arr) = cfg.pointer(ptr).and_then(Value::as_array) {
                for item in arr {
                    if let Some(p) = item
                        .as_str()
                        .or_else(|| item.get("path").and_then(Value::as_str))
                    {
                        raw_roots.push(p.to_string());
                    }
                }
            }
        }
    }
    if let Ok(stats) = st.control.storage_stats().await {
        if let Some(arr) = stats.get("download_roots").and_then(Value::as_array) {
            for item in arr {
                if let Some(p) = item
                    .as_str()
                    .or_else(|| item.get("path").and_then(Value::as_str))
                {
                    raw_roots.push(p.to_string());
                }
            }
        }
    }
    let mut canonical = Vec::new();
    let mut seen = HashSet::new();
    for raw in raw_roots {
        let Ok(clean) = validate_canonical_abs_path(&raw, "root") else {
            continue;
        };
        if let Ok(canon) = std::fs::canonicalize(&clean) {
            if canon.is_dir()
                && !is_forbidden_root_folder_path(&canon, data_dir.as_deref())
                && seen.insert(canon.clone())
            {
                canonical.push(canon);
            }
        }
    }
    canonical
}

fn path_within_roots(candidate: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| candidate.starts_with(root))
}

fn resolve_confined_fs_path(
    raw_path: &str,
    roots: &[PathBuf],
) -> std::result::Result<PathBuf, Response> {
    if roots.is_empty() {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "no configured media or download roots are accessible",
        ));
    }
    let clean = validate_canonical_abs_path(raw_path, "path")?;
    let target = PathBuf::from(&clean);
    match std::fs::canonicalize(&target) {
        Ok(canon) => {
            if !path_within_roots(&canon, roots) {
                return Err(json_err(
                    StatusCode::FORBIDDEN,
                    "requested path is outside configured media/download roots",
                ));
            }
            Ok(canon)
        }
        Err(_) => {
            // Check nearest existing ancestor fail-closed so nonexistent paths outside roots still return 403.
            let mut probe = target.as_path();
            while let Some(parent) = probe.parent() {
                if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                    if !path_within_roots(&canon_parent, roots) {
                        return Err(json_err(
                            StatusCode::FORBIDDEN,
                            "requested path is outside configured media/download roots",
                        ));
                    }
                    return Err(json_err(
                        StatusCode::NOT_FOUND,
                        format!("path '{clean}' not found"),
                    ));
                }
                probe = parent;
            }
            Err(json_err(
                StatusCode::FORBIDDEN,
                "requested path is outside configured media/download roots",
            ))
        }
    }
}

fn is_video_media_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|ext| {
            matches!(
                ext.as_str(),
                "mkv" | "mp4" | "avi" | "m4v" | "mov" | "ts" | "m2ts" | "wmv" | "webm" | "iso"
            )
        })
}

async fn filesystem_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<FilesystemQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let roots = collect_confined_fs_roots(&st).await;
    let raw_path = q.path.as_deref().map(str::trim).unwrap_or_default();
    if raw_path.is_empty() {
        let dirs: Vec<Value> = roots
            .iter()
            .map(|r| {
                let name = r
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| r.to_string_lossy().into_owned());
                json!({
                    "type": "folder",
                    "name": name,
                    "path": r.to_string_lossy(),
                    "lastModified": chrono::Utc::now().to_rfc3339(),
                })
            })
            .collect();
        return Json(json!({
            "parent": Value::Null,
            "directories": dirs,
            "files": [],
        }))
        .into_response();
    }
    let _allow_no_slash = q.allow_folders_without_trailing_slashes.unwrap_or(true);
    let canon = match resolve_confined_fs_path(raw_path, &roots) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if !canon.is_dir() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "filesystem path is not a directory",
        );
    }
    let parent = canon
        .parent()
        .filter(|p| path_within_roots(p, &roots))
        .map(|p| json!(p.to_string_lossy()))
        .unwrap_or(Value::Null);
    let include_files = q.include_files.unwrap_or(false);
    let mut directories = Vec::new();
    let mut files = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&canon) {
        for entry in rd.flatten().take(500) {
            let Ok(child_canon) = std::fs::canonicalize(entry.path()) else {
                continue;
            };
            if !path_within_roots(&child_canon, &roots) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let meta = std::fs::metadata(&child_canon).ok();
            let modified = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .map(chrono::DateTime::<chrono::Utc>::from)
                .unwrap_or_else(chrono::Utc::now)
                .to_rfc3339();
            if child_canon.is_dir() {
                directories.push(json!({
                    "type": "folder",
                    "name": name,
                    "path": child_canon.to_string_lossy(),
                    "lastModified": modified,
                }));
            } else if include_files && child_canon.is_file() {
                files.push(json!({
                    "type": "file",
                    "name": name,
                    "path": child_canon.to_string_lossy(),
                    "extension": child_canon.extension().and_then(|e| e.to_str()).map(|e| format!(".{e}")).unwrap_or_default(),
                    "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
                    "lastModified": modified,
                }));
            }
        }
    }
    directories.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    files.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Json(json!({
        "parent": parent,
        "directories": directories,
        "files": files,
    }))
    .into_response()
}

async fn filesystem_type(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<FilesystemQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(raw_path) = q.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "GET /filesystem/type requires 'path'",
        );
    };
    let roots = collect_confined_fs_roots(&st).await;
    let canon = match resolve_confined_fs_path(raw_path, &roots) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let kind = if canon.is_dir() { "folder" } else { "file" };
    Json(json!({ "type": kind })).into_response()
}

async fn filesystem_mediafiles(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<FilesystemQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(raw_path) = q.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "GET /filesystem/mediafiles requires 'path'",
        );
    };
    let roots = collect_confined_fs_roots(&st).await;
    let canon = match resolve_confined_fs_path(raw_path, &roots) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if !canon.is_dir() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "filesystem/mediafiles path must be a directory",
        );
    }
    let mut media_files = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&canon) {
        for entry in rd.flatten().take(500) {
            let Ok(child_canon) = std::fs::canonicalize(entry.path()) else {
                continue;
            };
            if !path_within_roots(&child_canon, &roots)
                || !child_canon.is_file()
                || !is_video_media_extension(&child_canon)
            {
                continue;
            }
            let rel = child_canon
                .strip_prefix(&canon)
                .ok()
                .and_then(|p| p.to_str())
                .unwrap_or_default();
            media_files.push(json!({
                "path": child_canon.to_string_lossy(),
                "relativePath": rel,
                "name": entry.file_name().to_string_lossy(),
            }));
        }
    }
    media_files.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Json(Value::Array(media_files)).into_response()
}

async fn history_failed_post(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "history id must be positive");
    }
    let history = match st.control.radarr_compat_history(500).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let records = history
        .get("records")
        .and_then(Value::as_array)
        .or_else(|| history.as_array())
        .cloned()
        .unwrap_or_default();
    let Some(matched) = records
        .into_iter()
        .find(|r| r.get("id").and_then(Value::as_u64) == Some(id))
    else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("history record {id} not found"),
        );
    };
    let download_id = matched
        .get("downloadId")
        .or_else(|| matched.pointer("/data/downloadId"))
        .or_else(|| matched.pointer("/data/infoHash"))
        .or_else(|| matched.get("infoHash"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let Some(info_hash) = download_id else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("history record {id} has no downloadId/infoHash to mark failed"),
        );
    };
    let source_title = matched
        .get("sourceTitle")
        .and_then(Value::as_str)
        .unwrap_or("radarr-compat");
    let reason = format!("Marked failed via Radarr API (history {id}: {source_title})");
    match st.control.blocklist_transfer(&info_hash, &reason).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            cache.invalidate_library_and_wanted().await;
            Json(json!({
                "id": id,
                "downloadId": info_hash,
                "markedFailed": true,
                "blocklist": v,
            }))
            .into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn extract_alttitles_for_movie(movie: &Value) -> Vec<Value> {
    let Some(movie_id) = movie.get("id").and_then(Value::as_u64) else {
        return Vec::new();
    };
    let primary = movie
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(orig) = movie
        .get("originalTitle")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(primary))
    {
        if seen.insert(orig.to_ascii_lowercase()) {
            let aid = radarr_stable_id(&format!("alt:{movie_id}:orig:{orig}"), 1);
            out.push(json!({
                "id": aid,
                "sourceType": "tmdb",
                "movieMetadataId": movie_id,
                "title": orig,
                "cleanTitle": monarr_scoring::normalize_search_title(orig),
            }));
        }
    }

    if let Some(alts) = movie.get("alternateTitles").and_then(Value::as_array) {
        for (idx, entry) in alts.iter().take(100).enumerate() {
            let title = entry
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| entry.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(t) = title else {
                continue;
            };
            if !seen.insert(t.to_ascii_lowercase()) {
                continue;
            }
            let aid = entry
                .get("id")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
                .unwrap_or_else(|| {
                    radarr_stable_id(&format!("alt:{movie_id}:{idx}:{t}"), idx as u64 + 2)
                });
            out.push(json!({
                "id": aid,
                "sourceType": entry.get("sourceType").and_then(Value::as_str).unwrap_or("tmdb"),
                "movieMetadataId": movie_id,
                "title": t,
                "cleanTitle": monarr_scoring::normalize_search_title(t),
            }));
        }
    }
    out
}

async fn alttitle_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<MovieIdQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Some(mid) = q.movie_id {
        if mid == 0 {
            return json_err(StatusCode::BAD_REQUEST, "movieId must be positive");
        }
        return match st.control.radarr_compat_movie_get(mid).await {
            Ok(movie) => Json(Value::Array(extract_alttitles_for_movie(&movie))).into_response(),
            Err(e) => monarr_err_response(&e),
        };
    }
    let movies = match st.control.radarr_compat_movie_list(None).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let mut out = Vec::new();
    for m in &movies {
        out.extend(extract_alttitles_for_movie(m));
    }
    Json(Value::Array(out)).into_response()
}

async fn alttitle_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let movies = match st.control.radarr_compat_movie_list(None).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    for m in &movies {
        if let Some(found) = extract_alttitles_for_movie(m)
            .into_iter()
            .find(|a| a.get("id").and_then(Value::as_u64) == Some(id))
        {
            return Json(found).into_response();
        }
    }
    json_err(StatusCode::NOT_FOUND, format!("alttitle {id} not found"))
}

fn validate_autotagging_payload(body: &Value) -> std::result::Result<Value, Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "autotagging expects a JSON object",
        ));
    };
    let Some(name) = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "autotagging requires non-empty 'name' (<= 128 chars)",
        ));
    };
    let specs = obj
        .get("specifications")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tags: Vec<u64> = obj
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    Ok(json!({
        "name": name,
        "removeTagsAutomatically": obj.get("removeTagsAutomatically").and_then(Value::as_bool).unwrap_or(false),
        "tags": tags,
        "specifications": specs,
    }))
}

async fn autotagging_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "name": "Genre",
            "implementation": "GenreSpecification",
            "implementationName": "Genre",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Genres", "type": "tag", "value": [] }]
        },
        {
            "name": "Original Language",
            "implementation": "OriginalLanguageSpecification",
            "implementationName": "Original Language",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Language", "type": "select", "value": 1 }]
        },
        {
            "name": "Root Folder",
            "implementation": "RootFolderSpecification",
            "implementationName": "Root Folder",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Root Folder", "type": "textbox", "value": "" }]
        },
        {
            "name": "Year",
            "implementation": "YearSpecification",
            "implementationName": "Year",
            "negate": false,
            "required": false,
            "fields": [
                { "name": "min", "label": "Min Year", "type": "number", "value": 1900 },
                { "name": "max", "label": "Max Year", "type": "number", "value": 2100 }
            ]
        },
        {
            "name": "Monitored",
            "implementation": "MonitoredSpecification",
            "implementationName": "Monitored",
            "negate": false,
            "required": false,
            "fields": []
        }
    ]))
    .into_response()
}

async fn autotagging_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st
        .control
        .arr_compat_custom_filters("radarr", "autotagging", json!({ "action": "list" }))
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) if e.is_module_unavailable() => Json(json!([])).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn autotagging_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let rows = match st
        .control
        .arr_compat_custom_filters("radarr", "autotagging", json!({ "action": "list" }))
        .await
    {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    match rows
        .into_iter()
        .find(|r| r.get("id").and_then(Value::as_i64) == Some(id))
    {
        Some(found) => Json(found).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("autotagging {id} not found")),
    }
}

async fn autotagging_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let filter = match validate_autotagging_payload(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st
        .control
        .arr_compat_custom_filters(
            "radarr",
            "autotagging",
            json!({ "action": "upsert", "id": Value::Null, "filter": filter }),
        )
        .await
    {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn autotagging_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "autotagging id must be positive");
    }
    let filter = match validate_autotagging_payload(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st
        .control
        .arr_compat_custom_filters(
            "radarr",
            "autotagging",
            json!({ "action": "upsert", "id": id, "filter": filter }),
        )
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn autotagging_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "autotagging id must be positive");
    }
    match st
        .control
        .arr_compat_custom_filters(
            "radarr",
            "autotagging",
            json!({ "action": "delete", "id": id }),
        )
        .await
    {
        Ok(v) => {
            if v.get("deleted").and_then(Value::as_bool) == Some(false) {
                return json_err(StatusCode::NOT_FOUND, format!("autotagging {id} not found"));
            }
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn validate_customfilter_payload(body: &Value) -> std::result::Result<Value, Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "customfilter expects a JSON object",
        ));
    };
    let Some(label) = obj
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "customfilter requires non-empty 'label'",
        ));
    };
    let filter_type = obj
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("movieIndex");
    let filters = obj
        .get("filters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(json!({
        "type": filter_type,
        "label": label,
        "filters": filters,
    }))
}

async fn customfilter_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let principal = radarr_principal_key(&st.cfg, &headers, q.apikey.as_deref());
    match st
        .control
        .arr_compat_custom_filters("radarr", &principal, json!({ "action": "list" }))
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) if e.is_module_unavailable() => Json(json!([])).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn customfilter_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let principal = radarr_principal_key(&st.cfg, &headers, q.apikey.as_deref());
    let rows = match st
        .control
        .arr_compat_custom_filters("radarr", &principal, json!({ "action": "list" }))
        .await
    {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    match rows
        .into_iter()
        .find(|r| r.get("id").and_then(Value::as_i64) == Some(id))
    {
        Some(found) => Json(found).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("customfilter {id} not found"),
        ),
    }
}

async fn customfilter_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let filter = match validate_customfilter_payload(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let principal = radarr_principal_key(&st.cfg, &headers, q.apikey.as_deref());
    match st
        .control
        .arr_compat_custom_filters(
            "radarr",
            &principal,
            json!({ "action": "upsert", "id": Value::Null, "filter": filter }),
        )
        .await
    {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn customfilter_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "customfilter id must be positive");
    }
    let filter = match validate_customfilter_payload(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let principal = radarr_principal_key(&st.cfg, &headers, q.apikey.as_deref());
    match st
        .control
        .arr_compat_custom_filters(
            "radarr",
            &principal,
            json!({ "action": "upsert", "id": id, "filter": filter }),
        )
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn customfilter_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "customfilter id must be positive");
    }
    let principal = radarr_principal_key(&st.cfg, &headers, q.apikey.as_deref());
    match st
        .control
        .arr_compat_custom_filters(
            "radarr",
            &principal,
            json!({ "action": "delete", "id": id }),
        )
        .await
    {
        Ok(v) => {
            if v.get("deleted").and_then(Value::as_bool) == Some(false) {
                return json_err(
                    StatusCode::NOT_FOUND,
                    format!("customfilter {id} not found"),
                );
            }
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn map_native_indexer_to_radarr(idx: usize, row: &Value) -> Value {
    let raw_id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    let id = radarr_stable_id(raw_id, idx as u64 + 1);
    let name = row.get("name").and_then(Value::as_str).unwrap_or("Indexer");
    let kind = row
        .get("kind")
        .or_else(|| row.get("protocol"))
        .and_then(Value::as_str)
        .unwrap_or("torznab");
    let protocol = if kind.eq_ignore_ascii_case("newznab") || kind.eq_ignore_ascii_case("usenet") {
        "usenet"
    } else {
        "torrent"
    };
    let implementation = if protocol == "usenet" {
        "Newznab"
    } else {
        "Torznab"
    };
    let safe_url = row
        .get("base_url")
        .or_else(|| row.get("url"))
        .and_then(Value::as_str)
        .map(redact_url_secrets)
        .unwrap_or_default();
    let enabled = row.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let mut dto = json!({
        "id": id,
        "monarrId": raw_id,
        "name": name,
        "enableRss": enabled,
        "enableAutomaticSearch": enabled,
        "enableInteractiveSearch": enabled,
        "supportsRss": true,
        "supportsSearch": true,
        "protocol": protocol,
        "priority": row.get("priority").and_then(Value::as_u64).unwrap_or(25),
        "downloadClientId": 0,
        "implementationName": implementation,
        "implementation": implementation,
        "configContract": format!("{implementation}Settings"),
        "fields": [
            { "name": "baseUrl", "value": safe_url },
            { "name": "apiKey", "value": "[REDACTED]" },
            { "name": "categories", "value": row.get("categories").cloned().unwrap_or_else(|| json!([2000])) },
        ],
        "tags": row.get("tags").and_then(Value::as_array).cloned().unwrap_or_default(),
    });
    scrub_arr_field_secrets(&mut dto);
    dto
}

fn radarr_indexer_body_to_native(
    body: &Value,
    id_override: Option<String>,
) -> std::result::Result<Value, Response> {
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "indexer missing non-empty 'name'",
        ));
    };
    let base_url = parse_radarr_field_str(body, "baseUrl")
        .or_else(|| parse_radarr_field_str(body, "url"))
        .map(str::trim)
        .unwrap_or_default();
    if base_url.is_empty()
        || !url::Url::parse(base_url).is_ok_and(|u| {
            u.scheme().eq_ignore_ascii_case("http") || u.scheme().eq_ignore_ascii_case("https")
        })
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "indexer requires valid http(s) 'baseUrl'",
        ));
    }
    let protocol = body
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("torrent");
    let kind = if protocol.eq_ignore_ascii_case("usenet")
        || body
            .get("implementation")
            .and_then(Value::as_str)
            .is_some_and(|i| i.eq_ignore_ascii_case("newznab"))
    {
        "newznab"
    } else {
        "torznab"
    };
    let enabled = body
        .get("enableRss")
        .or_else(|| body.get("enableAutomaticSearch"))
        .or_else(|| body.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let priority = body.get("priority").and_then(Value::as_u64).unwrap_or(25);
    let mut req = json!({
        "name": name,
        "kind": kind,
        "base_url": base_url,
        "enabled": enabled,
        "priority": priority,
    });
    if let Some(api_key) = parse_radarr_field_str(body, "apiKey")
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "[REDACTED]")
    {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("api_key".to_string(), json!(api_key));
        }
    }
    if let Some(rid) = id_override {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("id".to_string(), json!(rid));
        }
    }
    Ok(req)
}

async fn load_native_indexers(st: &WebAppState) -> std::result::Result<Vec<Value>, Response> {
    match st.control.list_indexers().await {
        Ok(val) => Ok(val
            .get("indexers")
            .and_then(Value::as_array)
            .or_else(|| val.as_array())
            .cloned()
            .unwrap_or_default()),
        Err(e) if e.is_module_unavailable() => Ok(Vec::new()),
        Err(e) => Err(monarr_err_response(&e)),
    }
}

async fn indexer_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let rows = match load_native_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mapped: Vec<Value> = rows
        .iter()
        .enumerate()
        .map(|(idx, r)| map_native_indexer_to_radarr(idx, r))
        .collect();
    Json(Value::Array(mapped)).into_response()
}

async fn indexer_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let rows = match load_native_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match rows
        .iter()
        .enumerate()
        .map(|(idx, r)| map_native_indexer_to_radarr(idx, r))
        .find(|d| d.get("id").and_then(Value::as_u64) == Some(id))
    {
        Some(found) => Json(found).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("indexer {id} not found")),
    }
}

async fn indexer_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let req = match radarr_indexer_body_to_native(&body, None) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match st.control.upsert_native_indexer(req).await {
        Ok(saved) => {
            cache.invalidate_arr_compat().await;
            let mut dto = map_native_indexer_to_radarr(0, &saved);
            scrub_arr_field_secrets(&mut dto);
            (StatusCode::CREATED, Json(dto)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn indexer_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let rows = match load_native_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some((idx, row)) = rows.iter().enumerate().find(|(i, r)| {
        let raw = r.get("id").and_then(Value::as_str).unwrap_or_default();
        radarr_stable_id(raw, *i as u64 + 1) == id || raw == id.to_string()
    }) else {
        return json_err(StatusCode::NOT_FOUND, format!("indexer {id} not found"));
    };
    let raw_id = row
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let req = match radarr_indexer_body_to_native(&body, Some(raw_id)) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match st.control.upsert_native_indexer(req).await {
        Ok(saved) => {
            cache.invalidate_arr_compat().await;
            let mut dto = map_native_indexer_to_radarr(idx, &saved);
            scrub_arr_field_secrets(&mut dto);
            Json(dto).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn indexer_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let rows = match load_native_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(raw_id) = rows.iter().enumerate().find_map(|(i, r)| {
        let raw = r.get("id").and_then(Value::as_str)?;
        (radarr_stable_id(raw, i as u64 + 1) == id || raw == id.to_string())
            .then(|| raw.to_string())
    }) else {
        return json_err(StatusCode::NOT_FOUND, format!("indexer {id} not found"));
    };
    match st.control.delete_native_indexer(&raw_id).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn indexer_bulk_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let ids = match parse_distinct_positive_ids(&body, "ids") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    let rows = match load_native_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut targets = Vec::with_capacity(ids.len());
    for &id in &ids {
        let Some((idx, row)) = rows.iter().enumerate().find(|(i, r)| {
            let raw = r.get("id").and_then(Value::as_str).unwrap_or_default();
            radarr_stable_id(raw, *i as u64 + 1) == id || raw == id.to_string()
        }) else {
            return json_err(StatusCode::NOT_FOUND, format!("indexer {id} not found"));
        };
        let raw_id = row
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        targets.push((idx, raw_id));
    }
    let mut patch = serde_json::Map::new();
    if let Some(enabled) = body
        .get("enableRss")
        .or_else(|| body.get("enableAutomaticSearch"))
        .or_else(|| body.get("enabled"))
        .and_then(Value::as_bool)
    {
        patch.insert("enabled".to_string(), json!(enabled));
    }
    if let Some(priority) = body.get("priority").and_then(Value::as_u64) {
        patch.insert("priority".to_string(), json!(priority));
    }
    let patch_val = Value::Object(patch);
    let mut updated = Vec::with_capacity(targets.len());
    for (idx, raw_id) in targets {
        match st
            .control
            .patch_runtime_indexer(&raw_id, patch_val.clone())
            .await
        {
            Ok(v) => updated.push(map_native_indexer_to_radarr(idx, &v)),
            Err(e) => return monarr_err_response(&e),
        }
    }
    cache.invalidate_arr_compat().await;
    Json(Value::Array(updated)).into_response()
}

async fn indexer_bulk_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let ids = match parse_distinct_positive_ids(&body, "ids") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    let rows = match load_native_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut raw_ids = Vec::with_capacity(ids.len());
    for &id in &ids {
        let Some(raw_id) = rows.iter().enumerate().find_map(|(i, r)| {
            let raw = r.get("id").and_then(Value::as_str)?;
            (radarr_stable_id(raw, i as u64 + 1) == id || raw == id.to_string())
                .then(|| raw.to_string())
        }) else {
            return json_err(StatusCode::NOT_FOUND, format!("indexer {id} not found"));
        };
        raw_ids.push(raw_id);
    }
    for raw_id in &raw_ids {
        if let Err(e) = st.control.delete_native_indexer(raw_id).await {
            cache.invalidate_arr_compat().await;
            return monarr_err_response(&e);
        }
    }
    cache.invalidate_arr_compat().await;
    Json(json!({ "deleted": raw_ids.len(), "ids": ids })).into_response()
}

async fn indexer_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "name": "Torznab",
            "implementationName": "Torznab",
            "implementation": "Torznab",
            "configContract": "TorznabSettings",
            "protocol": "torrent",
            "enableRss": true,
            "enableAutomaticSearch": true,
            "enableInteractiveSearch": true,
            "supportsRss": true,
            "supportsSearch": true,
            "priority": 25,
            "fields": [
                { "name": "baseUrl", "label": "URL", "type": "textbox", "value": "" },
                { "name": "apiKey", "label": "API Key", "type": "password", "value": "" },
                { "name": "categories", "label": "Categories", "type": "tag", "value": [2000] }
            ],
            "tags": []
        },
        {
            "name": "Newznab",
            "implementationName": "Newznab",
            "implementation": "Newznab",
            "configContract": "NewznabSettings",
            "protocol": "usenet",
            "enableRss": true,
            "enableAutomaticSearch": true,
            "enableInteractiveSearch": true,
            "supportsRss": true,
            "supportsSearch": true,
            "priority": 25,
            "fields": [
                { "name": "baseUrl", "label": "URL", "type": "textbox", "value": "" },
                { "name": "apiKey", "label": "API Key", "type": "password", "value": "" },
                { "name": "categories", "label": "Categories", "type": "tag", "value": [2000] }
            ],
            "tags": []
        }
    ]))
    .into_response()
}

async fn indexer_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Some(id) = body.get("id").and_then(Value::as_u64).filter(|&n| n > 0) {
        let rows = match load_native_indexers(&st).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if let Some(raw_id) = rows.iter().enumerate().find_map(|(i, r)| {
            let raw = r.get("id").and_then(Value::as_str)?;
            (radarr_stable_id(raw, i as u64 + 1) == id || raw == id.to_string())
                .then(|| raw.to_string())
        }) {
            return match st.control.test_indexer(&raw_id).await {
                Ok(msg) => {
                    Json(json!({ "isValid": true, "validationFailures": [], "message": msg }))
                        .into_response()
                }
                Err(e) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!([{
                        "propertyName": "baseUrl",
                        "errorMessage": redact_url_secrets(&e.to_string()),
                        "severity": "error"
                    }])),
                )
                    .into_response(),
            };
        }
    }
    if let Err(resp) = radarr_indexer_body_to_native(&body, None) {
        return resp;
    }
    Json(json!({ "isValid": true, "validationFailures": [] })).into_response()
}

async fn indexer_testall(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let rows = match load_native_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut results = Vec::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let raw_id = row.get("id").and_then(Value::as_str).unwrap_or_default();
        let id = radarr_stable_id(raw_id, idx as u64 + 1);
        match st.control.test_indexer(raw_id).await {
            Ok(_) => results.push(json!({
                "id": id,
                "isValid": true,
                "validationFailures": [],
            })),
            Err(e) => results.push(json!({
                "id": id,
                "isValid": false,
                "validationFailures": [{
                    "propertyName": "baseUrl",
                    "errorMessage": redact_url_secrets(&e.to_string()),
                    "severity": "error"
                }],
            })),
        }
    }
    Json(Value::Array(results)).into_response()
}

async fn indexer_action(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(action): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
    body_bytes: Bytes,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let body = match parse_optional_json_bytes(&body_bytes) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match action.trim().to_ascii_lowercase().as_str() {
        "resetcircuit" => {
            let Some(id) = body.get("id").and_then(Value::as_u64).filter(|&n| n > 0) else {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "indexer action resetCircuit requires positive 'id'",
                );
            };
            let rows = match load_native_indexers(&st).await {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            let Some(raw_id) = rows.iter().enumerate().find_map(|(i, r)| {
                let raw = r.get("id").and_then(Value::as_str)?;
                (radarr_stable_id(raw, i as u64 + 1) == id || raw == id.to_string())
                    .then(|| raw.to_string())
            }) else {
                return json_err(StatusCode::NOT_FOUND, format!("indexer {id} not found"));
            };
            match st.control.reset_indexer_circuit(&raw_id).await {
                Ok(v) => Json(v).into_response(),
                Err(e) => monarr_err_response(&e),
            }
        }
        "test" => indexer_test(State(st), headers, Query(q), Json(body)).await,
        _ => json_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported indexer action '{action}'"),
        ),
    }
}

async fn indexer_flags_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        { "id": 1, "name": "G_Freeleech", "nameLower": "g_freeleech" },
        { "id": 2, "name": "G_Halfleech", "nameLower": "g_halfleech" },
        { "id": 4, "name": "G_DoubleUpload", "nameLower": "g_doubleupload" },
        { "id": 8, "name": "PTP_Golden", "nameLower": "ptp_golden" },
        { "id": 16, "name": "PTP_Approved", "nameLower": "ptp_approved" },
        { "id": 32, "name": "G_Internal", "nameLower": "g_internal" },
        { "id": 128, "name": "G_Scene", "nameLower": "g_scene" },
        { "id": 256, "name": "G_Freeleech75", "nameLower": "g_freeleech75" },
        { "id": 512, "name": "G_Freeleech25", "nameLower": "g_freeleech25" },
        { "id": 2048, "name": "Nuked", "nameLower": "nuked" }
    ]))
    .into_response()
}

fn radarr_downloadclient_body_to_qbit_entry(
    body: &Value,
) -> std::result::Result<(String, Value), Response> {
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "downloadclient missing non-empty 'name'",
        ));
    };
    let req = build_qbit_test_request(body)?;
    let url = req
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("http://127.0.0.1:8080")
        .to_string();
    let username = parse_radarr_field_str(body, "username")
        .unwrap_or("admin")
        .to_string();
    let category = parse_radarr_field_str(body, "movieCategory")
        .unwrap_or("radarr")
        .to_string();
    let mut entry = json!({
        "id": name,
        "url": url,
        "username": username,
        "default_category": category,
    });
    if let Some(pw) = parse_radarr_field_str(body, "password")
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "[REDACTED]")
    {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("password".to_string(), json!(pw));
        }
    }
    Ok((name.to_string(), entry))
}

async fn download_client_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let (name, entry) = match radarr_downloadclient_body_to_qbit_entry(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let cfg_val = match load_redacted_config_obj(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut instances =
        match extract_optional_config_array(&cfg_val, "/clients/qbittorrent_instances") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let primary_name = cfg_val
        .pointer("/clients/qbittorrent/id")
        .and_then(Value::as_str)
        .unwrap_or("qBittorrent");
    if primary_name.eq_ignore_ascii_case(&name)
        || instances.iter().any(|i| {
            i.get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case(&name))
        })
    {
        return json_err(
            StatusCode::CONFLICT,
            format!("downloadclient '{name}' already exists"),
        );
    }
    instances.push(entry);
    if let Err(e) = st
        .control
        .patch_config(json!({ "clients": { "qbittorrent_instances": instances } }))
        .await
    {
        return monarr_err_response(&e);
    }
    cache.invalidate_all().await;
    let Ok(clients) = collect_radarr_download_clients(&st, &cache).await else {
        return readback_reconciliation_err();
    };
    let Some(mut dto) = clients.into_iter().find(|c| {
        c.get("name")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case(&name))
    }) else {
        return readback_reconciliation_err();
    };
    scrub_arr_field_secrets(&mut dto);
    (StatusCode::CREATED, Json(dto)).into_response()
}

async fn download_client_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let clients = match collect_radarr_download_clients(&st, &cache).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let Some(existing) = clients
        .into_iter()
        .find(|c| c.get("id").and_then(Value::as_u64) == Some(id))
    else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("downloadclient {id} not found"),
        );
    };
    let existing_impl = existing
        .get("implementation")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !existing_impl.is_empty() && !existing_impl.eq_ignore_ascii_case("qbittorrent") {
        return json_err(
            StatusCode::CONFLICT,
            format!("downloadclient {id} ('{existing_impl}') cannot be updated as qBittorrent"),
        );
    }
    if let Some(req_impl) = body
        .get("implementation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !req_impl.eq_ignore_ascii_case("qbittorrent") {
            return json_err(
                StatusCode::CONFLICT,
                format!("unsupported downloadclient implementation update '{req_impl}'"),
            );
        }
    }
    let existing_name = existing
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let (new_name, entry) = match radarr_downloadclient_body_to_qbit_entry(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let cfg_val = match load_redacted_config_obj(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let primary_name = cfg_val
        .pointer("/clients/qbittorrent/id")
        .and_then(Value::as_str)
        .unwrap_or("qBittorrent");
    let patch = if existing_name.eq_ignore_ascii_case(primary_name)
        && existing_impl.eq_ignore_ascii_case("qbittorrent")
    {
        json!({ "clients": { "qbittorrent": entry } })
    } else {
        let mut instances =
            match extract_optional_config_array(&cfg_val, "/clients/qbittorrent_instances") {
                Ok(v) => v,
                Err(resp) => return resp,
            };
        let Some(slot) = instances.iter_mut().find(|i| {
            i.get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case(&existing_name))
        }) else {
            return json_err(
                StatusCode::CONFLICT,
                format!("downloadclient {id} is not a matching configurable qBittorrent instance"),
            );
        };
        *slot = entry;
        json!({ "clients": { "qbittorrent_instances": instances } })
    };
    if let Err(e) = st.control.patch_config(patch).await {
        return monarr_err_response(&e);
    }
    cache.invalidate_all().await;
    let Ok(refreshed) = collect_radarr_download_clients(&st, &cache).await else {
        return readback_reconciliation_err();
    };
    let Some(mut updated) = refreshed.into_iter().find(|c| {
        c.get("id").and_then(Value::as_u64) == Some(id)
            || c.get("name")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case(&new_name))
    }) else {
        return readback_reconciliation_err();
    };
    scrub_arr_field_secrets(&mut updated);
    Json(updated).into_response()
}

async fn download_client_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let clients = match collect_radarr_download_clients(&st, &cache).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let Some(existing) = clients
        .into_iter()
        .find(|c| c.get("id").and_then(Value::as_u64) == Some(id))
    else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("downloadclient {id} not found"),
        );
    };
    let existing_impl = existing
        .get("implementation")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !existing_impl.is_empty() && !existing_impl.eq_ignore_ascii_case("qbittorrent") {
        return json_err(
            StatusCode::CONFLICT,
            format!("downloadclient {id} ('{existing_impl}') cannot be deleted via Radarr compat"),
        );
    }
    let existing_name = existing
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let cfg_val = match load_redacted_config_obj(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let primary_name = cfg_val
        .pointer("/clients/qbittorrent/id")
        .and_then(Value::as_str)
        .unwrap_or("qBittorrent");
    if existing_name.eq_ignore_ascii_case(primary_name) && id == 1 {
        return json_err(
            StatusCode::CONFLICT,
            "cannot delete primary configured download client",
        );
    }
    let existing_instances =
        match extract_optional_config_array(&cfg_val, "/clients/qbittorrent_instances") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let orig_len = existing_instances.len();
    let instances: Vec<Value> = existing_instances
        .into_iter()
        .filter(|i| {
            !i.get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case(existing_name))
        })
        .collect();
    if instances.len() == orig_len {
        return json_err(
            StatusCode::CONFLICT,
            format!("downloadclient {id} ('{existing_name}') is immutable or not in secondary instances"),
        );
    }
    if let Err(e) = st
        .control
        .patch_config(json!({ "clients": { "qbittorrent_instances": instances } }))
        .await
    {
        return monarr_err_response(&e);
    }
    cache.invalidate_all().await;
    Json(json!({ "deleted": true, "id": id })).into_response()
}

async fn download_client_bulk_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let ids = match parse_distinct_positive_ids(&body, "ids") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    let clients = match collect_radarr_download_clients(&st, &cache).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    for &id in &ids {
        if !clients
            .iter()
            .any(|c| c.get("id").and_then(Value::as_u64) == Some(id))
        {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("downloadclient {id} not found"),
            );
        }
    }
    for unsupported in [
        "enable",
        "priority",
        "removeCompletedDownloads",
        "removeFailedDownloads",
    ] {
        if body.get(unsupported).is_some_and(|v| !v.is_null()) {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "downloadclient/bulk field '{unsupported}' is not backed by persistent config mutation"
                ),
            );
        }
    }
    let Some(cat) = body
        .get("movieCategory")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "downloadclient/bulk requires persisted field 'movieCategory'",
        );
    };
    if let Err(e) = st
        .control
        .patch_config(json!({ "media": { "movie_download_category": cat } }))
        .await
    {
        return monarr_err_response(&e);
    }
    cache.invalidate_all().await;
    let Ok(refreshed) = collect_radarr_download_clients(&st, &cache).await else {
        return readback_reconciliation_err();
    };
    let mut updated = Vec::with_capacity(ids.len());
    for &id in &ids {
        let Some(mut found) = refreshed
            .iter()
            .find(|c| c.get("id").and_then(Value::as_u64) == Some(id))
            .cloned()
        else {
            return readback_reconciliation_err();
        };
        scrub_arr_field_secrets(&mut found);
        updated.push(found);
    }
    Json(Value::Array(updated)).into_response()
}

async fn download_client_bulk_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let ids = match parse_distinct_positive_ids(&body, "ids") {
        Ok(ids) => ids,
        Err(resp) => return resp,
    };
    let clients = match collect_radarr_download_clients(&st, &cache).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let cfg_val = match load_redacted_config_obj(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let primary_name = cfg_val
        .pointer("/clients/qbittorrent/id")
        .and_then(Value::as_str)
        .unwrap_or("qBittorrent");
    let mut names_to_remove = HashSet::new();
    for &id in &ids {
        let Some(found) = clients
            .iter()
            .find(|c| c.get("id").and_then(Value::as_u64) == Some(id))
        else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("downloadclient {id} not found"),
            );
        };
        let cname = found
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if cname.eq_ignore_ascii_case(primary_name) && id == 1 {
            return json_err(
                StatusCode::CONFLICT,
                "cannot delete primary configured download client",
            );
        }
        names_to_remove.insert(cname.to_ascii_lowercase());
    }
    let existing_instances =
        match extract_optional_config_array(&cfg_val, "/clients/qbittorrent_instances") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let remaining: Vec<Value> = existing_instances
        .into_iter()
        .filter(|i| {
            !i.get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| names_to_remove.contains(&s.to_ascii_lowercase()))
        })
        .collect();
    if let Err(e) = st
        .control
        .patch_config(json!({ "clients": { "qbittorrent_instances": remaining } }))
        .await
    {
        return monarr_err_response(&e);
    }
    cache.invalidate_all().await;
    Json(json!({ "deleted": ids.len(), "ids": ids })).into_response()
}

fn validate_singleton_config_id(id: u64, resource: &str) -> std::result::Result<(), Response> {
    if id != 1 {
        return Err(json_err(
            StatusCode::NOT_FOUND,
            format!("{resource} config {id} not found"),
        ));
    }
    Ok(())
}

async fn config_host_get_by_id(
    State(st): State<WebAppState>,
    live: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_arr_auth(cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = validate_singleton_config_id(id, "host") {
        return resp;
    }
    arr_compat::config_host_get_with_cfg(&st, cfg, DOMAIN, headers, q).await
}

async fn config_host_put(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    live: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    if let Err(resp) = validate_singleton_config_id(id, "host") {
        return resp;
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "config/host expects a JSON object");
    }
    let mut general_patch = serde_json::Map::new();
    if let Some(level) = body.get("logLevel").and_then(Value::as_str).map(str::trim) {
        let lower = level.to_ascii_lowercase();
        if !matches!(
            lower.as_str(),
            "trace" | "debug" | "info" | "warn" | "error"
        ) {
            return json_err(StatusCode::BAD_REQUEST, "invalid logLevel");
        }
        general_patch.insert("log_level".to_string(), json!(lower));
    }
    if let Some(name) = body
        .get("instanceName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    {
        general_patch.insert("instance_name".to_string(), json!(name));
    }
    if !general_patch.is_empty() {
        if let Err(e) = st
            .control
            .patch_config(json!({ "general": Value::Object(general_patch) }))
            .await
        {
            return monarr_err_response(&e);
        }
        cache.invalidate_all().await;
    }
    if load_redacted_config_obj(&st).await.is_err() {
        return readback_reconciliation_err();
    }
    arr_compat::config_host_get_with_cfg(&st, cfg, DOMAIN, headers, q).await
}

async fn config_naming_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = validate_singleton_config_id(id, "naming") {
        return resp;
    }
    arr_compat::config_naming_get(st, DOMAIN, headers, q).await
}

async fn config_naming_put_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = validate_singleton_config_id(id, "naming") {
        return resp;
    }
    arr_compat::config_naming_put(st, DOMAIN, headers, q, body).await
}

async fn config_naming_examples(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.preview_naming(MediaKind::Movie, json!({})).await {
        Ok(v) => Json(v).into_response(),
        Err(e) if e.is_module_unavailable() => Json(json!({
            "movieExample": "The Movie Title (2010) [Bluray-1080p]",
            "movieFolderExample": "The Movie Title (2010)",
        }))
        .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn config_mediamanagement_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = validate_singleton_config_id(id, "mediamanagement") {
        return resp;
    }
    arr_compat::config_mediamanagement_get(st, DOMAIN, headers, q).await
}

async fn config_mediamanagement_put(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    if let Err(resp) = validate_singleton_config_id(id, "mediamanagement") {
        return resp;
    }
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "config/mediamanagement expects a JSON object",
        );
    }
    let mut patch = serde_json::Map::new();
    if let Some(hl) = body.get("copyUsingHardlinks").and_then(Value::as_bool) {
        patch.insert(
            "storage".to_string(),
            json!({ "preserve_hardlinks_default": hl }),
        );
    }
    if let Some(extra) = body.get("importExtraFiles").and_then(Value::as_bool) {
        patch.insert(
            "media".to_string(),
            json!({ "artwork_sidecar_read": extra }),
        );
    }
    if !patch.is_empty() {
        if let Err(e) = st.control.patch_config(Value::Object(patch)).await {
            return monarr_err_response(&e);
        }
        cache.invalidate_all().await;
    }
    if load_redacted_config_obj(&st).await.is_err() {
        return readback_reconciliation_err();
    }
    arr_compat::config_mediamanagement_get(st, DOMAIN, headers, q).await
}

async fn build_config_downloadclient_dto(st: &WebAppState) -> std::result::Result<Value, Response> {
    let cfg = load_redacted_config_obj(st).await?;
    let auto_import = cfg
        .pointer("/media/auto_import_on_complete")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut dto = json!({
        "id": 1,
        "downloadClientWorkingFolders": "_UNPACK_|_FAILED_",
        "enableCompletedDownloadHandling": auto_import,
        "checkForFinishedDownloadInterval": 1,
        "autoRedownloadFailed": true,
        "autoRedownloadFailedFromInteractiveSearch": true,
    });
    scrub_arr_field_secrets(&mut dto);
    Ok(dto)
}

async fn config_downloadclient_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match build_config_downloadclient_dto(&st).await {
        Ok(dto) => Json(dto).into_response(),
        Err(resp) => resp,
    }
}

async fn config_downloadclient_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = validate_singleton_config_id(id, "downloadclient") {
        return resp;
    }
    match build_config_downloadclient_dto(&st).await {
        Ok(dto) => Json(dto).into_response(),
        Err(resp) => resp,
    }
}

async fn config_downloadclient_put(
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
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    if let Err(resp) = validate_singleton_config_id(id, "downloadclient") {
        return resp;
    }
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "config/downloadclient expects a JSON object",
        );
    }
    if let Some(cdh) = body
        .get("enableCompletedDownloadHandling")
        .and_then(Value::as_bool)
    {
        if let Err(e) = st
            .control
            .patch_config(json!({ "media": { "auto_import_on_complete": cdh } }))
            .await
        {
            return monarr_err_response(&e);
        }
        cache.invalidate_all().await;
    }
    match build_config_downloadclient_dto(&st).await {
        Ok(dto) => Json(dto).into_response(),
        Err(_) => readback_reconciliation_err(),
    }
}

fn build_config_importlist_dto() -> Value {
    json!({
        "id": 1,
        "listSyncLevel": "disabled",
        "importExclusions": "",
    })
}

async fn config_importlist_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(build_config_importlist_dto()).into_response()
}

async fn config_importlist_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = validate_singleton_config_id(id, "importlist") {
        return resp;
    }
    Json(build_config_importlist_dto()).into_response()
}

async fn config_importlist_put(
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
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    if let Err(resp) = validate_singleton_config_id(id, "importlist") {
        return resp;
    }
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "config/importlist expects a JSON object",
        );
    };
    let level = obj
        .get("listSyncLevel")
        .and_then(Value::as_str)
        .unwrap_or("disabled");
    if !matches!(
        level,
        "disabled" | "logOnly" | "keepAndUnmonitor" | "removeAndKeep"
    ) {
        return json_err(StatusCode::BAD_REQUEST, "invalid listSyncLevel");
    }
    let mut dto = json!({
        "id": 1,
        "listSyncLevel": level,
        "importExclusions": obj.get("importExclusions").and_then(Value::as_str).unwrap_or(""),
    });
    scrub_arr_field_secrets(&mut dto);
    Json(dto).into_response()
}

async fn build_config_indexer_dto(st: &WebAppState) -> std::result::Result<Value, Response> {
    let cfg = load_redacted_config_obj(st).await?;
    let rss_secs = cfg
        .pointer("/media/rss_sync_interval_secs")
        .and_then(Value::as_u64)
        .unwrap_or(900);
    let mut dto = json!({
        "id": 1,
        "minimumAge": 0,
        "retention": 0,
        "maximumSize": 0,
        "rssSyncInterval": (rss_secs / 60).max(1),
        "preferIndexerFlags": false,
        "availabilityDelay": 0,
        "allowHardcodedSubs": false,
        "whitelistedHardcodedSubs": "",
    });
    scrub_arr_field_secrets(&mut dto);
    Ok(dto)
}

async fn config_indexer_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match build_config_indexer_dto(&st).await {
        Ok(dto) => Json(dto).into_response(),
        Err(resp) => resp,
    }
}

async fn config_indexer_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = validate_singleton_config_id(id, "indexer") {
        return resp;
    }
    match build_config_indexer_dto(&st).await {
        Ok(dto) => Json(dto).into_response(),
        Err(resp) => resp,
    }
}

async fn config_indexer_put(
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
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    if let Err(resp) = validate_singleton_config_id(id, "indexer") {
        return resp;
    }
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "config/indexer expects a JSON object",
        );
    }
    if let Some(mins) = body.get("rssSyncInterval").and_then(Value::as_u64) {
        if !(5..=1440).contains(&mins) && mins != 0 {
            return json_err(
                StatusCode::BAD_REQUEST,
                "rssSyncInterval must be 0 or between 5 and 1440 minutes",
            );
        }
        let secs = if mins == 0 { 900 } else { mins * 60 };
        if let Err(e) = st
            .control
            .patch_config(json!({ "media": { "rss_sync_interval_secs": secs } }))
            .await
        {
            return monarr_err_response(&e);
        }
        cache.invalidate_all().await;
    }
    match build_config_indexer_dto(&st).await {
        Ok(dto) => Json(dto).into_response(),
        Err(_) => readback_reconciliation_err(),
    }
}

fn build_config_metadata_dto() -> Value {
    json!({
        "id": 1,
        "certificationCountry": "us",
    })
}

async fn config_metadata_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(build_config_metadata_dto()).into_response()
}

async fn config_metadata_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = validate_singleton_config_id(id, "metadata") {
        return resp;
    }
    Json(build_config_metadata_dto()).into_response()
}

async fn config_metadata_put(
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
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    if let Err(resp) = validate_singleton_config_id(id, "metadata") {
        return resp;
    }
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "config/metadata expects a JSON object",
        );
    };
    let country = obj
        .get("certificationCountry")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 8)
        .unwrap_or("us");
    let mut dto = json!({
        "id": 1,
        "certificationCountry": country,
    });
    scrub_arr_field_secrets(&mut dto);
    Json(dto).into_response()
}

fn build_config_ui_dto() -> Value {
    json!({
        "id": 1,
        "firstDayOfWeek": 0,
        "calendarWeekColumnHeader": "ddd M/D",
        "movieRuntimeFormat": "hoursMinutes",
        "shortDateFormat": "MMM D YYYY",
        "longDateFormat": "dddd, MMMM D YYYY",
        "timeFormat": "h(:mm)a",
        "showRelativeDates": true,
        "enableColorImpairedMode": false,
        "movieInfoLanguage": 1,
        "uiLanguage": 1,
        "theme": "auto",
    })
}

async fn config_ui_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(build_config_ui_dto()).into_response()
}

async fn config_ui_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = validate_singleton_config_id(id, "ui") {
        return resp;
    }
    Json(build_config_ui_dto()).into_response()
}

async fn config_ui_put(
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
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    if let Err(resp) = validate_singleton_config_id(id, "ui") {
        return resp;
    }
    let Some(obj) = body.as_object() else {
        return json_err(StatusCode::BAD_REQUEST, "config/ui expects a JSON object");
    };
    let mut out = build_config_ui_dto();
    if let Some(dst) = out.as_object_mut() {
        for key in [
            "firstDayOfWeek",
            "calendarWeekColumnHeader",
            "movieRuntimeFormat",
            "shortDateFormat",
            "longDateFormat",
            "timeFormat",
            "showRelativeDates",
            "enableColorImpairedMode",
            "movieInfoLanguage",
            "uiLanguage",
            "theme",
        ] {
            if let Some(v) = obj.get(key) {
                dst.insert(key.to_string(), v.clone());
            }
        }
    }
    scrub_arr_field_secrets(&mut out);
    Json(out).into_response()
}

fn validate_metadata_consumer_payload(body: &Value) -> std::result::Result<Value, Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "metadata consumer expects a JSON object",
        ));
    };
    let Some(name) = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "metadata consumer requires non-empty 'name'",
        ));
    };
    let implementation = obj
        .get("implementation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("XbmcMetadata");
    let mut consumer = json!({
        "name": name,
        "enable": obj.get("enable").and_then(Value::as_bool).unwrap_or(false),
        "implementationName": obj.get("implementationName").and_then(Value::as_str).unwrap_or(implementation),
        "implementation": implementation,
        "configContract": obj.get("configContract").and_then(Value::as_str).unwrap_or("XbmcMetadataSettings"),
        "fields": obj.get("fields").cloned().unwrap_or_else(|| json!([])),
        "tags": obj.get("tags").cloned().unwrap_or_else(|| json!([])),
    });
    scrub_arr_field_secrets(&mut consumer);
    Ok(consumer)
}

async fn metadata_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "name": "Kodi (XBMC) / Emby",
            "enable": false,
            "implementationName": "Kodi (XBMC) / Emby",
            "implementation": "XbmcMetadata",
            "configContract": "XbmcMetadataSettings",
            "fields": [
                { "name": "movieMetadata", "label": "Movie Metadata", "type": "checkbox", "value": true },
                { "name": "movieImages", "label": "Movie Images", "type": "checkbox", "value": true }
            ],
            "tags": []
        },
        {
            "name": "Plex / Sidecar Artwork",
            "enable": false,
            "implementationName": "Plex / Sidecar Artwork",
            "implementation": "MonarrSidecarMetadata",
            "configContract": "MonarrSidecarMetadataSettings",
            "fields": [
                { "name": "movieImages", "label": "Movie Images", "type": "checkbox", "value": true }
            ],
            "tags": []
        }
    ]))
    .into_response()
}

async fn metadata_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st
        .control
        .arr_compat_custom_filters("radarr", "metadata", json!({ "action": "list" }))
        .await
    {
        Ok(Value::Array(mut rows)) if !rows.is_empty() => {
            for r in &mut rows {
                scrub_arr_field_secrets(r);
            }
            Json(Value::Array(rows)).into_response()
        }
        Ok(_) => {
            let cfg = match load_redacted_config_obj(&st).await {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            let sidecar_write = cfg
                .pointer("/media/artwork_sidecar_write")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Json(json!([{
                "id": 1,
                "name": "Kodi (XBMC) / Emby",
                "enable": sidecar_write,
                "implementationName": "Kodi (XBMC) / Emby",
                "implementation": "XbmcMetadata",
                "configContract": "XbmcMetadataSettings",
                "fields": [
                    { "name": "movieMetadata", "value": sidecar_write },
                    { "name": "movieImages", "value": sidecar_write }
                ],
                "tags": []
            }]))
            .into_response()
        }
        Err(e) if e.is_module_unavailable() => Json(json!([])).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn metadata_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let rows = match st
        .control
        .arr_compat_custom_filters("radarr", "metadata", json!({ "action": "list" }))
        .await
    {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    if let Some(mut found) = rows
        .into_iter()
        .find(|r| r.get("id").and_then(Value::as_i64) == Some(id))
    {
        scrub_arr_field_secrets(&mut found);
        return Json(found).into_response();
    }
    if id == 1 {
        let cfg = match load_redacted_config_obj(&st).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let sidecar_write = cfg
            .pointer("/media/artwork_sidecar_write")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return Json(json!({
            "id": 1,
            "name": "Kodi (XBMC) / Emby",
            "enable": sidecar_write,
            "implementationName": "Kodi (XBMC) / Emby",
            "implementation": "XbmcMetadata",
            "configContract": "XbmcMetadataSettings",
            "fields": [
                { "name": "movieMetadata", "value": sidecar_write },
                { "name": "movieImages", "value": sidecar_write }
            ],
            "tags": []
        }))
        .into_response();
    }
    json_err(StatusCode::NOT_FOUND, format!("metadata {id} not found"))
}

async fn metadata_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let consumer = match validate_metadata_consumer_payload(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st
        .control
        .arr_compat_custom_filters(
            "radarr",
            "metadata",
            json!({ "action": "upsert", "id": Value::Null, "filter": consumer }),
        )
        .await
    {
        Ok(mut v) => {
            scrub_arr_field_secrets(&mut v);
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn metadata_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "metadata id must be positive");
    }
    let consumer = match validate_metadata_consumer_payload(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Some(enabled) = consumer.get("enable").and_then(Value::as_bool) {
        if let Err(e) = st
            .control
            .patch_config(json!({ "media": { "artwork_sidecar_write": enabled } }))
            .await
        {
            return monarr_err_response(&e);
        }
        cache.invalidate_all().await;
    }
    match st
        .control
        .arr_compat_custom_filters(
            "radarr",
            "metadata",
            json!({ "action": "upsert", "id": id, "filter": consumer }),
        )
        .await
    {
        Ok(mut v) => {
            scrub_arr_field_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn metadata_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "metadata id must be positive");
    }
    match st
        .control
        .arr_compat_custom_filters(
            "radarr",
            "metadata",
            json!({ "action": "delete", "id": id }),
        )
        .await
    {
        Ok(v) => {
            if v.get("deleted").and_then(Value::as_bool) == Some(false) {
                return json_err(StatusCode::NOT_FOUND, format!("metadata {id} not found"));
            }
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn metadata_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = validate_metadata_consumer_payload(&body) {
        return resp;
    }
    Json(json!({ "isValid": true, "validationFailures": [] })).into_response()
}

async fn metadata_testall(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let rows = match st
        .control
        .arr_compat_custom_filters("radarr", "metadata", json!({ "action": "list" }))
        .await
    {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) if e.is_module_unavailable() => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let out: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let id = r.get("id").and_then(Value::as_i64).unwrap_or(1);
            json!({ "id": id, "isValid": true, "validationFailures": [] })
        })
        .collect();
    Json(Value::Array(out)).into_response()
}

async fn metadata_action(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(action): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
    body_bytes: Bytes,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let body = match parse_optional_json_bytes(&body_bytes) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match action.trim().to_ascii_lowercase().as_str() {
        "refresh" => match st.control.metadata_refresh(body).await {
            Ok(v) => Json(v).into_response(),
            Err(e) => monarr_err_response(&e),
        },
        "test" => metadata_test(State(st), headers, Query(q), Json(body)).await,
        _ => json_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported metadata action '{action}'"),
        ),
    }
}

fn validate_mediacover_filename(
    filename: &str,
) -> std::result::Result<(&str, &'static str), Response> {
    let trimmed = filename.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid mediacover filename",
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "mediacover filename contains disallowed characters",
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    let mime = if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "mediacover filename must end with .jpg, .jpeg, .png, or .webp",
        ));
    };
    Ok((trimmed, mime))
}

async fn mediacover_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath((movie_id, filename)): AxumPath<(u64, String)>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if movie_id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "movieId must be positive");
    }
    let (safe_name, mime) = match validate_mediacover_filename(&filename) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let movie = match st.control.radarr_compat_movie_get(movie_id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let roots = collect_confined_fs_roots(&st).await;
    if let Some(raw_movie_path) = movie
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(canon_dir) = resolve_confined_fs_path(raw_movie_path, &roots) {
            let roots_bg = roots.clone();
            let safe_name_bg = safe_name.to_string();
            const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
            if let Ok(Some(bytes)) = tokio::task::spawn_blocking(move || -> Option<Vec<u8>> {
                if !canon_dir.is_dir() {
                    return None;
                }
                let candidate = canon_dir.join(safe_name_bg);
                let sym_meta = std::fs::symlink_metadata(&candidate).ok()?;
                if !sym_meta.file_type().is_file() {
                    return None;
                }
                let canon_file = std::fs::canonicalize(&candidate).ok()?;
                if !canon_file.starts_with(&canon_dir)
                    || !path_within_roots(&canon_file, &roots_bg)
                    || !canon_file.is_file()
                {
                    return None;
                }
                if sym_meta.len() > MAX_IMAGE_BYTES {
                    return None;
                }
                std::fs::read(&canon_file).ok()
            })
            .await
            {
                return (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, mime),
                        (header::CACHE_CONTROL, "private, max-age=3600"),
                    ],
                    bytes,
                )
                    .into_response();
            }
        }
    }
    json_err(
        StatusCode::NOT_FOUND,
        format!("mediacover '{safe_name}' for movie {movie_id} not found"),
    )
}

async fn localization_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!({
        "strings": {
            "AppName": "Radarr",
            "Movies": "Movies",
            "Wanted": "Wanted",
            "Activity": "Activity",
            "Settings": "Settings",
            "System": "System",
        }
    }))
    .into_response()
}

async fn localization_language_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!({ "identifier": "en" })).into_response()
}

fn radarr_language_catalog() -> Vec<Value> {
    (-2..=42)
        .map(|id| {
            let lang = monarr_scoring::Language::from_arr_id(id);
            json!({
                "id": lang.to_arr_id(),
                "name": lang.arr_name(),
                "nameLower": lang.arr_name().to_ascii_lowercase(),
            })
        })
        .collect()
}

async fn language_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(Value::Array(radarr_language_catalog())).into_response()
}

async fn language_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i32>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match radarr_language_catalog()
        .into_iter()
        .find(|l| l.get("id").and_then(Value::as_i64) == Some(i64::from(id)))
    {
        Some(found) => Json(found).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("language {id} not found")),
    }
}

async fn log_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
    let mut records = Vec::new();
    if let Some(log_dir) = resolve_radarr_log_dir(&st).await {
        let log_paths: Vec<PathBuf> = tokio::task::spawn_blocking(move || {
            let Ok(rd) = std::fs::read_dir(&log_dir) else {
                return Vec::new();
            };
            let mut paths: Vec<PathBuf> = rd
                .flatten()
                .filter_map(|e| {
                    let fname = e.file_name().into_string().ok()?;
                    validate_log_filename(&fname).ok()?;
                    let entry_path = e.path();
                    let sym_meta = std::fs::symlink_metadata(&entry_path).ok()?;
                    if !sym_meta.file_type().is_file() {
                        return None;
                    }
                    let canon = std::fs::canonicalize(&entry_path).ok()?;
                    (canon.starts_with(&log_dir) && canon.is_file()).then_some(canon)
                })
                .collect();
            paths.sort();
            paths
        })
        .await
        .unwrap_or_default();
        let mut next_id = 1u64;
        for path in log_paths.into_iter().rev().take(5) {
            let Ok(raw_bytes) = arr_compat::read_log_tail_bounded(path, 256 * 1024).await else {
                continue;
            };
            let contents = String::from_utf8_lossy(&raw_bytes);
            for line in redact_log_text(&contents).lines().rev().take(200) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let level = if trimmed.contains("ERROR") {
                    "error"
                } else if trimmed.contains("WARN") {
                    "warn"
                } else if trimmed.contains("DEBUG") {
                    "debug"
                } else {
                    "info"
                };
                records.push(json!({
                    "id": next_id,
                    "time": chrono::Utc::now().to_rfc3339(),
                    "level": level,
                    "logger": "Monarr.RadarrCompat",
                    "message": trimmed,
                }));
                next_id += 1;
                if records.len() >= 500 {
                    break;
                }
            }
            if records.len() >= 500 {
                break;
            }
        }
    }
    let total = records.len();
    let offset = (page - 1).saturating_mul(page_size);
    let paged: Vec<Value> = records.into_iter().skip(offset).take(page_size).collect();
    Json(json!({
        "page": page,
        "pageSize": page_size,
        "sortKey": "time",
        "sortDirection": "descending",
        "totalRecords": total,
        "records": paged,
    }))
    .into_response()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QbitSlotOrigin {
    Primary,
    Named(usize),
}

#[derive(Debug, Clone)]
struct QbitMappingSlot {
    origin: QbitSlotOrigin,
    instance_id: String,
    display_name: Option<String>,
    url_host: Option<String>,
    url_host_port: Option<String>,
    url_host_default_port: Option<String>,
    host_display: String,
    mappings: Vec<(String, String)>,
}

impl QbitMappingSlot {
    fn matches_host(&self, candidate: &str) -> bool {
        let q = candidate.trim();
        if q.is_empty() {
            return false;
        }
        self.url_host
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case(q))
            || self
                .url_host_port
                .as_deref()
                .is_some_and(|hp| hp.eq_ignore_ascii_case(q))
            || self
                .url_host_default_port
                .as_deref()
                .is_some_and(|hp| hp.eq_ignore_ascii_case(q))
            || self.instance_id.eq_ignore_ascii_case(q)
            || self
                .display_name
                .as_deref()
                .is_some_and(|dn| dn.eq_ignore_ascii_case(q))
    }
}

struct ValidatedRemotePathMapping {
    host: Option<String>,
    instance_id: Option<String>,
    remote: String,
    local: String,
}

fn remote_path_mapping_id(instance_id: &str, remote_prefix: &str, local_prefix: &str) -> u64 {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"monarr-rpm-v1\0");
    hasher.update(instance_id.to_ascii_lowercase().as_bytes());
    hasher.update(b"\0");
    hasher.update(remote_prefix.as_bytes());
    hasher.update(b"\0");
    hasher.update(local_prefix.as_bytes());
    let digest = hasher.finalize();
    let raw = u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    (raw & 0x001F_FFFF_FFFF_FFFF).max(1)
}

fn parse_qbit_slot_mappings(
    client_obj: &serde_json::Map<String, Value>,
    label: &str,
) -> std::result::Result<Vec<(String, String)>, Response> {
    let Some(raw) = client_obj.get("path_mappings") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = raw.as_array() else {
        return Err(json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("corrupted non-array path_mappings on '{label}'"),
        ));
    };
    let mut out = Vec::with_capacity(arr.len());
    for (idx, m) in arr.iter().enumerate() {
        let Some(obj) = m.as_object() else {
            return Err(json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("corrupted non-object path_mappings[{idx}] on '{label}'"),
            ));
        };
        let remote = obj
            .get("remote_prefix")
            .or_else(|| obj.get("remotePath"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let local = obj
            .get("local_prefix")
            .or_else(|| obj.get("localPath"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if remote.is_empty() && local.is_empty() {
            continue;
        }
        out.push((remote.to_string(), local.to_string()));
    }
    Ok(out)
}

fn build_qbit_mapping_slot(
    origin: QbitSlotOrigin,
    instance_id: String,
    client_obj: &serde_json::Map<String, Value>,
    mappings: Vec<(String, String)>,
) -> QbitMappingSlot {
    let display_name = client_obj
        .get("display_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let parsed_url = client_obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|u| url::Url::parse(u).ok());
    let url_host = parsed_url
        .as_ref()
        .and_then(|u| u.host_str().map(ToOwned::to_owned));
    let url_host_port = parsed_url.as_ref().and_then(|u| {
        let host = u.host_str()?;
        u.port().map(|p| format!("{host}:{p}"))
    });
    let url_host_default_port = parsed_url.as_ref().and_then(|u| {
        let host = u.host_str()?;
        u.port_or_known_default().map(|p| format!("{host}:{p}"))
    });
    let host_display = url_host_port
        .clone()
        .or_else(|| url_host.clone())
        .unwrap_or_else(|| instance_id.clone());
    QbitMappingSlot {
        origin,
        instance_id,
        display_name,
        url_host,
        url_host_port,
        url_host_default_port,
        host_display,
        mappings,
    }
}

fn enumerate_qbit_mapping_slots(
    cfg_val: &Value,
) -> std::result::Result<(Vec<QbitMappingSlot>, Vec<Value>), Response> {
    let mut slots = Vec::new();
    let mut seen = HashSet::new();

    if let Some(qb) = cfg_val.pointer("/clients/qbittorrent") {
        if !qb.is_null() {
            let Some(obj) = qb.as_object() else {
                return Err(json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "corrupted non-object configuration at '/clients/qbittorrent'",
                ));
            };
            let has_url = obj
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let mappings = parse_qbit_slot_mappings(obj, "/clients/qbittorrent")?;
            if has_url || !mappings.is_empty() {
                let instance_id = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("qbittorrent")
                    .to_string();
                seen.insert(instance_id.to_ascii_lowercase());
                slots.push(build_qbit_mapping_slot(
                    QbitSlotOrigin::Primary,
                    instance_id,
                    obj,
                    mappings,
                ));
            }
        }
    }

    let raw_instances = match cfg_val.pointer("/clients/qbittorrent_instances") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            for (idx, elem) in arr.iter().enumerate() {
                let Some(obj) = elem.as_object() else {
                    return Err(json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!(
                            "corrupted non-object configuration at '/clients/qbittorrent_instances[{idx}]'"
                        ),
                    ));
                };
                let mut instance_id = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("qbittorrent")
                    .to_string();
                if seen.contains(&instance_id.to_ascii_lowercase()) {
                    instance_id = format!("qbittorrent-{}", idx + 2);
                    while seen.contains(&instance_id.to_ascii_lowercase()) {
                        instance_id.push('x');
                    }
                }
                seen.insert(instance_id.to_ascii_lowercase());
                let mappings = parse_qbit_slot_mappings(
                    obj,
                    &format!("/clients/qbittorrent_instances[{idx}]"),
                )?;
                slots.push(build_qbit_mapping_slot(
                    QbitSlotOrigin::Named(idx),
                    instance_id,
                    obj,
                    mappings,
                ));
            }
            arr.clone()
        }
        Some(_) => {
            return Err(json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "corrupted non-array configuration at '/clients/qbittorrent_instances'",
            ));
        }
    };

    Ok((slots, raw_instances))
}

fn project_remote_path_mappings(slots: &[QbitMappingSlot]) -> Vec<Value> {
    let mut out = Vec::new();
    for slot in slots {
        for (remote, local) in &slot.mappings {
            let id = remote_path_mapping_id(&slot.instance_id, remote, local);
            out.push(json!({
                "id": id,
                "host": slot.host_display,
                "remotePath": remote,
                "localPath": local,
                "instanceId": slot.instance_id,
            }));
        }
    }
    out
}

fn find_mapping_positions_by_id(slots: &[QbitMappingSlot], id: u64) -> Vec<(usize, usize)> {
    let mut matches = Vec::new();
    for (slot_idx, slot) in slots.iter().enumerate() {
        for (entry_idx, (remote, local)) in slot.mappings.iter().enumerate() {
            if remote_path_mapping_id(&slot.instance_id, remote, local) == id {
                matches.push((slot_idx, entry_idx));
            }
        }
    }
    matches
}

fn validate_remote_path_mapping_body(
    body: &Value,
) -> std::result::Result<ValidatedRemotePathMapping, Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "remotepathmapping payload must be a JSON object",
        ));
    };

    let instance_id = match obj.get("instanceId").or_else(|| obj.get("instance_id")) {
        None | Some(Value::Null) => None,
        Some(v) => {
            let valid = v
                .as_str()
                .map(str::trim)
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 128
                        && !s.chars().any(|c| c.is_control() || c.is_whitespace())
                })
                .ok_or_else(|| {
                    json_err(
                        StatusCode::BAD_REQUEST,
                        "remotepathmapping 'instanceId' must be a valid non-empty string",
                    )
                })?;
            Some(valid.to_string())
        }
    };

    let host = match obj.get("host") {
        None | Some(Value::Null) => {
            if instance_id.is_none() {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "remotepathmapping requires a valid non-empty 'host'",
                ));
            }
            None
        }
        Some(v) => {
            let valid = v
                .as_str()
                .map(str::trim)
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 255
                        && !s.chars().any(|c| c.is_control() || c.is_whitespace())
                })
                .ok_or_else(|| {
                    json_err(
                        StatusCode::BAD_REQUEST,
                        "remotepathmapping requires a valid non-empty 'host'",
                    )
                })?;
            Some(valid.to_string())
        }
    };

    let raw_remote = obj
        .get("remotePath")
        .or_else(|| obj.get("remote_prefix"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if raw_remote.trim().len() > 1024 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "'remotePath' exceeds maximum length",
        ));
    }
    let remote = validate_canonical_abs_path(raw_remote, "remotePath")?;
    let raw_local = obj
        .get("localPath")
        .or_else(|| obj.get("local_prefix"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if raw_local.trim().len() > 1024 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "'localPath' exceeds maximum length",
        ));
    }
    let local = validate_canonical_abs_path(raw_local, "localPath")?;
    Ok(ValidatedRemotePathMapping {
        host,
        instance_id,
        remote,
        local,
    })
}

fn resolve_target_qbit_slot(
    slots: &[QbitMappingSlot],
    host: Option<&str>,
    instance_id: Option<&str>,
) -> std::result::Result<usize, Response> {
    if let Some(req_id) = instance_id {
        let matching: Vec<usize> = slots
            .iter()
            .enumerate()
            .filter_map(|(idx, slot)| slot.instance_id.eq_ignore_ascii_case(req_id).then_some(idx))
            .collect();
        match matching.as_slice() {
            [] => {
                return Err(json_err(
                    StatusCode::NOT_FOUND,
                    format!("no configured download client matches instanceId '{req_id}'"),
                ));
            }
            [idx] => {
                if let Some(h) = host {
                    if !slots[*idx].matches_host(h) {
                        return Err(json_err(
                            StatusCode::BAD_REQUEST,
                            format!(
                                "host '{h}' does not match download client instanceId '{}'",
                                slots[*idx].instance_id
                            ),
                        ));
                    }
                }
                return Ok(*idx);
            }
            _ => {
                return Err(json_err(
                    StatusCode::CONFLICT,
                    format!("ambiguous download client instanceId '{req_id}'"),
                ));
            }
        }
    }

    let Some(h) = host else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "remotepathmapping requires a valid non-empty 'host' or 'instanceId'",
        ));
    };
    let matching: Vec<usize> = slots
        .iter()
        .enumerate()
        .filter_map(|(idx, slot)| slot.matches_host(h).then_some(idx))
        .collect();
    match matching.as_slice() {
        [] => Err(json_err(
            StatusCode::NOT_FOUND,
            format!("no configured download client matches host '{h}'"),
        )),
        [idx] => Ok(*idx),
        _ => Err(json_err(
            StatusCode::CONFLICT,
            format!("ambiguous download client host '{h}'; specify unique host:port or instanceId"),
        )),
    }
}

fn serialize_slot_mappings(mappings: &[(String, String)]) -> Vec<Value> {
    mappings
        .iter()
        .map(|(remote, local)| {
            json!({
                "remote_prefix": remote,
                "local_prefix": local,
            })
        })
        .collect()
}

fn build_qbit_mappings_patch(
    slots: &[QbitMappingSlot],
    raw_instances: &[Value],
    touched: &[QbitSlotOrigin],
) -> std::result::Result<Value, Response> {
    let mut clients_patch = serde_json::Map::new();
    let mut needs_named = false;

    for origin in touched {
        match *origin {
            QbitSlotOrigin::Primary => {
                let Some(slot) = slots
                    .iter()
                    .find(|s| matches!(s.origin, QbitSlotOrigin::Primary))
                else {
                    return Err(json_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "primary qbittorrent slot unavailable",
                    ));
                };
                clients_patch.insert(
                    "qbittorrent".to_string(),
                    json!({ "path_mappings": serialize_slot_mappings(&slot.mappings) }),
                );
            }
            QbitSlotOrigin::Named(_) => {
                needs_named = true;
            }
        }
    }

    if needs_named {
        let mut full_instances = raw_instances.to_vec();
        for slot in slots {
            if let QbitSlotOrigin::Named(idx) = slot.origin {
                if touched.contains(&slot.origin) {
                    let Some(obj) = full_instances.get_mut(idx).and_then(Value::as_object_mut)
                    else {
                        return Err(json_err(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("corrupted qbittorrent_instances[{idx}] during patch build"),
                        ));
                    };
                    obj.insert(
                        "path_mappings".to_string(),
                        Value::Array(serialize_slot_mappings(&slot.mappings)),
                    );
                }
            }
        }
        clients_patch.insert(
            "qbittorrent_instances".to_string(),
            Value::Array(full_instances),
        );
    }

    Ok(json!({ "clients": Value::Object(clients_patch) }))
}

async fn remote_path_mappings_list_impl(st: &WebAppState) -> Response {
    let cfg_val = match load_redacted_config_obj(st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let (slots, _) = match enumerate_qbit_mapping_slots(&cfg_val) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    Json(Value::Array(project_remote_path_mappings(&slots))).into_response()
}

async fn remote_path_mapping_get_impl(st: &WebAppState, id: u64) -> Response {
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid remotepathmapping id");
    }
    let cfg_val = match load_redacted_config_obj(st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let (slots, _) = match enumerate_qbit_mapping_slots(&cfg_val) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut matches = project_remote_path_mappings(&slots)
        .into_iter()
        .filter(|m| m.get("id").and_then(Value::as_u64) == Some(id));
    match (matches.next(), matches.next()) {
        (None, _) => json_err(
            StatusCode::NOT_FOUND,
            format!("remotepathmapping {id} not found"),
        ),
        (Some(m), None) => Json(m).into_response(),
        (Some(_), Some(_)) => json_err(
            StatusCode::CONFLICT,
            format!("ambiguous remotepathmapping id {id}"),
        ),
    }
}

async fn remote_path_mapping_create_impl(
    st: &WebAppState,
    cache: Option<&WebReadCache>,
    body: &Value,
) -> Response {
    if let Err(resp) = check_runtime_mutations_locked_opt(st, cache).await {
        return resp;
    }
    let req = match validate_remote_path_mapping_body(body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let cfg_val = match load_redacted_config_obj(st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let (mut slots, raw_instances) = match enumerate_qbit_mapping_slots(&cfg_val) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let target_idx =
        match resolve_target_qbit_slot(&slots, req.host.as_deref(), req.instance_id.as_deref()) {
            Ok(i) => i,
            Err(resp) => return resp,
        };
    if slots[target_idx]
        .mappings
        .iter()
        .any(|(r, l)| r == &req.remote && l == &req.local)
    {
        return json_err(
            StatusCode::CONFLICT,
            "remotepathmapping already exists for this download client",
        );
    }
    let target_instance_id = slots[target_idx].instance_id.clone();
    let expected_id = remote_path_mapping_id(&target_instance_id, &req.remote, &req.local);
    if !find_mapping_positions_by_id(&slots, expected_id).is_empty() {
        return json_err(
            StatusCode::CONFLICT,
            "remotepathmapping identifier collision; adjust mapping paths",
        );
    }
    let target_origin = slots[target_idx].origin;
    slots[target_idx]
        .mappings
        .push((req.remote.clone(), req.local.clone()));
    let patch = match build_qbit_mappings_patch(&slots, &raw_instances, &[target_origin]) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(e) = st.control.patch_config(patch).await {
        return monarr_err_response(&e);
    }
    if let Some(cache) = cache {
        cache.invalidate_arr_compat().await;
    }
    let fresh_cfg = match load_redacted_config_obj(st).await {
        Ok(v) => v,
        Err(_) => return readback_reconciliation_err(),
    };
    let (fresh_slots, _) = match enumerate_qbit_mapping_slots(&fresh_cfg) {
        Ok(v) => v,
        Err(_) => return readback_reconciliation_err(),
    };
    match project_remote_path_mappings(&fresh_slots)
        .into_iter()
        .find(|m| {
            m.get("id").and_then(Value::as_u64) == Some(expected_id)
                && m.get("instanceId").and_then(Value::as_str) == Some(target_instance_id.as_str())
                && m.get("remotePath").and_then(Value::as_str) == Some(req.remote.as_str())
                && m.get("localPath").and_then(Value::as_str) == Some(req.local.as_str())
        }) {
        Some(created) => (StatusCode::CREATED, Json(created)).into_response(),
        None => readback_reconciliation_err(),
    }
}

async fn remote_path_mapping_update_impl(
    st: &WebAppState,
    cache: Option<&WebReadCache>,
    id: u64,
    body: &Value,
) -> Response {
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid remotepathmapping id");
    }
    if let Err(resp) = check_runtime_mutations_locked_opt(st, cache).await {
        return resp;
    }
    let req = match validate_remote_path_mapping_body(body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let cfg_val = match load_redacted_config_obj(st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let (mut slots, raw_instances) = match enumerate_qbit_mapping_slots(&cfg_val) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let matches = find_mapping_positions_by_id(&slots, id);
    let (src_slot_idx, src_entry_idx) = match matches.as_slice() {
        [] => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("remotepathmapping {id} not found"),
            );
        }
        [pos] => *pos,
        _ => {
            return json_err(
                StatusCode::CONFLICT,
                format!("ambiguous remotepathmapping id {id}"),
            );
        }
    };
    let target_slot_idx =
        match resolve_target_qbit_slot(&slots, req.host.as_deref(), req.instance_id.as_deref()) {
            Ok(i) => i,
            Err(resp) => return resp,
        };
    let duplicate = slots[target_slot_idx]
        .mappings
        .iter()
        .enumerate()
        .any(|(j, (r, l))| {
            !(target_slot_idx == src_slot_idx && j == src_entry_idx)
                && r == &req.remote
                && l == &req.local
        });
    if duplicate {
        return json_err(
            StatusCode::CONFLICT,
            "remotepathmapping already exists for this download client",
        );
    }
    let target_instance_id = slots[target_slot_idx].instance_id.clone();
    let new_id = remote_path_mapping_id(&target_instance_id, &req.remote, &req.local);
    let id_collision = find_mapping_positions_by_id(&slots, new_id)
        .into_iter()
        .any(|pos| pos != (src_slot_idx, src_entry_idx));
    if id_collision {
        return json_err(
            StatusCode::CONFLICT,
            "remotepathmapping identifier collision; adjust mapping paths",
        );
    }

    let touched = if src_slot_idx == target_slot_idx {
        slots[src_slot_idx].mappings[src_entry_idx] = (req.remote.clone(), req.local.clone());
        vec![slots[src_slot_idx].origin]
    } else {
        let src_origin = slots[src_slot_idx].origin;
        let dst_origin = slots[target_slot_idx].origin;
        slots[src_slot_idx].mappings.remove(src_entry_idx);
        slots[target_slot_idx]
            .mappings
            .push((req.remote.clone(), req.local.clone()));
        vec![src_origin, dst_origin]
    };

    let patch = match build_qbit_mappings_patch(&slots, &raw_instances, &touched) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(e) = st.control.patch_config(patch).await {
        return monarr_err_response(&e);
    }
    if let Some(cache) = cache {
        cache.invalidate_arr_compat().await;
    }
    let fresh_cfg = match load_redacted_config_obj(st).await {
        Ok(v) => v,
        Err(_) => return readback_reconciliation_err(),
    };
    let (fresh_slots, _) = match enumerate_qbit_mapping_slots(&fresh_cfg) {
        Ok(v) => v,
        Err(_) => return readback_reconciliation_err(),
    };
    if new_id != id && !find_mapping_positions_by_id(&fresh_slots, id).is_empty() {
        return readback_reconciliation_err();
    }
    match project_remote_path_mappings(&fresh_slots)
        .into_iter()
        .find(|m| {
            m.get("id").and_then(Value::as_u64) == Some(new_id)
                && m.get("instanceId").and_then(Value::as_str) == Some(target_instance_id.as_str())
                && m.get("remotePath").and_then(Value::as_str) == Some(req.remote.as_str())
                && m.get("localPath").and_then(Value::as_str) == Some(req.local.as_str())
        }) {
        Some(updated) => Json(updated).into_response(),
        None => readback_reconciliation_err(),
    }
}

async fn remote_path_mapping_delete_impl(
    st: &WebAppState,
    cache: Option<&WebReadCache>,
    id: u64,
) -> Response {
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid remotepathmapping id");
    }
    if let Err(resp) = check_runtime_mutations_locked_opt(st, cache).await {
        return resp;
    }
    let cfg_val = match load_redacted_config_obj(st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let (mut slots, raw_instances) = match enumerate_qbit_mapping_slots(&cfg_val) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let matches = find_mapping_positions_by_id(&slots, id);
    let (src_slot_idx, src_entry_idx) = match matches.as_slice() {
        [] => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("remotepathmapping {id} not found"),
            );
        }
        [pos] => *pos,
        _ => {
            return json_err(
                StatusCode::CONFLICT,
                format!("ambiguous remotepathmapping id {id}"),
            );
        }
    };

    let src_origin = slots[src_slot_idx].origin;
    let src_instance_id = slots[src_slot_idx].instance_id.clone();
    let expected_src_len = slots[src_slot_idx].mappings.len() - 1;
    let sibling_ids: Vec<u64> = slots
        .iter()
        .enumerate()
        .flat_map(|(si, slot)| {
            slot.mappings
                .iter()
                .enumerate()
                .filter(move |&(ei, _)| (si, ei) != (src_slot_idx, src_entry_idx))
                .map(|(_, (r, l))| remote_path_mapping_id(&slot.instance_id, r, l))
        })
        .collect();

    slots[src_slot_idx].mappings.remove(src_entry_idx);
    let patch = match build_qbit_mappings_patch(&slots, &raw_instances, &[src_origin]) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(e) = st.control.patch_config(patch).await {
        return monarr_err_response(&e);
    }
    if let Some(cache) = cache {
        cache.invalidate_arr_compat().await;
    }
    let fresh_cfg = match load_redacted_config_obj(st).await {
        Ok(v) => v,
        Err(_) => return readback_reconciliation_err(),
    };
    let (fresh_slots, _) = match enumerate_qbit_mapping_slots(&fresh_cfg) {
        Ok(v) => v,
        Err(_) => return readback_reconciliation_err(),
    };
    if !find_mapping_positions_by_id(&fresh_slots, id).is_empty() {
        return readback_reconciliation_err();
    }
    let src_len_ok = match fresh_slots
        .iter()
        .find(|s| s.origin == src_origin && s.instance_id == src_instance_id)
    {
        Some(s) => s.mappings.len() == expected_src_len,
        None => matches!(src_origin, QbitSlotOrigin::Primary) && expected_src_len == 0,
    };
    let siblings_ok = sibling_ids
        .iter()
        .all(|sid| !find_mapping_positions_by_id(&fresh_slots, *sid).is_empty());
    if !src_len_ok || !siblings_ok {
        return readback_reconciliation_err();
    }
    Json(json!({ "deleted": true, "id": id, "instanceId": src_instance_id })).into_response()
}

async fn remote_path_mappings_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    remote_path_mappings_list_impl(&st).await
}

async fn remote_path_mapping_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    remote_path_mapping_get_impl(&st, id).await
}

async fn remote_path_mapping_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    remote_path_mapping_create_impl(&st, Some(cache.as_ref()), &body).await
}

async fn remote_path_mapping_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    remote_path_mapping_update_impl(&st, Some(cache.as_ref()), id, &body).await
}

async fn remote_path_mapping_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    remote_path_mapping_delete_impl(&st, Some(cache.as_ref()), id).await
}

fn check_native_transfer_auth(
    st: &WebAppState,
    live: Option<&Extension<EffectiveWebConfig>>,
    headers: &HeaderMap,
) -> bool {
    let cfg = live.map(|Extension(c)| c.0.as_ref()).unwrap_or(&st.cfg);
    check_auth(cfg, headers)
}

async fn native_transfer_path_mappings_list(
    State(st): State<WebAppState>,
    live: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    if !check_native_transfer_auth(&st, live.as_ref(), &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    remote_path_mappings_list_impl(&st).await
}

async fn native_transfer_path_mapping_get(
    State(st): State<WebAppState>,
    live: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
) -> Response {
    if !check_native_transfer_auth(&st, live.as_ref(), &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    remote_path_mapping_get_impl(&st, id).await
}

async fn native_transfer_path_mapping_create(
    State(st): State<WebAppState>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    live: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_native_transfer_auth(&st, live.as_ref(), &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    remote_path_mapping_create_impl(&st, cache.as_ref().map(|Extension(c)| c.as_ref()), &body).await
}

async fn native_transfer_path_mapping_update(
    State(st): State<WebAppState>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    live: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Json(body): Json<Value>,
) -> Response {
    if !check_native_transfer_auth(&st, live.as_ref(), &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    remote_path_mapping_update_impl(
        &st,
        cache.as_ref().map(|Extension(c)| c.as_ref()),
        id,
        &body,
    )
    .await
}

async fn native_transfer_path_mapping_delete(
    State(st): State<WebAppState>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    live: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
) -> Response {
    if !check_native_transfer_auth(&st, live.as_ref(), &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    remote_path_mapping_delete_impl(&st, cache.as_ref().map(|Extension(c)| c.as_ref()), id).await
}

const RADARR_V3_ROUTE_INVENTORY: &[(&str, &[&str])] = &[
    ("/ping", &["GET", "HEAD"]),
    ("/api", &["GET"]),
    ("/api/system/status", &["GET"]),
    ("/api/v3/system/status", &["GET"]),
    ("/feed/v3/calendar/Radarr.ics", &["GET"]),
    ("/feed/v3/calendar/radarr.ics", &["GET"]),
    ("/api/v3/system/backup", &["GET"]),
    ("/api/v3/system/task", &["GET"]),
    ("/api/v3/system/task/{id}", &["GET"]),
    ("/api/v3/system/routes", &["GET"]),
    ("/api/v3/system/routes/duplicate", &["GET"]),
    ("/api/v3/config/naming", &["GET", "PUT"]),
    ("/api/v3/config/naming/examples", &["GET"]),
    ("/api/v3/config/naming/{id}", &["GET", "PUT"]),
    ("/api/v3/config/host", &["GET"]),
    ("/api/v3/config/host/{id}", &["GET", "PUT"]),
    ("/api/v3/config/mediamanagement", &["GET"]),
    ("/api/v3/config/mediamanagement/{id}", &["GET", "PUT"]),
    ("/api/v3/config/downloadclient", &["GET"]),
    ("/api/v3/config/downloadclient/{id}", &["GET", "PUT"]),
    ("/api/v3/config/importlist", &["GET"]),
    ("/api/v3/config/importlist/{id}", &["GET", "PUT"]),
    ("/api/v3/config/indexer", &["GET"]),
    ("/api/v3/config/indexer/{id}", &["GET", "PUT"]),
    ("/api/v3/config/metadata", &["GET"]),
    ("/api/v3/config/metadata/{id}", &["GET", "PUT"]),
    ("/api/v3/config/ui", &["GET"]),
    ("/api/v3/config/ui/{id}", &["GET", "PUT"]),
    ("/api/v3/downloadclient", &["GET", "POST"]),
    ("/api/v3/downloadclient/schema", &["GET"]),
    ("/api/v3/downloadclient/test", &["POST"]),
    ("/api/v3/downloadclient/testall", &["POST"]),
    ("/api/v3/downloadclient/bulk", &["PUT", "DELETE"]),
    ("/api/v3/downloadclient/action/{name}", &["POST"]),
    ("/api/v3/downloadclient/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/indexer", &["GET", "POST"]),
    ("/api/v3/indexer/schema", &["GET"]),
    ("/api/v3/indexer/test", &["POST"]),
    ("/api/v3/indexer/testall", &["POST"]),
    ("/api/v3/indexer/bulk", &["PUT", "DELETE"]),
    ("/api/v3/indexer/action/{name}", &["POST"]),
    ("/api/v3/indexer/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/indexerflag", &["GET"]),
    ("/api/v3/metadata", &["GET", "POST"]),
    ("/api/v3/metadata/schema", &["GET"]),
    ("/api/v3/metadata/test", &["POST"]),
    ("/api/v3/metadata/testall", &["POST"]),
    ("/api/v3/metadata/action/{name}", &["POST"]),
    ("/api/v3/metadata/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/autotagging", &["GET", "POST"]),
    ("/api/v3/autotagging/schema", &["GET"]),
    ("/api/v3/autotagging/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/customfilter", &["GET", "POST"]),
    ("/api/v3/customfilter/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/alttitle", &["GET"]),
    ("/api/v3/alttitle/{id}", &["GET"]),
    ("/api/v3/filesystem", &["GET"]),
    ("/api/v3/filesystem/type", &["GET"]),
    ("/api/v3/filesystem/mediafiles", &["GET"]),
    ("/api/v3/mediacover/{movieId}/{filename}", &["GET"]),
    ("/api/v3/localization", &["GET"]),
    ("/api/v3/localization/language", &["GET"]),
    ("/api/v3/language", &["GET"]),
    ("/api/v3/language/{id}", &["GET"]),
    ("/api/v3/movie", &["GET", "POST", "PUT"]),
    ("/api/v3/movie/editor", &["PUT", "DELETE"]),
    ("/api/v3/movie/import", &["POST"]),
    ("/api/v3/movie/lookup", &["GET"]),
    ("/api/v3/movie/lookup/tmdb", &["GET"]),
    ("/api/v3/movie/lookup/imdb", &["GET"]),
    ("/api/v3/movie/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/movie/{id}/folder", &["GET"]),
    ("/api/v3/moviefile", &["GET"]),
    ("/api/v3/moviefile/editor", &["PUT"]),
    ("/api/v3/moviefile/bulk", &["PUT", "DELETE"]),
    ("/api/v3/moviefile/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/credit", &["GET"]),
    ("/api/v3/credit/{id}", &["GET"]),
    ("/api/v3/extrafile", &["GET"]),
    ("/api/v3/collection", &["GET", "PUT"]),
    ("/api/v3/collection/{id}", &["GET", "PUT"]),
    ("/api/v3/exclusions", &["GET", "POST"]),
    ("/api/v3/exclusions/paged", &["GET"]),
    ("/api/v3/exclusions/import", &["POST"]),
    ("/api/v3/exclusions/bulk", &["POST", "DELETE"]),
    ("/api/v3/exclusions/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/importlist", &["GET", "POST"]),
    ("/api/v3/importlist/schema", &["GET"]),
    ("/api/v3/importlist/test", &["POST"]),
    ("/api/v3/importlist/testall", &["POST"]),
    ("/api/v3/importlist/bulk", &["PUT", "DELETE"]),
    ("/api/v3/importlist/action/{name}", &["POST"]),
    ("/api/v3/importlist/movie", &["GET", "POST"]),
    ("/api/v3/importlist/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/qualityprofile", &["GET", "POST"]),
    ("/api/v3/qualityprofile/schema", &["GET"]),
    ("/api/v3/qualityprofile/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/qualitydefinition", &["GET"]),
    ("/api/v3/qualitydefinition/limits", &["GET"]),
    ("/api/v3/qualitydefinition/update", &["PUT"]),
    ("/api/v3/qualitydefinition/{id}", &["GET", "PUT"]),
    ("/api/v3/customformat", &["GET", "POST"]),
    ("/api/v3/customformat/schema", &["GET"]),
    ("/api/v3/customformat/bulk", &["PUT", "DELETE"]),
    ("/api/v3/customformat/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/delayprofile", &["GET", "POST"]),
    ("/api/v3/delayprofile/reorder/{id}", &["PUT"]),
    ("/api/v3/delayprofile/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/releaseprofile", &["GET", "POST"]),
    ("/api/v3/releaseprofile/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/rootfolder", &["GET", "POST"]),
    ("/api/v3/rootfolder/{id}", &["GET", "DELETE"]),
    ("/api/v3/remotepathmapping", &["GET", "POST"]),
    ("/api/v3/remotepathmapping/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/tag", &["GET", "POST"]),
    ("/api/v3/tag/detail", &["GET"]),
    ("/api/v3/tag/detail/{id}", &["GET"]),
    ("/api/v3/tag/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/notification", &["GET", "POST"]),
    ("/api/v3/notification/schema", &["GET"]),
    ("/api/v3/notification/test", &["POST"]),
    ("/api/v3/notification/testall", &["POST"]),
    ("/api/v3/notification/action/{name}", &["POST"]),
    ("/api/v3/notification/{id}", &["GET", "PUT", "DELETE"]),
    ("/api/v3/command", &["GET", "POST"]),
    ("/api/v3/command/{id}", &["GET", "DELETE"]),
    ("/api/v3/release", &["GET", "POST"]),
    ("/api/v3/release/push", &["POST"]),
    ("/api/v3/parse", &["GET"]),
    ("/api/v3/rename", &["GET"]),
    ("/api/v3/queue", &["GET"]),
    ("/api/v3/queue/details", &["GET"]),
    ("/api/v3/queue/grab/bulk", &["POST"]),
    ("/api/v3/queue/grab/{id}", &["POST"]),
    ("/api/v3/queue/status", &["GET"]),
    ("/api/v3/queue/bulk", &["DELETE"]),
    ("/api/v3/queue/{id}", &["DELETE"]),
    ("/api/v3/blocklist", &["GET"]),
    ("/api/v3/blocklist/movie", &["GET"]),
    ("/api/v3/blocklist/bulk", &["DELETE"]),
    ("/api/v3/blocklist/{id}", &["DELETE"]),
    ("/api/v3/history", &["GET"]),
    ("/api/v3/history/since", &["GET"]),
    ("/api/v3/history/movie", &["GET"]),
    ("/api/v3/history/failed/{id}", &["POST"]),
    ("/api/v3/wanted/missing", &["GET"]),
    ("/api/v3/wanted/cutoff", &["GET"]),
    ("/api/v3/calendar", &["GET"]),
    ("/api/v3/manualimport", &["GET", "POST"]),
    ("/api/v3/health", &["GET"]),
    ("/api/v3/diskspace", &["GET"]),
    ("/api/v3/log", &["GET"]),
    ("/api/v3/log/file", &["GET"]),
    ("/api/v3/log/file/{filename}", &["GET"]),
];

async fn system_routes_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let out: Vec<Value> = RADARR_V3_ROUTE_INVENTORY
        .iter()
        .map(|(path, methods)| {
            json!({
                "path": path,
                "methods": methods,
                "name": path.trim_start_matches('/'),
            })
        })
        .collect();
    Json(Value::Array(out)).into_response()
}

async fn system_routes_duplicate(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_arr_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let mut seen = HashSet::new();
    let mut dupes = Vec::new();
    for (path, methods) in RADARR_V3_ROUTE_INVENTORY {
        for method in *methods {
            let key = format!("{method} {path}");
            if !seen.insert(key) {
                dupes.push(json!({ "path": path, "method": method }));
            }
        }
    }
    Json(Value::Array(dupes)).into_response()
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
        queue_deletes: Mutex<Vec<(u64, bool, bool, bool)>>,
        executed_commands: Mutex<Vec<Value>>,
        removed_blocklist: Mutex<Vec<String>>,
        upserted_cfs: Mutex<Vec<Value>>,
        upserted_qps: Mutex<Vec<Value>>,
        upserted_qdefs: Mutex<Vec<Value>>,
        movie_file_updates: Mutex<Vec<Vec<(u64, Value)>>>,
        custom_filters: Mutex<HashMap<String, Vec<Value>>>,
    }

    #[async_trait]
    impl ControlPlane for RadarrWebMock {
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
        async fn arr_compat_queue_delete(
            &self,
            kind: MediaKind,
            id: u64,
            remove: bool,
            blocklist: bool,
            skip_redownload: bool,
        ) -> Result<Value> {
            assert_eq!(kind, MediaKind::Movie);
            self.queue_deletes
                .lock()
                .unwrap()
                .push((id, remove, blocklist, skip_redownload));
            Ok(json!({"id":id,"deleted":true,"removedFromClient":remove,"blocklisted":blocklist}))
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
        async fn radarr_compat_calendar(
            &self,
            _start: Option<String>,
            _end: Option<String>,
        ) -> Result<Value> {
            Ok(json!([
                { "id": 1, "title": "Monitored Movie", "monitored": true },
                { "id": 2, "title": "Unmonitored Movie", "monitored": false }
            ]))
        }
        async fn radarr_compat_movie_file_update_batch(
            &self,
            updates: Vec<(u64, Value)>,
        ) -> Result<Value> {
            self.movie_file_updates
                .lock()
                .unwrap()
                .push(updates.clone());
            let mut out = Vec::with_capacity(updates.len());
            for (id, body) in updates {
                if id != 88 {
                    return Err(monarr_core::MonarrError::NotFound(format!(
                        "moviefile {id} not found"
                    )));
                }
                let mut merged = json!({
                    "id": 88,
                    "movieId": 329865,
                    "path": "/media/movies/Arrival/old.mkv",
                    "size": 4_000_000_000_u64,
                });
                if let (Some(dst), Some(src)) = (merged.as_object_mut(), body.as_object()) {
                    for (k, v) in src {
                        dst.insert(k.clone(), v.clone());
                    }
                }
                out.push(merged);
            }
            Ok(Value::Array(out))
        }
        async fn arr_compat_custom_filters(
            &self,
            domain: &str,
            principal: &str,
            op: Value,
        ) -> Result<Value> {
            let key = format!("{domain}:{principal}");
            let mut store = self.custom_filters.lock().unwrap();
            let list = store.entry(key).or_default();
            match op.get("action").and_then(Value::as_str).unwrap_or("list") {
                "list" => Ok(Value::Array(list.clone())),
                "upsert" => {
                    let mut filter = op.get("filter").cloned().unwrap_or_else(|| json!({}));
                    if let Some(id) = op.get("id").and_then(Value::as_i64) {
                        let Some(slot) = list
                            .iter_mut()
                            .find(|r| r.get("id").and_then(Value::as_i64) == Some(id))
                        else {
                            return Err(monarr_core::MonarrError::NotFound(format!(
                                "filter {id} not found"
                            )));
                        };
                        if let Some(obj) = filter.as_object_mut() {
                            obj.insert("id".to_string(), json!(id));
                        }
                        *slot = filter.clone();
                        Ok(filter)
                    } else {
                        let next_id = list
                            .iter()
                            .filter_map(|r| r.get("id").and_then(Value::as_i64))
                            .max()
                            .unwrap_or(0)
                            + 1;
                        if let Some(obj) = filter.as_object_mut() {
                            obj.insert("id".to_string(), json!(next_id));
                        }
                        list.push(filter.clone());
                        Ok(filter)
                    }
                }
                "delete" => {
                    let id = op.get("id").and_then(Value::as_i64).unwrap_or(0);
                    let before = list.len();
                    list.retain(|r| r.get("id").and_then(Value::as_i64) != Some(id));
                    Ok(json!({ "deleted": list.len() < before, "id": id }))
                }
                other => Err(monarr_core::MonarrError::Parse(format!(
                    "unsupported custom_filters action '{other}'"
                ))),
            }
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
        assert_eq!(
            mock.queue_deletes.lock().unwrap().as_slice(),
            &[(901, true, true, false)]
        );
        // A destructive request cannot silently skip malformed IDs or dispatch an ID twice.
        for ids in [
            json!([901, 901]),
            json!([901, "902"]),
            json!(null),
            json!([]),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri("/radarr/api/v3/queue/bulk")
                        .header("x-api-key", "rk-parity")
                        .header("content-type", "application/json")
                        .body(Body::from(json!({"ids": ids}).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(mock.queue_deletes.lock().unwrap().len(), 1);
        assert!(mock.executed_commands.lock().unwrap().is_empty());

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

    #[tokio::test]
    async fn radarr_calendar_honors_unmonitored_query_param() {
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

        let default_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/calendar")
                    .header("x-api-key", "rk-parity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(default_res.status(), StatusCode::OK);
        let default_arr = json_resp(default_res).await;
        assert_eq!(default_arr.as_array().unwrap().len(), 1);
        assert_eq!(default_arr[0]["title"], "Monitored Movie");

        let unmon_res = app
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/calendar?unmonitored=true")
                    .header("x-api-key", "rk-parity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unmon_res.status(), StatusCode::OK);
        let unmon_arr = json_resp(unmon_res).await;
        assert_eq!(unmon_arr.as_array().unwrap().len(), 2);
    }

    #[derive(Default)]
    struct RadarrWave1Mock {
        data_dir: Option<String>,
        movie_root_override: Option<String>,
        fail_config_read: bool,
        corrupt_config_override: Option<Value>,
        drop_readback: bool,
        mutations_locked: bool,
        extra_roots_state: Mutex<Option<Vec<String>>>,
        qbit_primary_url_override: Option<String>,
        qbit_instances_state: Mutex<Option<Vec<Value>>>,
        qbit_path_mappings_state: Mutex<Option<Vec<Value>>>,
        added_movies: Mutex<Vec<Value>>,
        updated_movies: Mutex<Vec<(u64, Value)>>,
        deleted_movie_files: Mutex<Vec<u64>>,
        movie_file_state: Mutex<HashMap<u64, Value>>,
        updated_collections: Mutex<Vec<(u64, Value)>>,
        added_exclusions: Mutex<Vec<Value>>,
        deleted_exclusions: Mutex<Vec<u64>>,
        upserted_import_lists: Mutex<Vec<Value>>,
        deleted_import_lists: Mutex<Vec<String>>,
        synced_import_lists: Mutex<Vec<String>>,
        upserted_delay_profiles: Mutex<Vec<Value>>,
        deleted_delay_profiles: Mutex<Vec<String>>,
        upserted_release_profiles: Mutex<Vec<Value>>,
        deleted_release_profiles: Mutex<Vec<String>>,
        upserted_cfs: Mutex<Vec<Value>>,
        deleted_cfs: Mutex<Vec<String>>,
        upserted_qdefs: Mutex<Vec<Value>>,
        patched_configs: Mutex<Vec<Value>>,
        upserted_notifications: Mutex<Vec<Value>>,
        deleted_notifications: Mutex<Vec<String>>,
        tested_notifications: Mutex<Vec<String>>,
        tested_qbits: Mutex<Vec<Value>>,
        resumed_transfers: Mutex<Vec<String>>,
        executed_commands: Mutex<Vec<Value>>,
        blocklisted_transfers: Mutex<Vec<(String, String)>>,
        custom_filters: Mutex<HashMap<String, Vec<Value>>>,
        upserted_indexers: Mutex<Vec<Value>>,
        patched_indexers: Mutex<Vec<(String, Value)>>,
        deleted_indexers: Mutex<Vec<String>>,
        reset_circuits: Mutex<Vec<String>>,
        metadata_refreshes: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl ControlPlane for RadarrWave1Mock {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({
                "ok": true,
                "runtime_mutations_locked": self.mutations_locked,
                "clients": [{ "kind": "qbittorrent", "name": "qbit-main", "reachable": true }]
            }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(monarr_core::MonarrError::ModuleUnavailable("test".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            if self.fail_config_read {
                return Err(monarr_core::MonarrError::Internal(
                    "simulated config read failure".into(),
                ));
            }
            if let Some(ref corrupt) = self.corrupt_config_override {
                return Ok(corrupt.clone());
            }
            let root = self
                .movie_root_override
                .as_deref()
                .unwrap_or("/media/movies");
            let extra_roots = self
                .extra_roots_state
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| vec!["/media/movies-4k".to_string()]);
            let instances = self
                .qbit_instances_state
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| {
                    vec![json!({
                        "id": "qbit-secondary",
                        "url": "http://127.0.0.1:8081",
                        "username": "ops",
                        "password": "secondary-secret-password"
                    })]
                });
            let path_mappings = self
                .qbit_path_mappings_state
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_default();
            let primary_url = self
                .qbit_primary_url_override
                .as_deref()
                .unwrap_or("http://127.0.0.1:8080");
            Ok(json!({
                "general": {
                    "data_dir": self.data_dir
                },
                "media": {
                    "movie_root": root,
                    "movie_extra_roots": extra_roots,
                    "movie_download_category": "radarr",
                    "rss_sync_interval_secs": 900,
                    "auto_import_on_complete": true,
                    "artwork_sidecar_write": false
                },
                "clients": {
                    "qbittorrent": {
                        "id": "qbit-main",
                        "url": primary_url,
                        "username": "admin",
                        "password": "super-secret-qbit-password",
                        "path_mappings": path_mappings
                    },
                    "qbittorrent_instances": instances
                }
            }))
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            self.patched_configs.lock().unwrap().push(patch.clone());
            if !self.drop_readback {
                if let Some(extra) = patch
                    .pointer("/media/movie_extra_roots")
                    .and_then(Value::as_array)
                {
                    let roots: Vec<String> = extra
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect();
                    *self.extra_roots_state.lock().unwrap() = Some(roots);
                }
                if let Some(insts) = patch
                    .pointer("/clients/qbittorrent_instances")
                    .and_then(Value::as_array)
                {
                    *self.qbit_instances_state.lock().unwrap() = Some(insts.clone());
                }
                if let Some(pms) = patch
                    .pointer("/clients/qbittorrent/path_mappings")
                    .and_then(Value::as_array)
                {
                    *self.qbit_path_mappings_state.lock().unwrap() = Some(pms.clone());
                }
            }
            Ok(patch)
        }
        async fn radarr_compat_root_folders(&self) -> Result<Value> {
            let root = self
                .movie_root_override
                .as_deref()
                .unwrap_or("/media/movies");
            let extra_roots = self
                .extra_roots_state
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| vec!["/media/movies-4k".to_string()]);
            let mut out = vec![json!({
                "id": 1,
                "path": root,
                "accessible": true,
                "freeSpace": 1000
            })];
            for (idx, er) in extra_roots.into_iter().enumerate() {
                out.push(json!({
                    "id": idx as u64 + 2,
                    "path": er,
                    "accessible": true,
                    "freeSpace": 2000
                }));
            }
            Ok(Value::Array(out))
        }
        async fn calendar_events(
            &self,
            _start: Option<&str>,
            _end: Option<&str>,
            _include_unmonitored: bool,
            _horizon_overlay: Option<&str>,
        ) -> Result<Value> {
            Ok(json!({
                "items": [
                    {
                        "kind": "movie",
                        "movie_compat_id": 329865,
                        "title": "Arrival; Part 1",
                        "release_date": "2026-12-20"
                    },
                    {
                        "kind": "tv",
                        "episode_compat_id": 99,
                        "title": "Ignored TV Episode",
                        "release_date": "2026-12-21"
                    }
                ]
            }))
        }
        async fn radarr_compat_movie_list(&self, _tmdb_id: Option<u64>) -> Result<Value> {
            let root = self
                .movie_root_override
                .as_deref()
                .unwrap_or("/media/movies");
            Ok(json!([{
                "id": 329865,
                "monarrId": "radarr:329865",
                "tmdbId": 329865,
                "imdbId": "tt2543164",
                "title": "Arrival",
                "originalTitle": "Story of Your Life",
                "alternateTitles": [{ "title": "L'Arrivee", "sourceType": "tmdb" }],
                "year": 2016,
                "path": format!("{root}/Arrival (2016)"),
                "tags": [1]
            }]))
        }
        async fn radarr_compat_movie_get(&self, id: u64) -> Result<Value> {
            if id != 329865 {
                return Err(monarr_core::MonarrError::NotFound(format!(
                    "movie {id} not found"
                )));
            }
            let root = self
                .movie_root_override
                .as_deref()
                .unwrap_or("/media/movies");
            Ok(json!({
                "id": 329865,
                "monarrId": "radarr:329865",
                "tmdbId": 329865,
                "imdbId": "tt2543164",
                "title": "Arrival",
                "originalTitle": "Story of Your Life",
                "alternateTitles": [{ "title": "L'Arrivee", "sourceType": "tmdb" }],
                "year": 2016,
                "path": format!("{root}/Arrival (2016)"),
                "tags": [1]
            }))
        }
        async fn radarr_compat_movie_add(&self, body: Value) -> Result<Value> {
            self.added_movies.lock().unwrap().push(body.clone());
            Ok(body)
        }
        async fn radarr_compat_movie_update(&self, id: u64, body: Value) -> Result<Value> {
            self.updated_movies.lock().unwrap().push((id, body.clone()));
            Ok(json!({ "id": id, "updated": body }))
        }
        async fn radarr_compat_lookup(
            &self,
            _term: &str,
            tmdb_id: Option<u64>,
            imdb_id: Option<&str>,
        ) -> Result<Value> {
            if tmdb_id == Some(329865) || imdb_id == Some("tt2543164") {
                Ok(
                    json!([{ "tmdbId": 329865, "imdbId": "tt2543164", "title": "Arrival", "year": 2016 }]),
                )
            } else {
                Ok(json!([]))
            }
        }
        async fn radarr_compat_movie_files(
            &self,
            _movie_id: Option<u64>,
            file_ids: Option<Vec<u64>>,
        ) -> Result<Value> {
            let state = self.movie_file_state.lock().unwrap();
            let base = state.get(&88).cloned().unwrap_or_else(|| {
                json!({
                    "id": 88,
                    "movieId": 329865,
                    "path": "/media/movies/Arrival (2016)/Arrival.2016.1080p.mkv",
                    "size": 4_200_000_000_u64,
                    "edition": "",
                    "releaseGroup": "OLD"
                })
            });
            let all = vec![base];
            if let Some(ids) = file_ids {
                Ok(Value::Array(
                    all.into_iter()
                        .filter(|f| {
                            f.get("id")
                                .and_then(Value::as_u64)
                                .is_some_and(|i| ids.contains(&i))
                        })
                        .collect(),
                ))
            } else {
                Ok(Value::Array(all))
            }
        }
        async fn radarr_compat_movie_file_update_batch(
            &self,
            updates: Vec<(u64, Value)>,
        ) -> Result<Value> {
            // Atomic preflight: verify all IDs exist before applying any mutation.
            for (id, _) in &updates {
                if *id != 88 {
                    return Err(monarr_core::MonarrError::NotFound(format!(
                        "moviefile {id} not found"
                    )));
                }
            }
            let mut state = self.movie_file_state.lock().unwrap();
            let mut out = Vec::with_capacity(updates.len());
            for (id, body) in updates {
                let mut cur = state.get(&id).cloned().unwrap_or_else(|| {
                    json!({
                        "id": id,
                        "movieId": 329865,
                        "path": "/media/movies/Arrival (2016)/Arrival.2016.1080p.mkv",
                        "size": 4_200_000_000_u64,
                        "edition": "",
                        "releaseGroup": "OLD"
                    })
                });
                if let (Some(dst), Some(src)) = (cur.as_object_mut(), body.as_object()) {
                    for k in [
                        "edition",
                        "releaseGroup",
                        "sceneName",
                        "quality",
                        "languages",
                    ] {
                        if let Some(v) = src.get(k) {
                            dst.insert(k.to_string(), v.clone());
                        }
                    }
                }
                state.insert(id, cur.clone());
                out.push(cur);
            }
            Ok(Value::Array(out))
        }
        async fn arr_compat_custom_filters(
            &self,
            domain: &str,
            principal: &str,
            op: Value,
        ) -> Result<Value> {
            let key = format!("{domain}:{principal}");
            let mut store = self.custom_filters.lock().unwrap();
            let list = store.entry(key).or_default();
            match op.get("action").and_then(Value::as_str).unwrap_or("list") {
                "list" => Ok(Value::Array(list.clone())),
                "upsert" => {
                    let mut filter = op.get("filter").cloned().unwrap_or_else(|| json!({}));
                    if let Some(id) = op.get("id").and_then(Value::as_i64) {
                        let Some(slot) = list
                            .iter_mut()
                            .find(|r| r.get("id").and_then(Value::as_i64) == Some(id))
                        else {
                            return Err(monarr_core::MonarrError::NotFound(format!(
                                "filter {id} not found"
                            )));
                        };
                        if let Some(obj) = filter.as_object_mut() {
                            obj.insert("id".to_string(), json!(id));
                        }
                        *slot = filter.clone();
                        Ok(filter)
                    } else {
                        let next_id = list
                            .iter()
                            .filter_map(|r| r.get("id").and_then(Value::as_i64))
                            .max()
                            .unwrap_or(0)
                            + 1;
                        if let Some(obj) = filter.as_object_mut() {
                            obj.insert("id".to_string(), json!(next_id));
                        }
                        list.push(filter.clone());
                        Ok(filter)
                    }
                }
                "delete" => {
                    let id = op.get("id").and_then(Value::as_i64).unwrap_or(0);
                    let before = list.len();
                    list.retain(|r| r.get("id").and_then(Value::as_i64) != Some(id));
                    Ok(json!({ "deleted": list.len() < before, "id": id }))
                }
                other => Err(monarr_core::MonarrError::Parse(format!(
                    "unsupported custom_filters action '{other}'"
                ))),
            }
        }
        async fn radarr_compat_history(&self, _page_size: usize) -> Result<Value> {
            Ok(json!({
                "page": 1,
                "pageSize": 20,
                "totalRecords": 1,
                "records": [{
                    "id": 501,
                    "movieId": 329865,
                    "sourceTitle": "Arrival.2016.BROKEN-GRP",
                    "downloadId": "DEADHASH501",
                    "eventType": "grabbed"
                }]
            }))
        }
        async fn blocklist_transfer(&self, info_hash: &str, reason: &str) -> Result<Value> {
            self.blocklisted_transfers
                .lock()
                .unwrap()
                .push((info_hash.to_string(), reason.to_string()));
            Ok(json!({ "blocklisted": true, "info_hash": info_hash }))
        }
        async fn list_indexers(&self) -> Result<Value> {
            Ok(json!({
                "indexers": [{
                    "id": "idx:3",
                    "name": "PTP",
                    "kind": "torznab",
                    "base_url": "https://ptp.example/api?apikey=idxsecret999",
                    "enabled": true,
                    "priority": 10
                }]
            }))
        }
        async fn upsert_native_indexer(&self, req: Value) -> Result<Value> {
            self.upserted_indexers.lock().unwrap().push(req.clone());
            Ok(json!({
                "id": req.get("id").cloned().unwrap_or_else(|| json!("idx:9")),
                "name": req.get("name").cloned().unwrap_or_else(|| json!("Indexer")),
                "kind": req.get("kind").cloned().unwrap_or_else(|| json!("torznab")),
                "base_url": req.get("base_url").cloned().unwrap_or_else(|| json!("https://idx.example")),
                "enabled": req.get("enabled").cloned().unwrap_or(Value::Bool(true)),
                "priority": req.get("priority").cloned().unwrap_or_else(|| json!(25))
            }))
        }
        async fn patch_runtime_indexer(&self, id: &str, patch: Value) -> Result<Value> {
            self.patched_indexers
                .lock()
                .unwrap()
                .push((id.to_string(), patch.clone()));
            Ok(json!({
                "id": id,
                "name": "PTP",
                "kind": "torznab",
                "base_url": "https://ptp.example/api",
                "enabled": patch.get("enabled").cloned().unwrap_or(Value::Bool(true)),
                "priority": patch.get("priority").cloned().unwrap_or_else(|| json!(10))
            }))
        }
        async fn delete_native_indexer(&self, id: &str) -> Result<Value> {
            self.deleted_indexers.lock().unwrap().push(id.to_string());
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn test_indexer(&self, id: &str) -> Result<String> {
            Ok(format!("indexer {id} reachable"))
        }
        async fn reset_indexer_circuit(&self, id: &str) -> Result<Value> {
            self.reset_circuits.lock().unwrap().push(id.to_string());
            Ok(json!({ "id": id, "reset": true }))
        }
        async fn preview_naming(&self, _kind: MediaKind, _patch: Value) -> Result<Value> {
            Ok(json!({
                "movieExample": "Arrival (2016) [WEBDL-1080p]",
                "movieFolderExample": "Arrival (2016)"
            }))
        }
        async fn metadata_refresh(&self, req: Value) -> Result<Value> {
            self.metadata_refreshes.lock().unwrap().push(req);
            Ok(json!({ "refreshed": true }))
        }
        async fn radarr_compat_movie_file_delete(&self, file_id: u64) -> Result<Value> {
            self.deleted_movie_files.lock().unwrap().push(file_id);
            Ok(json!({ "deleted": true, "id": file_id }))
        }
        async fn movie_detail(&self, _item_id: &str) -> Result<Value> {
            Ok(json!({
                "movie_meta": {
                    "credits": {
                        "cast": [{ "id": 9273, "name": "Amy Adams", "character": "Louise Banks", "order": 0 }],
                        "crew": [{ "id": 137427, "name": "Denis Villeneuve", "department": "Directing", "job": "Director" }]
                    }
                }
            }))
        }
        async fn subtitles_item_tracks(&self, _item_id: &str) -> Result<Value> {
            Ok(json!({
                "files": [{
                    "media_file_id": "mf-88",
                    "path": "/media/movies/Arrival (2016)/Arrival.2016.1080p.mkv",
                    "sidecars": [
                        { "path": "/media/movies/Arrival (2016)/Arrival.2016.1080p.en.srt", "language": "en", "title": "English" }
                    ],
                    "sidecar_tracks": []
                }]
            }))
        }
        async fn radarr_compat_collections(&self) -> Result<Value> {
            Ok(
                json!([{ "id": 422837, "tmdbId": 422837, "title": "Dune Collection", "monitored": true }]),
            )
        }
        async fn radarr_compat_collection_update(&self, id: u64, body: Value) -> Result<Value> {
            self.updated_collections
                .lock()
                .unwrap()
                .push((id, body.clone()));
            Ok(json!({
                "id": id,
                "monitored": body
                    .get("monitored")
                    .cloned()
                    .unwrap_or(Value::Bool(true))
            }))
        }
        async fn radarr_compat_exclusions_list(&self) -> Result<Value> {
            Ok(json!([
                { "id": 10, "tmdbId": 550, "movieTitle": "Fight Club", "movieYear": 1999 },
                { "id": 11, "tmdbId": 603, "movieTitle": "The Matrix", "movieYear": 1999 }
            ]))
        }
        async fn radarr_compat_exclusion_add(&self, body: Value) -> Result<Value> {
            self.added_exclusions.lock().unwrap().push(body.clone());
            Ok(body)
        }
        async fn radarr_compat_exclusion_delete(&self, id: u64) -> Result<Value> {
            self.deleted_exclusions.lock().unwrap().push(id);
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn list_import_lists(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!({
                "items": [{
                    "id": "il:5",
                    "name": "Top Movies",
                    "provider": "tmdb_list",
                    "enabled": true,
                    "enable_auto_add": true,
                    "search_on_add": false,
                    "root_path": "/media/movies",
                    "tags": [1]
                }]
            }))
        }
        async fn upsert_import_list(&self, req: Value) -> Result<Value> {
            self.upserted_import_lists.lock().unwrap().push(req.clone());
            Ok(req)
        }
        async fn delete_import_list(&self, id: &str) -> Result<Value> {
            self.deleted_import_lists
                .lock()
                .unwrap()
                .push(id.to_string());
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn sync_import_list(&self, id: &str) -> Result<Value> {
            self.synced_import_lists
                .lock()
                .unwrap()
                .push(id.to_string());
            Ok(json!({ "id": id, "added": 2 }))
        }
        async fn movie_discover_recommendations(&self) -> Result<Value> {
            Ok(
                json!([{ "tmdbId": 157336, "title": "Interstellar", "year": 2014, "inLibrary": false }]),
            )
        }
        async fn arr_compat_quality_definitions(&self, _kind: MediaKind) -> Result<Value> {
            Ok(
                json!([{ "id": 3, "quality": { "id": 3, "name": "WEBDL-1080p" }, "minSize": 2.0, "maxSize": 130.0 }]),
            )
        }
        async fn quality_definition_upsert(&self, req: Value) -> Result<Value> {
            self.upserted_qdefs.lock().unwrap().push(req.clone());
            Ok(req)
        }
        async fn arr_compat_custom_formats(&self, _kind: MediaKind) -> Result<Value> {
            Ok(json!([{
                "id": "cf:7",
                "name": "x265",
                "include_when_renaming": false,
                "specifications": []
            }]))
        }
        async fn custom_format_upsert(&self, req: Value) -> Result<Value> {
            self.upserted_cfs.lock().unwrap().push(req.clone());
            Ok(req)
        }
        async fn delete_custom_format(&self, id: &str) -> Result<Value> {
            self.deleted_cfs.lock().unwrap().push(id.to_string());
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn delay_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!([
                {
                    "id": "dp:1",
                    "name": "Default Delay",
                    "order_index": 1,
                    "profile_json": { "preferredProtocol": "torrent", "torrentDelay": 30, "tags": [1] }
                },
                {
                    "id": "dp:2",
                    "name": "Fast Usenet",
                    "order_index": 2,
                    "profile_json": { "preferredProtocol": "usenet", "usenetDelay": 0, "tags": [] }
                }
            ]))
        }
        async fn upsert_delay_profile(&self, req: Value) -> Result<Value> {
            self.upserted_delay_profiles
                .lock()
                .unwrap()
                .push(req.clone());
            Ok(req)
        }
        async fn delete_delay_profile(&self, id: &str) -> Result<Value> {
            self.deleted_delay_profiles
                .lock()
                .unwrap()
                .push(id.to_string());
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn release_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!([{
                "id": "rp:4",
                "name": "Prefer Internal",
                "enabled": true,
                "profile_json": { "required": ["x265"], "ignored": ["CAM"], "tags": [1] }
            }]))
        }
        async fn upsert_release_profile(&self, req: Value) -> Result<Value> {
            self.upserted_release_profiles
                .lock()
                .unwrap()
                .push(req.clone());
            Ok(req)
        }
        async fn delete_release_profile(&self, id: &str) -> Result<Value> {
            self.deleted_release_profiles
                .lock()
                .unwrap()
                .push(id.to_string());
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn arr_compat_tags(&self, _domain: &str) -> Result<Value> {
            Ok(json!([{ "id": 1, "label": "uhd" }]))
        }
        async fn notification_list_channels(&self) -> Result<Value> {
            Ok(json!({
                "channels": [{
                    "id": "ch:9",
                    "name": "Ops Webhook",
                    "kind": "webhook",
                    "target": "https://hooks.example/notify?token=secret123",
                    "enabled": true,
                    "secret": "super-secret-webhook-token",
                    "events": ["grab", "download"],
                    "include_tags": ["uhd"]
                }]
            }))
        }
        async fn notification_upsert_channel(&self, req: Value) -> Result<Value> {
            self.upserted_notifications
                .lock()
                .unwrap()
                .push(req.clone());
            Ok(json!({
                "id": req.get("id").cloned().unwrap_or_else(|| json!("ch:12")),
                "name": req.get("name").cloned().unwrap_or_else(|| json!("Hook")),
                "kind": req.get("kind").cloned().unwrap_or_else(|| json!("webhook")),
                "target": req.get("target").cloned().unwrap_or_else(|| json!("")),
                "enabled": true,
                "has_secret": true,
                "events": req.get("events").cloned().unwrap_or_else(|| json!([])),
                "include_tags": []
            }))
        }
        async fn notification_delete_channel(&self, id: &str) -> Result<Value> {
            self.deleted_notifications
                .lock()
                .unwrap()
                .push(id.to_string());
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn notification_test_channel(&self, id: &str) -> Result<Value> {
            self.tested_notifications
                .lock()
                .unwrap()
                .push(id.to_string());
            Ok(json!({ "ok": true, "id": id }))
        }
        async fn send_test_notification(&self, req: Value) -> Result<Value> {
            self.tested_notifications.lock().unwrap().push(
                req.get("channel")
                    .and_then(Value::as_str)
                    .unwrap_or("test")
                    .to_string(),
            );
            Ok(json!({ "ok": true }))
        }
        async fn qbit_instance_test(&self, req: Value) -> Result<Value> {
            self.tested_qbits.lock().unwrap().push(req);
            Ok(json!({ "ok": true, "version": "5.3.1" }))
        }
        async fn radarr_compat_queue(&self) -> Result<Value> {
            Ok(json!({
                "records": [{
                    "id": 701,
                    "movieId": 329865,
                    "downloadId": "HASH701",
                    "title": "Arrival.2016.2160p.WEB-DL",
                    "status": "held",
                    "trackedDownloadStatus": "ok",
                    "trackedDownloadState": "importPending",
                    "holdReason": "Manual verification required"
                }]
            }))
        }
        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            if matches!(action, TransferAction::Resume) {
                self.resumed_transfers
                    .lock()
                    .unwrap()
                    .push(info_hash.to_string());
            }
            Ok(())
        }
        async fn blocklist_list(&self, _item_id: Option<&str>) -> Result<Value> {
            Ok(json!([{
                "id": "bl-movie-1",
                "source_title": "Arrival.2016.BAD-GRP",
                "info_hash": "badbeef1",
                "protocol": "torrent",
                "indexer": "ptp",
                "quality_json": {},
                "languages_json": [],
                "message": "corrupt archive",
                "created_at": "2026-12-01T00:00:00Z"
            }]))
        }
        async fn arr_compat_commands_list(&self, _domain: &str) -> Result<Value> {
            Ok(json!([
                { "id": 100, "name": "RssSync", "status": "completed", "started": "2026-12-10T01:00:00Z", "ended": "2026-12-10T01:00:05Z", "duration": "00:00:05" },
                { "id": 101, "name": "RefreshMovie", "status": "queued", "queued": "2026-12-10T02:00:00Z" }
            ]))
        }
        async fn arr_compat_command_get(&self, _domain: &str, id: u64) -> Result<Value> {
            match id {
                100 => Ok(json!({ "id": 100, "name": "RssSync", "status": "completed" })),
                101 => Ok(json!({ "id": 101, "name": "RefreshMovie", "status": "queued" })),
                _ => Err(monarr_core::MonarrError::NotFound(format!(
                    "command {id} not found"
                ))),
            }
        }
        async fn arr_compat_command_execute(&self, _domain: &str, body: Value) -> Result<Value> {
            self.executed_commands.lock().unwrap().push(body);
            Ok(json!({ "status": "cancelled" }))
        }
    }

    fn build_wave1_app(mock: Arc<RadarrWave1Mock>) -> Router {
        build_router(
            WebAppState {
                cfg: WebConfig {
                    enable_radarr_compat: true,
                    radarr_compat_api_key: Some(SecretString::new("rk-wave1")),
                    ..Default::default()
                },
                control: mock as Arc<dyn ControlPlane>,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        )
    }

    #[tokio::test]
    async fn radarr_v3_movies_files_credits_extras_collections_and_exclusions() {
        let mock = Arc::new(RadarrWave1Mock::default());
        let app = build_wave1_app(Arc::clone(&mock));

        // /movie/lookup/tmdb and /movie/lookup/imdb return single movie objects & reject missing query params
        let bad_tmdb = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/movie/lookup/tmdb")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_tmdb.status(), StatusCode::BAD_REQUEST);

        let ok_tmdb = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/movie/lookup/tmdb?tmdbId=329865")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_tmdb.status(), StatusCode::OK);
        assert_eq!(json_resp(ok_tmdb).await["title"], "Arrival");

        let ok_imdb = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/movie/lookup/imdb?imdbId=tt2543164")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_imdb.status(), StatusCode::OK);
        assert_eq!(json_resp(ok_imdb).await["tmdbId"], 329865);

        // /movie/import rejects path traversal and imports valid batch
        let bad_import = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/movie/import")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!([{ "tmdbId": 1, "rootFolderPath": "/media/../etc" }]).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_import.status(), StatusCode::BAD_REQUEST);

        let ok_import = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/movie/import")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!([{ "tmdbId": 157336, "title": "Interstellar", "rootFolderPath": "/media/movies" }]).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_import.status(), StatusCode::CREATED);
        assert_eq!(mock.added_movies.lock().unwrap().len(), 1);

        // /movie/{id}/folder returns safe folder basename
        let folder_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/movie/329865/folder")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(folder_res.status(), StatusCode::OK);
        assert_eq!(json_resp(folder_res).await["folder"], "Arrival (2016)");

        // /moviefile/{id} PUT, /moviefile/editor PUT, /moviefile/bulk DELETE
        let mf_put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/moviefile/88")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "edition": "Directors Cut", "releaseGroup": "DON" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mf_put.status(), StatusCode::OK);
        assert_eq!(json_resp(mf_put).await["releaseGroup"], "DON");

        let mf_bulk_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/moviefile/bulk")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "movieFileIds": [88, 88] }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mf_bulk_bad.status(), StatusCode::BAD_REQUEST);

        let mf_bulk_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/moviefile/bulk")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "movieFileIds": [88] }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mf_bulk_del.status(), StatusCode::OK);
        assert_eq!(mock.deleted_movie_files.lock().unwrap().as_slice(), &[88]);

        // /credit + /credit/{id} + /extrafile
        let cred_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/credit?movieId=329865")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cred_res.status(), StatusCode::OK);
        let creds = json_resp(cred_res).await;
        assert_eq!(creds.as_array().unwrap().len(), 2);
        let first_cid = creds[0]["id"].as_u64().unwrap();
        let cred_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/radarr/api/v3/credit/{first_cid}"))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cred_get.status(), StatusCode::OK);
        assert_eq!(json_resp(cred_get).await["personName"], "Amy Adams");

        let ef_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/extrafile?movieId=329865")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ef_res.status(), StatusCode::OK);
        let efs = json_resp(ef_res).await;
        assert_eq!(efs[0]["type"], "subtitle");
        assert_eq!(efs[0]["relativePath"], "Arrival.2016.1080p.en.srt");

        // /collection PUT bulk
        let col_put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/collection")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "collectionIds": [422837], "monitored": false }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(col_put.status(), StatusCode::OK);
        assert_eq!(mock.updated_collections.lock().unwrap().len(), 1);

        // /exclusions paged, get, import, bulk delete
        let ex_paged = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/exclusions/paged?page=1&pageSize=1")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ex_paged.status(), StatusCode::OK);
        let ex_p = json_resp(ex_paged).await;
        assert_eq!(ex_p["totalRecords"], 2);
        assert_eq!(ex_p["records"].as_array().unwrap().len(), 1);

        let ex_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/exclusions/10")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ex_get.status(), StatusCode::OK);
        assert_eq!(json_resp(ex_get).await["movieTitle"], "Fight Club");

        let ex_imp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/exclusions/import")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!([{ "tmdbId": 13, "movieTitle": "Forrest Gump", "movieYear": 1994 }])
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ex_imp.status(), StatusCode::CREATED);
        assert_eq!(mock.added_exclusions.lock().unwrap().len(), 1);

        let ex_del = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/exclusions/bulk")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "ids": [10, 11] }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ex_del.status(), StatusCode::OK);
        assert_eq!(
            mock.deleted_exclusions.lock().unwrap().as_slice(),
            &[10, 11]
        );
    }

    #[tokio::test]
    async fn radarr_v3_profiles_importlists_parse_queue_and_blocklist() {
        let mock = Arc::new(RadarrWave1Mock::default());
        let app = build_wave1_app(Arc::clone(&mock));

        // /parse matches Arrival (2016)
        let parse_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/parse?title=Arrival.2016.1080p.WEB-DL.DD5.1.H264-FGT")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(parse_res.status(), StatusCode::OK);
        let parsed = json_resp(parse_res).await;
        assert_eq!(parsed["movie"]["tmdbId"], 329865);
        assert_eq!(parsed["parsedMovieInfo"]["year"], 2016);

        // /qualityprofile/schema, /qualitydefinition/limits, /qualitydefinition/{id}, /qualitydefinition/update
        let qps = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/qualityprofile/schema")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qps.status(), StatusCode::OK);
        assert_eq!(json_resp(qps).await["id"], 0);

        let qdl = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/qualitydefinition/limits")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qdl.status(), StatusCode::OK);
        assert_eq!(json_resp(qdl).await["max"], 2000);

        let qd_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/qualitydefinition/3")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qd_get.status(), StatusCode::OK);

        let qd_bulk = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/qualitydefinition/update")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(json!([{ "id": 3, "minSize": 4.0 }]).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qd_bulk.status(), StatusCode::OK);
        assert_eq!(mock.upserted_qdefs.lock().unwrap().len(), 1);

        // /customformat/schema + /customformat/bulk PUT/DELETE
        let cfs = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/customformat/schema")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cfs.status(), StatusCode::OK);
        assert!(!json_resp(cfs).await.as_array().unwrap().is_empty());

        let cf_bulk_put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/customformat/bulk")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "ids": [7], "includeCustomFormatWhenRenaming": true }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cf_bulk_put.status(), StatusCode::OK);
        assert_eq!(mock.upserted_cfs.lock().unwrap().len(), 1);

        // /delayprofile CRUD + reorder & /releaseprofile CRUD
        let dp_list = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/delayprofile")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dp_list.status(), StatusCode::OK);
        assert_eq!(json_resp(dp_list).await.as_array().unwrap().len(), 2);

        let dp_reorder = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/delayprofile/reorder/2?after=0")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dp_reorder.status(), StatusCode::OK);
        assert_eq!(mock.upserted_delay_profiles.lock().unwrap().len(), 2);

        let rp_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/releaseprofile/4")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rp_get.status(), StatusCode::OK);
        assert_eq!(json_resp(rp_get).await["name"], "Prefer Internal");

        // /importlist schema, test, testall, action/sync, action/unknown, movie
        let il_schema = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/importlist/schema")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(il_schema.status(), StatusCode::OK);

        let il_sync = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/importlist/action/sync")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(il_sync.status(), StatusCode::OK);
        assert_eq!(
            mock.synced_import_lists.lock().unwrap().as_slice(),
            &["il:5"]
        );

        let il_bad_act = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/importlist/action/notARealAction")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(il_bad_act.status(), StatusCode::BAD_REQUEST);

        let il_movie = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/importlist/movie")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(il_movie.status(), StatusCode::OK);
        assert_eq!(json_resp(il_movie).await[0]["tmdbId"], 157336);

        // /queue surfaces importBlocked + statusMessages; /queue/grab/bulk resumes transfer
        let q_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/queue")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(q_res.status(), StatusCode::OK);
        let q_json = json_resp(q_res).await;
        assert_eq!(
            q_json["records"][0]["trackedDownloadState"],
            "importBlocked"
        );
        assert_eq!(q_json["records"][0]["trackedDownloadStatus"], "warning");
        assert!(!q_json["records"][0]["statusMessages"]
            .as_array()
            .unwrap()
            .is_empty());

        let q_grab_bulk = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/queue/grab/bulk")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "ids": [701] }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(q_grab_bulk.status(), StatusCode::OK);
        assert_eq!(
            mock.resumed_transfers.lock().unwrap().as_slice(),
            &["HASH701"]
        );

        // /blocklist/movie + /command/{id} DELETE (409 completed, 200 queued)
        let bl_mv = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/blocklist/movie?movieId=329865")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bl_mv.status(), StatusCode::OK);
        assert_eq!(json_resp(bl_mv).await[0]["movieId"], 329865);

        let cmd_done_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/command/100")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cmd_done_del.status(), StatusCode::CONFLICT);

        let cmd_queued_del = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/command/101")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cmd_queued_del.status(), StatusCode::OK);
        assert_eq!(mock.executed_commands.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn radarr_v3_rootfolders_tags_notifications_clients_tasks_and_logs_security() {
        let tmp_dir =
            std::env::temp_dir().join(format!("monarr-radarr-log-test-{}", uuid::Uuid::new_v4()));
        let logs_dir = tmp_dir.join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::write(
            logs_dir.join("radarr.log"),
            "INFO fetch https://indexer.example/api?apikey=topsecret123 ok\n",
        )
        .unwrap();

        let mock = Arc::new(RadarrWave1Mock {
            data_dir: Some(tmp_dir.to_string_lossy().into_owned()),
            ..Default::default()
        });
        let app = build_wave1_app(Arc::clone(&mock));

        // Fail-closed 401 auth on new endpoints
        for uri in [
            "/radarr/api/v3/parse?title=Arrival.2016",
            "/radarr/api/v3/delayprofile",
            "/radarr/api/v3/releaseprofile",
            "/radarr/api/v3/tag/detail",
            "/radarr/api/v3/system/task",
            "/radarr/api/v3/log/file",
            "/radarr/api/v3/downloadclient/schema",
            "/radarr/api/v3/notification/schema",
        ] {
            let unauth = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }

        // /rootfolder path traversal rejection, duplicate 409, create 201, delete primary 409 vs extra 200
        let rf_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/rootfolder")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "path": "/media/../etc" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rf_bad.status(), StatusCode::BAD_REQUEST);

        let rf_dup = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/rootfolder")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "path": "/media/movies" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rf_dup.status(), StatusCode::CONFLICT);

        for bad_path in ["/", "/etc", "/tmp/outside-root"] {
            let rf_escape = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/radarr/api/v3/rootfolder")
                        .header("x-api-key", "rk-wave1")
                        .header("content-type", "application/json")
                        .body(Body::from(json!({ "path": bad_path }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(
                matches!(
                    rf_escape.status(),
                    StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN
                ),
                "rootfolder must reject {bad_path}, got {}",
                rf_escape.status()
            );
        }

        let rf_new = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/rootfolder")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "path": "/media/movies/remux" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rf_new.status(), StatusCode::CREATED);

        let rf_del_primary = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/rootfolder/1")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rf_del_primary.status(), StatusCode::CONFLICT);

        let rf_del_extra = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/rootfolder/2")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rf_del_extra.status(), StatusCode::OK);

        // /tag/{id} and /tag/detail/{id} reflect real cross-entity usage
        let tag_det = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/tag/detail/1")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tag_det.status(), StatusCode::OK);
        let td = json_resp(tag_det).await;
        assert_eq!(td["movieIds"], json!([329865]));
        assert_eq!(td["delayProfileIds"], json!([1]));
        assert_eq!(td["importListIds"], json!([5]));
        assert_eq!(td["notificationIds"], json!([9]));

        // /notification GET/POST/testall redact secrets strictly
        let notif_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/notification/9")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(notif_res.status(), StatusCode::OK);
        let notif_raw = serde_json::to_string(&json_resp(notif_res).await).unwrap();
        assert!(!notif_raw.contains("super-secret-webhook-token"));
        assert!(!notif_raw.contains("secret123"));

        let notif_testall = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/notification/testall")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(notif_testall.status(), StatusCode::OK);
        assert_eq!(
            mock.tested_notifications.lock().unwrap().as_slice(),
            &["ch:9"]
        );

        // /downloadclient/{id} redacts password; /downloadclient/test delegates to qbit_instance_test
        let dc_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/downloadclient/1")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_get.status(), StatusCode::OK);
        let dc_raw = serde_json::to_string(&json_resp(dc_get).await).unwrap();
        assert!(!dc_raw.contains("super-secret-qbit-password"));

        let dc_test = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/downloadclient/test")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "implementation": "QBittorrent",
                            "fields": [
                                { "name": "host", "value": "127.0.0.1" },
                                { "name": "port", "value": 8080 }
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_test.status(), StatusCode::OK);
        assert_eq!(mock.tested_qbits.lock().unwrap().len(), 1);

        // /system/task + /system/task/{id}
        let task_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/system/task/1")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(task_res.status(), StatusCode::OK);
        assert_eq!(json_resp(task_res).await["taskName"], "RssSync");

        // /manualimport rejects traversal folder
        let mi_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/manualimport?folder=/downloads/../etc")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mi_bad.status(), StatusCode::BAD_REQUEST);

        // /log/file + /log/file/{filename}: lists valid logs, redacts secrets, blocks traversal
        let lf_list = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/log/file")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lf_list.status(), StatusCode::OK);
        assert_eq!(json_resp(lf_list).await[0]["filename"], "radarr.log");

        let lf_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/log/file/radarr.log")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lf_get.status(), StatusCode::OK);
        let lf_bytes = to_bytes(lf_get.into_body(), usize::MAX).await.unwrap();
        let lf_text = String::from_utf8(lf_bytes.to_vec()).unwrap();
        assert!(!lf_text.contains("topsecret123"));

        let lf_bad = app
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/log/file/.secret.log")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lf_bad.status(), StatusCode::BAD_REQUEST);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn radarr_v3_wave16_atomic_moviefile_batch_confined_fs_history_failed_and_mediacover() {
        let tmp_base =
            std::env::temp_dir().join(format!("monarr-radarr-wave16-{}", uuid::Uuid::new_v4()));
        let allowed_root = tmp_base.join("movies");
        let movie_dir = allowed_root.join("Arrival (2016)");
        let outside_dir = tmp_base.join("outside-secret");
        std::fs::create_dir_all(&movie_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(movie_dir.join("Arrival.2016.1080p.mkv"), b"fake-mkv").unwrap();
        std::fs::write(movie_dir.join("poster.jpg"), b"\xff\xd8\xff\xe0fake-jpeg").unwrap();
        std::fs::write(outside_dir.join("secret.mkv"), b"secret").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(
            outside_dir.join("secret.mkv"),
            movie_dir.join("escape.mkv"),
        );

        let mock = Arc::new(RadarrWave1Mock {
            movie_root_override: Some(allowed_root.to_string_lossy().into_owned()),
            ..Default::default()
        });
        let app = build_wave1_app(Arc::clone(&mock));

        // 1. Atomic moviefile PUT: rejects path/size tampering fail-closed (400) with zero state change
        let tamper_path = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/moviefile/88")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "path": "/etc/passwd",
                            "releaseGroup": "EVIL"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tamper_path.status(), StatusCode::BAD_REQUEST);

        let tamper_size = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/moviefile/bulk")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!([{ "id": 88, "size": 1, "releaseGroup": "EVIL" }]).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tamper_size.status(), StatusCode::BAD_REQUEST);

        // Atomic bulk failure: [88, 999] fails with 404 and leaves 88 untouched!
        let atomic_fail = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/moviefile/editor")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "movieFileIds": [88, 999], "releaseGroup": "SHOULD_NOT_APPLY" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(atomic_fail.status(), StatusCode::NOT_FOUND);
        let readback_before = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/moviefile/88")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(json_resp(readback_before).await["releaseGroup"], "OLD");

        // Valid atomic bulk update persists and reads back cleanly
        let mf_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/moviefile/bulk")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!([{
                            "id": 88,
                            "edition": "IMAX",
                            "releaseGroup": "CtrlHD"
                        }])
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mf_ok.status(), StatusCode::OK);
        let mf_readback = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/moviefile/88")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let rb = json_resp(mf_readback).await;
        assert_eq!(rb["releaseGroup"], "CtrlHD");
        assert_eq!(rb["edition"], "IMAX");

        // 2. Strictly confined /filesystem, /filesystem/type, /filesystem/mediafiles
        let fs_outside = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/radarr/api/v3/filesystem?path={}",
                        outside_dir.to_string_lossy()
                    ))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fs_outside.status(), StatusCode::FORBIDDEN);

        let fs_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/radarr/api/v3/filesystem?path={}&includeFiles=true",
                        allowed_root.to_string_lossy()
                    ))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fs_ok.status(), StatusCode::OK);
        assert_eq!(
            json_resp(fs_ok).await["directories"][0]["name"],
            "Arrival (2016)"
        );

        let fs_type = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/radarr/api/v3/filesystem/type?path={}",
                        allowed_root.to_string_lossy()
                    ))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fs_type.status(), StatusCode::OK);
        assert_eq!(json_resp(fs_type).await["type"], "folder");

        // Symlink escaping outside_dir is excluded from /filesystem/mediafiles!
        let fs_media = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/radarr/api/v3/filesystem/mediafiles?path={}",
                        movie_dir.to_string_lossy().replace(' ', "%20")
                    ))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fs_media.status(), StatusCode::OK);
        let media_arr = json_resp(fs_media).await;
        assert_eq!(media_arr.as_array().unwrap().len(), 1);
        assert_eq!(media_arr[0]["name"], "Arrival.2016.1080p.mkv");

        // 3. POST /history/failed/{id} delegates to blocklist_transfer
        let hf_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/history/failed/501")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hf_ok.status(), StatusCode::OK);
        assert_eq!(
            mock.blocklisted_transfers.lock().unwrap()[0].0,
            "DEADHASH501"
        );

        let hf_missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/history/failed/999")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hf_missing.status(), StatusCode::NOT_FOUND);

        // 4. /mediacover/{movieId}/{filename}: serves valid confined poster, rejects traversal
        let mc_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/mediacover/329865/poster.jpg")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mc_ok.status(), StatusCode::OK);
        assert_eq!(
            mc_ok.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/jpeg"
        );

        let mc_bad = app
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/mediacover/329865/.hidden.jpg")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mc_bad.status(), StatusCode::BAD_REQUEST);

        let _ = std::fs::remove_dir_all(&tmp_base);
    }

    #[tokio::test]
    async fn radarr_v3_wave16_alttitle_autotagging_customfilter_indexer_clients_config_metadata_log_routes(
    ) {
        let tmp_dir =
            std::env::temp_dir().join(format!("monarr-radarr-wave16-log-{}", uuid::Uuid::new_v4()));
        let logs_dir = tmp_dir.join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::write(
            logs_dir.join("radarr.log"),
            "WARN sync failed https://idx.example/api?apikey=leakme999\n",
        )
        .unwrap();

        let mock = Arc::new(RadarrWave1Mock {
            data_dir: Some(tmp_dir.to_string_lossy().into_owned()),
            ..Default::default()
        });
        let app = build_wave1_app(Arc::clone(&mock));

        // 1. /alttitle + /alttitle/{id}
        let alt_list = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/alttitle?movieId=329865")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(alt_list.status(), StatusCode::OK);
        let alts = json_resp(alt_list).await;
        assert_eq!(alts.as_array().unwrap().len(), 2);
        let alt_id = alts[0]["id"].as_u64().unwrap();
        let alt_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/radarr/api/v3/alttitle/{alt_id}"))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(alt_get.status(), StatusCode::OK);

        // 2. /autotagging CRUD + schema & /customfilter CRUD via arr_compat_custom_filters
        let at_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/autotagging")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "name": "Sci-Fi AutoTag", "tags": [1], "specifications": [] })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(at_post.status(), StatusCode::CREATED);
        let at_id = json_resp(at_post).await["id"].as_i64().unwrap();
        let at_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/radarr/api/v3/autotagging/{at_id}"))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(at_get.status(), StatusCode::OK);

        let cf_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/customfilter")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "type": "movieIndex", "label": "4K Missing", "filters": [] })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cf_post.status(), StatusCode::CREATED);
        let cf_id = json_resp(cf_post).await["id"].as_i64().unwrap();
        let cf_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/radarr/api/v3/customfilter/{cf_id}"))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cf_del.status(), StatusCode::OK);

        // 3. /indexer CRUD, bulk, test, action(resetCircuit), secret redaction
        let idx_list = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/indexer")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(idx_list.status(), StatusCode::OK);
        let idx_raw = serde_json::to_string(&json_resp(idx_list).await).unwrap();
        assert!(!idx_raw.contains("idxsecret999"));

        let idx_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/indexer")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "name": "HDB",
                            "protocol": "torrent",
                            "fields": [{ "name": "baseUrl", "value": "https://hdb.example/api" }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(idx_create.status(), StatusCode::CREATED);

        let idx_reset = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/indexer/action/resetCircuit")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "id": 3 }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(idx_reset.status(), StatusCode::OK);
        assert_eq!(mock.reset_circuits.lock().unwrap().as_slice(), &["idx:3"]);

        // 4. /downloadclient POST/PUT/DELETE/bulk + primary delete 409
        let dc_del_primary = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/downloadclient/1")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_del_primary.status(), StatusCode::CONFLICT);

        let dc_del_secondary = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/downloadclient/2")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_del_secondary.status(), StatusCode::OK);

        // 5. /config/* GET & PUT /{id} + /config/naming/examples + 404 on id != 1
        for uri in [
            "/radarr/api/v3/config/host/1",
            "/radarr/api/v3/config/downloadclient",
            "/radarr/api/v3/config/downloadclient/1",
            "/radarr/api/v3/config/importlist",
            "/radarr/api/v3/config/indexer",
            "/radarr/api/v3/config/metadata",
            "/radarr/api/v3/config/ui",
            "/radarr/api/v3/config/naming/examples",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-api-key", "rk-wave1")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{uri}");
        }
        let bad_cfg_id = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/config/host/2")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_cfg_id.status(), StatusCode::NOT_FOUND);

        // 6. /metadata CRUD + action(refresh), /localization, /language, /log (redacted), /system/routes
        let meta_refresh = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/metadata/action/refresh")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(meta_refresh.status(), StatusCode::OK);
        assert_eq!(mock.metadata_refreshes.lock().unwrap().len(), 1);

        let loc_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/localization/language")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(loc_res.status(), StatusCode::OK);
        assert_eq!(json_resp(loc_res).await["identifier"], "en");

        let lang_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/language/1")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lang_res.status(), StatusCode::OK);
        assert_eq!(json_resp(lang_res).await["name"], "English");

        let log_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/log?page=1&pageSize=10")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(log_res.status(), StatusCode::OK);
        let log_v = json_resp(log_res).await;
        assert_eq!(log_v["totalRecords"], 1);
        assert!(!log_v["records"][0]["message"]
            .as_str()
            .unwrap()
            .contains("leakme999"));

        let routes_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/system/routes")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(routes_res.status(), StatusCode::OK);
        assert!(json_resp(routes_res).await.as_array().unwrap().len() >= 100);

        let dup_res = app
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/system/routes/duplicate")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_res.status(), StatusCode::OK);
        assert!(json_resp(dup_res).await.as_array().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn radarr_v3_wave17_fail_closed_config_read_shape_and_readback_reconciliation() {
        // 1. Failed get_redacted_config on POST /downloadclient and POST /rootfolder => 0 patch_config calls
        let fail_mock = Arc::new(RadarrWave1Mock {
            fail_config_read: true,
            ..Default::default()
        });
        let fail_app = build_wave1_app(Arc::clone(&fail_mock));

        let dc_fail = fail_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/downloadclient")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "name": "qbit-new",
                            "implementation": "QBittorrent",
                            "fields": [
                                { "name": "host", "value": "127.0.0.1" },
                                { "name": "port", "value": 8082 },
                                { "name": "password", "value": "RADARR-CANARY-SECRET-771" }
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_fail.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let dc_fail_bytes = to_bytes(dc_fail.into_body(), usize::MAX).await.unwrap();
        assert!(!String::from_utf8_lossy(&dc_fail_bytes).contains("RADARR-CANARY-SECRET-771"));

        let rf_fail = fail_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/rootfolder")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "path": "/media/movies-new" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rf_fail.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(fail_mock.patched_configs.lock().unwrap().is_empty());

        // 2. Non-array /clients/qbittorrent_instances and /media/movie_extra_roots => 502 with 0 patch_config calls
        let corrupt_mock = Arc::new(RadarrWave1Mock {
            corrupt_config_override: Some(json!({
                "media": {
                    "movie_root": "/media/movies",
                    "movie_extra_roots": "corrupted-non-array"
                },
                "clients": {
                    "qbittorrent": { "id": "qbit-main", "url": "http://127.0.0.1:8080" },
                    "qbittorrent_instances": "corrupted-non-array"
                }
            })),
            ..Default::default()
        });
        let corrupt_app = build_wave1_app(Arc::clone(&corrupt_mock));

        let dc_corrupt = corrupt_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/downloadclient")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "name": "qbit-new",
                            "implementation": "QBittorrent",
                            "fields": [
                                { "name": "host", "value": "127.0.0.1" },
                                { "name": "port", "value": 8082 }
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_corrupt.status(), StatusCode::BAD_GATEWAY);

        let rf_corrupt = corrupt_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/rootfolder")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "path": "/media/movies-new" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            matches!(
                rf_corrupt.status(),
                StatusCode::FORBIDDEN | StatusCode::BAD_GATEWAY
            ),
            "got {}",
            rf_corrupt.status()
        );
        assert!(corrupt_mock.patched_configs.lock().unwrap().is_empty());

        // 3. Readback miss after patch_config => 502 reconciliation error (NEVER raw body or fabricated id, NEVER canary secret)
        let miss_mock = Arc::new(RadarrWave1Mock {
            drop_readback: true,
            ..Default::default()
        });
        let miss_app = build_wave1_app(Arc::clone(&miss_mock));

        let dc_miss = miss_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/downloadclient")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "name": "qbit-unconfirmed",
                            "implementation": "QBittorrent",
                            "fields": [
                                { "name": "host", "value": "127.0.0.1" },
                                { "name": "port", "value": 8083 },
                                { "name": "password", "value": "RADARR-CANARY-SECRET-771" }
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_miss.status(), StatusCode::BAD_GATEWAY);
        let miss_text = String::from_utf8(
            to_bytes(dc_miss.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(miss_text.contains("authoritative readback"));
        assert!(!miss_text.contains("RADARR-CANARY-SECRET-771"));

        let rf_miss = miss_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/rootfolder")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "path": "/media/movies-unconfirmed" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            matches!(
                rf_miss.status(),
                StatusCode::FORBIDDEN | StatusCode::BAD_GATEWAY
            ),
            "got {}",
            rf_miss.status()
        );

        // 4. Mutation lock rejects mutating setters with 403 and 0 patch_config calls
        let locked_mock = Arc::new(RadarrWave1Mock {
            mutations_locked: true,
            ..Default::default()
        });
        let locked_app = build_wave1_app(Arc::clone(&locked_mock));
        let locked_dc = locked_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/downloadclient")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "name": "qbit-locked",
                            "implementation": "QBittorrent",
                            "fields": [{ "name": "host", "value": "127.0.0.1" }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(locked_dc.status(), StatusCode::FORBIDDEN);
        let locked_cfg = locked_app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/config/host/1")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "logLevel": "debug" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(locked_cfg.status(), StatusCode::FORBIDDEN);
        assert!(locked_mock.patched_configs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn radarr_v3_wave17_nested_secret_scrubbing_and_p00b_ping_api_ics() {
        let mock = Arc::new(RadarrWave1Mock::default());
        let app = build_wave1_app(Arc::clone(&mock));

        // 1. Nested *arr fields[{name, value}] secret canary is scrubbed BEFORE persistence and in responses
        let meta_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/metadata")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "name": "Custom Meta",
                            "enable": true,
                            "implementation": "XbmcMetadata",
                            "fields": [
                                { "name": "password", "value": "RADARR-CANARY-SECRET-771" },
                                { "name": "api_key", "value": "RADARR-CANARY-APIKEY-772" },
                                { "name": "url", "value": "https://user:pass@meta.example/hook?token=RADARR-CANARY-TOK-773" }
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(meta_post.status(), StatusCode::CREATED);
        let meta_body = String::from_utf8(
            to_bytes(meta_post.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!meta_body.contains("RADARR-CANARY-SECRET-771"));
        assert!(!meta_body.contains("RADARR-CANARY-APIKEY-772"));
        assert!(!meta_body.contains("RADARR-CANARY-TOK-773"));
        assert!(meta_body.contains("***REDACTED***"));
        let stored = serde_json::to_string(&*mock.custom_filters.lock().unwrap()).unwrap();
        assert!(!stored.contains("RADARR-CANARY-SECRET-771"));
        assert!(!stored.contains("RADARR-CANARY-APIKEY-772"));

        // Happy-path POST /downloadclient persists sibling + returns authoritative readback without canary secret
        let dc_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/downloadclient")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "name": "qbit-tertiary",
                            "implementation": "QBittorrent",
                            "fields": [
                                { "name": "host", "value": "127.0.0.1" },
                                { "name": "port", "value": 8084 },
                                { "name": "password", "value": "RADARR-CANARY-SECRET-771" }
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_post.status(), StatusCode::CREATED);
        let dc_text = String::from_utf8(
            to_bytes(dc_post.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(dc_text.contains("qbit-tertiary"));
        assert!(!dc_text.contains("RADARR-CANARY-SECRET-771"));

        // 2. P00-B non-matrix routes: /ping (GET & HEAD), /api (auth), /feed/v3/calendar/{Radarr,radarr}.ics (auth + RFC 5545)
        for method in ["GET", "HEAD"] {
            let ping_res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/radarr/ping")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(ping_res.status(), StatusCode::OK, "{method} /radarr/ping");
            if method == "GET" {
                assert_eq!(json_resp(ping_res).await["status"], "OK");
            }
        }

        let api_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(api_unauth.status(), StatusCode::UNAUTHORIZED);

        let api_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(api_ok.status(), StatusCode::OK);
        assert_eq!(json_resp(api_ok).await["current"], "v3");

        let ics_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/feed/v3/calendar/Radarr.ics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ics_unauth.status(), StatusCode::UNAUTHORIZED);

        for uri in [
            "/radarr/feed/v3/calendar/Radarr.ics",
            "/radarr/feed/v3/calendar/radarr.ics",
        ] {
            let ics_res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-api-key", "rk-wave1")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(ics_res.status(), StatusCode::OK, "{uri}");
            assert_eq!(
                ics_res.headers().get(header::CONTENT_TYPE).unwrap(),
                "text/calendar; charset=utf-8"
            );
            let ics_text = String::from_utf8(
                to_bytes(ics_res.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(ics_text.starts_with("BEGIN:VCALENDAR\r\n"));
            assert!(ics_text.contains("SUMMARY:Arrival\\; Part 1\r\n"));
            assert!(!ics_text.contains("Ignored TV Episode"));
            assert!(ics_text.ends_with("END:VCALENDAR\r\n"));
        }
    }

    #[tokio::test]
    async fn radarr_v3_remote_path_mapping_crud_validation_lock_and_readback() {
        let mock = Arc::new(RadarrWave1Mock::default());
        let app = build_wave1_app(Arc::clone(&mock));

        // 1. Fail-closed auth on all verbs.
        for (method, uri, body) in [
            ("GET", "/radarr/api/v3/remotepathmapping", None),
            (
                "POST",
                "/radarr/api/v3/remotepathmapping",
                Some(
                    json!({ "host": "127.0.0.1", "remotePath": "/downloads", "localPath": "/mnt/dl" }),
                ),
            ),
            ("GET", "/radarr/api/v3/remotepathmapping/1", None),
            (
                "PUT",
                "/radarr/api/v3/remotepathmapping/1",
                Some(
                    json!({ "host": "127.0.0.1", "remotePath": "/downloads", "localPath": "/mnt/dl" }),
                ),
            ),
            ("DELETE", "/radarr/api/v3/remotepathmapping/1", None),
        ] {
            let mut req = Request::builder().method(method).uri(uri);
            let b = if let Some(v) = body {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            } else {
                Body::empty()
            };
            let res = app.clone().oneshot(req.body(b).unwrap()).await.unwrap();
            assert_eq!(
                res.status(),
                StatusCode::UNAUTHORIZED,
                "unauth {method} {uri}"
            );
        }

        // 2. Empty initial list, id=0 -> 400, missing id -> 404.
        let list0 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/remotepathmapping")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list0.status(), StatusCode::OK);
        assert_eq!(json_resp(list0).await, json!([]));

        for (method, uri) in [
            ("GET", "/radarr/api/v3/remotepathmapping/0"),
            ("PUT", "/radarr/api/v3/remotepathmapping/0"),
            ("DELETE", "/radarr/api/v3/remotepathmapping/0"),
        ] {
            let mut req = Request::builder()
                .method(method)
                .uri(uri)
                .header("x-api-key", "rk-wave1");
            let body = if method == "PUT" {
                req = req.header("content-type", "application/json");
                Body::from(
                    json!({ "host": "127.0.0.1", "remotePath": "/a", "localPath": "/b" })
                        .to_string(),
                )
            } else {
                Body::empty()
            };
            let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{method} {uri}");
        }

        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/remotepathmapping/99")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // 3. Reject invalid host, relative paths, control chars, backslashes, and `..` traversal.
        for bad_payload in [
            json!({ "host": "", "remotePath": "/dl", "localPath": "/mnt/dl" }),
            json!({ "host": "bad host", "remotePath": "/dl", "localPath": "/mnt/dl" }),
            json!({ "host": "qbit", "remotePath": "relative/path", "localPath": "/mnt/dl" }),
            json!({ "host": "qbit", "remotePath": "/dl/../etc/passwd", "localPath": "/mnt/dl" }),
            json!({ "host": "qbit", "remotePath": "/dl", "localPath": "/mnt/../secret" }),
            json!({ "host": "qbit", "remotePath": "/dl/\x07bad", "localPath": "/mnt/dl" }),
            json!({ "host": "qbit", "remotePath": "/dl", "localPath": "\\\\server\\share" }),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/radarr/api/v3/remotepathmapping")
                        .header("x-api-key", "rk-wave1")
                        .header("content-type", "application/json")
                        .body(Body::from(bad_payload.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "bad payload should fail closed: {bad_payload}"
            );
        }
        assert!(mock.patched_configs.lock().unwrap().is_empty());

        // 4. Full CRUD lifecycle using deterministic IDs (including camelCase alias + zero leaked secrets).
        let created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/remotepathmapping")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "host": "127.0.0.1:8080",
                            "remotePath": "/data/torrents/",
                            "localPath": "/mnt/seedbox/torrents"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let created_json = json_resp(created).await;
        let created_id = created_json["id"].as_u64().expect("deterministic id");
        assert_eq!(
            created_id,
            remote_path_mapping_id("qbit-main", "/data/torrents", "/mnt/seedbox/torrents")
        );
        assert_eq!(created_json["host"], "127.0.0.1:8080");
        assert_eq!(created_json["instanceId"], "qbit-main");
        assert_eq!(created_json["remotePath"], "/data/torrents");
        assert_eq!(created_json["localPath"], "/mnt/seedbox/torrents");
        let created_text = serde_json::to_string(&created_json).unwrap();
        assert!(!created_text.contains("super-secret-qbit-password"));

        let fetched = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/radarr/api/v3/remotePathMapping/{created_id}"))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fetched.status(), StatusCode::OK);
        assert_eq!(json_resp(fetched).await["remotePath"], "/data/torrents");

        let updated = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/radarr/api/v3/remotepathmapping/{created_id}"))
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "host": "127.0.0.1:8080",
                            "remotePath": "/data/completed",
                            "localPath": "/mnt/seedbox/completed"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(updated.status(), StatusCode::OK);
        let updated_json = json_resp(updated).await;
        let updated_id = updated_json["id"].as_u64().expect("updated id");
        assert_eq!(
            updated_id,
            remote_path_mapping_id("qbit-main", "/data/completed", "/mnt/seedbox/completed")
        );
        assert_ne!(updated_id, created_id);
        assert_eq!(updated_json["instanceId"], "qbit-main");
        assert_eq!(updated_json["remotePath"], "/data/completed");
        assert_eq!(updated_json["localPath"], "/mnt/seedbox/completed");

        // Stale pre-update ID now returns 404.
        let stale_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/radarr/api/v3/remotepathmapping/{created_id}"))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale_get.status(), StatusCode::NOT_FOUND);

        let deleted = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/radarr/api/v3/remotepathmapping/{updated_id}"))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::OK);
        assert_eq!(json_resp(deleted).await["deleted"], true);

        let after_delete = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/radarr/api/v3/remotepathmapping/{updated_id}"))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(after_delete.status(), StatusCode::NOT_FOUND);

        // 5. Runtime mutation lock blocks POST/PUT/DELETE with 403.
        let seeded_id = remote_path_mapping_id("qbit-main", "/remote", "/local");
        let locked_mock = Arc::new(RadarrWave1Mock {
            mutations_locked: true,
            qbit_path_mappings_state: Mutex::new(Some(vec![json!({
                "remote_prefix": "/remote",
                "local_prefix": "/local"
            })])),
            ..Default::default()
        });
        let locked_app = build_wave1_app(Arc::clone(&locked_mock));
        let seeded_uri = format!("/radarr/api/v3/remotepathmapping/{seeded_id}");
        for (method, uri, body) in [
            (
                "POST",
                "/radarr/api/v3/remotepathmapping",
                Some(json!({ "host": "127.0.0.1:8080", "remotePath": "/r2", "localPath": "/l2" })),
            ),
            (
                "PUT",
                seeded_uri.as_str(),
                Some(json!({ "host": "127.0.0.1:8080", "remotePath": "/r2", "localPath": "/l2" })),
            ),
            ("DELETE", seeded_uri.as_str(), None),
        ] {
            let mut req = Request::builder()
                .method(method)
                .uri(uri)
                .header("x-api-key", "rk-wave1");
            let b = if let Some(v) = body {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            } else {
                Body::empty()
            };
            let res = locked_app
                .clone()
                .oneshot(req.body(b).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "locked {method} {uri}");
        }
        assert!(locked_mock.patched_configs.lock().unwrap().is_empty());

        // 6. Dropped readback fails closed with 502 (zero raw-body fallback).
        let miss_mock = Arc::new(RadarrWave1Mock {
            drop_readback: true,
            qbit_path_mappings_state: Mutex::new(Some(vec![json!({
                "remote_prefix": "/remote",
                "local_prefix": "/local"
            })])),
            ..Default::default()
        });
        let miss_app = build_wave1_app(Arc::clone(&miss_mock));
        for (method, uri, body) in [
            (
                "POST",
                "/radarr/api/v3/remotepathmapping",
                Some(json!({ "host": "127.0.0.1:8080", "remotePath": "/r3", "localPath": "/l3" })),
            ),
            (
                "PUT",
                seeded_uri.as_str(),
                Some(json!({ "host": "127.0.0.1:8080", "remotePath": "/r3", "localPath": "/l3" })),
            ),
            ("DELETE", seeded_uri.as_str(), None),
        ] {
            let mut req = Request::builder()
                .method(method)
                .uri(uri)
                .header("x-api-key", "rk-wave1");
            let b = if let Some(v) = body {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            } else {
                Body::empty()
            };
            let res = miss_app
                .clone()
                .oneshot(req.body(b).unwrap())
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::BAD_GATEWAY,
                "readback miss {method} {uri}"
            );
        }
    }

    #[tokio::test]
    async fn radarr_v3_remote_path_mapping_routes_named_instance_preserves_siblings_and_rejects_stale_or_ambiguous(
    ) {
        let mock = Arc::new(RadarrWave1Mock {
            qbit_primary_url_override: Some("http://qbit-primary.local:8080".to_string()),
            qbit_path_mappings_state: Mutex::new(Some(vec![json!({
                "remote_prefix": "/primary/dl",
                "local_prefix": "/mnt/primary/dl"
            })])),
            qbit_instances_state: Mutex::new(Some(vec![
                json!({
                    "id": "seedbox-2",
                    "display_name": "Seedbox Two",
                    "url": "http://seedbox2.local:8080",
                    "username": "sb2-user",
                    "password": "[REDACTED]",
                    "api_key": "[REDACTED]",
                    "default_category": "movies-sb2",
                    "path_mappings": []
                }),
                json!({
                    "id": "seedbox-3",
                    "url": "http://shared-host.local:8081",
                    "username": "sb3-user",
                    "password": "[REDACTED]",
                    "path_mappings": []
                }),
                json!({
                    "id": "seedbox-4",
                    "url": "http://shared-host.local:8082",
                    "username": "sb4-user",
                    "password": "[REDACTED]",
                    "path_mappings": []
                }),
            ])),
            ..Default::default()
        });
        let app = build_wave1_app(Arc::clone(&mock));

        // 1. Ambiguous host shared by seedbox-3 and seedbox-4 -> 409 CONFLICT (zero patches).
        let ambig = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/remotepathmapping")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "host": "shared-host.local",
                            "remotePath": "/sb/dl",
                            "localPath": "/mnt/sb/dl"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ambig.status(), StatusCode::CONFLICT);

        // 2. Unknown host -> 404 NOT_FOUND (zero patches).
        let unknown = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/remotepathmapping")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "host": "nonexistent.local",
                            "remotePath": "/sb/dl",
                            "localPath": "/mnt/sb/dl"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        assert!(mock.patched_configs.lock().unwrap().is_empty());

        // 3. Create M1 and M2 targeting seedbox2.local; mutates ONLY qbittorrent_instances[0] and preserves primary & credentials.
        let m1_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/remotepathmapping")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "host": "seedbox2.local",
                            "remotePath": "/sb2/one",
                            "localPath": "/mnt/sb2/one"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(m1_res.status(), StatusCode::CREATED);
        let m1 = json_resp(m1_res).await;
        let m1_id = m1["id"].as_u64().unwrap();
        assert_eq!(m1["instanceId"], "seedbox-2");
        assert_eq!(m1["host"], "seedbox2.local:8080");
        assert!(!serde_json::to_string(&m1).unwrap().contains("REDACTED"));

        // Duplicate (remotePath, localPath) on seedbox-2 -> 409 CONFLICT.
        let dup_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/remotepathmapping")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "host": "seedbox2.local",
                            "remotePath": "/sb2/one",
                            "localPath": "/mnt/sb2/one"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_res.status(), StatusCode::CONFLICT);

        let m2_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/radarr/api/v3/remotepathmapping")
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "host": "seedbox2.local",
                            "remotePath": "/sb2/two",
                            "localPath": "/mnt/sb2/two"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(m2_res.status(), StatusCode::CREATED);
        let m2 = json_resp(m2_res).await;
        let m2_id = m2["id"].as_u64().unwrap();
        assert_ne!(m1_id, m2_id);

        // Verify patch_config touched ONLY qbittorrent_instances (leaving primary untouched) and preserved sibling instances & REDACTED sentinels.
        {
            let patches = mock.patched_configs.lock().unwrap();
            let last_patch = patches.last().unwrap();
            assert!(last_patch.pointer("/clients/qbittorrent").is_none());
            let inst_arr = last_patch
                .pointer("/clients/qbittorrent_instances")
                .and_then(Value::as_array)
                .unwrap();
            assert_eq!(inst_arr.len(), 3);
            assert_eq!(inst_arr[0]["id"], "seedbox-2");
            assert_eq!(inst_arr[0]["password"], "[REDACTED]");
            assert_eq!(inst_arr[0]["api_key"], "[REDACTED]");
            assert_eq!(inst_arr[0]["default_category"], "movies-sb2");
            assert_eq!(inst_arr[1]["id"], "seedbox-3");
            assert_eq!(inst_arr[2]["id"], "seedbox-4");
            let primary_pms = mock
                .qbit_path_mappings_state
                .lock()
                .unwrap()
                .clone()
                .unwrap();
            assert_eq!(primary_pms.len(), 1);
            assert_eq!(primary_pms[0]["remote_prefix"], "/primary/dl");
        }

        // 4. Delete M1: M2 keeps the exact same deterministic ID; stale DELETE & PUT on M1.id return 404 without mutating M2.
        let del_m1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/radarr/api/v3/remotepathmapping/{m1_id}"))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_m1.status(), StatusCode::OK);

        let patches_before_stale = mock.patched_configs.lock().unwrap().len();
        let retry_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/radarr/api/v3/remotepathmapping/{m1_id}"))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(retry_del.status(), StatusCode::NOT_FOUND);

        let retry_put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/radarr/api/v3/remotepathmapping/{m1_id}"))
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "host": "seedbox2.local",
                            "remotePath": "/sb2/stale",
                            "localPath": "/mnt/sb2/stale"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(retry_put.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            mock.patched_configs.lock().unwrap().len(),
            patches_before_stale,
            "stale retries must never mutate M2"
        );

        let m2_still = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/radarr/api/v3/remotepathmapping/{m2_id}"))
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(m2_still.status(), StatusCode::OK);
        let m2_still_json = json_resp(m2_still).await;
        assert_eq!(m2_still_json["id"], m2_id);
        assert_eq!(m2_still_json["remotePath"], "/sb2/two");

        // 5. PUT targeting primary host moves M2 atomically from seedbox-2 -> qbit-main in one patch_config call.
        let patches_before_move = mock.patched_configs.lock().unwrap().len();
        let moved = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/radarr/api/v3/remotepathmapping/{m2_id}"))
                    .header("x-api-key", "rk-wave1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "host": "qbit-primary.local",
                            "remotePath": "/primary/moved",
                            "localPath": "/mnt/primary/moved"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(moved.status(), StatusCode::OK);
        let moved_json = json_resp(moved).await;
        assert_eq!(moved_json["instanceId"], "qbit-main");
        assert_eq!(
            mock.patched_configs.lock().unwrap().len(),
            patches_before_move + 1
        );
        let sb2_remaining = mock.qbit_instances_state.lock().unwrap().clone().unwrap()[0]
            ["path_mappings"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(sb2_remaining, 0);

        // 6. Corrupt non-array qbittorrent_instances fails closed with 500.
        let corrupt_mock = Arc::new(RadarrWave1Mock {
            corrupt_config_override: Some(json!({
                "clients": { "qbittorrent_instances": "not-an-array" }
            })),
            ..Default::default()
        });
        let corrupt_app = build_wave1_app(corrupt_mock);
        let corrupt_res = corrupt_app
            .oneshot(
                Request::builder()
                    .uri("/radarr/api/v3/remotepathmapping")
                    .header("x-api-key", "rk-wave1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(corrupt_res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn native_transfer_path_mappings_crud_works_without_compat_and_enforces_auth_and_path_safety(
    ) {
        let mock = Arc::new(RadarrWave1Mock::default());
        let state = WebAppState {
            cfg: WebConfig {
                enable_radarr_compat: false,
                enable_sonarr_compat: false,
                auth_token: Some(SecretString::new("native-ops-tok")),
                ..Default::default()
            },
            control: Arc::clone(&mock) as Arc<dyn ControlPlane>,
            mcp: None,
            events: EventBus::default(),
        };

        // 1. With compat toggles disabled, /radarr/{ping,api,remotepathmapping} and /sonarr/ping return 404.
        let main_app = build_router(state.clone(), None);
        for uri in [
            "/radarr/ping",
            "/radarr/api",
            "/radarr/api/v3/remotepathmapping",
            "/sonarr/ping",
        ] {
            let res = main_app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::NOT_FOUND,
                "disabled compat must return 404 for {uri}"
            );
        }

        // 2. Native /api/v1/transfers/path-mappings works independently of compat toggles.
        let native_app = native_transfer_path_mappings_router()
            .with_state(state)
            .layer(Extension(Arc::new(WebReadCache::new())));

        // Unauthenticated requests fail closed with 401.
        for (method, uri) in [
            ("GET", "/api/v1/transfers/path-mappings"),
            ("POST", "/api/v1/transfers/path-mappings"),
            ("GET", "/api/v1/transfers/path-mappings/1"),
            ("PUT", "/api/v1/transfers/path-mappings/1"),
            ("DELETE", "/api/v1/transfers/path-mappings/1"),
        ] {
            let mut req = Request::builder().method(method).uri(uri);
            let body = if matches!(method, "POST" | "PUT") {
                req = req.header("content-type", "application/json");
                Body::from(
                    json!({ "host": "qbit-main", "remotePath": "/dl", "localPath": "/mnt/dl" })
                        .to_string(),
                )
            } else {
                Body::empty()
            };
            let res = native_app
                .clone()
                .oneshot(req.body(body).unwrap())
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::UNAUTHORIZED,
                "unauth {method} {uri}"
            );
        }

        // Traversal and invalid host fail closed with 400.
        let bad = native_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/path-mappings")
                    .header(header::AUTHORIZATION, "Bearer native-ops-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "host": "qbit-main",
                            "remotePath": "/downloads/../etc",
                            "localPath": "/mnt/downloads"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // Authorized full CRUD lifecycle with deterministic IDs & zero compat enabled.
        let created = native_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/path-mappings")
                    .header(header::AUTHORIZATION, "Bearer native-ops-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "instanceId": "qbit-secondary",
                            "remotePath": "/remote/dl",
                            "localPath": "/local/dl"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let cjson = json_resp(created).await;
        let created_id = cjson["id"].as_u64().expect("deterministic native id");
        assert_eq!(
            created_id,
            remote_path_mapping_id("qbit-secondary", "/remote/dl", "/local/dl")
        );
        assert_eq!(cjson["instanceId"], "qbit-secondary");
        assert_eq!(cjson["remotePath"], "/remote/dl");
        assert_eq!(cjson["localPath"], "/local/dl");
        assert!(!serde_json::to_string(&cjson)
            .unwrap()
            .contains("secondary-secret-password"));

        let listed = native_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers/path-mappings")
                    .header(header::AUTHORIZATION, "Bearer native-ops-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        assert_eq!(json_resp(listed).await.as_array().unwrap().len(), 1);

        let updated = native_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/v1/transfers/path-mappings/{created_id}"))
                    .header(header::AUTHORIZATION, "Bearer native-ops-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "instanceId": "qbit-secondary",
                            "remotePath": "/remote/complete",
                            "localPath": "/local/complete"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(updated.status(), StatusCode::OK);
        let ujson = json_resp(updated).await;
        let updated_id = ujson["id"].as_u64().expect("updated native id");
        assert_eq!(ujson["remotePath"], "/remote/complete");

        let deleted = native_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/v1/transfers/path-mappings/{updated_id}"))
                    .header(header::AUTHORIZATION, "Bearer native-ops-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::OK);
        assert_eq!(json_resp(deleted).await["deleted"], true);

        let gone = native_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/transfers/path-mappings/{updated_id}"))
                    .header(header::AUTHORIZATION, "Bearer native-ops-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn compat_p1_02_radarr_redact_log_text_scrubs_bearer_and_quoted_urls() {
        let raw = "INFO started\nAuthorization: Bearer tok123\nX-Api-Key: key456\npassword=pw789\nurl=\"https://u:p@tracker.example/dl?apikey=k9\"";
        let scrubbed = redact_log_text(raw);
        assert!(scrubbed.contains("INFO started"));
        assert!(!scrubbed.contains("tok123"));
        assert!(!scrubbed.contains("key456"));
        assert!(!scrubbed.contains("pw789"));
        assert!(!scrubbed.contains("k9"));
        assert!(!scrubbed.contains("u:p@"));
    }

    #[tokio::test]
    async fn compat_p1_17_radarr_scoped_key_cannot_mutate_global_host_or_indexers() {
        let mock = Arc::new(RadarrWave1Mock::default());
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    enable_radarr_compat: true,
                    auth_token: Some(SecretString::new("admin-tok")),
                    radarr_compat_api_key: Some(SecretString::new("radarr-scoped")),
                    ..Default::default()
                },
                control: mock,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );
        let r_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/radarr/api/v3/config/host/1")
                    .header("x-api-key", "radarr-scoped")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"logLevel":"debug"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_host.status(), StatusCode::FORBIDDEN);

        let r_idx = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/radarr/api/v3/indexer/1")
                    .header("x-api-key", "radarr-scoped")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_idx.status(), StatusCode::FORBIDDEN);
    }
}
