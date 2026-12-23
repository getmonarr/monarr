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
use monarr_core::secret::redact_json_secrets;
use monarr_core::{
    redact_audit_detail, redact_url_secrets, DeletePolicy, MediaKind, TransferAction,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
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
struct SeriesIdQuery {
    #[serde(rename = "seriesId")]
    series_id: Option<u64>,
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

#[derive(Debug, Default, Deserialize)]
struct ParseQuery {
    title: Option<String>,
    path: Option<String>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RenameBulkQuery {
    #[serde(rename = "seriesIds")]
    series_ids: Option<String>,
    apikey: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct DelayReorderQuery {
    after: Option<u64>,
    #[serde(rename = "afterId")]
    after_id: Option<u64>,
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

#[derive(Debug, Default, Deserialize)]
struct NamingExamplesQuery {
    #[serde(rename = "renameEpisodes")]
    rename_episodes: Option<bool>,
    #[serde(rename = "standardEpisodeFormat")]
    standard_episode_format: Option<String>,
    #[serde(rename = "dailyEpisodeFormat")]
    daily_episode_format: Option<String>,
    #[serde(rename = "animeEpisodeFormat")]
    anime_episode_format: Option<String>,
    #[serde(rename = "seriesFolderFormat")]
    series_folder_format: Option<String>,
    #[serde(rename = "seasonFolderFormat")]
    season_folder_format: Option<String>,
    #[serde(rename = "specialsFolderFormat")]
    specials_folder_format: Option<String>,
    apikey: Option<String>,
}

pub fn router() -> Router<WebAppState> {
    Router::new()
        .route("/ping", get(sonarr_ping).head(sonarr_ping))
        .route("/api", get(api_versions))
        .route("/api/system/status", get(system_status))
        .route("/api/v3/system/status", get(system_status))
        .route("/api/v3/system/backup", get(system_backup_list))
        .route("/api/v3/system/task", get(system_tasks_list))
        .route("/api/v3/system/task/{id}", get(system_task_get))
        .route("/api/v3/system/routes", get(system_routes_list))
        .route(
            "/api/v3/system/routes/duplicate",
            get(system_routes_duplicate),
        )
        .route("/api/v3/diskspace", get(disk_space))
        .route("/api/v3/diskSpace", get(disk_space))
        .route(
            "/api/v3/config/naming",
            get(config_naming_get).put(config_naming_put),
        )
        .route(
            "/api/v3/config/naming/{id}",
            get(config_naming_get_by_id).put(config_naming_put_by_id),
        )
        .route(
            "/api/v3/config/naming/examples",
            get(config_naming_examples),
        )
        .route("/api/v3/config/host", get(config_host_get))
        .route(
            "/api/v3/config/host/{id}",
            get(config_host_get_by_id).put(config_host_put_by_id),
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
            get(config_mediamanagement_get_by_id).put(config_mediamanagement_put_by_id),
        )
        .route(
            "/api/v3/config/mediaManagement/{id}",
            get(config_mediamanagement_get_by_id).put(config_mediamanagement_put_by_id),
        )
        .route(
            "/api/v3/config/downloadclient",
            get(config_downloadclient_get),
        )
        .route(
            "/api/v3/config/downloadclient/{id}",
            get(config_downloadclient_get_by_id).put(config_downloadclient_put_by_id),
        )
        .route("/api/v3/config/indexer", get(config_indexer_get))
        .route(
            "/api/v3/config/indexer/{id}",
            get(config_indexer_get_by_id).put(config_indexer_put_by_id),
        )
        .route("/api/v3/config/importlist", get(config_importlist_get))
        .route(
            "/api/v3/config/importlist/{id}",
            get(config_importlist_get_by_id).put(config_importlist_put_by_id),
        )
        .route("/api/v3/config/ui", get(config_ui_get))
        .route(
            "/api/v3/config/ui/{id}",
            get(config_ui_get_by_id).put(config_ui_put_by_id),
        )
        .route(
            "/api/v3/downloadclient",
            get(download_clients_list).post(download_client_create),
        )
        .route(
            "/api/v3/downloadClient",
            get(download_clients_list).post(download_client_create),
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
            "/api/v3/downloadclient/action/{name}",
            post(download_client_action),
        )
        .route(
            "/api/v3/downloadClient/action/{name}",
            post(download_client_action),
        )
        .route("/api/v3/indexer", get(indexers_list).post(indexer_create))
        .route(
            "/api/v3/indexer/bulk",
            put(indexer_bulk_update).delete(indexer_bulk_delete),
        )
        .route(
            "/api/v3/indexer/{id}",
            get(indexer_get).put(indexer_update).delete(indexer_delete),
        )
        .route("/api/v3/indexer/schema", get(indexer_schema))
        .route("/api/v3/indexer/test", post(indexer_test))
        .route("/api/v3/indexer/testall", post(indexer_testall))
        .route("/api/v3/indexer/action/{name}", post(indexer_action))
        .route("/api/v3/indexerflag", get(indexer_flags_list))
        .route(
            "/api/v3/notification",
            get(notifications_list).post(notification_create),
        )
        .route(
            "/api/v3/notification/{id}",
            get(notification_get)
                .put(notification_update)
                .delete(notification_delete),
        )
        .route("/api/v3/notification/schema", get(notification_schema))
        .route("/api/v3/notification/test", post(notification_test))
        .route("/api/v3/notification/testall", post(notification_testall))
        .route(
            "/api/v3/notification/action/{name}",
            post(notification_action),
        )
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
            get(custom_filters_list).post(custom_filter_create),
        )
        .route(
            "/api/v3/customfilter/{id}",
            get(custom_filter_get)
                .put(custom_filter_update)
                .delete(custom_filter_delete),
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
        .route(
            "/api/v3/qualityprofile",
            get(quality_profiles).post(quality_profile_create),
        )
        .route(
            "/api/v3/qualityProfile",
            get(quality_profiles).post(quality_profile_create),
        )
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
        .route("/api/v3/profile", get(quality_profiles))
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
            get(delay_profiles_list).post(delay_profile_create),
        )
        .route(
            "/api/v3/delayProfile",
            get(delay_profiles_list).post(delay_profile_create),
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
        .route("/api/v3/language", get(languages_list))
        .route("/api/v3/language/{id}", get(language_get))
        .route(
            "/api/v3/languageprofile",
            get(language_profiles).post(language_profile_create),
        )
        .route(
            "/api/v3/languageProfile",
            get(language_profiles).post(language_profile_create),
        )
        .route(
            "/api/v3/languageprofile/schema",
            get(language_profile_schema),
        )
        .route(
            "/api/v3/languageProfile/schema",
            get(language_profile_schema),
        )
        .route(
            "/api/v3/languageprofile/{id}",
            get(language_profile_get)
                .put(language_profile_update)
                .delete(language_profile_delete),
        )
        .route(
            "/api/v3/languageProfile/{id}",
            get(language_profile_get)
                .put(language_profile_update)
                .delete(language_profile_delete),
        )
        .route("/api/v3/tag", get(tags_list).post(tags_create))
        .route("/api/v3/tag/detail", get(tags_detail_list))
        .route("/api/v3/tag/detail/{id}", get(tags_detail_get))
        .route(
            "/api/v3/tag/{id}",
            get(tags_get).put(tags_update).delete(tags_delete),
        )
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
        .route("/api/v3/series/import", post(series_import))
        .route("/api/v3/series/lookup", get(series_lookup))
        .route("/api/v3/series/{id}/folder", get(series_folder_get))
        .route(
            "/api/v3/series/{id}",
            get(series_get).put(series_update).delete(series_delete),
        )
        .route("/api/v3/seasonpass", post(season_pass_post))
        .route("/api/v3/episode", get(episode_list))
        .route("/api/v3/episode/", get(episode_list))
        .route("/api/v3/episode/monitor", put(episode_monitor))
        .route("/api/v3/episode/{id}", get(episode_get).put(episode_update))
        .route("/api/v3/episodefile", get(episode_file_list))
        .route("/api/v3/episodeFile", get(episode_file_list))
        .route("/api/v3/episodefile/editor", put(episode_file_bulk_update))
        .route("/api/v3/episodeFile/editor", put(episode_file_bulk_update))
        .route(
            "/api/v3/episodefile/bulk",
            put(episode_file_bulk_update).delete(episode_file_bulk_delete),
        )
        .route(
            "/api/v3/episodeFile/bulk",
            put(episode_file_bulk_update).delete(episode_file_bulk_delete),
        )
        .route(
            "/api/v3/episodefile/{id}",
            get(episode_file_get)
                .put(episode_file_update)
                .delete(episode_file_delete),
        )
        .route(
            "/api/v3/episodeFile/{id}",
            get(episode_file_get)
                .put(episode_file_update)
                .delete(episode_file_delete),
        )
        .route("/api/v3/command", get(command_list).post(command_post))
        .route(
            "/api/v3/command/{id}",
            get(command_get).delete(command_delete),
        )
        .route("/api/v3/release", get(release_search).post(release_grab))
        .route("/api/v3/release/push", post(release_push))
        .route("/api/v3/parse", get(parse_release_title))
        .route("/api/v3/rename", get(rename_preview))
        .route("/api/v3/rename/bulk", get(rename_preview_bulk))
        .route("/api/v3/queue", get(queue_list))
        .route("/api/v3/queue/details", get(queue_details))
        .route("/api/v3/queue/grab/bulk", post(queue_grab_bulk))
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
        .route("/api/v3/importlist/schema", get(import_list_schema))
        .route("/api/v3/importList/schema", get(import_list_schema))
        .route("/api/v3/importlist/test", post(import_list_test))
        .route("/api/v3/importList/test", post(import_list_test))
        .route("/api/v3/importlist/testall", post(import_list_testall))
        .route("/api/v3/importList/testall", post(import_list_testall))
        .route(
            "/api/v3/importlist/bulk",
            put(import_lists_bulk_update).delete(import_lists_bulk_delete),
        )
        .route(
            "/api/v3/importList/bulk",
            put(import_lists_bulk_update).delete(import_lists_bulk_delete),
        )
        .route(
            "/api/v3/importlist/action/sync",
            post(import_lists_sync_all),
        )
        .route(
            "/api/v3/importlist/action/{name}",
            post(import_lists_action),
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
            "/api/v3/importlistexclusion",
            get(import_exclusions_list).post(import_exclusions_create),
        )
        .route(
            "/api/v3/importListExclusion",
            get(import_exclusions_list).post(import_exclusions_create),
        )
        .route(
            "/api/v3/importlistexclusion/paged",
            get(import_exclusions_paged),
        )
        .route(
            "/api/v3/importListExclusion/paged",
            get(import_exclusions_paged),
        )
        .route(
            "/api/v3/importlistexclusion/bulk",
            delete(import_exclusions_bulk_delete),
        )
        .route(
            "/api/v3/importlistexclusion/{id}",
            get(import_exclusions_get)
                .put(import_exclusions_update)
                .delete(import_exclusions_delete),
        )
        .route(
            "/api/v3/importListExclusion/{id}",
            get(import_exclusions_get)
                .put(import_exclusions_update)
                .delete(import_exclusions_delete),
        )
        .route("/api/v3/history", get(history_list))
        .route("/api/v3/history/since", get(history_since))
        .route("/api/v3/history/series", get(history_series))
        .route("/api/v3/history/failed/{id}", post(history_mark_failed))
        .route("/api/v3/wanted/missing", get(wanted_missing))
        .route("/api/v3/wanted/missing/{id}", get(wanted_missing_get))
        .route("/api/v3/wanted/cutoff", get(wanted_cutoff))
        .route("/api/v3/wanted/cutoff/{id}", get(wanted_cutoff_get))
        .route("/api/v3/calendar", get(sonarr_calendar))
        .route("/api/v3/calendar/{id}", get(sonarr_calendar_get))
        .route("/feed/v3/calendar/Sonarr.ics", get(sonarr_calendar_ics))
        .route(
            "/api/v3/manualimport",
            get(manual_import_get).post(manual_import_post),
        )
        .route("/api/v3/health", get(health_list))
        .route("/api/v3/log", get(log_list))
        .route("/api/v3/log/file", get(log_files_list))
        .route("/api/v3/log/file/update", get(log_update_files_list))
        .route(
            "/api/v3/log/file/update/{filename}",
            get(log_update_file_read),
        )
        .route("/api/v3/log/file/{filename}", get(log_file_read))
        .route(
            "/api/v3/mediacover/{seriesId}/{filename}",
            get(mediacover_get),
        )
        .route("/api/v3/filesystem", get(filesystem_browse))
        .route("/api/v3/filesystem/type", get(filesystem_type))
        .route("/api/v3/filesystem/mediafiles", get(filesystem_mediafiles))
        .route("/api/v3/localization", get(localization_strings))
        .route("/api/v3/localization/language", get(localization_language))
        .route("/api/v3/localization/{id}", get(localization_get))
        .route("/api/v3/update", get(update_list))
}

fn check_sonarr_auth(
    cfg: &monarr_core::config::WebConfig,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> bool {
    check_arr_auth(cfg, DOMAIN, headers, query_apikey)
}

async fn sonarr_ping() -> Response {
    Json(json!({ "status": "OK" })).into_response()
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
    match collect_sonarr_language_profiles(&st).await {
        Ok(items) => Json(Value::Array(items)).into_response(),
        Err(resp) => resp,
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
    Query(mut q): Query<ManualImportQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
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

fn normalize_queue_hold_visibility(mut val: Value) -> Value {
    let records = val.get_mut("records").and_then(Value::as_array_mut);
    if let Some(records) = records {
        for rec in records.iter_mut() {
            let Some(obj) = rec.as_object_mut() else {
                continue;
            };
            let state = obj
                .get("trackedDownloadState")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let status = obj
                .get("trackedDownloadStatus")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let err_msg = obj
                .get("errorMessage")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let is_held = state.eq_ignore_ascii_case("importBlocked")
                || state.eq_ignore_ascii_case("importPending")
                || status.eq_ignore_ascii_case("warning")
                || status.eq_ignore_ascii_case("error");
            let needs_messages = obj
                .get("statusMessages")
                .and_then(Value::as_array)
                .is_none_or(|a| a.is_empty());
            if is_held && needs_messages {
                let title = obj
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Release")
                    .to_string();
                let reason = err_msg.unwrap_or_else(|| {
                    if state.eq_ignore_ascii_case("importBlocked") {
                        "Import blocked pending operator review".to_string()
                    } else {
                        "Download requires attention".to_string()
                    }
                });
                obj.insert(
                    "statusMessages".to_string(),
                    json!([{ "title": title, "messages": [reason] }]),
                );
            } else if !obj.contains_key("statusMessages") {
                obj.insert("statusMessages".to_string(), json!([]));
            }
        }
    }
    val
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
        Ok(v) => {
            let paged = paginate_arr_response((*v).clone(), page, page_size);
            Json(normalize_queue_hold_visibility(paged)).into_response()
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
    live: Option<Extension<crate::EffectiveWebConfig>>,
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
    arr_compat::download_clients_list(st, &cache, DOMAIN, headers, q).await
}

async fn notifications_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match collect_sonarr_notifications(&st).await {
        Ok(items) => {
            let mut val = Value::Array(items);
            scrub_arr_field_secrets(&mut val);
            Json(val).into_response()
        }
        Err(resp) => resp,
    }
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
            let series_id = it
                .get("series_compat_id")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .unwrap_or_else(|| {
                    if cat_id.is_empty() {
                        (idx as u64) + 1
                    } else {
                        deterministic_sonarr_id(cat_id, 100_000_000)
                    }
                });
            let ep_id = it
                .get("episode_compat_id")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .unwrap_or_else(|| {
                    if node_id.is_empty() {
                        100_000_000 + (idx as u64) + 1
                    } else {
                        deterministic_sonarr_id(node_id, 100_000_000)
                    }
                });
            let episode_file_id = it
                .get("episode_file_compat_id")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let has_file =
                it.get("has_file").and_then(Value::as_bool).unwrap_or(false) || episode_file_id > 0;
            let mut ep = json!({
                "id": ep_id,
                "seriesId": series_id,
                "seasonNumber": it.get("season").and_then(Value::as_i64).unwrap_or(1),
                "episodeNumber": it.get("episode").and_then(Value::as_i64).unwrap_or(1),
                "title": it.get("title").and_then(Value::as_str).unwrap_or("Episode"),
                "airDate": it.get("release_date").cloned().unwrap_or(Value::Null),
                "airDateUtc": it.get("air_date_utc").cloned().unwrap_or(Value::Null),
                "monitored": it.get("monitored").and_then(Value::as_bool).unwrap_or(true),
                "hasFile": has_file,
                "episodeFileId": episode_file_id,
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

async fn history_since(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Response {
    arr_compat::video_history::history_since(st, DOMAIN, headers, raw_query).await
}

async fn history_series(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Response {
    arr_compat::video_history::history_series(st, headers, raw_query).await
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

async fn resolve_sonarr_series_catalog_item(
    st: &WebAppState,
    sid: u64,
) -> std::result::Result<monarr_core::CatalogItem, Response> {
    let series_dto = st
        .control
        .sonarr_compat_series_get(sid)
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let tv_items = st
        .control
        .list_library(Some(MediaKind::Tv))
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let dto_path = series_dto.get("path").and_then(Value::as_str);
    let dto_tvdb = series_dto
        .get("tvdbId")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0);
    let dto_title = series_dto.get("title").and_then(Value::as_str);
    tv_items
        .into_iter()
        .find(|it| {
            dto_path.is_some_and(|p| it.root_path.to_string_lossy() == p)
                || dto_tvdb.is_some_and(|tid| {
                    it.metadata_json.get("tvdb_id").and_then(Value::as_u64) == Some(tid)
                })
                || dto_title.is_some_and(|t| it.title.eq_ignore_ascii_case(t))
        })
        .ok_or_else(|| json_err(StatusCode::NOT_FOUND, format!("series {sid} not found")))
}

async fn rename_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<SeriesIdQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(series_id) = q.series_id else {
        return json_err(StatusCode::BAD_REQUEST, "GET /rename requires 'seriesId'");
    };
    let matched_item = match resolve_sonarr_series_catalog_item(&st, series_id).await {
        Ok(it) => it,
        Err(resp) => return resp,
    };
    let preview = match st.control.rename_preview(&matched_item.id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let compat_files = st
        .control
        .sonarr_compat_episode_files(Some(series_id), None)
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let compat_episodes = st
        .control
        .sonarr_compat_episodes(Some(series_id), None, None, false)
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
        let matched_file = compat_files
            .iter()
            .find(|f| f.get("path").and_then(Value::as_str) == Some(existing));
        let file_compat_id = matched_file
            .and_then(|f| f.get("id").and_then(Value::as_u64))
            .unwrap_or(1);
        let mut ep_numbers: Vec<i64> = compat_episodes
            .iter()
            .filter(|ep| {
                file_compat_id > 0
                    && ep.get("episodeFileId").and_then(Value::as_u64) == Some(file_compat_id)
            })
            .filter_map(|ep| ep.get("episodeNumber").and_then(Value::as_i64))
            .collect();
        ep_numbers.sort_unstable();
        let season_number = matched_file
            .and_then(|f| f.get("seasonNumber").and_then(Value::as_i64))
            .or_else(|| {
                compat_episodes
                    .iter()
                    .find(|ep| {
                        file_compat_id > 0
                            && ep.get("episodeFileId").and_then(Value::as_u64)
                                == Some(file_compat_id)
                    })
                    .and_then(|ep| ep.get("seasonNumber").and_then(Value::as_i64))
            })
            .unwrap_or(1);
        out.push(json!({
            "seriesId": series_id,
            "seasonNumber": season_number,
            "episodeNumbers": ep_numbers,
            "episodeFileId": file_compat_id,
            "existingPath": existing,
            "newPath": new_path,
        }));
    }
    Json(Value::Array(out)).into_response()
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
    let matched_item = match resolve_sonarr_series_catalog_item(&st, sid).await {
        Ok(it) => it,
        Err(resp) => return resp,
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
            let handle = arr_compat::store_candidate_handle(DOMAIN, &matched_item.id, cand.clone());
            let redacted_cand = arr_compat::redact_candidate_for_response(cand, &handle);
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
                "downloadUrl": "[REDACTED]",
                "candidateHandle": handle,
                "infoHash": cand.get("info_hash").cloned().unwrap_or(Value::Null),
                "publishDate": cand.get("published_at").cloned().unwrap_or(Value::Null),
                "seriesId": sid,
                "seasonNumber": season_number,
                "candidate": redacted_cand,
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
    let provided_handle = arr_compat::extract_candidate_handle(&body);
    let resp = if let Some(sid) = body.get("seriesId").and_then(Value::as_u64) {
        if provided_handle.is_some() || body.get("candidate").is_some() {
            if let Ok(series_dto) = st.control.sonarr_compat_series_get(sid).await {
                if let Ok(tv_items) = st.control.list_library(Some(MediaKind::Tv)).await {
                    let dto_path = series_dto.get("path").and_then(Value::as_str);
                    let dto_title = series_dto.get("title").and_then(Value::as_str);
                    if let Some(it) = tv_items.into_iter().find(|it| {
                        dto_path.is_some_and(|p| it.root_path.to_string_lossy() == p)
                            || dto_title.is_some_and(|t| it.title.eq_ignore_ascii_case(t))
                    }) {
                        let cand = if let Some(ref handle) = provided_handle {
                            let Some(resolved) =
                                arr_compat::resolve_candidate_handle(handle, DOMAIN, &it.id)
                            else {
                                return json_err(
                                    StatusCode::NOT_FOUND,
                                    "release candidate handle is expired or does not match series",
                                );
                            };
                            resolved
                        } else if let Some(raw_cand) = body.get("candidate").cloned() {
                            if raw_cand
                                .get("download_url")
                                .and_then(Value::as_str)
                                .is_some_and(|u| u.trim() == "[REDACTED]")
                            {
                                return json_err(
                                    StatusCode::BAD_REQUEST,
                                    "redacted release candidate requires a valid candidateHandle",
                                );
                            }
                            raw_cand
                        } else {
                            return json_err(
                                StatusCode::BAD_REQUEST,
                                "missing release candidate or candidateHandle",
                            );
                        };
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
        }
        if provided_handle.is_some() {
            return json_err(
                StatusCode::NOT_FOUND,
                "release candidate handle could not be resolved for series",
            );
        }
        st.control.sonarr_compat_release_push(body).await
    } else if provided_handle.is_some() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "candidateHandle grab requires 'seriesId'",
        );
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

async fn remove_owned_queue_record(
    st: &WebAppState,
    id: u64,
    q: &QueueDeleteQuery,
) -> monarr_core::Result<Value> {
    st.control
        .arr_compat_queue_delete(
            MediaKind::Tv,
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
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
    Json(json!({"deleted":results.len(),"ids":ids})).into_response()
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
    let mut dto = json!({
        "id": id,
        "monarrId": raw_id,
        "name": row.get("name").cloned().unwrap_or_else(|| json!("Import List")),
        "enable": row.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        "enableAuto": row.get("enable_auto_add").and_then(Value::as_bool).unwrap_or(true),
        "searchForMissingEpisodes": row.get("search_on_add").and_then(Value::as_bool).unwrap_or(false),
        "implementation": row.get("provider").cloned().unwrap_or_else(|| json!("rss_feed")),
        "rootFolderPath": row.get("root_path").cloned().unwrap_or_else(|| json!("/media/tv")),
        "fields": row.get("fields").cloned().unwrap_or_else(|| json!([])),
    });
    scrub_arr_field_secrets(&mut dto);
    dto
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

// ---------------------------------------------------------------------------
// Extended Sonarr v3 API Parity Handlers (Real ControlPlane / Scoring / Config)
// ---------------------------------------------------------------------------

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

fn is_sensitive_arr_field_name(raw: &str) -> bool {
    let norm: String = raw
        .chars()
        .filter(|c| *c != '_' && *c != '-' && !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    const SENSITIVE_SUBSTRINGS: &[&str] = &[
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
    SENSITIVE_SUBSTRINGS.iter().any(|s| norm.contains(s))
}

fn scrub_arr_field_secrets_inner(val: &mut Value) {
    match val {
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                scrub_arr_field_secrets_inner(item);
            }
        }
        Value::Object(obj) => {
            let field_name = obj
                .get("name")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let is_password_type = obj
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("password"));
            let is_secret_privacy = obj.get("privacy").and_then(Value::as_str).is_some_and(|p| {
                p.eq_ignore_ascii_case("password") || p.eq_ignore_ascii_case("apikey")
            });
            let is_arr_field_tuple = field_name.is_some()
                && (obj.contains_key("value") || obj.contains_key("defaultValue"));
            let sensitive_tuple = is_arr_field_tuple
                && (is_password_type
                    || is_secret_privacy
                    || field_name
                        .as_deref()
                        .is_some_and(is_sensitive_arr_field_name));

            if sensitive_tuple {
                for key in ["value", "defaultValue"] {
                    if let Some(slot) = obj.get_mut(key) {
                        let non_empty = match slot {
                            Value::Null => false,
                            Value::String(s) => !s.is_empty(),
                            _ => true,
                        };
                        if non_empty {
                            *slot = json!("[REDACTED]");
                        }
                    }
                }
            } else if is_arr_field_tuple {
                for key in ["value", "defaultValue"] {
                    if let Some(Value::String(s)) = obj.get_mut(key) {
                        let trimmed = s.trim();
                        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                            *s = redact_url_secrets(trimmed);
                        }
                    }
                }
            }

            for v in obj.values_mut() {
                scrub_arr_field_secrets_inner(v);
            }
        }
        _ => {}
    }
}

fn scrub_arr_field_secrets(val: &mut Value) {
    redact_json_secrets(val);
    scrub_arr_field_secrets_inner(val);
}

async fn read_config_object(st: &WebAppState) -> std::result::Result<Value, Response> {
    let cfg_val = st
        .control
        .get_redacted_config()
        .await
        .map_err(|e| monarr_err_response(&e))?;
    if !cfg_val.is_object() {
        return Err(json_err(
            StatusCode::BAD_GATEWAY,
            "configuration snapshot is malformed (expected JSON object)",
        ));
    }
    Ok(cfg_val)
}

fn read_config_array_field(
    cfg_val: &Value,
    pointer: &str,
) -> std::result::Result<Vec<Value>, Response> {
    match cfg_val.pointer(pointer) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => Ok(arr.clone()),
        Some(_) => Err(json_err(
            StatusCode::BAD_GATEWAY,
            format!("configuration field '{pointer}' is malformed (expected JSON array)"),
        )),
    }
}

fn read_config_string_array_field(
    cfg_val: &Value,
    pointer: &str,
) -> std::result::Result<Vec<String>, Response> {
    let arr = read_config_array_field(cfg_val, pointer)?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(json_err(
                StatusCode::BAD_GATEWAY,
                format!("configuration field '{pointer}' contains non-string entry"),
            ));
        };
        out.push(s.to_string());
    }
    Ok(out)
}

fn readback_unconfirmed_err() -> Response {
    json_err(
        StatusCode::BAD_GATEWAY,
        "persisted change could not be confirmed by authoritative readback; reconcile before retrying",
    )
}

fn extract_bounded_distinct_u64_ids(
    arr: Option<&Vec<Value>>,
    max_len: usize,
    label: &str,
) -> std::result::Result<Vec<u64>, Response> {
    let Some(items) = arr else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("expected 1 to {max_len} distinct positive {label}"),
        ));
    };
    if items.is_empty() || items.len() > max_len {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("expected 1 to {max_len} distinct positive {label}"),
        ));
    }
    let mut seen = HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for v in items {
        let Some(id) = v.as_u64().filter(|&n| n > 0) else {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("all {label} must be positive integers"),
            ));
        };
        if !seen.insert(id) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("duplicate id {id} in {label}"),
            ));
        }
        out.push(id);
    }
    Ok(out)
}

fn validate_canonical_abs_path(raw: &str, label: &str) -> std::result::Result<String, Response> {
    arr_compat::validate_canonical_abs_path(raw, label)
}

fn normalize_match_title(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn escape_ics_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\r' | '\n' => out.push(' '),
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            _ => out.push(ch),
        }
    }
    out
}

async fn series_folder_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid series id");
    }
    match st.control.sonarr_compat_series_get(id).await {
        Ok(series) => {
            let full_path = series
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let folder = Path::new(full_path)
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .or_else(|| series.get("title").and_then(Value::as_str))
                .unwrap_or(full_path);
            Json(json!({
                "folder": folder,
                "path": full_path,
            }))
            .into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn series_import(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(items) = body.as_array() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "POST /api/v3/series/import expects a JSON array of 1 to 200 series",
        );
    };
    if items.is_empty() || items.len() > 200 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "POST /api/v3/series/import requires 1 to 200 series entries",
        );
    }
    let mut validated = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("series import entry {idx} must be a JSON object"),
            );
        };
        let has_title = obj
            .get("title")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let has_tvdb = obj
            .get("tvdbId")
            .and_then(Value::as_u64)
            .is_some_and(|v| v > 0);
        if !has_title && !has_tvdb {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "series import entry {idx} requires non-empty 'title' or positive 'tvdbId'"
                ),
            );
        }
        let mut cloned = item.clone();
        if let Some(raw_path) = obj.get("path").and_then(Value::as_str) {
            match validate_canonical_abs_path(raw_path, "path") {
                Ok(clean) => {
                    if let Some(m) = cloned.as_object_mut() {
                        m.insert("path".to_string(), json!(clean));
                    }
                }
                Err(resp) => return resp,
            }
        }
        if let Some(raw_root) = obj.get("rootFolderPath").and_then(Value::as_str) {
            match validate_canonical_abs_path(raw_root, "rootFolderPath") {
                Ok(clean) => {
                    if let Some(m) = cloned.as_object_mut() {
                        m.insert("rootFolderPath".to_string(), json!(clean));
                    }
                }
                Err(resp) => return resp,
            }
        }
        validated.push(cloned);
    }
    let mut imported = Vec::with_capacity(validated.len());
    for entry in validated {
        match st.control.sonarr_compat_series_add(entry).await {
            Ok(v) => imported.push(v),
            Err(e) => {
                if !imported.is_empty() {
                    cache.invalidate_library_and_wanted().await;
                }
                return monarr_err_response(&e);
            }
        }
    }
    cache.invalidate_library_and_wanted().await;
    Json(Value::Array(imported)).into_response()
}

async fn season_pass_post(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(series_list) = body.get("series").and_then(Value::as_array) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "POST /api/v3/seasonpass requires a 'series' array",
        );
    };
    if series_list.is_empty() || series_list.len() > 200 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "POST /api/v3/seasonpass requires 1 to 200 series entries",
        );
    }
    let monitor_mode = body
        .pointer("/monitoringOptions/monitor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut parsed_entries = Vec::with_capacity(series_list.len());
    let mut seen_ids = HashSet::with_capacity(series_list.len());
    for entry in series_list {
        let Some(sid) = entry.get("id").and_then(Value::as_u64).filter(|&v| v > 0) else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "each seasonpass series entry requires a positive integer 'id'",
            );
        };
        if !seen_ids.insert(sid) {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("duplicate series id {sid} in seasonpass request"),
            );
        }
        parsed_entries.push((sid, entry.clone()));
    }

    let mut updated = Vec::with_capacity(parsed_entries.len());
    for (sid, mut patch) in parsed_entries {
        if let Some(obj) = patch.as_object_mut() {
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
        if let Some(mode) = monitor_mode {
            if let Ok(item) = resolve_sonarr_series_catalog_item(&st, sid).await {
                if let Err(e) = st.control.tv_apply_monitoring(&item.id, mode).await {
                    if !e.is_module_unavailable() {
                        cache.invalidate_library_and_wanted().await;
                        return monarr_err_response(&e);
                    }
                }
            }
        }
    }
    cache.invalidate_library_and_wanted().await;
    Json(json!({
        "updated": updated.len(),
        "series": updated,
    }))
    .into_response()
}

fn validate_episode_file_metadata_text(
    raw: &str,
    label: &str,
    max_len: usize,
) -> std::result::Result<(), Response> {
    if raw.len() > max_len {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("episodefile '{label}' exceeds maximum length of {max_len}"),
        ));
    }
    if raw.chars().any(|c| c.is_control())
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains("..")
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("episodefile '{label}' contains forbidden path or control characters"),
        ));
    }
    Ok(())
}

fn validate_episode_file_update_payload(
    id: u64,
    patch: &Value,
    existing: &Value,
) -> std::result::Result<(), Response> {
    let Some(obj) = patch.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "episodefile update payload must be a JSON object",
        ));
    };
    if let Some(body_id) = obj.get("id").and_then(Value::as_u64) {
        if body_id != 0 && body_id != id {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("episodefile body id {body_id} does not match target id {id}"),
            ));
        }
    }
    for immutable in [
        "path",
        "relativePath",
        "originalFilePath",
        "size",
        "seriesId",
        "seasonNumber",
        "episodeIds",
        "mediaInfo",
    ] {
        if let Some(incoming) = obj.get(immutable) {
            if incoming.is_null() {
                continue;
            }
            if existing.get(immutable) != Some(incoming) {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("episodefile field '{immutable}' cannot be modified via PUT"),
                ));
            }
        }
    }
    if let Some(rg) = obj.get("releaseGroup").and_then(Value::as_str) {
        validate_episode_file_metadata_text(rg, "releaseGroup", 128)?;
    }
    if let Some(sn) = obj.get("sceneName").and_then(Value::as_str) {
        validate_episode_file_metadata_text(sn, "sceneName", 256)?;
    }
    if let Some(qval) = obj.get("quality") {
        if !qval.is_null() {
            let Some(qobj) = qval.as_object() else {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "episodefile 'quality' must be a JSON object",
                ));
            };
            if let Some(rev) = qobj.get("revision").and_then(Value::as_object) {
                for k in ["version", "real"] {
                    if let Some(n) = rev.get(k).and_then(Value::as_i64) {
                        if n < 0 {
                            return Err(json_err(
                                StatusCode::BAD_REQUEST,
                                format!("episodefile quality.revision.{k} must be non-negative"),
                            ));
                        }
                    }
                }
            }
            if let Some(inner) = qobj.get("quality") {
                let valid = inner.is_object()
                    && (inner.get("id").and_then(Value::as_u64).is_some()
                        || inner
                            .get("name")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty()));
                if !valid {
                    return Err(json_err(
                        StatusCode::BAD_REQUEST,
                        "episodefile 'quality.quality' must specify an id or name",
                    ));
                }
            }
        }
    }
    if let Some(langs) = obj.get("languages") {
        if !langs.is_null() {
            let Some(arr) = langs.as_array() else {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "episodefile 'languages' must be an array",
                ));
            };
            if arr.is_empty() {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "episodefile 'languages' must not be empty",
                ));
            }
        }
    }
    Ok(())
}

async fn episode_file_update(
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
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid episodefile id");
    }
    let existing = match st
        .control
        .sonarr_compat_episode_files(None, Some(vec![id]))
        .await
    {
        Ok(v) => match v.as_array().and_then(|a| a.first()).cloned() {
            Some(ef) => ef,
            None => {
                return json_err(StatusCode::NOT_FOUND, format!("episodefile {id} not found"));
            }
        },
        Err(e) => return monarr_err_response(&e),
    };
    if let Err(resp) = validate_episode_file_update_payload(id, &body, &existing) {
        return resp;
    }
    match st
        .control
        .sonarr_compat_episode_file_update_batch(vec![(id, body)])
        .await
    {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            let single = v.as_array().and_then(|a| a.first()).cloned().unwrap_or(v);
            Json(single).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn episode_file_bulk_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let items: Vec<(u64, Value)> = if let Some(arr) = body.as_array() {
        if arr.is_empty() || arr.len() > 200 {
            return json_err(
                StatusCode::BAD_REQUEST,
                "expected 1 to 200 episodefile entries",
            );
        }
        let mut seen = HashSet::with_capacity(arr.len());
        let mut out = Vec::with_capacity(arr.len());
        for row in arr {
            if !row.is_object() {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "every episodefile entry must be a JSON object",
                );
            }
            let Some(fid) = row.get("id").and_then(Value::as_u64).filter(|&n| n > 0) else {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "every episodefile entry requires a positive integer 'id'",
                );
            };
            if !seen.insert(fid) {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("duplicate episodefile id {fid}"),
                );
            }
            out.push((fid, row.clone()));
        }
        out
    } else if body.is_object() {
        let ids_arr = body
            .get("episodeFileIds")
            .or_else(|| body.get("ids"))
            .and_then(Value::as_array);
        let ids = match extract_bounded_distinct_u64_ids(ids_arr, 200, "episodeFileIds") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let mut clean_patch = body.clone();
        if let Some(obj) = clean_patch.as_object_mut() {
            obj.remove("episodeFileIds");
            obj.remove("ids");
        }
        ids.into_iter()
            .map(|fid| (fid, clean_patch.clone()))
            .collect()
    } else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "episodefile bulk/editor payload must be a JSON object or array",
        );
    };

    let all_ids: Vec<u64> = items.iter().map(|(fid, _)| *fid).collect();
    let existing_rows = match st
        .control
        .sonarr_compat_episode_files(None, Some(all_ids))
        .await
    {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let existing_map: HashMap<u64, &Value> = existing_rows
        .iter()
        .filter_map(|ef| ef.get("id").and_then(Value::as_u64).map(|id| (id, ef)))
        .collect();
    for (fid, patch) in &items {
        let Some(existing) = existing_map.get(fid) else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("episodefile {fid} not found"),
            );
        };
        if let Err(resp) = validate_episode_file_update_payload(*fid, patch, existing) {
            return resp;
        }
    }

    match st
        .control
        .sonarr_compat_episode_file_update_batch(items)
        .await
    {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            let arr = if v.is_array() { v } else { json!([v]) };
            Json(arr).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn episode_file_bulk_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids_arr = body
        .get("episodeFileIds")
        .or_else(|| body.get("ids"))
        .and_then(Value::as_array);
    let ids = match extract_bounded_distinct_u64_ids(ids_arr, 200, "episodeFileIds") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut deleted_ids = Vec::with_capacity(ids.len());
    for fid in ids {
        match st.control.sonarr_compat_episode_file_delete(fid).await {
            Ok(_) => deleted_ids.push(fid),
            Err(e) => {
                if !deleted_ids.is_empty() {
                    cache.invalidate_library_and_wanted().await;
                }
                return monarr_err_response(&e);
            }
        }
    }
    cache.invalidate_library_and_wanted().await;
    Json(json!({
        "deleted": deleted_ids.len(),
        "episodeFileIds": deleted_ids,
    }))
    .into_response()
}

async fn wanted_item_get(
    st: WebAppState,
    headers: HeaderMap,
    id: u64,
    q: ApiKeyQuery,
    cutoff: bool,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid episode id");
    }
    match st.control.sonarr_compat_wanted(cutoff, 5000).await {
        Ok(v) => {
            let records = v
                .get("records")
                .and_then(Value::as_array)
                .or_else(|| v.as_array());
            let found = records.and_then(|arr| {
                arr.iter()
                    .find(|ep| ep.get("id").and_then(Value::as_u64) == Some(id))
                    .cloned()
            });
            match found {
                Some(ep) => Json(ep).into_response(),
                None => json_err(
                    StatusCode::NOT_FOUND,
                    format!(
                        "wanted {} episode {id} not found",
                        if cutoff { "cutoff" } else { "missing" }
                    ),
                ),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn wanted_missing_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    wanted_item_get(st, headers, id, q, false).await
}

async fn wanted_cutoff_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    wanted_item_get(st, headers, id, q, true).await
}

async fn sonarr_calendar_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid calendar episode id");
    }
    match st
        .control
        .sonarr_compat_episodes(None, Some(vec![id]), None, false)
        .await
    {
        Ok(v) => match v.as_array().and_then(|a| a.first()).cloned() {
            Some(ep) => Json(ep).into_response(),
            None => json_err(
                StatusCode::NOT_FOUND,
                format!("calendar episode {id} not found"),
            ),
        },
        Err(e) => monarr_err_response(&e),
    }
}

async fn sonarr_calendar_ics(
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

    let dtstamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut ics = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Monarr//Sonarr Compat//EN\r\nCALSCALE:GREGORIAN\r\nX-WR-CALNAME:Monarr TV Schedule\r\n",
    );
    if let Some(items) = cal.get("items").and_then(Value::as_array) {
        for (idx, it) in items.iter().enumerate() {
            let kind = it.get("kind").and_then(Value::as_str);
            let event_type = it.get("event_type").and_then(Value::as_str);
            let is_tv = kind == Some("tv") || (kind.is_none() && event_type == Some("episode_air"));
            if !is_tv {
                continue;
            }
            let ep_id = it
                .get("episode_compat_id")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .unwrap_or(idx as u64 + 1);
            let series_title = it
                .get("series_title")
                .and_then(Value::as_str)
                .unwrap_or("Series");
            let ep_title = it.get("title").and_then(Value::as_str).unwrap_or("Episode");
            let season = it.get("season").and_then(Value::as_i64).unwrap_or(1);
            let episode = it.get("episode").and_then(Value::as_i64).unwrap_or(1);
            let summary = escape_ics_text(&format!(
                "{series_title} - {season}x{episode:02} - {ep_title}"
            ));
            let dtstart = it
                .get("air_date_utc")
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
                        .and_then(Value::as_str)
                        .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
                        .map(|d| format!("DTSTART;VALUE=DATE:{}", d.format("%Y%m%d")))
                })
                .unwrap_or_else(|| format!("DTSTART:{dtstamp}"));
            ics.push_str("BEGIN:VEVENT\r\n");
            ics.push_str(&format!("UID:monarr-sonarr-ep-{ep_id}@monarr\r\n"));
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

async fn parse_release_title(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ParseQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let raw_title = q
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            q.path.as_deref().and_then(|p| {
                Path::new(p.trim())
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
        });
    let Some(raw_title) = raw_title else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "GET /api/v3/parse requires non-empty 'title' or 'path'",
        );
    };

    let parsed = monarr_scoring::parse_release(&raw_title);
    let ep_nums: Vec<u32> = if !parsed.episodes.is_empty() {
        parsed.episodes.clone()
    } else if let Some(ep) = parsed.episode {
        vec![ep]
    } else {
        Vec::new()
    };
    let languages_json: Vec<Value> = if parsed.languages.is_empty() {
        vec![json!({ "id": 1, "name": "English" })]
    } else {
        parsed
            .languages
            .iter()
            .map(|l| json!({ "id": l.to_arr_id(), "name": l.arr_name() }))
            .collect()
    };
    let quality_json = if let Some(qm) = parsed.quality.as_ref() {
        json!({
            "quality": {
                "id": qm.quality.sonarr_id(),
                "name": qm.quality.title(),
                "source": format!("{:?}", qm.quality.source()).to_ascii_lowercase(),
                "resolution": qm.quality.resolution_px(),
            },
            "revision": {
                "version": qm.revision.version,
                "real": qm.revision.real,
                "isRepack": qm.revision.is_repack,
            }
        })
    } else {
        json!({
            "quality": {
                "id": 0,
                "name": parsed.quality_label,
                "source": format!("{:?}", parsed.source).to_ascii_lowercase(),
                "resolution": 0,
            },
            "revision": {
                "version": if parsed.is_proper || parsed.is_repack { 2 } else { 1 },
                "real": 0,
                "isRepack": parsed.is_repack,
            }
        })
    };

    let target_norm = normalize_match_title(&parsed.clean_title);
    let mut matched_series = Value::Null;
    let mut matched_episodes: Vec<Value> = Vec::new();
    if !target_norm.is_empty() {
        if let Ok(Value::Array(series_arr)) = st.control.sonarr_compat_series_list(None).await {
            if let Some(series) = series_arr.into_iter().find(|s| {
                s.get("title")
                    .and_then(Value::as_str)
                    .is_some_and(|t| normalize_match_title(t) == target_norm)
                    || s.get("sortTitle")
                        .and_then(Value::as_str)
                        .is_some_and(|t| normalize_match_title(t) == target_norm)
            }) {
                if let Some(sid) = series.get("id").and_then(Value::as_u64) {
                    if let Ok(Value::Array(eps)) = st
                        .control
                        .sonarr_compat_episodes(Some(sid), None, None, false)
                        .await
                    {
                        matched_episodes = eps
                            .into_iter()
                            .filter(|ep| {
                                if let Some(air_date) = parsed.air_date.as_deref() {
                                    if ep.get("airDate").and_then(Value::as_str) == Some(air_date) {
                                        return true;
                                    }
                                }
                                let s_match = parsed.season.is_some_and(|sn| {
                                    ep.get("seasonNumber").and_then(Value::as_u64)
                                        == Some(u64::from(sn))
                                });
                                if !s_match {
                                    return false;
                                }
                                if parsed.is_season_pack && ep_nums.is_empty() {
                                    return true;
                                }
                                ep.get("episodeNumber")
                                    .and_then(Value::as_u64)
                                    .is_some_and(|en| ep_nums.contains(&(en as u32)))
                            })
                            .collect();
                    }
                }
                matched_series = series;
            }
        }
    }

    Json(json!({
        "title": raw_title,
        "parsedEpisodeInfo": {
            "releaseTitle": parsed.raw_title,
            "seriesTitle": parsed.clean_title,
            "seasonNumber": parsed.season.unwrap_or(0),
            "episodeNumbers": ep_nums,
            "absoluteEpisodeNumbers": parsed.absolute_episodes,
            "airDate": parsed.air_date,
            "fullSeason": parsed.is_season_pack,
            "isPartialSeason": false,
            "isMultiSeason": false,
            "isAbsoluteNumbering": !parsed.absolute_episodes.is_empty(),
            "isDaily": parsed.air_date.is_some(),
            "quality": quality_json,
            "languages": languages_json,
            "releaseGroup": parsed.release_group,
            "isProper": parsed.is_proper,
            "isRepack": parsed.is_repack,
        },
        "series": matched_series,
        "episodes": matched_episodes,
        "languages": languages_json,
        "customFormats": [],
    }))
    .into_response()
}

async fn compute_rename_preview_for_series(
    st: &WebAppState,
    series_id: u64,
) -> std::result::Result<Vec<Value>, Response> {
    let matched_item = resolve_sonarr_series_catalog_item(st, series_id).await?;
    let preview = st
        .control
        .rename_preview(&matched_item.id)
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let compat_files = st
        .control
        .sonarr_compat_episode_files(Some(series_id), None)
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let compat_episodes = st
        .control
        .sonarr_compat_episodes(Some(series_id), None, None, false)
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
        let matched_file = compat_files
            .iter()
            .find(|f| f.get("path").and_then(Value::as_str) == Some(existing));
        let file_compat_id = matched_file
            .and_then(|f| f.get("id").and_then(Value::as_u64))
            .unwrap_or(1);
        let mut ep_numbers: Vec<i64> = compat_episodes
            .iter()
            .filter(|ep| {
                file_compat_id > 0
                    && ep.get("episodeFileId").and_then(Value::as_u64) == Some(file_compat_id)
            })
            .filter_map(|ep| ep.get("episodeNumber").and_then(Value::as_i64))
            .collect();
        ep_numbers.sort_unstable();
        let season_number = matched_file
            .and_then(|f| f.get("seasonNumber").and_then(Value::as_i64))
            .or_else(|| {
                compat_episodes
                    .iter()
                    .find(|ep| {
                        file_compat_id > 0
                            && ep.get("episodeFileId").and_then(Value::as_u64)
                                == Some(file_compat_id)
                    })
                    .and_then(|ep| ep.get("seasonNumber").and_then(Value::as_i64))
            })
            .unwrap_or(1);
        out.push(json!({
            "seriesId": series_id,
            "seasonNumber": season_number,
            "episodeNumbers": ep_numbers,
            "episodeFileId": file_compat_id,
            "existingPath": existing,
            "newPath": new_path,
        }));
    }
    Ok(out)
}

async fn rename_preview_bulk(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<RenameBulkQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids = match parse_csv_u64(q.series_ids.as_deref()) {
        Ok(Some(v)) if !v.is_empty() && v.len() <= 50 => v,
        Ok(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "GET /api/v3/rename/bulk requires 1 to 50 comma-separated 'seriesIds'",
            );
        }
        Err(resp) => return resp,
    };
    let mut seen = HashSet::with_capacity(ids.len());
    let mut out = Vec::new();
    for sid in ids {
        if sid == 0 || !seen.insert(sid) {
            continue;
        }
        match compute_rename_preview_for_series(&st, sid).await {
            Ok(items) => out.extend(items),
            Err(resp) => return resp,
        }
    }
    Json(Value::Array(out)).into_response()
}

async fn queue_grab_bulk(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(ids) = arr_compat::queue_delete_ids(&body) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "expected 1 to 200 distinct positive queue IDs",
        );
    };
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let queue = match st.control.sonarr_compat_queue().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let records = queue
        .get("records")
        .unwrap_or(&queue)
        .as_array()
        .cloned()
        .unwrap_or_default();

    let mut targets: Vec<(u64, Option<String>)> = Vec::with_capacity(ids.len());
    for &id in &ids {
        let mut matching = records
            .iter()
            .filter(|row| row.get("id").and_then(Value::as_u64) == Some(id));
        let Some(first) = matching.next() else {
            return json_err(StatusCode::NOT_FOUND, format!("queue item {id} not found"));
        };
        if matching.next().is_some() {
            return json_err(StatusCode::CONFLICT, format!("queue ID {id} is ambiguous"));
        }
        let hash = first
            .get("downloadId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        targets.push((id, hash));
    }

    let mut grabbed = Vec::with_capacity(targets.len());
    for (id, hash) in targets {
        if let Some(h) = hash {
            match st
                .control
                .control_transfer(&h, TransferAction::Resume, DeletePolicy::TorrentOnly)
                .await
            {
                Ok(()) => grabbed.push(json!({ "id": id, "downloadId": h, "grabbed": true })),
                Err(e) if e.is_module_unavailable() => {
                    grabbed.push(json!({ "id": id, "downloadId": h, "grabbed": false }));
                }
                Err(e) => {
                    cache.invalidate_transfers().await;
                    return monarr_err_response(&e);
                }
            }
        } else {
            grabbed.push(json!({ "id": id, "grabbed": false }));
        }
    }
    cache.invalidate_transfers().await;
    Json(json!({
        "grabbed": grabbed.len(),
        "ids": ids,
        "results": grabbed,
    }))
    .into_response()
}

async fn history_mark_failed(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid history id");
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let history = match st.control.sonarr_compat_history(5000).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let records = history
        .get("records")
        .and_then(Value::as_array)
        .or_else(|| history.as_array());
    let Some(record) = records.and_then(|arr| {
        arr.iter()
            .find(|r| r.get("id").and_then(Value::as_u64) == Some(id))
    }) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("history record {id} not found"),
        );
    };
    let Some(download_id) = record
        .get("downloadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("history record {id} has no downloadId to mark failed"),
        );
    };
    match st
        .control
        .blocklist_transfer(download_id, "Marked failed via Sonarr v3 history/failed")
        .await
    {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(json!({
                "id": id,
                "downloadId": download_id,
                "markedFailed": true,
                "blocklist": v,
            }))
            .into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn validate_quality_definition_bounds(body: &Value) -> std::result::Result<(), Response> {
    let min_size = body
        .get("minSize")
        .or_else(|| body.get("min_size"))
        .and_then(Value::as_f64);
    let max_size = body
        .get("maxSize")
        .or_else(|| body.get("max_size"))
        .and_then(Value::as_f64);
    let pref_size = body
        .get("preferredSize")
        .or_else(|| body.get("preferred_size"))
        .and_then(Value::as_f64);

    for (name, val) in [
        ("minSize", min_size),
        ("maxSize", max_size),
        ("preferredSize", pref_size),
    ] {
        if let Some(v) = val {
            if !v.is_finite() || !(0.0..=2000.0).contains(&v) {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("quality definition '{name}' must be a finite number within 0..=2000"),
                ));
            }
        }
    }
    if let (Some(min_v), Some(max_v)) = (min_size, max_size) {
        if max_v > 0.0 && min_v > max_v {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "quality definition 'minSize' cannot exceed 'maxSize'",
            ));
        }
    }
    if let Some(pref_v) = pref_size {
        if let Some(min_v) = min_size {
            if pref_v < min_v {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "quality definition 'preferredSize' cannot be less than 'minSize'",
                ));
            }
        }
        if let Some(max_v) = max_size {
            if max_v > 0.0 && pref_v > max_v {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "quality definition 'preferredSize' cannot exceed 'maxSize'",
                ));
            }
        }
    }
    Ok(())
}

async fn quality_definition_limits(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st
        .control
        .arr_compat_quality_definitions(MediaKind::Tv)
        .await
    {
        Ok(v) => {
            let found = v.as_array().and_then(|arr| {
                arr.iter()
                    .find(|qd| {
                        qd.get("id").and_then(Value::as_u64) == Some(id)
                            || qd.pointer("/quality/id").and_then(Value::as_u64) == Some(id)
                    })
                    .cloned()
            });
            match found {
                Some(qd) => Json(qd).into_response(),
                None => json_err(
                    StatusCode::NOT_FOUND,
                    format!("qualitydefinition {id} not found"),
                ),
            }
        }
        Err(e) => monarr_err_response(&e),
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid qualitydefinition id");
    }
    if let Err(resp) = validate_quality_definition_bounds(&body) {
        return resp;
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
        obj.insert("kind".to_string(), json!("tv"));
    }
    match st.control.quality_definition_upsert(body).await {
        Ok(v) => {
            cache.invalidate_arr_compat().await;
            Json(v).into_response()
        }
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(items) = body.as_array() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "PUT /api/v3/qualitydefinition/update expects a JSON array",
        );
    };
    if items.is_empty() || items.len() > 100 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "expected 1 to 100 quality definitions",
        );
    }
    let mut prepared = Vec::with_capacity(items.len());
    for item in items {
        if let Err(resp) = validate_quality_definition_bounds(item) {
            return resp;
        }
        let has_id = item
            .get("id")
            .and_then(Value::as_u64)
            .or_else(|| item.pointer("/quality/id").and_then(Value::as_u64))
            .is_some_and(|v| v > 0);
        if !has_id {
            return json_err(
                StatusCode::BAD_REQUEST,
                "every quality definition requires a positive 'id' or 'quality.id'",
            );
        }
        let mut cloned = item.clone();
        if let Some(obj) = cloned.as_object_mut() {
            obj.insert("kind".to_string(), json!("tv"));
        }
        prepared.push(cloned);
    }
    let mut updated = Vec::with_capacity(prepared.len());
    for item in prepared {
        match st.control.quality_definition_upsert(item).await {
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

async fn quality_profile_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cfs = load_parsed_cfs(&st, MediaKind::Tv).await;
    let cf_refs: Vec<(u64, &monarr_scoring::CustomFormat)> =
        cfs.iter().map(|(cid, cf)| (*cid, cf)).collect();
    let template = json!({
        "id": 0,
        "name": "",
        "upgradeAllowed": false,
        "cutoff": 0,
        "items": [],
        "minFormatScore": 0,
        "cutoffFormatScore": 0,
        "formatItems": [],
    });
    let mut norm = arr_compat::normalize_quality_profile_v3(&template, 0, MediaKind::Tv, &cf_refs);
    if let Some(obj) = norm.as_object_mut() {
        obj.insert("id".to_string(), json!(0));
        obj.insert("name".to_string(), json!(""));
    }
    Json(norm).into_response()
}

async fn custom_format_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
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
            "name": "Quality Modifier",
            "implementation": "QualityModifierSpecification",
            "implementationName": "Quality Modifier",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Quality Modifier", "type": "select", "value": 0 }]
        },
        {
            "name": "Language",
            "implementation": "LanguageSpecification",
            "implementationName": "Language",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Language", "type": "select", "value": 1 }]
        },
        {
            "name": "Indexer Flag",
            "implementation": "IndexerFlagSpecification",
            "implementationName": "Indexer Flag",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Flag", "type": "select", "value": 1 }]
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
        }
    ]))
    .into_response()
}

async fn custom_format_bulk_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids = match extract_bounded_distinct_u64_ids(
        body.get("ids").and_then(Value::as_array),
        200,
        "customformat ids",
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let include_when_renaming = body
        .get("includeCustomFormatWhenRenaming")
        .or_else(|| body.get("include_when_renaming"))
        .and_then(Value::as_bool);
    let existing_rows = match st.control.custom_formats_list(Some(MediaKind::Tv)).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };

    let mut targets: Vec<(u64, Value)> = Vec::with_capacity(ids.len());
    for cid in ids {
        let Some(matched) = existing_rows.iter().enumerate().find_map(|(idx, r)| {
            let rid = r.get("id").and_then(Value::as_str)?;
            let compat_id = rid
                .rsplit(':')
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(idx as u64 + 1);
            if compat_id == cid || rid == cid.to_string() {
                Some(r.clone())
            } else {
                None
            }
        }) else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("customformat {cid} not found"),
            );
        };
        targets.push((cid, matched));
    }

    let mut updated = Vec::with_capacity(targets.len());
    for (cid, mut row) in targets {
        if let Some(obj) = row.as_object_mut() {
            obj.insert("kind".to_string(), json!("tv"));
            if let Some(flag) = include_when_renaming {
                obj.insert("include_when_renaming".to_string(), json!(flag));
                obj.insert("includeCustomFormatWhenRenaming".to_string(), json!(flag));
            }
        }
        match st.control.custom_format_upsert(row).await {
            Ok(v) => updated.push(normalize_custom_format_dto(&v, cid, MediaKind::Tv)),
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids = match extract_bounded_distinct_u64_ids(
        body.get("ids").and_then(Value::as_array),
        200,
        "customformat ids",
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut resolved_ids = Vec::with_capacity(ids.len());
    for cid in &ids {
        match resolve_custom_format_id(&st, MediaKind::Tv, *cid).await {
            Ok(rid) => resolved_ids.push((*cid, rid)),
            Err(resp) => return resp,
        }
    }
    let mut deleted_ids = Vec::with_capacity(resolved_ids.len());
    for (cid, rid) in resolved_ids {
        match st.control.delete_custom_format(&rid).await {
            Ok(_) => deleted_ids.push(cid),
            Err(e) => {
                if !deleted_ids.is_empty() {
                    cache.invalidate_arr_compat().await;
                }
                return monarr_err_response(&e);
            }
        }
    }
    cache.invalidate_arr_compat().await;
    Json(json!({ "deleted": deleted_ids.len(), "ids": deleted_ids })).into_response()
}

async fn delay_profile_reorder(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<DelayReorderQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid delayprofile id");
    }
    let rows = match st.control.delay_profiles_list(Some(MediaKind::Tv)).await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let mut entries: Vec<(u64, String, Value)> = rows
        .iter()
        .enumerate()
        .map(|(idx, r)| {
            let mapped = delay_profile_row_to_sonarr(idx, r);
            let cid = mapped
                .get("id")
                .and_then(Value::as_u64)
                .unwrap_or(idx as u64 + 1);
            let raw_id = r
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| cid.to_string());
            (cid, raw_id, r.clone())
        })
        .collect();
    entries.sort_by_key(|(_, _, r)| {
        r.get("order_index")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX)
    });

    let Some(target_pos) = entries.iter().position(|(cid, _, _)| *cid == id) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("delayprofile {id} not found"),
        );
    };
    let target = entries.remove(target_pos);
    let after = q.after.or(q.after_id);
    match after {
        None | Some(0) => entries.insert(0, target),
        Some(after_id) => {
            let Some(after_pos) = entries.iter().position(|(cid, _, _)| *cid == after_id) else {
                return json_err(
                    StatusCode::NOT_FOUND,
                    format!("delayprofile {after_id} not found"),
                );
            };
            entries.insert(after_pos + 1, target);
        }
    }

    let mut out = Vec::with_capacity(entries.len());
    for (idx, (_, raw_id, row)) in entries.into_iter().enumerate() {
        let new_order = (idx as i64) + 1;
        let pj = row
            .get("profile_json")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let req = json!({
            "id": raw_id,
            "kind": "tv",
            "name": row.get("name").and_then(Value::as_str).unwrap_or("Delay Profile"),
            "order_index": new_order,
            "profile_json": pj,
        });
        match st.control.upsert_delay_profile(req).await {
            Ok(v) => out.push(delay_profile_row_to_sonarr(idx, &v)),
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(Value::Array(out)).into_response()
}

fn canonical_sonarr_languages() -> Vec<Value> {
    let mut out = Vec::new();
    for arr_id in -2..=51 {
        let lang = monarr_scoring::Language::from_arr_id(arr_id);
        if lang.to_arr_id() != arr_id {
            continue;
        }
        let name = lang.arr_name();
        out.push(json!({
            "id": arr_id,
            "name": name,
            "nameLower": name.to_ascii_lowercase(),
        }));
    }
    out
}

async fn languages_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(Value::Array(canonical_sonarr_languages())).into_response()
}

async fn language_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i32>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let lang = monarr_scoring::Language::from_arr_id(id);
    if lang.to_arr_id() != id {
        return json_err(StatusCode::NOT_FOUND, format!("language {id} not found"));
    }
    let name = lang.arr_name();
    Json(json!({
        "id": id,
        "name": name,
        "nameLower": name.to_ascii_lowercase(),
    }))
    .into_response()
}

async fn language_profile_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match collect_sonarr_language_profiles(&st).await {
        Ok(items) => match items
            .into_iter()
            .find(|p| p.get("id").and_then(Value::as_u64) == Some(id))
        {
            Some(p) => Json(p).into_response(),
            None => json_err(
                StatusCode::NOT_FOUND,
                format!("languageprofile {id} not found"),
            ),
        },
        Err(resp) => resp,
    }
}

async fn language_profile_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let langs: Vec<Value> = canonical_sonarr_languages()
        .into_iter()
        .filter(|l| l.get("id").and_then(Value::as_i64).is_some_and(|i| i > 0))
        .map(|l| {
            let is_en = l.get("id").and_then(Value::as_i64) == Some(1);
            json!({
                "language": { "id": l["id"], "name": l["name"] },
                "allowed": is_en,
            })
        })
        .collect();
    Json(json!({
        "id": 0,
        "name": "",
        "upgradeAllowed": false,
        "cutoff": { "id": 1, "name": "English" },
        "languages": langs,
    }))
    .into_response()
}

fn tag_ids_from_row(row: &Value) -> Vec<u64> {
    row.get("tags")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default()
}

async fn build_tag_details(st: &WebAppState) -> std::result::Result<Vec<Value>, Response> {
    let raw_tags = st
        .control
        .arr_compat_tags("sonarr")
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let tags = raw_tags.as_array().cloned().unwrap_or_default();

    let series_rows = st
        .control
        .sonarr_compat_series_list(None)
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let delay_rows = st
        .control
        .delay_profiles_list(Some(MediaKind::Tv))
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let release_rows = st
        .control
        .release_profiles_list(Some(MediaKind::Tv))
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let import_rows = st
        .control
        .list_import_lists(Some(MediaKind::Tv))
        .await
        .ok()
        .and_then(|v| {
            v.get("items")
                .and_then(Value::as_array)
                .or_else(|| v.as_array())
                .cloned()
        })
        .unwrap_or_default();

    let mut out = Vec::with_capacity(tags.len());
    for tag in tags {
        let Some(tid) = tag.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let label = tag
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let series_ids: Vec<u64> = series_rows
            .iter()
            .filter(|s| tag_ids_from_row(s).contains(&tid))
            .filter_map(|s| s.get("id").and_then(Value::as_u64))
            .collect();
        let delay_ids: Vec<u64> = delay_rows
            .iter()
            .enumerate()
            .map(|(i, r)| delay_profile_row_to_sonarr(i, r))
            .filter(|d| tag_ids_from_row(d).contains(&tid))
            .filter_map(|d| d.get("id").and_then(Value::as_u64))
            .collect();
        let restriction_ids: Vec<u64> = release_rows
            .iter()
            .enumerate()
            .map(|(i, r)| release_profile_row_to_sonarr(i, r))
            .filter(|r| tag_ids_from_row(r).contains(&tid))
            .filter_map(|r| r.get("id").and_then(Value::as_u64))
            .collect();
        let import_ids: Vec<u64> = import_rows
            .iter()
            .enumerate()
            .map(|(i, r)| import_list_row_to_sonarr(i, r))
            .filter(|l| tag_ids_from_row(l).contains(&tid))
            .filter_map(|l| l.get("id").and_then(Value::as_u64))
            .collect();
        out.push(json!({
            "id": tid,
            "label": label,
            "delayProfileIds": delay_ids,
            "importListIds": import_ids,
            "notificationIds": [],
            "restrictionIds": restriction_ids,
            "indexerIds": [],
            "downloadClientIds": [],
            "autoTagIds": [],
            "seriesIds": series_ids,
        }));
    }
    Ok(out)
}

async fn tags_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.arr_compat_tags("sonarr").await {
        Ok(v) => {
            let found = v.as_array().and_then(|arr| {
                arr.iter()
                    .find(|t| t.get("id").and_then(Value::as_u64) == Some(id))
                    .cloned()
            });
            match found {
                Some(t) => Json(t).into_response(),
                None => json_err(StatusCode::NOT_FOUND, format!("tag {id} not found")),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn tags_detail_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match build_tag_details(&st).await {
        Ok(details) => {
            let found = details
                .into_iter()
                .find(|t| t.get("id").and_then(Value::as_u64) == Some(id));
            match found {
                Some(t) => Json(t).into_response(),
                None => json_err(StatusCode::NOT_FOUND, format!("tag {id} not found")),
            }
        }
        Err(resp) => resp,
    }
}

async fn root_folder_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match st.control.sonarr_compat_root_folders().await {
        Ok(v) => {
            let found = v.as_array().and_then(|arr| {
                arr.iter()
                    .find(|f| f.get("id").and_then(Value::as_u64) == Some(id))
                    .cloned()
            });
            match found {
                Some(f) => Json(f).into_response(),
                None => json_err(StatusCode::NOT_FOUND, format!("rootfolder {id} not found")),
            }
        }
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
    for ptr in ["/storage/media_roots", "/storage/download_roots"] {
        if let Some(arr) = cfg_val.pointer(ptr).and_then(Value::as_array) {
            for p in arr.iter().filter_map(Value::as_str) {
                let t = p.trim();
                if !t.is_empty() {
                    let c = canonicalize_if_possible_or_ancestor(Path::new(t));
                    if !is_forbidden_root_folder_path(&c, data_dir.as_deref()) {
                        allowed.push(c);
                    }
                }
            }
        }
    }
    if let Some(tv_root) = cfg_val
        .pointer("/media/tv_root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let c = canonicalize_if_possible_or_ancestor(Path::new(tv_root));
        if !is_forbidden_root_folder_path(&c, data_dir.as_deref()) {
            allowed.push(c);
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
    let raw_path = body.get("path").and_then(Value::as_str).unwrap_or_default();
    let clean_path = match validate_canonical_abs_path(raw_path, "rootfolder path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_root_folder_confined(&clean_path, &cfg_val) {
        return resp;
    }

    let existing_folders = match st.control.sonarr_compat_root_folders().await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "rootfolder snapshot is malformed (expected JSON array)",
            );
        }
        Err(e) => return monarr_err_response(&e),
    };
    if existing_folders.iter().any(|f| {
        f.get("path")
            .and_then(Value::as_str)
            .map(|p| p.trim_end_matches('/'))
            == Some(clean_path.as_str())
    }) {
        return json_err(
            StatusCode::CONFLICT,
            format!("rootfolder '{clean_path}' already exists"),
        );
    }
    let mut media_roots = match read_config_string_array_field(&cfg_val, "/storage/media_roots") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if media_roots
        .iter()
        .any(|p| p.trim_end_matches('/') == clean_path)
    {
        return json_err(
            StatusCode::CONFLICT,
            format!("rootfolder '{clean_path}' already configured"),
        );
    }
    media_roots.push(clean_path.clone());
    if let Err(e) = st
        .control
        .patch_config(json!({ "storage": { "media_roots": media_roots } }))
        .await
    {
        return monarr_err_response(&e);
    }
    cache.invalidate_arr_compat().await;

    let refreshed = match st.control.sonarr_compat_root_folders().await {
        Ok(Value::Array(arr)) => arr,
        _ => return readback_unconfirmed_err(),
    };
    match refreshed.into_iter().find(|f| {
        f.get("path")
            .and_then(Value::as_str)
            .map(|p| p.trim_end_matches('/'))
            == Some(clean_path.as_str())
    }) {
        Some(created) => (StatusCode::CREATED, Json(created)).into_response(),
        None => readback_unconfirmed_err(),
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
    let folders = match st.control.sonarr_compat_root_folders().await {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "rootfolder snapshot is malformed (expected JSON array)",
            );
        }
        Err(e) => return monarr_err_response(&e),
    };
    let Some(target) = folders
        .iter()
        .find(|f| f.get("id").and_then(Value::as_u64) == Some(id))
    else {
        return json_err(StatusCode::NOT_FOUND, format!("rootfolder {id} not found"));
    };
    if folders.len() <= 1 {
        return json_err(
            StatusCode::CONFLICT,
            "cannot remove the last configured rootfolder",
        );
    }
    let target_path = target
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim_end_matches('/');

    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let tv_root = cfg_val
        .pointer("/media/tv_root")
        .and_then(Value::as_str)
        .map(|s| s.trim_end_matches('/'));
    if tv_root == Some(target_path) {
        return json_err(
            StatusCode::CONFLICT,
            "cannot remove primary media.tv_root via rootfolder delete",
        );
    }
    let media_roots = match read_config_string_array_field(&cfg_val, "/storage/media_roots") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let remaining: Vec<String> = media_roots
        .iter()
        .filter(|p| p.trim_end_matches('/') != target_path)
        .cloned()
        .collect();
    if remaining.len() == media_roots.len() {
        return json_err(
            StatusCode::CONFLICT,
            format!("rootfolder {id} ('{target_path}') is not removable from storage.media_roots"),
        );
    }
    if let Err(e) = st
        .control
        .patch_config(json!({ "storage": { "media_roots": remaining } }))
        .await
    {
        return monarr_err_response(&e);
    }
    cache.invalidate_arr_compat().await;
    Json(json!({ "deleted": true, "id": id, "path": target_path })).into_response()
}

fn collect_remote_path_mappings(cfg_val: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let mut next_id = 1u64;
    let mut push_from_client = |client_val: &Value| {
        let host = client_val
            .get("url")
            .and_then(Value::as_str)
            .and_then(|u| url::Url::parse(u.trim()).ok())
            .and_then(|u| u.host_str().map(ToOwned::to_owned))
            .unwrap_or_else(|| "127.0.0.1".to_string());
        if let Some(mappings) = client_val.get("path_mappings").and_then(Value::as_array) {
            for m in mappings {
                let remote = m
                    .get("remote_prefix")
                    .or_else(|| m.get("remotePath"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let local = m
                    .get("local_prefix")
                    .or_else(|| m.get("localPath"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if remote.is_empty() && local.is_empty() {
                    continue;
                }
                out.push(json!({
                    "id": next_id,
                    "host": host,
                    "remotePath": remote,
                    "localPath": local,
                }));
                next_id += 1;
            }
        }
    };

    if let Some(qb) = cfg_val.pointer("/clients/qbittorrent") {
        if qb.is_object() {
            push_from_client(qb);
        }
    }
    for ptr in [
        "/clients/qbittorrent_instances",
        "/clients/transmission_instances",
    ] {
        if let Some(arr) = cfg_val.pointer(ptr).and_then(Value::as_array) {
            for inst in arr {
                push_from_client(inst);
            }
        }
    }
    out
}

async fn remote_path_mappings_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    Json(Value::Array(collect_remote_path_mappings(&cfg_val))).into_response()
}

async fn remote_path_mapping_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let found = collect_remote_path_mappings(&cfg_val)
        .into_iter()
        .find(|m| m.get("id").and_then(Value::as_u64) == Some(id));
    match found {
        Some(m) => Json(m).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("remotepathmapping {id} not found"),
        ),
    }
}

fn notification_channel_to_sonarr(idx: usize, ch: &Value) -> Value {
    let raw_id = ch.get("id").and_then(Value::as_str).unwrap_or_default();
    let numeric_id = if raw_id.is_empty() {
        (idx as u64) + 1
    } else {
        deterministic_sonarr_id(raw_id, idx as u64 + 1)
    };
    let name = ch
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Notification");
    let kind = ch.get("kind").and_then(Value::as_str).unwrap_or("webhook");
    let enabled = ch.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let raw_target = ch.get("target").and_then(Value::as_str).unwrap_or("");
    let safe_target =
        if raw_target.trim().starts_with("http://") || raw_target.trim().starts_with("https://") {
            redact_url_secrets(raw_target.trim())
        } else {
            redact_audit_detail(raw_target.trim())
        };
    let mut fields = vec![
        json!({ "name": "url", "value": safe_target }),
        json!({ "name": "channelType", "value": kind }),
    ];
    let has_secret = ch
        .get("webhook_secret")
        .or_else(|| ch.get("secret"))
        .or_else(|| ch.get("has_secret"))
        .is_some_and(|v| {
            v.as_bool() == Some(true) || v.as_str().is_some_and(|s| !s.trim().is_empty())
        });
    if has_secret {
        fields.push(json!({ "name": "webhookSecret", "value": "[REDACTED]" }));
    }
    let events: Vec<String> = ch
        .get("events")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let event_enabled = |needle: &str| {
        enabled && (events.is_empty() || events.iter().any(|e| e == needle || e == "*"))
    };
    let mut item = json!({
        "id": numeric_id,
        "monarrId": raw_id,
        "name": name,
        "fields": fields,
        "implementationName": kind,
        "implementation": if kind.eq_ignore_ascii_case("webhook") { "Webhook" } else { kind },
        "configContract": "WebhookSettings",
        "onGrab": event_enabled("grab"),
        "onDownload": event_enabled("import"),
        "onUpgrade": event_enabled("upgrade"),
        "onRename": false,
        "onSeriesDelete": event_enabled("delete"),
        "onEpisodeFileDelete": event_enabled("delete"),
        "onHealthIssue": event_enabled("health"),
        "supportsOnGrab": true,
        "supportsOnDownload": true,
        "supportsOnUpgrade": true,
        "supportsOnSeriesDelete": true,
        "supportsOnEpisodeFileDelete": true,
        "supportsOnHealthIssue": true,
        "tags": [],
    });
    scrub_arr_field_secrets(&mut item);
    item
}

async fn collect_sonarr_notifications_raw(
    st: &WebAppState,
) -> std::result::Result<Vec<(u64, Option<String>, Value)>, Response> {
    let mut out: Vec<(u64, Option<String>, Value)> = Vec::new();
    let mut seen_names = HashSet::new();

    match st.control.notification_list_channels().await {
        Ok(v) => {
            let channels = v
                .get("channels")
                .and_then(Value::as_array)
                .or_else(|| v.as_array())
                .cloned()
                .unwrap_or_default();
            for (idx, ch) in channels.iter().enumerate() {
                let dto = notification_channel_to_sonarr(idx, ch);
                let cid = dto
                    .get("id")
                    .and_then(Value::as_u64)
                    .unwrap_or(idx as u64 + 1);
                let raw_id = ch
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                if let Some(name) = ch.get("name").and_then(Value::as_str) {
                    seen_names.insert(name.to_ascii_lowercase());
                }
                out.push((cid, raw_id, dto));
            }
        }
        Err(e) if e.is_module_unavailable() => {}
        Err(e) => return Err(monarr_err_response(&e)),
    }

    let cfg_val = match read_config_object(st).await {
        Ok(v) => v,
        Err(resp) => return Err(resp),
    };
    let cfg_channels = read_config_array_field(&cfg_val, "/arr/notifications/channels")?;
    for ch in &cfg_channels {
        let name_key = ch
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !name_key.is_empty() && seen_names.contains(&name_key) {
            continue;
        }
        let idx = out.len();
        let mut dto = notification_channel_to_sonarr(idx, ch);
        let cid = (idx as u64) + 1;
        if let Some(obj) = dto.as_object_mut() {
            obj.insert("id".to_string(), json!(cid));
        }
        out.push((cid, None, dto));
    }
    Ok(out)
}

async fn collect_sonarr_notifications(
    st: &WebAppState,
) -> std::result::Result<Vec<Value>, Response> {
    Ok(collect_sonarr_notifications_raw(st)
        .await?
        .into_iter()
        .map(|(_, _, dto)| dto)
        .collect())
}

fn sonarr_field_str<'a>(body: &'a Value, names: &[&str]) -> Option<&'a str> {
    for name in names {
        if let Some(s) = body
            .get(*name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s);
        }
    }
    let fields = body.get("fields").and_then(Value::as_array)?;
    for f in fields {
        let fname = f.get("name").and_then(Value::as_str).unwrap_or_default();
        if names.iter().any(|n| fname.eq_ignore_ascii_case(n)) {
            if let Some(s) = f
                .get("value")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s);
            }
        }
    }
    None
}

fn sonarr_notification_body_to_upsert(
    body: &Value,
    id_override: Option<String>,
) -> std::result::Result<Value, Response> {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "notification requires non-empty 'name'",
            )
        })?;
    let target = sonarr_field_str(body, &["url", "target", "webhookUrl", "webhook_url"])
        .ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "notification requires a non-empty 'url' or 'target' field",
            )
        })?;
    let kind = sonarr_field_str(body, &["channelType", "kind"])
        .or_else(|| body.get("implementation").and_then(Value::as_str))
        .unwrap_or("webhook")
        .to_ascii_lowercase();
    let mut events = Vec::new();
    if body.get("onGrab").and_then(Value::as_bool).unwrap_or(false) {
        events.push("grab");
    }
    if body
        .get("onDownload")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        events.push("import");
    }
    if body
        .get("onUpgrade")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        events.push("upgrade");
    }
    if body
        .get("onHealthIssue")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        events.push("health");
    }
    if body
        .get("onSeriesDelete")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || body
            .get("onEpisodeFileDelete")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        events.push("delete");
    }
    let enabled = body
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(!events.is_empty());
    let secret = sonarr_field_str(body, &["webhookSecret", "secret", "password"])
        .filter(|s| *s != "[REDACTED]");

    let mut req = json!({
        "name": name,
        "kind": kind,
        "target": target,
        "enabled": enabled,
        "events": events,
    });
    if let Some(rid) = id_override {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("id".to_string(), json!(rid));
        }
    }
    if let Some(sec) = secret {
        if let Some(obj) = req.as_object_mut() {
            obj.insert("secret".to_string(), json!(sec));
        }
    }
    Ok(req)
}

async fn notification_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match collect_sonarr_notifications_raw(&st).await {
        Ok(items) => match items.into_iter().find(|(cid, _, _)| *cid == id) {
            Some((_, _, mut dto)) => {
                scrub_arr_field_secrets(&mut dto);
                Json(dto).into_response()
            }
            None => json_err(
                StatusCode::NOT_FOUND,
                format!("notification {id} not found"),
            ),
        },
        Err(resp) => resp,
    }
}

async fn notification_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    let req = match sonarr_notification_body_to_upsert(&body, None) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match st.control.notification_upsert_channel(req).await {
        Ok(v) => {
            let mut dto = notification_channel_to_sonarr(0, &v);
            scrub_arr_field_secrets(&mut dto);
            (StatusCode::CREATED, Json(dto)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn notification_update(
    State(st): State<WebAppState>,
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
    let items = match collect_sonarr_notifications_raw(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some((_, raw_id, _)) = items.into_iter().find(|(cid, _, _)| *cid == id) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("notification {id} not found"),
        );
    };
    let Some(resolved) = raw_id else {
        return json_err(
            StatusCode::CONFLICT,
            format!("notification {id} is defined in static config and cannot be mutated here"),
        );
    };
    let req = match sonarr_notification_body_to_upsert(&body, Some(resolved)) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match st.control.notification_upsert_channel(req).await {
        Ok(v) => {
            let mut dto = notification_channel_to_sonarr(0, &v);
            scrub_arr_field_secrets(&mut dto);
            Json(dto).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn notification_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    let items = match collect_sonarr_notifications_raw(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some((_, raw_id, _)) = items.into_iter().find(|(cid, _, _)| *cid == id) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("notification {id} not found"),
        );
    };
    let Some(resolved) = raw_id else {
        return json_err(
            StatusCode::CONFLICT,
            format!("notification {id} is defined in static config and cannot be deleted here"),
        );
    };
    match st.control.notification_delete_channel(&resolved).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn notification_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "implementation": "Webhook",
            "implementationName": "Webhook",
            "configContract": "WebhookSettings",
            "fields": [
                { "name": "url", "label": "URL", "type": "textbox", "value": "" },
                { "name": "channelType", "label": "Channel Type", "type": "select", "value": "webhook" },
                { "name": "webhookSecret", "label": "Webhook Secret", "type": "password", "value": "" }
            ],
            "supportsOnGrab": true,
            "supportsOnDownload": true,
            "supportsOnUpgrade": true,
            "supportsOnSeriesDelete": true,
            "supportsOnEpisodeFileDelete": true,
            "supportsOnHealthIssue": true
        },
        {
            "implementation": "Discord",
            "implementationName": "Discord",
            "configContract": "DiscordSettings",
            "fields": [
                { "name": "url", "label": "Webhook URL", "type": "textbox", "value": "" },
                { "name": "channelType", "label": "Channel Type", "type": "select", "value": "discord" }
            ],
            "supportsOnGrab": true,
            "supportsOnDownload": true,
            "supportsOnUpgrade": true,
            "supportsOnHealthIssue": true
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Some(id) = body.get("id").and_then(Value::as_u64).filter(|&v| v > 0) {
        let items = match collect_sonarr_notifications_raw(&st).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if let Some((_, Some(raw_id), _)) = items.into_iter().find(|(cid, _, _)| *cid == id) {
            return match st.control.notification_test_channel(&raw_id).await {
                Ok(mut v) => {
                    scrub_arr_field_secrets(&mut v);
                    Json(json!({ "isValid": true, "result": v })).into_response()
                }
                Err(e) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!([{
                        "propertyName": "url",
                        "errorMessage": redact_audit_detail(&e.to_string()),
                        "severity": "error"
                    }])),
                )
                    .into_response(),
            };
        }
    }
    let req = match sonarr_notification_body_to_upsert(&body, None) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match st.control.send_test_notification(req).await {
        Ok(mut v) => {
            scrub_arr_field_secrets(&mut v);
            Json(json!({ "isValid": true, "result": v })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!([{
                "propertyName": "url",
                "errorMessage": redact_audit_detail(&e.to_string()),
                "severity": "error"
            }])),
        )
            .into_response(),
    }
}

async fn notification_testall(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let items = match collect_sonarr_notifications_raw(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut results = Vec::with_capacity(items.len());
    for (cid, raw_id, _) in items {
        let test_res = if let Some(rid) = raw_id {
            st.control.notification_test_channel(&rid).await
        } else {
            Ok(json!({ "status": "configured" }))
        };
        match test_res {
            Ok(_) => results.push(json!({
                "id": cid,
                "isValid": true,
                "validationFailures": [],
            })),
            Err(e) => results.push(json!({
                "id": cid,
                "isValid": false,
                "validationFailures": [{
                    "propertyName": "url",
                    "errorMessage": redact_audit_detail(&e.to_string()),
                    "severity": "error"
                }],
            })),
        }
    }
    Json(Value::Array(results)).into_response()
}

async fn collect_sonarr_download_clients(
    st: &WebAppState,
    cache: &WebReadCache,
    headers: &HeaderMap,
    q: &ApiKeyQuery,
) -> std::result::Result<Vec<Value>, Response> {
    let resp = arr_compat::download_clients_list(
        st.clone(),
        cache,
        DOMAIN,
        headers.clone(),
        ApiKeyQuery {
            apikey: q.apikey.clone(),
        },
    )
    .await;
    if !resp.status().is_success() {
        return Err(resp);
    }
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut val: Value = serde_json::from_slice(&bytes)
        .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    scrub_arr_field_secrets(&mut val);
    Ok(val.as_array().cloned().unwrap_or_default())
}

async fn download_client_get(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match collect_sonarr_download_clients(&st, &cache, &headers, &q).await {
        Ok(clients) => match clients
            .into_iter()
            .find(|c| c.get("id").and_then(Value::as_u64) == Some(id))
        {
            Some(c) => Json(c).into_response(),
            None => json_err(
                StatusCode::NOT_FOUND,
                format!("downloadclient {id} not found"),
            ),
        },
        Err(resp) => resp,
    }
}

async fn download_client_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "implementation": "QBittorrent",
            "implementationName": "qBittorrent",
            "configContract": "QBittorrentSettings",
            "protocol": "torrent",
            "fields": [
                { "name": "host", "label": "Host", "type": "textbox", "value": "localhost" },
                { "name": "port", "label": "Port", "type": "textbox", "value": 8080 },
                { "name": "useSsl", "label": "Use SSL", "type": "checkbox", "value": false },
                { "name": "urlBase", "label": "URL Base", "type": "textbox", "value": "" },
                { "name": "username", "label": "Username", "type": "textbox", "value": "" },
                { "name": "password", "label": "Password", "type": "password", "value": "" },
                { "name": "tvCategory", "label": "Category", "type": "textbox", "value": "tv-sonarr" }
            ]
        },
        {
            "implementation": "Transmission",
            "implementationName": "Transmission",
            "configContract": "TransmissionSettings",
            "protocol": "torrent",
            "fields": [
                { "name": "host", "label": "Host", "type": "textbox", "value": "localhost" },
                { "name": "port", "label": "Port", "type": "textbox", "value": 9091 },
                { "name": "useSsl", "label": "Use SSL", "type": "checkbox", "value": false },
                { "name": "urlBase", "label": "URL Base", "type": "textbox", "value": "/transmission/" },
                { "name": "username", "label": "Username", "type": "textbox", "value": "" },
                { "name": "password", "label": "Password", "type": "password", "value": "" },
                { "name": "tvCategory", "label": "Category", "type": "textbox", "value": "tv-sonarr" }
            ]
        },
        {
            "implementation": "MonarrUsenet",
            "implementationName": "Monarr Usenet",
            "configContract": "MonarrUsenetSettings",
            "protocol": "usenet",
            "fields": [
                { "name": "host", "label": "Host", "type": "textbox", "value": "" },
                { "name": "port", "label": "Port", "type": "textbox", "value": 563 },
                { "name": "useSsl", "label": "Use SSL", "type": "checkbox", "value": true },
                { "name": "tvCategory", "label": "Category", "type": "textbox", "value": "tv-sonarr" }
            ]
        }
    ]))
    .into_response()
}

async fn download_client_test(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let target_id = body.get("id").and_then(Value::as_u64).filter(|&v| v > 0);
    let target_name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if target_id.is_none() && target_name.is_none() && body.get("implementation").is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "downloadclient test requires 'id', 'name', or 'implementation'",
        );
    }
    if let Some(id) = target_id {
        let clients = match collect_sonarr_download_clients(&st, &cache, &headers, &q).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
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
    match st.control.list_transfers().await {
        Ok(transfers) => Json(json!({
            "isValid": true,
            "activeTransfers": transfers.len(),
            "validationFailures": [],
        }))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!([{
                "propertyName": "host",
                "errorMessage": redact_audit_detail(&e.to_string()),
                "severity": "error"
            }])),
        )
            .into_response(),
    }
}

async fn download_client_testall(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let clients = match collect_sonarr_download_clients(&st, &cache, &headers, &q).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let probe = st.control.list_transfers().await;
    let out: Vec<Value> = clients
        .iter()
        .map(|c| {
            let cid = c.get("id").and_then(Value::as_u64).unwrap_or(0);
            match &probe {
                Ok(_) => json!({
                    "id": cid,
                    "isValid": true,
                    "validationFailures": [],
                }),
                Err(e) => json!({
                    "id": cid,
                    "isValid": false,
                    "validationFailures": [{
                        "propertyName": "host",
                        "errorMessage": redact_audit_detail(&e.to_string()),
                        "severity": "error"
                    }],
                }),
            }
        })
        .collect();
    Json(Value::Array(out)).into_response()
}

fn indexer_row_to_sonarr(idx: usize, row: &Value) -> (u64, String, Value) {
    let raw_id = row
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let cid = if raw_id.is_empty() {
        (idx as u64) + 1
    } else {
        deterministic_sonarr_id(&raw_id, idx as u64 + 1)
    };
    let name = row
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(if raw_id.is_empty() {
            "Indexer"
        } else {
            &raw_id
        });
    let protocol = row
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("torrent");
    let kind = row.get("kind").and_then(Value::as_str).unwrap_or(
        if protocol.eq_ignore_ascii_case("usenet") {
            "Newznab"
        } else {
            "Torznab"
        },
    );
    let enabled = row.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let raw_url = row
        .get("url")
        .or_else(|| row.get("base_url"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let safe_url = if raw_url.trim().is_empty() {
        String::new()
    } else {
        redact_url_secrets(raw_url.trim())
    };
    let mut dto = json!({
        "id": cid,
        "monarrId": raw_id,
        "name": name,
        "enableRss": enabled,
        "enableAutomaticSearch": enabled,
        "enableInteractiveSearch": enabled,
        "supportsRss": true,
        "supportsSearch": true,
        "protocol": protocol,
        "priority": row.get("priority").and_then(Value::as_i64).unwrap_or(25),
        "implementationName": kind,
        "implementation": kind,
        "configContract": format!("{kind}Settings"),
        "fields": [
            { "name": "baseUrl", "value": safe_url },
            { "name": "apiKey", "value": "[REDACTED]" },
        ],
        "tags": [],
    });
    scrub_arr_field_secrets(&mut dto);
    (cid, raw_id, dto)
}

async fn collect_sonarr_indexers(
    st: &WebAppState,
) -> std::result::Result<Vec<(u64, String, Value)>, Response> {
    let raw = st
        .control
        .list_indexers()
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let rows = raw
        .get("indexers")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(rows
        .iter()
        .enumerate()
        .map(|(idx, r)| indexer_row_to_sonarr(idx, r))
        .collect())
}

async fn indexers_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match collect_sonarr_indexers(&st).await {
        Ok(items) => {
            let mut val = Value::Array(items.into_iter().map(|(_, _, dto)| dto).collect());
            scrub_arr_field_secrets(&mut val);
            Json(val).into_response()
        }
        Err(resp) => resp,
    }
}

async fn indexer_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match collect_sonarr_indexers(&st).await {
        Ok(items) => match items.into_iter().find(|(cid, _, _)| *cid == id) {
            Some((_, _, mut dto)) => {
                scrub_arr_field_secrets(&mut dto);
                Json(dto).into_response()
            }
            None => json_err(StatusCode::NOT_FOUND, format!("indexer {id} not found")),
        },
        Err(resp) => resp,
    }
}

async fn indexer_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "implementation": "Torznab",
            "implementationName": "Torznab",
            "configContract": "TorznabSettings",
            "protocol": "torrent",
            "supportsRss": true,
            "supportsSearch": true,
            "fields": [
                { "name": "baseUrl", "label": "URL", "type": "textbox", "value": "" },
                { "name": "apiPath", "label": "API Path", "type": "textbox", "value": "/api" },
                { "name": "apiKey", "label": "API Key", "type": "password", "value": "" }
            ]
        },
        {
            "implementation": "Newznab",
            "implementationName": "Newznab",
            "configContract": "NewznabSettings",
            "protocol": "usenet",
            "supportsRss": true,
            "supportsSearch": true,
            "fields": [
                { "name": "baseUrl", "label": "URL", "type": "textbox", "value": "" },
                { "name": "apiPath", "label": "API Path", "type": "textbox", "value": "/api" },
                { "name": "apiKey", "label": "API Key", "type": "password", "value": "" }
            ]
        },
        {
            "implementation": "BroadcastheNet",
            "implementationName": "BroadcastheNet",
            "configContract": "BroadcastheNetSettings",
            "protocol": "torrent",
            "supportsRss": true,
            "supportsSearch": true,
            "fields": [
                { "name": "baseUrl", "label": "API URL", "type": "textbox", "value": "https://api.broadcasthe.net/" },
                { "name": "apiKey", "label": "API Key", "type": "password", "value": "" }
            ]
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let items = match collect_sonarr_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let req_id = body.get("id").and_then(Value::as_u64).filter(|&v| v > 0);
    let req_monarr_id = body
        .get("monarrId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let req_name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let matched_raw_id = items.into_iter().find_map(|(cid, raw_id, dto)| {
        if req_id.is_some_and(|id| id == cid)
            || req_monarr_id.is_some_and(|m| m == raw_id)
            || req_name.is_some_and(|n| {
                dto.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|dn| dn.eq_ignore_ascii_case(n))
            })
        {
            Some(raw_id)
        } else {
            None
        }
    });
    let Some(raw_id) = matched_raw_id else {
        return json_err(
            StatusCode::NOT_FOUND,
            "matching configured indexer not found for test",
        );
    };
    match st.control.test_indexer(&raw_id).await {
        Ok(msg) => Json(json!({
            "isValid": true,
            "message": redact_audit_detail(&msg),
            "validationFailures": [],
        }))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!([{
                "propertyName": "baseUrl",
                "errorMessage": redact_audit_detail(&e.to_string()),
                "severity": "error"
            }])),
        )
            .into_response(),
    }
}

async fn indexer_testall(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let items = match collect_sonarr_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut results = Vec::with_capacity(items.len());
    for (cid, raw_id, _) in items {
        match st.control.test_indexer(&raw_id).await {
            Ok(_) => results.push(json!({
                "id": cid,
                "isValid": true,
                "validationFailures": [],
            })),
            Err(e) => results.push(json!({
                "id": cid,
                "isValid": false,
                "validationFailures": [{
                    "propertyName": "baseUrl",
                    "errorMessage": redact_audit_detail(&e.to_string()),
                    "severity": "error"
                }],
            })),
        }
    }
    Json(Value::Array(results)).into_response()
}

async fn indexer_flags_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    use monarr_scoring::IndexerFlags;
    Json(json!([
        { "id": IndexerFlags::G_FREELEECH, "name": "freeleech", "nameLower": "freeleech" },
        { "id": IndexerFlags::G_HALFLEECH, "name": "halfleech", "nameLower": "halfleech" },
        { "id": IndexerFlags::G_DOUBLE_UPLOAD, "name": "doubleUpload", "nameLower": "doubleupload" },
        { "id": IndexerFlags::G_INTERNAL, "name": "internal", "nameLower": "internal" },
        { "id": IndexerFlags::G_SCENE, "name": "scene", "nameLower": "scene" },
        { "id": IndexerFlags::G_FREELEECH_75, "name": "freeleech75", "nameLower": "freeleech75" },
        { "id": IndexerFlags::G_FREELEECH_25, "name": "freeleech25", "nameLower": "freeleech25" },
        { "id": IndexerFlags::NUKED, "name": "nuked", "nameLower": "nuked" },
    ]))
    .into_response()
}

async fn import_list_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "implementation": "rss_feed",
            "implementationName": "RSS Feed",
            "configContract": "RssImportSettings",
            "listType": "other",
            "fields": [{ "name": "url", "label": "URL", "type": "textbox", "value": "" }]
        },
        {
            "implementation": "trakt_list",
            "implementationName": "Trakt List",
            "configContract": "TraktListSettings",
            "listType": "trakt",
            "fields": [{ "name": "listname", "label": "List Name", "type": "textbox", "value": "" }]
        },
        {
            "implementation": "imdb_list",
            "implementationName": "IMDb List",
            "configContract": "ImdbListSettings",
            "listType": "imdb",
            "fields": [{ "name": "listId", "label": "List ID", "type": "textbox", "value": "" }]
        },
        {
            "implementation": "plex_watchlist",
            "implementationName": "Plex Watchlist",
            "configContract": "PlexListSettings",
            "listType": "plex",
            "fields": []
        }
    ]))
    .into_response()
}

async fn import_list_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Some(id) = body.get("id").and_then(Value::as_u64).filter(|&v| v > 0) {
        let Some(resolved) = resolve_sonarr_import_list_id(&st, id).await else {
            return json_err(StatusCode::NOT_FOUND, format!("importlist {id} not found"));
        };
        return match st.control.sync_import_list(&resolved).await {
            Ok(rep) => Json(json!({ "isValid": true, "report": rep })).into_response(),
            Err(e) => (
                StatusCode::BAD_REQUEST,
                Json(json!([{
                    "propertyName": "implementation",
                    "errorMessage": redact_audit_detail(&e.to_string()),
                    "severity": "error"
                }])),
            )
                .into_response(),
        };
    }
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let provider = body
        .get("provider")
        .or_else(|| body.get("implementation"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if name.is_none() || provider.is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "importlist test requires 'id' or non-empty 'name' and 'implementation'",
        );
    }
    Json(json!({ "isValid": true, "validationFailures": [] })).into_response()
}

async fn import_list_testall(
    State(st): State<WebAppState>,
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
    let mut results = Vec::with_capacity(lists.len());
    for (idx, l) in lists.iter().enumerate() {
        let mapped = import_list_row_to_sonarr(idx, l);
        let cid = mapped
            .get("id")
            .and_then(Value::as_u64)
            .unwrap_or(idx as u64 + 1);
        let raw_id = l.get("id").and_then(Value::as_str).unwrap_or_default();
        match st.control.sync_import_list(raw_id).await {
            Ok(_) => results.push(json!({
                "id": cid,
                "isValid": true,
                "validationFailures": [],
            })),
            Err(e) => results.push(json!({
                "id": cid,
                "isValid": false,
                "validationFailures": [{
                    "propertyName": "implementation",
                    "errorMessage": redact_audit_detail(&e.to_string()),
                    "severity": "error"
                }],
            })),
        }
    }
    Json(Value::Array(results)).into_response()
}

async fn import_lists_bulk_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids = match extract_bounded_distinct_u64_ids(
        body.get("ids").and_then(Value::as_array),
        200,
        "importlist ids",
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut resolved = Vec::with_capacity(ids.len());
    for cid in &ids {
        let Some(rid) = resolve_sonarr_import_list_id(&st, *cid).await else {
            return json_err(StatusCode::NOT_FOUND, format!("importlist {cid} not found"));
        };
        resolved.push((*cid, rid));
    }
    let mut deleted = Vec::with_capacity(resolved.len());
    for (cid, rid) in resolved {
        match st.control.delete_import_list(&rid).await {
            Ok(_) => deleted.push(cid),
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(json!({ "deleted": deleted.len(), "ids": deleted })).into_response()
}

async fn import_lists_action(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if name.eq_ignore_ascii_case("sync") {
        return import_lists_sync_all(State(st), Extension(cache), headers, Query(q)).await;
    }
    json_err(
        StatusCode::BAD_REQUEST,
        format!("unsupported importlist action '{name}'"),
    )
}

async fn import_exclusions_paged(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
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
            let wrapped = json!({
                "page": page,
                "pageSize": page_size,
                "sortKey": "id",
                "sortDirection": "ascending",
                "totalRecords": mapped.len(),
                "records": mapped,
            });
            Json(paginate_arr_response(wrapped, page, page_size)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn import_exclusions_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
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
            let found = arr
                .iter()
                .enumerate()
                .map(|(idx, r)| exclusion_row_to_sonarr(idx, r))
                .find(|e| e.get("id").and_then(Value::as_u64) == Some(id));
            match found {
                Some(item) => Json(item).into_response(),
                None => json_err(
                    StatusCode::NOT_FOUND,
                    format!("importlistexclusion {id} not found"),
                ),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn import_exclusions_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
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
    let Some((raw_id, existing)) = rows.iter().enumerate().find_map(|(idx, r)| {
        let raw = r.get("id").and_then(Value::as_str)?;
        if deterministic_sonarr_id(raw, idx as u64 + 1) == id || raw == id.to_string() {
            Some((raw.to_string(), r.clone()))
        } else {
            None
        }
    }) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("importlistexclusion {id} not found"),
        );
    };
    let tvdb_id = body
        .get("tvdbId")
        .or_else(|| body.get("tvdb_id"))
        .cloned()
        .or_else(|| existing.get("tvdb_id").cloned())
        .unwrap_or(Value::Null);
    let title = body
        .get("title")
        .and_then(Value::as_str)
        .or_else(|| existing.get("title").and_then(Value::as_str))
        .unwrap_or("");
    if let Err(e) = st.control.delete_import_exclusion(&raw_id).await {
        return monarr_err_response(&e);
    }
    let req = json!({
        "kind": "tv",
        "tvdb_id": tvdb_id,
        "external_id": body.get("external_id").cloned().or_else(|| existing.get("external_id").cloned()).unwrap_or(Value::Null),
        "title": title,
    });
    match st.control.add_import_exclusion(req).await {
        Ok(v) => Json(exclusion_row_to_sonarr(0, &v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn config_naming_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("naming config {id} not found"),
        );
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("naming config {id} not found"),
        );
    }
    arr_compat::config_naming_put(st, DOMAIN, headers, q, body).await
}

async fn config_naming_examples(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<NamingExamplesQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let mut patch = serde_json::Map::new();
    if let Some(v) = q.rename_episodes {
        patch.insert("rename_episodes".to_string(), json!(v));
    }
    if let Some(v) = q.standard_episode_format {
        patch.insert("standard_episode_format".to_string(), json!(v));
    }
    if let Some(v) = q.daily_episode_format {
        patch.insert("daily_episode_format".to_string(), json!(v));
    }
    if let Some(v) = q.anime_episode_format {
        patch.insert("anime_episode_format".to_string(), json!(v));
    }
    if let Some(v) = q.series_folder_format {
        patch.insert("series_folder_format".to_string(), json!(v));
    }
    if let Some(v) = q.season_folder_format {
        patch.insert("season_folder_format".to_string(), json!(v));
    }
    if let Some(v) = q.specials_folder_format {
        patch.insert("specials_folder_format".to_string(), json!(v));
    }
    match st
        .control
        .preview_naming(MediaKind::Tv, Value::Object(patch))
        .await
    {
        Ok(v) => {
            let ex = v.get("examples").unwrap_or(&v);
            Json(json!({
                "singleEpisodeExample": ex.get("singleEpisodeExample").or_else(|| ex.get("standard_episode")).or_else(|| ex.get("single_episode")).cloned().unwrap_or_else(|| json!("The Series Title - S01E01 - Episode Title WEBDL-1080p")),
                "multiEpisodeExample": ex.get("multiEpisodeExample").or_else(|| ex.get("multi_episode")).cloned().unwrap_or_else(|| json!("The Series Title - S01E01-E02 - Episode Title WEBDL-1080p")),
                "dailyEpisodeExample": ex.get("dailyEpisodeExample").or_else(|| ex.get("daily_episode")).cloned().unwrap_or_else(|| json!("The Series Title - 2024-01-15 - Episode Title WEBDL-1080p")),
                "animeEpisodeExample": ex.get("animeEpisodeExample").or_else(|| ex.get("anime_episode")).cloned().unwrap_or_else(|| json!("The Series Title - S01E01 - 001 - Episode Title WEBDL-1080p")),
                "animeMultiEpisodeExample": ex.get("animeMultiEpisodeExample").or_else(|| ex.get("anime_multi_episode")).cloned().unwrap_or_else(|| json!("The Series Title - S01E01-E02 - 001-002 - Episode Title WEBDL-1080p")),
                "seriesFolderExample": ex.get("seriesFolderExample").or_else(|| ex.get("series_folder")).cloned().unwrap_or_else(|| json!("The Series Title (2024)")),
                "seasonFolderExample": ex.get("seasonFolderExample").or_else(|| ex.get("season_folder")).cloned().unwrap_or_else(|| json!("Season 01")),
                "specialsFolderExample": ex.get("specialsFolderExample").or_else(|| ex.get("specials_folder")).cloned().unwrap_or_else(|| json!("Specials")),
            }))
            .into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn config_host_get_by_id(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_sonarr_auth(cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id != 1 {
        return json_err(StatusCode::NOT_FOUND, format!("host config {id} not found"));
    }
    arr_compat::config_host_get_with_cfg(&st, cfg, DOMAIN, headers, q).await
}

async fn config_mediamanagement_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("mediamanagement config {id} not found"),
        );
    }
    arr_compat::config_mediamanagement_get(st, DOMAIN, headers, q).await
}

async fn config_downloadclient_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let auto_import = cfg_val
        .pointer("/media/auto_import_on_complete")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Json(json!({
        "id": 1,
        "downloadClientWorkingFolders": "_UNPACK_|_FAILED_",
        "enableCompletedDownloadHandling": auto_import,
        "autoRedownloadFailed": false,
        "autoRedownloadFailedFromInteractiveSearch": false,
    }))
    .into_response()
}

async fn config_downloadclient_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("downloadclient config {id} not found"),
        );
    }
    config_downloadclient_get(State(st), headers, Query(q)).await
}

async fn config_indexer_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let rss_secs = cfg_val
        .pointer("/media/rss_sync_interval_secs")
        .and_then(Value::as_u64)
        .unwrap_or(900);
    let rss_mins = (rss_secs / 60).max(10);
    Json(json!({
        "id": 1,
        "minimumAge": 0,
        "retention": 0,
        "maximumSize": 0,
        "rssSyncInterval": rss_mins,
    }))
    .into_response()
}

async fn config_indexer_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("indexer config {id} not found"),
        );
    }
    config_indexer_get(State(st), headers, Query(q)).await
}

async fn config_importlist_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let sync_level = match scoped_kv_list(&st, "sys_importlist_config").await {
        Ok(items) => items
            .last()
            .and_then(|v| v.get("listSyncLevel"))
            .and_then(Value::as_str)
            .unwrap_or("disabled")
            .to_string(),
        Err(resp) => return resp,
    };
    Json(json!({
        "id": 1,
        "listSyncLevel": sync_level,
    }))
    .into_response()
}

async fn config_importlist_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("importlist config {id} not found"),
        );
    }
    config_importlist_get(State(st), headers, Query(q)).await
}

async fn config_ui_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let saved = match scoped_kv_list(&st, "sys_ui_config").await {
        Ok(items) => items.into_iter().last(),
        Err(resp) => return resp,
    };
    let mut dto = saved.unwrap_or_else(|| {
        json!({
            "id": 1,
            "firstDayOfWeek": 0,
            "calendarWeekColumnHeader": "ddd M/D",
            "shortDateFormat": "MMM D YYYY",
            "longDateFormat": "dddd, MMMM D YYYY",
            "timeFormat": "h(:mm)a",
            "showRelativeDates": true,
            "enableColorImpairedMode": false,
            "theme": "dark",
            "uiLanguage": 1,
        })
    });
    if let Some(obj) = dto.as_object_mut() {
        obj.insert("id".to_string(), json!(1));
    }
    scrub_arr_field_secrets(&mut dto);
    Json(dto).into_response()
}

async fn config_ui_get_by_id(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id != 1 {
        return json_err(StatusCode::NOT_FOUND, format!("ui config {id} not found"));
    }
    config_ui_get(State(st), headers, Query(q)).await
}

async fn build_system_tasks(st: &WebAppState) -> Vec<Value> {
    let cfg_val = st
        .control
        .get_redacted_config()
        .await
        .unwrap_or(Value::Null);
    let rss_mins = cfg_val
        .pointer("/media/rss_sync_interval_secs")
        .and_then(Value::as_u64)
        .map(|s| (s / 60).max(5))
        .unwrap_or(15);
    let cmds = st
        .control
        .arr_compat_commands_list("sonarr")
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let mut latest_by_name: HashMap<String, Value> = HashMap::new();
    for cmd in cmds {
        if let Some(name) = cmd.get("name").and_then(Value::as_str) {
            latest_by_name
                .entry(name.to_ascii_lowercase())
                .or_insert(cmd);
        }
    }
    let now = chrono::Utc::now();
    let specs: [(u64, &str, &str, u64); 5] = [
        (1, "RSS Sync", "RssSync", rss_mins),
        (2, "Refresh Series", "RefreshSeries", 720),
        (3, "Check Health", "CheckHealth", 360),
        (4, "Backup", "Backup", 10080),
        (5, "Housekeeping", "Housekeeping", 1440),
    ];
    specs
        .into_iter()
        .map(|(id, name, task_name, interval)| {
            let last_cmd = latest_by_name.get(&task_name.to_ascii_lowercase());
            let last_exec = last_cmd
                .and_then(|c| c.get("ended").or_else(|| c.get("started")))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| now.to_rfc3339());
            let next_exec = (now + chrono::Duration::minutes(interval as i64)).to_rfc3339();
            json!({
                "id": id,
                "name": name,
                "taskName": task_name,
                "interval": interval,
                "lastExecution": last_exec,
                "lastStartTime": last_exec,
                "nextExecution": next_exec,
                "lastDuration": "00:00:01",
            })
        })
        .collect()
}

async fn system_tasks_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(Value::Array(build_system_tasks(&st).await)).into_response()
}

async fn system_task_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let found = build_system_tasks(&st)
        .await
        .into_iter()
        .find(|t| t.get("id").and_then(Value::as_u64) == Some(id));
    match found {
        Some(t) => Json(t).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("system task {id} not found")),
    }
}

async fn command_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid command id");
    }
    match st.control.arr_compat_command_get("sonarr", id).await {
        Ok(cmd) => {
            let status = cmd
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            json_err(
                StatusCode::CONFLICT,
                format!("command {id} has status '{status}' and cannot be cancelled"),
            )
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn log_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<PagingQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let (page, page_size) = normalize_paging(&q, 50);
    let fetch_limit = page.saturating_mul(page_size).clamp(1, 500);
    let rows = match st.control.activity_history(None, fetch_limit).await {
        Ok(v) => v
            .get("items")
            .and_then(Value::as_array)
            .or_else(|| v.as_array())
            .cloned()
            .unwrap_or_default(),
        Err(e) if e.is_module_unavailable() => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let records: Vec<Value> = rows
        .iter()
        .enumerate()
        .map(|(idx, r)| {
            let raw_msg = r
                .get("message")
                .or_else(|| r.get("detail"))
                .or_else(|| r.get("event_type"))
                .and_then(Value::as_str)
                .unwrap_or("activity");
            let time = r
                .get("created_at")
                .or_else(|| r.get("timestamp"))
                .cloned()
                .unwrap_or_else(|| json!(chrono::Utc::now().to_rfc3339()));
            let level = r
                .get("level")
                .or_else(|| r.get("severity"))
                .and_then(Value::as_str)
                .unwrap_or("info");
            let logger = r
                .get("module")
                .or_else(|| r.get("event_type"))
                .and_then(Value::as_str)
                .unwrap_or("Monarr");
            json!({
                "id": (idx as u64) + 1,
                "time": time,
                "level": level,
                "logger": logger,
                "message": redact_audit_detail(raw_msg),
            })
        })
        .collect();
    let wrapped = json!({
        "page": page,
        "pageSize": page_size,
        "sortKey": "time",
        "sortDirection": "descending",
        "totalRecords": records.len(),
        "records": records,
    });
    Json(paginate_arr_response(wrapped, page, page_size)).into_response()
}

async fn resolve_log_dir(st: &WebAppState) -> Option<PathBuf> {
    let cfg_val = st.control.get_redacted_config().await.ok()?;
    let data_dir = cfg_val
        .pointer("/general/data_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let log_dir = PathBuf::from(data_dir).join("logs");
    std::fs::canonicalize(log_dir).ok()
}

async fn log_files_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(log_dir) = resolve_log_dir(&st).await else {
        return Json(json!([])).into_response();
    };
    let mut entries: Vec<(std::time::SystemTime, String)> =
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&log_dir) {
                for entry in rd.flatten().take(200) {
                    let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                        continue;
                    };
                    if !meta.file_type().is_file() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.ends_with(".log") {
                        continue;
                    }
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    out.push((mtime, name));
                }
            }
            out
        })
        .await
        .unwrap_or_default();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let out: Vec<Value> = entries
        .into_iter()
        .enumerate()
        .map(|(idx, (mtime, name))| {
            let ts = chrono::DateTime::<chrono::Utc>::from(mtime).to_rfc3339();
            json!({
                "id": (idx as u64) + 1,
                "filename": name,
                "lastWriteTime": ts,
                "contentsUrl": format!("/api/v3/log/file/{name}"),
                "downloadUrl": format!("/api/v3/log/file/{name}"),
            })
        })
        .collect();
    Json(Value::Array(out)).into_response()
}

async fn log_file_read(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(filename): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if filename.is_empty()
        || filename.len() > 128
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || filename.contains('\0')
        || !filename.ends_with(".log")
    {
        return json_err(StatusCode::BAD_REQUEST, "invalid log filename");
    }
    let Some(log_dir) = resolve_log_dir(&st).await else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("log file '{filename}' not found"),
        );
    };
    let candidate = log_dir.join(&filename);
    let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("log file '{filename}' not found"),
        );
    };
    if !meta.file_type().is_file() {
        return json_err(StatusCode::FORBIDDEN, "log file must be a regular file");
    }
    let Ok(canonical) = std::fs::canonicalize(&candidate) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("log file '{filename}' not found"),
        );
    };
    if !canonical.starts_with(&log_dir) {
        return json_err(StatusCode::FORBIDDEN, "log file path escapes log directory");
    }
    const MAX_LOG_BYTES: usize = 256 * 1024;
    let Ok(raw_bytes) = arr_compat::read_log_tail_bounded(canonical, MAX_LOG_BYTES).await else {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, "failed to read log file");
    };
    let text = arr_compat::redact_multiline_log_text(&String::from_utf8_lossy(&raw_bytes));
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        text,
    )
        .into_response()
}

async fn allowed_filesystem_roots(st: &WebAppState) -> Vec<PathBuf> {
    let mut raw_roots: Vec<PathBuf> = Vec::new();
    let mut data_dir: Option<PathBuf> = None;
    if let Ok(cfg_val) = st.control.get_redacted_config().await {
        data_dir = cfg_val
            .pointer("/general/data_dir")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| std::fs::canonicalize(s).ok());
        for ptr in ["/storage/media_roots", "/storage/download_roots"] {
            if let Some(arr) = cfg_val.pointer(ptr).and_then(Value::as_array) {
                for p in arr.iter().filter_map(Value::as_str) {
                    if !p.trim().is_empty() {
                        raw_roots.push(PathBuf::from(p.trim()));
                    }
                }
            }
        }
        if let Some(tv_root) = cfg_val
            .pointer("/media/tv_root")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            raw_roots.push(PathBuf::from(tv_root));
        }
    }
    if let Ok(Value::Array(folders)) = st.control.sonarr_compat_root_folders().await {
        for f in folders {
            if let Some(p) = f
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                raw_roots.push(PathBuf::from(p));
            }
        }
    }
    let mut canonical_roots = Vec::new();
    for r in raw_roots {
        if let Ok(c) = std::fs::canonicalize(&r) {
            if !is_forbidden_root_folder_path(&c, data_dir.as_deref())
                && !canonical_roots.contains(&c)
            {
                canonical_roots.push(c);
            }
        }
    }
    canonical_roots
}

fn resolve_confined_fs_path(
    raw_path: &str,
    allowed_roots: &[PathBuf],
) -> std::result::Result<PathBuf, Response> {
    let clean = validate_canonical_abs_path(raw_path, "filesystem path")?;
    if allowed_roots.is_empty() {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "no configured media or download roots are accessible",
        ));
    }
    let candidate = PathBuf::from(&clean);
    let canonical = match std::fs::canonicalize(&candidate) {
        Ok(c) => c,
        Err(_) => {
            // If path does not exist, still fail closed with 403 if its nearest existing ancestor
            // is outside allowed roots (preventing existence probing outside roots).
            let mut probe = candidate.as_path();
            while let Some(parent) = probe.parent() {
                if let Ok(c_parent) = std::fs::canonicalize(parent) {
                    if allowed_roots.iter().any(|r| c_parent.starts_with(r)) {
                        return Err(json_err(
                            StatusCode::NOT_FOUND,
                            format!("path '{clean}' not found"),
                        ));
                    }
                    break;
                }
                probe = parent;
            }
            return Err(json_err(
                StatusCode::FORBIDDEN,
                "requested path is outside configured media/download roots",
            ));
        }
    };
    if !allowed_roots.iter().any(|r| canonical.starts_with(r)) {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "requested path is outside configured media/download roots",
        ));
    }
    Ok(canonical)
}

async fn filesystem_browse(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<FilesystemQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let _allow_no_slash = q.allow_folders_without_trailing_slashes.unwrap_or(false);
    let roots = allowed_filesystem_roots(&st).await;
    let target_raw = q.path.as_deref().map(str::trim).unwrap_or_default();
    if target_raw.is_empty() {
        let dirs: Vec<Value> = roots
            .iter()
            .map(|r| {
                let name = r
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| r.to_string_lossy().to_string());
                json!({
                    "type": "folder",
                    "name": name,
                    "path": r.to_string_lossy(),
                    "size": 0,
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
    let canonical = match resolve_confined_fs_path(target_raw, &roots) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if !canonical.is_dir() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "filesystem path is not a directory",
        );
    }
    let include_files = q.include_files.unwrap_or(false);
    let mut directories = Vec::new();
    let mut files = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&canonical) {
        for entry in rd.flatten().take(500) {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let mtime = meta
                .modified()
                .ok()
                .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339());
            if meta.is_dir() {
                directories.push(json!({
                    "type": "folder",
                    "name": name,
                    "path": path.to_string_lossy(),
                    "lastModified": mtime,
                    "size": 0,
                }));
            } else if include_files && meta.is_file() {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| format!(".{e}"))
                    .unwrap_or_default();
                files.push(json!({
                    "type": "file",
                    "name": name,
                    "path": path.to_string_lossy(),
                    "extension": ext,
                    "size": meta.len(),
                    "lastModified": mtime,
                }));
            }
        }
    }
    let parent = canonical
        .parent()
        .filter(|p| roots.iter().any(|r| p.starts_with(r)))
        .map(|p| json!(p.to_string_lossy()))
        .unwrap_or(Value::Null);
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let raw = q.path.as_deref().unwrap_or_default();
    let roots = allowed_filesystem_roots(&st).await;
    let canonical = match resolve_confined_fs_path(raw, &roots) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let kind = if canonical.is_dir() { "folder" } else { "file" };
    Json(json!({ "type": kind })).into_response()
}

fn is_video_media_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mkv" | "mp4" | "avi" | "m4v" | "ts" | "mov" | "wmv" | "webm"
    )
}

async fn filesystem_mediafiles(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<FilesystemQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let raw = q.path.as_deref().unwrap_or_default();
    let roots = allowed_filesystem_roots(&st).await;
    let canonical = match resolve_confined_fs_path(raw, &roots) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if !canonical.is_dir() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "filesystem path is not a directory",
        );
    }
    let mut media_files = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&canonical) {
        for entry in rd.flatten().take(500) {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() || !is_video_media_extension(&path) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            media_files.push(json!({
                "path": path.to_string_lossy(),
                "relativePath": name,
                "name": name,
            }));
        }
    }
    Json(Value::Array(media_files)).into_response()
}

async fn localization_strings(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!({
        "strings": {
            "AppName": "Sonarr",
            "Series": "Series",
            "Calendar": "Calendar",
            "Activity": "Activity",
            "Wanted": "Wanted",
            "Settings": "Settings",
            "System": "System"
        }
    }))
    .into_response()
}

async fn localization_language(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!({ "identifier": "en" })).into_response()
}

async fn update_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([{
        "version": "4.0.14.2939",
        "branch": "main",
        "releaseDate": "2026-12-01T00:00:00Z",
        "fileName": "monarr-sonarr-compat",
        "url": "",
        "installed": true,
        "installedOn": "2026-12-01T00:00:00Z",
        "installable": false,
        "latest": true,
        "changes": { "new": [], "fixed": [] },
        "hash": ""
    }]))
    .into_response()
}

// ---------------------------------------------------------------------------
// Wave 1.6 Sonarr v3 Parity Handlers (Durable ControlPlane / Config / Artwork)
// ---------------------------------------------------------------------------

fn sonarr_principal_key(headers: &HeaderMap, query_apikey: Option<&str>) -> String {
    let raw = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| query_apikey.map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    match raw {
        Some(secret) => {
            let digest = Sha256::digest(secret.as_bytes());
            let mut hex = String::with_capacity(16);
            for b in &digest[..8] {
                hex.push_str(&format!("{b:02x}"));
            }
            format!("user_{hex}")
        }
        None => "user_local".to_string(),
    }
}

async fn scoped_kv_list(
    st: &WebAppState,
    principal: &str,
) -> std::result::Result<Vec<Value>, Response> {
    match st
        .control
        .arr_compat_custom_filters("sonarr", principal, json!({ "action": "list" }))
        .await
    {
        Ok(Value::Array(arr)) => Ok(arr),
        Ok(v) => Ok(v
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()),
        Err(e) if e.is_module_unavailable() => Ok(Vec::new()),
        Err(e) => Err(monarr_err_response(&e)),
    }
}

async fn custom_filters_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let principal = sonarr_principal_key(&headers, q.apikey.as_deref());
    match scoped_kv_list(&st, &principal).await {
        Ok(items) => Json(Value::Array(items)).into_response(),
        Err(resp) => resp,
    }
}

async fn custom_filter_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid customfilter id");
    }
    let principal = sonarr_principal_key(&headers, q.apikey.as_deref());
    match scoped_kv_list(&st, &principal).await {
        Ok(items) => match items
            .into_iter()
            .find(|f| f.get("id").and_then(Value::as_i64) == Some(id))
        {
            Some(item) => Json(item).into_response(),
            None => json_err(
                StatusCode::NOT_FOUND,
                format!("customfilter {id} not found"),
            ),
        },
        Err(resp) => resp,
    }
}

fn validate_custom_filter_body(body: &Value) -> std::result::Result<Value, Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "customfilter payload must be a JSON object",
        ));
    };
    let ftype = obj
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "customfilter requires valid 'type'",
            )
        })?;
    let label = obj
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "customfilter requires valid 'label'",
            )
        })?;
    let filters = obj
        .get("filters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if filters.len() > 64 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "customfilter 'filters' capped at 64 rules",
        ));
    }
    Ok(json!({
        "type": ftype,
        "label": label,
        "filters": filters,
    }))
}

async fn custom_filter_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let clean = match validate_custom_filter_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let principal = sonarr_principal_key(&headers, q.apikey.as_deref());
    match st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            &principal,
            json!({ "action": "upsert", "id": Value::Null, "filter": clean }),
        )
        .await
    {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn custom_filter_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid customfilter id");
    }
    let clean = match validate_custom_filter_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let principal = sonarr_principal_key(&headers, q.apikey.as_deref());
    match st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            &principal,
            json!({ "action": "upsert", "id": id, "filter": clean }),
        )
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn custom_filter_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid customfilter id");
    }
    let principal = sonarr_principal_key(&headers, q.apikey.as_deref());
    match st
        .control
        .arr_compat_custom_filters(
            "sonarr",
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
            Json(json!({ "deleted": true, "id": id })).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn validate_autotagging_body(body: &Value) -> std::result::Result<Value, Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "autotagging payload must be a JSON object",
        ));
    };
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "autotagging requires non-empty 'name'",
            )
        })?;
    let remove_tags = obj
        .get("removeTagsAutomatically")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tags: Vec<u64> = obj
        .get("tags")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_u64)
                .filter(|&v| v > 0)
                .collect()
        })
        .unwrap_or_default();
    let specs = obj
        .get("specifications")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if specs.len() > 64 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "autotagging 'specifications' capped at 64 entries",
        ));
    }
    Ok(json!({
        "name": name,
        "removeTagsAutomatically": remove_tags,
        "tags": tags,
        "specifications": specs,
    }))
}

async fn autotagging_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match scoped_kv_list(&st, "sys_autotagging").await {
        Ok(items) => Json(Value::Array(items)).into_response(),
        Err(resp) => resp,
    }
}

async fn autotagging_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid autotagging id");
    }
    match scoped_kv_list(&st, "sys_autotagging").await {
        Ok(items) => match items
            .into_iter()
            .find(|r| r.get("id").and_then(Value::as_i64) == Some(id))
        {
            Some(item) => Json(item).into_response(),
            None => json_err(StatusCode::NOT_FOUND, format!("autotagging {id} not found")),
        },
        Err(resp) => resp,
    }
}

async fn autotagging_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let clean = match validate_autotagging_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            "sys_autotagging",
            json!({ "action": "upsert", "id": Value::Null, "filter": clean }),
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid autotagging id");
    }
    let clean = match validate_autotagging_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            "sys_autotagging",
            json!({ "action": "upsert", "id": id, "filter": clean }),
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid autotagging id");
    }
    match st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            "sys_autotagging",
            json!({ "action": "delete", "id": id }),
        )
        .await
    {
        Ok(v) => {
            if v.get("deleted").and_then(Value::as_bool) == Some(false) {
                return json_err(StatusCode::NOT_FOUND, format!("autotagging {id} not found"));
            }
            Json(json!({ "deleted": true, "id": id })).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn autotagging_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "name": "Series Type",
            "implementation": "SeriesTypeSpecification",
            "implementationName": "Series Type",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Series Type", "type": "select", "value": 0 }]
        },
        {
            "name": "Genre",
            "implementation": "GenreSpecification",
            "implementationName": "Genre",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Genres", "type": "tag", "value": [] }]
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
            "name": "Original Language",
            "implementation": "OriginalLanguageSpecification",
            "implementationName": "Original Language",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Language", "type": "select", "value": 1 }]
        }
    ]))
    .into_response()
}

fn builtin_english_language_profile() -> Value {
    json!({
        "id": 1,
        "name": "English",
        "upgradeAllowed": false,
        "cutoff": { "id": 1, "name": "English" },
        "languages": [{ "language": { "id": 1, "name": "English" }, "allowed": true }]
    })
}

async fn collect_sonarr_language_profiles(
    st: &WebAppState,
) -> std::result::Result<Vec<Value>, Response> {
    let mut out = vec![builtin_english_language_profile()];
    let stored = scoped_kv_list(st, "sys_languageprofile").await?;
    for mut item in stored {
        if let Some(raw_id) = item.get("id").and_then(Value::as_u64) {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("id".to_string(), json!(raw_id + 1));
            }
            out.push(item);
        }
    }
    Ok(out)
}

fn validate_language_profile_body(body: &Value) -> std::result::Result<Value, Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "languageprofile payload must be a JSON object",
        ));
    };
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "languageprofile requires non-empty 'name'",
            )
        })?;
    let upgrade_allowed = obj
        .get("upgradeAllowed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cutoff_id = obj
        .get("cutoff")
        .and_then(|c| c.get("id"))
        .and_then(Value::as_i64)
        .unwrap_or(1) as i32;
    let cutoff_lang = monarr_scoring::Language::from_arr_id(cutoff_id);
    if cutoff_lang.to_arr_id() != cutoff_id {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid cutoff language id {cutoff_id}"),
        ));
    }
    let languages = obj
        .get("languages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_else(|| {
            vec![json!({
                "language": { "id": cutoff_id, "name": cutoff_lang.arr_name() },
                "allowed": true
            })]
        });
    if languages.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "languageprofile 'languages' must not be empty",
        ));
    }
    Ok(json!({
        "name": name,
        "upgradeAllowed": upgrade_allowed,
        "cutoff": { "id": cutoff_id, "name": cutoff_lang.arr_name() },
        "languages": languages,
    }))
}

async fn language_profile_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let clean = match validate_language_profile_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            "sys_languageprofile",
            json!({ "action": "upsert", "id": Value::Null, "filter": clean }),
        )
        .await
    {
        Ok(mut v) => {
            if let Some(raw_id) = v.get("id").and_then(Value::as_u64) {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("id".to_string(), json!(raw_id + 1));
                }
            }
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn language_profile_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid languageprofile id");
    }
    if id == 1 {
        return json_err(
            StatusCode::CONFLICT,
            "built-in English languageprofile cannot be modified",
        );
    }
    let clean = match validate_language_profile_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let store_id = (id - 1) as i64;
    match st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            "sys_languageprofile",
            json!({ "action": "upsert", "id": store_id, "filter": clean }),
        )
        .await
    {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("id".to_string(), json!(id));
            }
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn language_profile_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid languageprofile id");
    }
    if id == 1 {
        return json_err(
            StatusCode::CONFLICT,
            "built-in English languageprofile cannot be deleted",
        );
    }
    let store_id = (id - 1) as i64;
    match st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            "sys_languageprofile",
            json!({ "action": "delete", "id": store_id }),
        )
        .await
    {
        Ok(v) => {
            if v.get("deleted").and_then(Value::as_bool) == Some(false) {
                return json_err(
                    StatusCode::NOT_FOUND,
                    format!("languageprofile {id} not found"),
                );
            }
            Json(json!({ "deleted": true, "id": id })).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn validate_metadata_body(body: &Value) -> std::result::Result<Value, Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "metadata consumer payload must be a JSON object",
        ));
    };
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "metadata requires non-empty 'name'",
            )
        })?;
    let implementation = obj
        .get("implementation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .unwrap_or("XbmcMetadata");
    let enable = obj.get("enable").and_then(Value::as_bool).unwrap_or(false);
    let fields = obj
        .get("fields")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = json!({
        "name": name,
        "enable": enable,
        "implementation": implementation,
        "implementationName": obj.get("implementationName").and_then(Value::as_str).unwrap_or(implementation),
        "configContract": obj.get("configContract").and_then(Value::as_str).unwrap_or("XbmcMetadataSettings"),
        "fields": fields,
        "tags": [],
    });
    scrub_arr_field_secrets(&mut out);
    Ok(out)
}

async fn metadata_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    match scoped_kv_list(&st, "sys_metadata").await {
        Ok(mut items) => {
            if items.is_empty() {
                let sidecar_on = st
                    .control
                    .get_redacted_config()
                    .await
                    .ok()
                    .and_then(|c| {
                        c.pointer("/media/artwork_sidecar_read")
                            .and_then(Value::as_bool)
                    })
                    .unwrap_or(false);
                items.push(json!({
                    "id": 1,
                    "name": "Kodi (XBMC) / Emby",
                    "enable": sidecar_on,
                    "implementation": "XbmcMetadata",
                    "implementationName": "Kodi (XBMC) / Emby",
                    "configContract": "XbmcMetadataSettings",
                    "fields": [
                        { "name": "seriesMetadata", "value": sidecar_on },
                        { "name": "episodeMetadata", "value": sidecar_on },
                        { "name": "seriesImages", "value": sidecar_on },
                        { "name": "seasonImages", "value": sidecar_on }
                    ],
                    "tags": []
                }));
            }
            let mut val = Value::Array(items);
            scrub_arr_field_secrets(&mut val);
            Json(val).into_response()
        }
        Err(resp) => resp,
    }
}

async fn metadata_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid metadata id");
    }
    let stored = match scoped_kv_list(&st, "sys_metadata").await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Some(mut found) = stored
        .into_iter()
        .find(|m| m.get("id").and_then(Value::as_i64) == Some(id))
    {
        scrub_arr_field_secrets(&mut found);
        return Json(found).into_response();
    }
    json_err(StatusCode::NOT_FOUND, format!("metadata {id} not found"))
}

async fn metadata_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let clean = match validate_metadata_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            "sys_metadata",
            json!({ "action": "upsert", "id": Value::Null, "filter": clean }),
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
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid metadata id");
    }
    let clean = match validate_metadata_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            "sys_metadata",
            json!({ "action": "upsert", "id": id, "filter": clean }),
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
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid metadata id");
    }
    match st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            "sys_metadata",
            json!({ "action": "delete", "id": id }),
        )
        .await
    {
        Ok(v) => {
            if v.get("deleted").and_then(Value::as_bool) == Some(false) {
                return json_err(StatusCode::NOT_FOUND, format!("metadata {id} not found"));
            }
            Json(json!({ "deleted": true, "id": id })).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn metadata_schema(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    Json(json!([
        {
            "implementation": "XbmcMetadata",
            "implementationName": "Kodi (XBMC) / Emby",
            "configContract": "XbmcMetadataSettings",
            "fields": [
                { "name": "seriesMetadata", "label": "Series Metadata", "type": "checkbox", "value": true },
                { "name": "episodeMetadata", "label": "Episode Metadata", "type": "checkbox", "value": true },
                { "name": "seriesImages", "label": "Series Images", "type": "checkbox", "value": true },
                { "name": "seasonImages", "label": "Season Images", "type": "checkbox", "value": true }
            ]
        },
        {
            "implementation": "WdtvMetadata",
            "implementationName": "WDTV",
            "configContract": "WdtvMetadataSettings",
            "fields": [
                { "name": "episodeMetadata", "label": "Episode Metadata", "type": "checkbox", "value": false }
            ]
        }
    ]))
    .into_response()
}

async fn metadata_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if let Err(resp) = validate_metadata_body(&body) {
        return resp;
    }
    Json(json!({ "isValid": true, "validationFailures": [] })).into_response()
}

async fn metadata_testall(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let items = match scoped_kv_list(&st, "sys_metadata").await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let out: Vec<Value> = items
        .iter()
        .map(|m| {
            json!({
                "id": m.get("id").and_then(Value::as_i64).unwrap_or(0),
                "isValid": true,
                "validationFailures": [],
            })
        })
        .collect();
    Json(Value::Array(out)).into_response()
}

async fn metadata_action(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if name.eq_ignore_ascii_case("test") || name.eq_ignore_ascii_case("refresh") {
        let items = match scoped_kv_list(&st, "sys_metadata").await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        return Json(json!({ "action": name, "count": items.len(), "ok": true })).into_response();
    }
    json_err(
        StatusCode::BAD_REQUEST,
        format!("unsupported metadata action '{name}'"),
    )
}

fn sonarr_field_u64(body: &Value, names: &[&str]) -> Option<u64> {
    for name in names {
        if let Some(n) = body.get(*name).and_then(Value::as_u64) {
            return Some(n);
        }
    }
    let fields = body.get("fields").and_then(Value::as_array)?;
    for f in fields {
        let fname = f.get("name").and_then(Value::as_str).unwrap_or_default();
        if names.iter().any(|n| fname.eq_ignore_ascii_case(n)) {
            if let Some(n) = f.get("value").and_then(Value::as_u64) {
                return Some(n);
            }
            if let Some(s) = f.get("value").and_then(Value::as_str) {
                if let Ok(n) = s.trim().parse::<u64>() {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn sonarr_field_bool(body: &Value, names: &[&str]) -> Option<bool> {
    for name in names {
        if let Some(b) = body.get(*name).and_then(Value::as_bool) {
            return Some(b);
        }
    }
    let fields = body.get("fields").and_then(Value::as_array)?;
    for f in fields {
        let fname = f.get("name").and_then(Value::as_str).unwrap_or_default();
        if names.iter().any(|n| fname.eq_ignore_ascii_case(n)) {
            if let Some(b) = f.get("value").and_then(Value::as_bool) {
                return Some(b);
            }
        }
    }
    None
}

fn parse_download_client_instance(body: &Value) -> std::result::Result<(String, Value), Response> {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "downloadclient requires non-empty 'name'",
            )
        })?;
    let implementation = body
        .get("implementation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("QBittorrent");
    let host = sonarr_field_str(body, &["host"]).unwrap_or("127.0.0.1");
    let url_base = sonarr_field_str(body, &["urlBase"]).unwrap_or("");
    let clean_base = arr_compat::validate_download_client_host_and_base(host, url_base)?;
    let default_port = if implementation.eq_ignore_ascii_case("transmission") {
        9091
    } else {
        8080
    };
    let port = sonarr_field_u64(body, &["port"]).unwrap_or(default_port);
    if port == 0 || port > 65535 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "downloadclient 'port' must be within 1..=65535",
        ));
    }
    let use_ssl = sonarr_field_bool(body, &["useSsl"]).unwrap_or(false);
    let scheme = if use_ssl { "https" } else { "http" };
    let url = format!("{scheme}://{host}:{port}{clean_base}");
    let username = sonarr_field_str(body, &["username"]).unwrap_or("");
    let password = sonarr_field_str(body, &["password"]).filter(|p| *p != "[REDACTED]");
    let cat = sonarr_field_str(body, &["tvCategory", "category"]).unwrap_or("tv-sonarr");

    let mut inst = json!({
        "id": name,
        "url": url,
        "username": username,
        "default_category": cat,
    });
    if let Some(pw) = password {
        if let Some(obj) = inst.as_object_mut() {
            obj.insert("password".to_string(), json!(pw));
        }
    }
    let bucket = if implementation.eq_ignore_ascii_case("transmission") {
        "transmission_instances"
    } else if implementation.eq_ignore_ascii_case("qbittorrent") {
        "qbittorrent_instances"
    } else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported downloadclient implementation '{implementation}'"),
        ));
    };
    Ok((bucket.to_string(), inst))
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
    let (bucket, inst) = match parse_download_client_instance(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut existing = match read_config_array_field(&cfg_val, &format!("/clients/{bucket}")) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let new_name = inst
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if existing.iter().any(|c| {
        c.get("id")
            .and_then(Value::as_str)
            .is_some_and(|n| n.eq_ignore_ascii_case(&new_name))
    }) {
        return json_err(
            StatusCode::CONFLICT,
            format!("downloadclient '{new_name}' already exists"),
        );
    }
    existing.push(inst);
    if let Err(e) = st
        .control
        .patch_config(json!({ "clients": { bucket: existing } }))
        .await
    {
        return monarr_err_response(&e);
    }
    cache.invalidate_arr_compat().await;
    let clients = match collect_sonarr_download_clients(&st, &cache, &headers, &q).await {
        Ok(v) => v,
        Err(_) => return readback_unconfirmed_err(),
    };
    match clients.into_iter().find(|c| {
        c.get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| n.eq_ignore_ascii_case(&new_name))
    }) {
        Some(mut created) => {
            scrub_arr_field_secrets(&mut created);
            (StatusCode::CREATED, Json(created)).into_response()
        }
        None => readback_unconfirmed_err(),
    }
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
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid downloadclient id");
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let clients = match collect_sonarr_download_clients(&st, &cache, &headers, &q).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(target) = clients
        .iter()
        .find(|c| c.get("id").and_then(Value::as_u64) == Some(id))
    else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("downloadclient {id} not found"),
        );
    };
    let (bucket, inst) = match parse_download_client_instance(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let target_impl = target
        .get("implementation")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let req_impl = body
        .get("implementation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("QBittorrent");
    if !target_impl.is_empty() && !target_impl.eq_ignore_ascii_case(req_impl) {
        return json_err(
            StatusCode::CONFLICT,
            format!(
                "downloadclient {id} implementation mismatch: target is '{target_impl}', got '{req_impl}'"
            ),
        );
    }
    let old_name = target
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut list = match read_config_array_field(&cfg_val, &format!("/clients/{bucket}")) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let primary_name = cfg_val
        .pointer("/clients/qbittorrent/id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("qBittorrent");
    if let Some(slot) = list.iter_mut().find(|c| {
        c.get("id")
            .and_then(Value::as_str)
            .is_some_and(|n| n.eq_ignore_ascii_case(old_name))
    }) {
        *slot = inst;
        if let Err(e) = st
            .control
            .patch_config(json!({ "clients": { bucket: list } }))
            .await
        {
            return monarr_err_response(&e);
        }
    } else if bucket == "qbittorrent_instances"
        && target_impl.eq_ignore_ascii_case("qbittorrent")
        && (old_name.eq_ignore_ascii_case(primary_name)
            || old_name.eq_ignore_ascii_case("qBittorrent"))
    {
        if let Err(e) = st
            .control
            .patch_config(json!({ "clients": { "qbittorrent": inst } }))
            .await
        {
            return monarr_err_response(&e);
        }
    } else {
        return json_err(
            StatusCode::CONFLICT,
            format!("downloadclient {id} ('{old_name}') is not a matching configurable instance"),
        );
    }
    cache.invalidate_arr_compat().await;
    let refreshed = match collect_sonarr_download_clients(&st, &cache, &headers, &q).await {
        Ok(v) => v,
        Err(_) => return readback_unconfirmed_err(),
    };
    match refreshed
        .into_iter()
        .find(|c| c.get("id").and_then(Value::as_u64) == Some(id))
    {
        Some(mut found) => {
            scrub_arr_field_secrets(&mut found);
            Json(found).into_response()
        }
        None => readback_unconfirmed_err(),
    }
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
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid downloadclient id");
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let clients = match collect_sonarr_download_clients(&st, &cache, &headers, &q).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(target) = clients
        .iter()
        .find(|c| c.get("id").and_then(Value::as_u64) == Some(id))
    else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("downloadclient {id} not found"),
        );
    };
    let target_name = target
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    for bucket in ["qbittorrent_instances", "transmission_instances"] {
        let list = match read_config_array_field(&cfg_val, &format!("/clients/{bucket}")) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let remaining: Vec<Value> = list
            .iter()
            .filter(|c| {
                !c.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.eq_ignore_ascii_case(target_name))
            })
            .cloned()
            .collect();
        if remaining.len() < list.len() {
            if let Err(e) = st
                .control
                .patch_config(json!({ "clients": { bucket: remaining } }))
                .await
            {
                return monarr_err_response(&e);
            }
            cache.invalidate_arr_compat().await;
            return Json(json!({ "deleted": true, "id": id })).into_response();
        }
    }
    json_err(
        StatusCode::CONFLICT,
        format!(
            "primary downloadclient {id} ('{target_name}') cannot be removed via compat delete"
        ),
    )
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
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "downloadclient/bulk payload must be a JSON object",
        );
    };
    for (k, v) in obj {
        if v.is_null() {
            continue;
        }
        if !matches!(k.as_str(), "ids" | "tvCategory" | "category" | "applyTags") {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("unsupported downloadclient/bulk mutation field '{k}'"),
            );
        }
    }
    let ids = match extract_bounded_distinct_u64_ids(
        body.get("ids").and_then(Value::as_array),
        200,
        "downloadclient ids",
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let clients = match collect_sonarr_download_clients(&st, &cache, &headers, &q).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    for cid in &ids {
        if !clients
            .iter()
            .any(|c| c.get("id").and_then(Value::as_u64) == Some(*cid))
        {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("downloadclient {cid} not found"),
            );
        }
    }
    if let Some(cat) = body
        .get("tvCategory")
        .or_else(|| body.get("category"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Err(e) = st
            .control
            .patch_config(json!({ "media": { "tv_download_category": cat } }))
            .await
        {
            return monarr_err_response(&e);
        }
        cache.invalidate_arr_compat().await;
    }
    let refreshed = match collect_sonarr_download_clients(&st, &cache, &headers, &q).await {
        Ok(v) => v,
        Err(_) => return readback_unconfirmed_err(),
    };
    let mut matched = Vec::with_capacity(ids.len());
    for cid in &ids {
        let Some(c) = refreshed
            .iter()
            .find(|c| c.get("id").and_then(Value::as_u64) == Some(*cid))
            .cloned()
        else {
            return readback_unconfirmed_err();
        };
        matched.push(c);
    }
    let mut val = Value::Array(matched);
    scrub_arr_field_secrets(&mut val);
    Json(val).into_response()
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
    let ids = match extract_bounded_distinct_u64_ids(
        body.get("ids").and_then(Value::as_array),
        200,
        "downloadclient ids",
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let clients = match collect_sonarr_download_clients(&st, &cache, &headers, &q).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut target_names = Vec::with_capacity(ids.len());
    for cid in &ids {
        let Some(c) = clients
            .iter()
            .find(|c| c.get("id").and_then(Value::as_u64) == Some(*cid))
        else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("downloadclient {cid} not found"),
            );
        };
        target_names.push(
            c.get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
    }
    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut pending_patches: Vec<(&str, Vec<Value>)> = Vec::new();
    let mut removed = 0usize;
    for bucket in ["qbittorrent_instances", "transmission_instances"] {
        let list = match read_config_array_field(&cfg_val, &format!("/clients/{bucket}")) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let remaining: Vec<Value> = list
            .iter()
            .filter(|c| {
                !c.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|n| target_names.iter().any(|t| t.eq_ignore_ascii_case(n)))
            })
            .cloned()
            .collect();
        if remaining.len() < list.len() {
            removed += list.len() - remaining.len();
            pending_patches.push((bucket, remaining));
        }
    }
    if removed == 0 {
        return json_err(
            StatusCode::CONFLICT,
            "requested downloadclient(s) cannot be removed from primary config",
        );
    }
    for (bucket, remaining) in pending_patches {
        if let Err(e) = st
            .control
            .patch_config(json!({ "clients": { bucket: remaining } }))
            .await
        {
            return monarr_err_response(&e);
        }
    }
    cache.invalidate_arr_compat().await;
    Json(json!({ "deleted": removed, "ids": ids })).into_response()
}

async fn download_client_action(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if name.eq_ignore_ascii_case("test") {
        return download_client_testall(State(st), Extension(cache), headers, Query(q)).await;
    }
    if name.eq_ignore_ascii_case("getcategories") {
        let cfg_val = match read_config_object(&st).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let default_cat = cfg_val
            .pointer("/media/tv_download_category")
            .and_then(Value::as_str)
            .unwrap_or("tv-sonarr");
        return Json(json!({
            "options": [{ "value": default_cat, "name": default_cat }]
        }))
        .into_response();
    }
    json_err(
        StatusCode::BAD_REQUEST,
        format!("unsupported downloadclient action '{name}'"),
    )
}

fn sonarr_indexer_body_to_native_req(
    body: &Value,
    id_override: Option<String>,
) -> std::result::Result<Value, Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "indexer payload must be a JSON object",
        ));
    };
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or_else(|| json_err(StatusCode::BAD_REQUEST, "indexer requires non-empty 'name'"))?;
    let base_url = sonarr_field_str(body, &["baseUrl", "url", "base_url"])
        .ok_or_else(|| json_err(StatusCode::BAD_REQUEST, "indexer requires 'baseUrl'"))?;
    let parsed_url = url::Url::parse(base_url).map_err(|_| {
        json_err(
            StatusCode::BAD_REQUEST,
            "indexer 'baseUrl' must be a valid HTTP/HTTPS URL",
        )
    })?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "indexer 'baseUrl' scheme must be http or https",
        ));
    }
    let protocol = obj
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("torrent");
    let kind = obj.get("implementation").and_then(Value::as_str).unwrap_or(
        if protocol.eq_ignore_ascii_case("usenet") {
            "newznab"
        } else {
            "torznab"
        },
    );
    let enabled = obj
        .get("enableRss")
        .or_else(|| obj.get("enableAutomaticSearch"))
        .or_else(|| obj.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let priority = obj.get("priority").and_then(Value::as_i64).unwrap_or(25);
    let api_key = sonarr_field_str(body, &["apiKey", "api_key"]).filter(|k| *k != "[REDACTED]");

    let mut req = json!({
        "name": name,
        "kind": kind,
        "protocol": protocol,
        "url": base_url,
        "enabled": enabled,
        "priority": priority,
    });
    if let Some(rid) = id_override {
        if let Some(m) = req.as_object_mut() {
            m.insert("id".to_string(), json!(rid));
        }
    }
    if let Some(key) = api_key {
        if let Some(m) = req.as_object_mut() {
            m.insert("api_key".to_string(), json!(key));
        }
    }
    Ok(req)
}

async fn indexer_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    let req = match sonarr_indexer_body_to_native_req(&body, None) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    match st.control.upsert_native_indexer(req).await {
        Ok(v) => {
            let (_, _, mut dto) = indexer_row_to_sonarr(0, &v);
            scrub_arr_field_secrets(&mut dto);
            (StatusCode::CREATED, Json(dto)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn indexer_update(
    State(st): State<WebAppState>,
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
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid indexer id");
    }
    let items = match collect_sonarr_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some((_, raw_id, _)) = items.into_iter().find(|(cid, _, _)| *cid == id) else {
        return json_err(StatusCode::NOT_FOUND, format!("indexer {id} not found"));
    };
    let req = match sonarr_indexer_body_to_native_req(&body, Some(raw_id.clone())) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let res = match st.control.patch_runtime_indexer(&raw_id, req.clone()).await {
        Ok(v) => Ok(v),
        Err(e) if e.is_module_unavailable() => st.control.upsert_native_indexer(req).await,
        Err(e) => Err(e),
    };
    match res {
        Ok(v) => {
            let (_, _, mut dto) = indexer_row_to_sonarr(0, &v);
            if let Some(obj) = dto.as_object_mut() {
                obj.insert("id".to_string(), json!(id));
            }
            scrub_arr_field_secrets(&mut dto);
            Json(dto).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn indexer_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid indexer id");
    }
    let items = match collect_sonarr_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some((_, raw_id, _)) = items.into_iter().find(|(cid, _, _)| *cid == id) else {
        return json_err(StatusCode::NOT_FOUND, format!("indexer {id} not found"));
    };
    match st.control.delete_native_indexer(&raw_id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn indexer_bulk_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    let ids = match extract_bounded_distinct_u64_ids(
        body.get("ids").and_then(Value::as_array),
        200,
        "indexer ids",
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let items = match collect_sonarr_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut targets = Vec::with_capacity(ids.len());
    for cid in &ids {
        let Some((_, raw_id, _)) = items.iter().find(|(id, _, _)| id == cid) else {
            return json_err(StatusCode::NOT_FOUND, format!("indexer {cid} not found"));
        };
        targets.push((*cid, raw_id.clone()));
    }
    let mut patch = serde_json::Map::new();
    if let Some(v) = body
        .get("enableRss")
        .or_else(|| body.get("enableAutomaticSearch"))
        .and_then(Value::as_bool)
    {
        patch.insert("enabled".to_string(), json!(v));
    }
    if let Some(p) = body.get("priority").and_then(Value::as_i64) {
        patch.insert("priority".to_string(), json!(p));
    }
    let mut updated = Vec::with_capacity(targets.len());
    for (cid, raw_id) in targets {
        match st
            .control
            .patch_runtime_indexer(&raw_id, Value::Object(patch.clone()))
            .await
        {
            Ok(v) => {
                let (_, _, mut dto) = indexer_row_to_sonarr(0, &v);
                if let Some(obj) = dto.as_object_mut() {
                    obj.insert("id".to_string(), json!(cid));
                }
                scrub_arr_field_secrets(&mut dto);
                updated.push(dto);
            }
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(Value::Array(updated)).into_response()
}

async fn indexer_bulk_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) =
        arr_compat::check_arr_infra_write_auth(&st.cfg, DOMAIN, &headers, q.apikey.as_deref())
    {
        return resp;
    }
    let ids = match extract_bounded_distinct_u64_ids(
        body.get("ids").and_then(Value::as_array),
        200,
        "indexer ids",
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let items = match collect_sonarr_indexers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut targets = Vec::with_capacity(ids.len());
    for cid in &ids {
        let Some((_, raw_id, _)) = items.iter().find(|(id, _, _)| id == cid) else {
            return json_err(StatusCode::NOT_FOUND, format!("indexer {cid} not found"));
        };
        targets.push((*cid, raw_id.clone()));
    }
    let mut deleted = Vec::with_capacity(targets.len());
    for (cid, raw_id) in targets {
        match st.control.delete_native_indexer(&raw_id).await {
            Ok(_) => deleted.push(cid),
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(json!({ "deleted": deleted.len(), "ids": deleted })).into_response()
}

async fn indexer_action(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if name.eq_ignore_ascii_case("sync") {
        return match st.control.sync_indexers().await {
            Ok(mut v) => {
                scrub_arr_field_secrets(&mut v);
                Json(v).into_response()
            }
            Err(e) => monarr_err_response(&e),
        };
    }
    if name.eq_ignore_ascii_case("resetcircuit") {
        let items = match collect_sonarr_indexers(&st).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let mut reset_count = 0usize;
        for (_, raw_id, _) in items {
            if st.control.reset_indexer_circuit(&raw_id).await.is_ok() {
                reset_count += 1;
            }
        }
        return Json(json!({ "action": "resetCircuit", "reset": reset_count })).into_response();
    }
    json_err(
        StatusCode::BAD_REQUEST,
        format!("unsupported indexer action '{name}'"),
    )
}

async fn import_lists_bulk_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let ids = match extract_bounded_distinct_u64_ids(
        body.get("ids").and_then(Value::as_array),
        200,
        "importlist ids",
    ) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let clean_root = if let Some(raw_root) = body
        .get("rootFolderPath")
        .or_else(|| body.get("root_path"))
        .and_then(Value::as_str)
    {
        match validate_canonical_abs_path(raw_root, "rootFolderPath") {
            Ok(p) => Some(p),
            Err(resp) => return resp,
        }
    } else {
        None
    };

    let lists = match st.control.list_import_lists(Some(MediaKind::Tv)).await {
        Ok(v) => v
            .get("items")
            .and_then(Value::as_array)
            .or_else(|| v.as_array())
            .cloned()
            .unwrap_or_default(),
        Err(e) => return monarr_err_response(&e),
    };
    let mut targets = Vec::with_capacity(ids.len());
    for cid in &ids {
        let Some((idx, row)) = lists.iter().enumerate().find(|(idx, r)| {
            r.get("id").and_then(Value::as_str).is_some_and(|raw| {
                deterministic_sonarr_id(raw, *idx as u64 + 1) == *cid || raw == cid.to_string()
            })
        }) else {
            return json_err(StatusCode::NOT_FOUND, format!("importlist {cid} not found"));
        };
        targets.push((idx, row.clone()));
    }

    let mut updated = Vec::with_capacity(targets.len());
    for (idx, mut row) in targets {
        let raw_id = row
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(obj) = row.as_object_mut() {
            if let Some(v) = body
                .get("enable")
                .or_else(|| body.get("enabled"))
                .and_then(Value::as_bool)
            {
                obj.insert("enabled".to_string(), json!(v));
            }
            if let Some(v) = body
                .get("enableAuto")
                .or_else(|| body.get("enable_auto_add"))
                .and_then(Value::as_bool)
            {
                obj.insert("enable_auto_add".to_string(), json!(v));
            }
            if let Some(v) = body
                .get("searchForMissingEpisodes")
                .or_else(|| body.get("search_on_add"))
                .and_then(Value::as_bool)
            {
                obj.insert("search_on_add".to_string(), json!(v));
            }
            if let Some(ref root) = clean_root {
                obj.insert("root_path".to_string(), json!(root));
            }
        }
        let req = sonarr_import_list_body_to_req(&row, Some(raw_id));
        match st.control.upsert_import_list(req).await {
            Ok(v) => updated.push(import_list_row_to_sonarr(idx, &v)),
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(Value::Array(updated)).into_response()
}

async fn notification_action(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
    body: Option<Json<Value>>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if name.eq_ignore_ascii_case("test") {
        let payload = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
        return notification_test(State(st), headers, Query(q), Json(payload)).await;
    }
    if name.eq_ignore_ascii_case("testall") {
        return notification_testall(State(st), headers, Query(q)).await;
    }
    json_err(
        StatusCode::BAD_REQUEST,
        format!("unsupported notification action '{name}'"),
    )
}

fn validate_remote_path_mapping_body(
    body: &Value,
) -> std::result::Result<(String, String, String), Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "remotepathmapping payload must be a JSON object",
        ));
    };
    let host = obj
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_control() || c.is_whitespace()))
        .ok_or_else(|| {
            json_err(
                StatusCode::BAD_REQUEST,
                "remotepathmapping requires a valid non-empty 'host'",
            )
        })?
        .to_string();
    let remote = validate_canonical_abs_path(
        obj.get("remotePath")
            .or_else(|| obj.get("remote_prefix"))
            .and_then(Value::as_str)
            .unwrap_or_default(),
        "remotePath",
    )?;
    let local = validate_canonical_abs_path(
        obj.get("localPath")
            .or_else(|| obj.get("local_prefix"))
            .and_then(Value::as_str)
            .unwrap_or_default(),
        "localPath",
    )?;
    Ok((host, remote, local))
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
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let (_host, remote, local) = match validate_remote_path_mapping_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut mappings = match read_config_array_field(&cfg_val, "/clients/qbittorrent/path_mappings")
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    mappings.push(json!({
        "remote_prefix": remote,
        "local_prefix": local,
    }));
    if let Err(e) = st
        .control
        .patch_config(json!({ "clients": { "qbittorrent": { "path_mappings": mappings } } }))
        .await
    {
        return monarr_err_response(&e);
    }
    cache.invalidate_arr_compat().await;
    let fresh_cfg = match read_config_object(&st).await {
        Ok(v) => v,
        Err(_) => return readback_unconfirmed_err(),
    };
    let refreshed = collect_remote_path_mappings(&fresh_cfg);
    match refreshed.into_iter().rev().find(|m| {
        m.get("remotePath").and_then(Value::as_str) == Some(remote.as_str())
            && m.get("localPath").and_then(Value::as_str) == Some(local.as_str())
    }) {
        Some(created) => (StatusCode::CREATED, Json(created)).into_response(),
        None => readback_unconfirmed_err(),
    }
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
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid remotepathmapping id");
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let (_host, remote, local) = match validate_remote_path_mapping_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut mappings = match read_config_array_field(&cfg_val, "/clients/qbittorrent/path_mappings")
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let idx = (id - 1) as usize;
    if idx >= mappings.len() {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("remotepathmapping {id} not found"),
        );
    }
    mappings[idx] = json!({
        "remote_prefix": remote,
        "local_prefix": local,
    });
    if let Err(e) = st
        .control
        .patch_config(json!({ "clients": { "qbittorrent": { "path_mappings": mappings } } }))
        .await
    {
        return monarr_err_response(&e);
    }
    cache.invalidate_arr_compat().await;
    let fresh_cfg = match read_config_object(&st).await {
        Ok(v) => v,
        Err(_) => return readback_unconfirmed_err(),
    };
    match collect_remote_path_mappings(&fresh_cfg)
        .into_iter()
        .find(|m| {
            m.get("id").and_then(Value::as_u64) == Some(id)
                && m.get("remotePath").and_then(Value::as_str) == Some(remote.as_str())
                && m.get("localPath").and_then(Value::as_str) == Some(local.as_str())
        }) {
        Some(updated) => Json(updated).into_response(),
        None => readback_unconfirmed_err(),
    }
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
    if id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid remotepathmapping id");
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let cfg_val = match read_config_object(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut mappings = match read_config_array_field(&cfg_val, "/clients/qbittorrent/path_mappings")
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let idx = (id - 1) as usize;
    if idx >= mappings.len() {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("remotepathmapping {id} not found"),
        );
    }
    mappings.remove(idx);
    if let Err(e) = st
        .control
        .patch_config(json!({ "clients": { "qbittorrent": { "path_mappings": mappings } } }))
        .await
    {
        return monarr_err_response(&e);
    }
    cache.invalidate_arr_compat().await;
    Json(json!({ "deleted": true, "id": id })).into_response()
}

async fn config_host_put_by_id(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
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
    if id != 1 {
        return json_err(StatusCode::NOT_FOUND, format!("host config {id} not found"));
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let mut general = serde_json::Map::new();
    if let Some(level) = body.get("logLevel").and_then(Value::as_str).map(str::trim) {
        let lower = level.to_ascii_lowercase();
        if !matches!(
            lower.as_str(),
            "trace" | "debug" | "info" | "warn" | "error"
        ) {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("unsupported logLevel '{level}'"),
            );
        }
        general.insert("log_level".to_string(), json!(lower));
    }
    if let Some(name) = body
        .get("instanceName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    {
        general.insert("instance_name".to_string(), json!(name));
    }
    if !general.is_empty() {
        if let Err(e) = st
            .control
            .patch_config(json!({ "general": Value::Object(general) }))
            .await
        {
            return monarr_err_response(&e);
        }
        cache.invalidate_arr_compat().await;
    }
    arr_compat::config_host_get_with_cfg(&st, cfg, DOMAIN, headers, q).await
}

async fn config_mediamanagement_put_by_id(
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
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("mediamanagement config {id} not found"),
        );
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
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
        cache.invalidate_arr_compat().await;
    }
    arr_compat::config_mediamanagement_get(st, DOMAIN, headers, q).await
}

async fn config_downloadclient_put_by_id(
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
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("downloadclient config {id} not found"),
        );
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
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
        cache.invalidate_arr_compat().await;
    }
    config_downloadclient_get(State(st), headers, Query(q)).await
}

async fn config_indexer_put_by_id(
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
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("indexer config {id} not found"),
        );
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    if let Some(mins) = body.get("rssSyncInterval").and_then(Value::as_u64) {
        if !(10..=1440).contains(&mins) {
            return json_err(
                StatusCode::BAD_REQUEST,
                "rssSyncInterval must be between 10 and 1440 minutes",
            );
        }
        if let Err(e) = st
            .control
            .patch_config(json!({ "media": { "rss_sync_interval_secs": mins * 60 } }))
            .await
        {
            return monarr_err_response(&e);
        }
        cache.invalidate_arr_compat().await;
    }
    config_indexer_get(State(st), headers, Query(q)).await
}

async fn config_importlist_put_by_id(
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
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("importlist config {id} not found"),
        );
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let sync_level = body
        .get("listSyncLevel")
        .and_then(Value::as_str)
        .unwrap_or("disabled");
    if !matches!(
        sync_level,
        "disabled" | "logOnly" | "keepAndUnmonitor" | "removeAndKeep"
    ) {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported listSyncLevel '{sync_level}'"),
        );
    }
    let existing = match scoped_kv_list(&st, "sys_importlist_config").await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let existing_id = existing
        .last()
        .and_then(|v| v.get("id"))
        .cloned()
        .unwrap_or(Value::Null);
    let payload = json!({ "listSyncLevel": sync_level });
    if let Err(e) = st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            "sys_importlist_config",
            json!({ "action": "upsert", "id": existing_id, "filter": payload }),
        )
        .await
    {
        return monarr_err_response(&e);
    }
    config_importlist_get(State(st), headers, Query(q)).await
}

async fn config_ui_put_by_id(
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
    if id != 1 {
        return json_err(StatusCode::NOT_FOUND, format!("ui config {id} not found"));
    }
    if let Err(resp) = check_runtime_mutations_locked(&st, &cache).await {
        return resp;
    }
    let theme = body.get("theme").and_then(Value::as_str).unwrap_or("dark");
    if !matches!(theme, "auto" | "light" | "dark") {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported theme '{theme}'"),
        );
    }
    let mut dto = json!({
        "firstDayOfWeek": body.get("firstDayOfWeek").and_then(Value::as_u64).unwrap_or(0).min(6),
        "calendarWeekColumnHeader": body.get("calendarWeekColumnHeader").and_then(Value::as_str).unwrap_or("ddd M/D"),
        "shortDateFormat": body.get("shortDateFormat").and_then(Value::as_str).unwrap_or("MMM D YYYY"),
        "longDateFormat": body.get("longDateFormat").and_then(Value::as_str).unwrap_or("dddd, MMMM D YYYY"),
        "timeFormat": body.get("timeFormat").and_then(Value::as_str).unwrap_or("h(:mm)a"),
        "showRelativeDates": body.get("showRelativeDates").and_then(Value::as_bool).unwrap_or(true),
        "enableColorImpairedMode": body.get("enableColorImpairedMode").and_then(Value::as_bool).unwrap_or(false),
        "theme": theme,
        "uiLanguage": body.get("uiLanguage").and_then(Value::as_u64).unwrap_or(1),
    });
    scrub_arr_field_secrets(&mut dto);
    let existing = match scoped_kv_list(&st, "sys_ui_config").await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let existing_id = existing
        .last()
        .and_then(|v| v.get("id"))
        .cloned()
        .unwrap_or(Value::Null);
    if let Err(e) = st
        .control
        .arr_compat_custom_filters(
            "sonarr",
            "sys_ui_config",
            json!({ "action": "upsert", "id": existing_id, "filter": dto }),
        )
        .await
    {
        return monarr_err_response(&e);
    }
    config_ui_get(State(st), headers, Query(q)).await
}

fn parse_mediacover_filename(filename: &str) -> std::result::Result<(&'static str, i32), Response> {
    if filename.is_empty()
        || filename.len() > 64
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || filename.contains('\0')
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid mediacover filename",
        ));
    }
    let lower = filename.to_ascii_lowercase();
    let valid_ext = lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".png")
        || lower.ends_with(".webp");
    if !valid_ext {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "unsupported mediacover file extension",
        ));
    }
    if lower.starts_with("poster") {
        return Ok(("poster", -1));
    }
    if lower.starts_with("banner") {
        return Ok(("banner", -1));
    }
    if lower.starts_with("fanart") {
        return Ok(("fanart", -1));
    }
    if lower.starts_with("clearlogo") {
        return Ok(("clearlogo", -1));
    }
    if let Some(rest) = lower.strip_prefix("season-") {
        if let Some((num_str, tail)) = rest.split_once('-') {
            if tail.starts_with("poster") {
                if let Ok(season_num) = num_str.parse::<i32>() {
                    if (0..=999).contains(&season_num) {
                        return Ok(("poster", season_num));
                    }
                }
            }
        }
    }
    Err(json_err(
        StatusCode::BAD_REQUEST,
        format!("unsupported mediacover asset '{filename}'"),
    ))
}

async fn mediacover_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath((series_id, filename)): AxumPath<(u64, String)>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if series_id == 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid seriesId");
    }
    let (kind, season) = match parse_mediacover_filename(&filename) {
        Ok(parsed) => parsed,
        Err(resp) => return resp,
    };
    let item = match resolve_sonarr_series_catalog_item(&st, series_id).await {
        Ok(it) => it,
        Err(resp) => return resp,
    };
    match st
        .control
        .artwork_signed(&item.id, kind, season, None, 0, "")
        .await
    {
        Ok((bytes, ct)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, ct),
                (header::CACHE_CONTROL, "private, max-age=3600".to_string()),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn localization_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("localization {id} not found"),
        );
    }
    Json(json!({
        "id": 1,
        "identifier": "en",
        "name": "English",
        "strings": {
            "AppName": "Sonarr",
            "Series": "Series",
            "Calendar": "Calendar",
            "Activity": "Activity",
            "Wanted": "Wanted",
            "Settings": "Settings",
            "System": "System"
        }
    }))
    .into_response()
}

async fn resolve_update_log_dir(st: &WebAppState) -> Option<PathBuf> {
    let base = resolve_log_dir(st).await?;
    let sub = base.join("update");
    if let Ok(c) = std::fs::canonicalize(&sub) {
        if c.starts_with(&base) && c.is_dir() {
            return Some(c);
        }
    }
    Some(base)
}

async fn log_update_files_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let Some(dir) = resolve_update_log_dir(&st).await else {
        return Json(json!([])).into_response();
    };
    let mut entries: Vec<(std::time::SystemTime, String)> =
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            let dir_is_update = dir.file_name().and_then(|s| s.to_str()) == Some("update");
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for entry in rd.flatten().take(200) {
                    let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                        continue;
                    };
                    if !meta.file_type().is_file() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.ends_with(".log") {
                        continue;
                    }
                    if !dir_is_update && !name.to_ascii_lowercase().contains("update") {
                        continue;
                    }
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    out.push((mtime, name));
                }
            }
            out
        })
        .await
        .unwrap_or_default();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let out: Vec<Value> = entries
        .into_iter()
        .enumerate()
        .map(|(idx, (mtime, name))| {
            let ts = chrono::DateTime::<chrono::Utc>::from(mtime).to_rfc3339();
            json!({
                "id": (idx as u64) + 1,
                "filename": name,
                "lastWriteTime": ts,
                "contentsUrl": format!("/api/v3/log/file/update/{name}"),
                "downloadUrl": format!("/api/v3/log/file/update/{name}"),
            })
        })
        .collect();
    Json(Value::Array(out)).into_response()
}

async fn log_update_file_read(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(filename): AxumPath<String>,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    if filename.is_empty()
        || filename.len() > 128
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || filename.contains('\0')
        || !filename.ends_with(".log")
    {
        return json_err(StatusCode::BAD_REQUEST, "invalid update log filename");
    }
    let Some(dir) = resolve_update_log_dir(&st).await else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("update log file '{filename}' not found"),
        );
    };
    let candidate = dir.join(&filename);
    let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("update log file '{filename}' not found"),
        );
    };
    if !meta.file_type().is_file() {
        return json_err(StatusCode::FORBIDDEN, "log file must be a regular file");
    }
    let Ok(canonical) = std::fs::canonicalize(&candidate) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("update log file '{filename}' not found"),
        );
    };
    if !canonical.starts_with(&dir) {
        return json_err(StatusCode::FORBIDDEN, "log file path escapes log directory");
    }
    const MAX_LOG_BYTES: usize = 256 * 1024;
    let Ok(raw_bytes) = arr_compat::read_log_tail_bounded(canonical, MAX_LOG_BYTES).await else {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, "failed to read log file");
    };
    let text = arr_compat::redact_multiline_log_text(&String::from_utf8_lossy(&raw_bytes));
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        text,
    )
        .into_response()
}

const SONARR_COMPAT_ROUTE_CATALOG: &[(&str, &str, &[&str])] = &[
    ("System", "/api/v3/system/status", &["GET"]),
    ("System", "/api/v3/system/backup", &["GET"]),
    ("System", "/api/v3/system/task", &["GET"]),
    ("System", "/api/v3/system/task/{id}", &["GET"]),
    ("System", "/api/v3/system/routes", &["GET"]),
    ("System", "/api/v3/system/routes/duplicate", &["GET"]),
    ("Series", "/api/v3/series", &["GET", "POST", "PUT"]),
    ("Series", "/api/v3/series/{id}", &["GET", "PUT", "DELETE"]),
    ("Series", "/api/v3/series/{id}/folder", &["GET"]),
    ("Series", "/api/v3/series/editor", &["PUT", "DELETE"]),
    ("Series", "/api/v3/series/import", &["POST"]),
    ("Series", "/api/v3/series/lookup", &["GET"]),
    ("SeasonPass", "/api/v3/seasonpass", &["POST"]),
    ("Episode", "/api/v3/episode", &["GET"]),
    ("Episode", "/api/v3/episode/{id}", &["GET", "PUT"]),
    ("Episode", "/api/v3/episode/monitor", &["PUT"]),
    ("EpisodeFile", "/api/v3/episodefile", &["GET"]),
    (
        "EpisodeFile",
        "/api/v3/episodefile/{id}",
        &["GET", "PUT", "DELETE"],
    ),
    ("EpisodeFile", "/api/v3/episodefile/editor", &["PUT"]),
    (
        "EpisodeFile",
        "/api/v3/episodefile/bulk",
        &["PUT", "DELETE"],
    ),
    ("Queue", "/api/v3/queue", &["GET"]),
    ("Queue", "/api/v3/queue/details", &["GET"]),
    ("Queue", "/api/v3/queue/status", &["GET"]),
    ("Queue", "/api/v3/queue/grab/{id}", &["POST"]),
    ("Queue", "/api/v3/queue/grab/bulk", &["POST"]),
    ("Queue", "/api/v3/queue/{id}", &["DELETE"]),
    ("Queue", "/api/v3/queue/bulk", &["DELETE"]),
    ("Parse", "/api/v3/parse", &["GET"]),
    ("Calendar", "/api/v3/calendar", &["GET"]),
    ("Calendar", "/api/v3/calendar/{id}", &["GET"]),
    ("Calendar", "/feed/v3/calendar/Sonarr.ics", &["GET"]),
    (
        "MediaCover",
        "/api/v3/mediacover/{seriesId}/{filename}",
        &["GET"],
    ),
    ("AutoTagging", "/api/v3/autotagging", &["GET", "POST"]),
    (
        "AutoTagging",
        "/api/v3/autotagging/{id}",
        &["GET", "PUT", "DELETE"],
    ),
    ("AutoTagging", "/api/v3/autotagging/schema", &["GET"]),
    ("CustomFilter", "/api/v3/customfilter", &["GET", "POST"]),
    (
        "CustomFilter",
        "/api/v3/customfilter/{id}",
        &["GET", "PUT", "DELETE"],
    ),
    ("Metadata", "/api/v3/metadata", &["GET", "POST"]),
    (
        "Metadata",
        "/api/v3/metadata/{id}",
        &["GET", "PUT", "DELETE"],
    ),
    ("Metadata", "/api/v3/metadata/schema", &["GET"]),
    ("Indexer", "/api/v3/indexer", &["GET", "POST"]),
    ("Indexer", "/api/v3/indexer/{id}", &["GET", "PUT", "DELETE"]),
    ("DownloadClient", "/api/v3/downloadclient", &["GET", "POST"]),
    (
        "DownloadClient",
        "/api/v3/downloadclient/{id}",
        &["GET", "PUT", "DELETE"],
    ),
    ("Notification", "/api/v3/notification", &["GET", "POST"]),
    (
        "Notification",
        "/api/v3/notification/{id}",
        &["GET", "PUT", "DELETE"],
    ),
    ("RootFolder", "/api/v3/rootfolder", &["GET", "POST"]),
    ("RootFolder", "/api/v3/rootfolder/{id}", &["GET", "DELETE"]),
    (
        "RemotePathMapping",
        "/api/v3/remotepathmapping",
        &["GET", "POST"],
    ),
    (
        "RemotePathMapping",
        "/api/v3/remotepathmapping/{id}",
        &["GET", "PUT", "DELETE"],
    ),
    ("FileSystem", "/api/v3/filesystem", &["GET"]),
    ("FileSystem", "/api/v3/filesystem/type", &["GET"]),
    ("FileSystem", "/api/v3/filesystem/mediafiles", &["GET"]),
    ("Log", "/api/v3/log", &["GET"]),
    ("Log", "/api/v3/log/file", &["GET"]),
    ("Log", "/api/v3/log/file/{filename}", &["GET"]),
    ("Log", "/api/v3/log/file/update", &["GET"]),
    ("Log", "/api/v3/log/file/update/{filename}", &["GET"]),
];

async fn system_routes_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<ApiKeyQuery>,
) -> Response {
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let out: Vec<Value> = SONARR_COMPAT_ROUTE_CATALOG
        .iter()
        .map(|(controller, path, methods)| {
            json!({
                "controller": controller,
                "action": path,
                "path": path,
                "methods": methods,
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
    if !check_sonarr_auth(&st.cfg, &headers, q.apikey.as_deref()) {
        return unauth_response();
    }
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut duplicates: Vec<Value> = Vec::new();
    for (controller, path, methods) in SONARR_COMPAT_ROUTE_CATALOG {
        for method in *methods {
            let key = (method.to_string(), (*path).to_string());
            if !seen.insert(key) {
                duplicates.push(json!({
                    "controller": controller,
                    "path": path,
                    "method": method,
                }));
            }
        }
    }
    Json(Value::Array(duplicates)).into_response()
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
        queue_deletes: Mutex<Vec<(u64, bool, bool, bool)>>,
        removed_blocklist_ids: Mutex<Vec<String>>,
        updated_series: Mutex<Vec<(u64, Value)>>,
        deleted_series: Mutex<Vec<(u64, bool, bool)>>,
        upserted_qps: Mutex<Vec<Value>>,
    }

    impl MockSonarrControl {
        fn new() -> Self {
            Self {
                queue_deletes: Mutex::new(Vec::new()),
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
        async fn arr_compat_queue_delete(
            &self,
            kind: MediaKind,
            id: u64,
            remove: bool,
            blocklist: bool,
            skip_redownload: bool,
        ) -> Result<Value> {
            assert_eq!(kind, MediaKind::Tv);
            self.queue_deletes
                .lock()
                .unwrap()
                .push((id, remove, blocklist, skip_redownload));
            Ok(json!({"id":id,"deleted":true,"removedFromClient":remove,"blocklisted":blocklist}))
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
            ctrl.queue_deletes.lock().unwrap().as_slice(),
            &[(42, true, true, false)]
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

    #[tokio::test]
    async fn sonarr_calendar_compat_ids_and_rename_preview_work() {
        struct CalAndRenameControl;

        #[async_trait]
        impl ControlPlane for CalAndRenameControl {
            async fn require_module_enabled(&self, _id: monarr_core::ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(
                &self,
                _ids: &[monarr_core::ModuleId],
            ) -> Result<()> {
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
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(Vec::new())
            }
            async fn calendar_events(
                &self,
                _start: Option<&str>,
                _end: Option<&str>,
                _include_unmonitored: bool,
                _horizon_overlay: Option<&str>,
            ) -> Result<Value> {
                Ok(json!({
                    "count": 1,
                    "items": [{
                        "kind": "tv",
                        "event_type": "episode_air",
                        "catalog_item_id": "monarr:tv:native-1",
                        "node_id": "monarr:tv:native-1:s01e02",
                        "series_compat_id": 77,
                        "episode_compat_id": 5002,
                        "episode_file_compat_id": 9002,
                        "series_title": "Native Show",
                        "title": "Episode 2",
                        "season": 1,
                        "episode": 2,
                        "monitored": true,
                        "has_file": true,
                        "release_date": "2026-12-10",
                        "air_date_utc": "2026-12-10T01:00:00Z"
                    }]
                }))
            }
            async fn list_library(
                &self,
                _kind: Option<MediaKind>,
            ) -> Result<Vec<monarr_core::CatalogItem>> {
                Ok(vec![monarr_core::CatalogItem {
                    id: "monarr:tv:native-1".into(),
                    kind: MediaKind::Tv,
                    title: "Native Show".into(),
                    year: Some(2026),
                    external_id: None,
                    monitored: true,
                    quality_profile: "HD-1080p".into(),
                    root_path: PathBuf::from("/media/tv/Native Show"),
                    status: "continuing".into(),
                    metadata_json: json!({ "tvdb_id": 77001 }),
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                }])
            }
            async fn sonarr_compat_series_get(&self, id: u64) -> Result<Value> {
                Ok(json!({
                    "id": id,
                    "title": "Native Show",
                    "path": "/media/tv/Native Show",
                    "tvdbId": 77001,
                }))
            }
            async fn rename_preview(&self, _item_id: &str) -> Result<Value> {
                Ok(json!({
                    "items": [{
                        "current_path": "/media/tv/Native Show/old.mkv",
                        "proposed_path": "/media/tv/Native Show/Season 01/Native Show - S01E02 - Episode 2.mkv"
                    }]
                }))
            }
            async fn sonarr_compat_episode_files(
                &self,
                _series_id: Option<u64>,
                _file_ids: Option<Vec<u64>>,
            ) -> Result<Value> {
                Ok(json!([{
                    "id": 9002,
                    "seasonNumber": 1,
                    "path": "/media/tv/Native Show/old.mkv"
                }]))
            }
            async fn sonarr_compat_episodes(
                &self,
                _series_id: Option<u64>,
                _episode_ids: Option<Vec<u64>>,
                _episode_file_id: Option<u64>,
                _include_episode_file: bool,
            ) -> Result<Value> {
                Ok(json!([{
                    "id": 5002,
                    "seriesId": 77,
                    "seasonNumber": 1,
                    "episodeNumber": 2,
                    "episodeFileId": 9002
                }]))
            }
        }

        let cfg = WebConfig {
            sonarr_compat_api_key: Some(SecretString::new("sonarr-test-key")),
            ..Default::default()
        };
        let state = WebAppState {
            cfg,
            control: Arc::new(CalAndRenameControl),
            mcp: None,
            events: EventBus::default(),
        };
        let app = router()
            .layer(Extension(Arc::new(WebReadCache::new())))
            .with_state(state);

        let cal_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/calendar?includeSeries=true")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cal_resp.status(), StatusCode::OK);
        let cal: Value = serde_json::from_slice(
            &axum::body::to_bytes(cal_resp.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cal[0]["id"], 5002);
        assert_eq!(cal[0]["seriesId"], 77);
        assert_eq!(cal[0]["episodeFileId"], 9002);
        assert_eq!(cal[0]["hasFile"], true);
        assert_eq!(cal[0]["series"]["id"], 77);

        let ren_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/rename?seriesId=77")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ren_resp.status(), StatusCode::OK);
        let ren: Value = serde_json::from_slice(
            &axum::body::to_bytes(ren_resp.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ren[0]["seriesId"], 77);
        assert_eq!(ren[0]["seasonNumber"], 1);
        assert_eq!(ren[0]["episodeNumbers"], json!([2]));
        assert_eq!(ren[0]["episodeFileId"], 9002);
    }

    struct ExtendedSonarrControl {
        added_series: Mutex<Vec<Value>>,
        updated_series: Mutex<Vec<(u64, Value)>>,
        applied_monitoring: Mutex<Vec<(String, String)>>,
        episode_files: Mutex<Vec<Value>>,
        deleted_ep_files: Mutex<Vec<u64>>,
        resumed_hashes: Mutex<Vec<String>>,
        blocklisted_transfers: Mutex<Vec<(String, String)>>,
        upserted_qds: Mutex<Vec<Value>>,
        upserted_cfs: Mutex<Vec<Value>>,
        deleted_cfs: Mutex<Vec<String>>,
        upserted_delays: Mutex<Vec<Value>>,
        patched_configs: Mutex<Vec<Value>>,
        notification_channels: Mutex<Vec<Value>>,
        exclusions: Mutex<Vec<Value>>,
        root_folders: Mutex<Vec<Value>>,
        config_value: Mutex<Value>,
        custom_filters: Mutex<HashMap<String, (i64, Vec<Value>)>>,
        indexers: Mutex<Vec<Value>>,
        import_lists: Mutex<Vec<Value>>,
    }

    impl ExtendedSonarrControl {
        fn new(data_dir: &Path, media_root: &Path) -> Self {
            let media_str = media_root.to_string_lossy().to_string();
            Self {
                added_series: Mutex::new(Vec::new()),
                updated_series: Mutex::new(Vec::new()),
                applied_monitoring: Mutex::new(Vec::new()),
                episode_files: Mutex::new(vec![
                    json!({
                        "id": 501,
                        "seriesId": 10,
                        "seasonNumber": 2,
                        "path": "/media/tv/Severance/old.mkv",
                        "size": 1_500_000_000_u64,
                        "releaseGroup": "NTb",
                        "quality": { "quality": { "id": 3, "name": "WEBDL-1080p" } }
                    }),
                    json!({
                        "id": 502,
                        "seriesId": 10,
                        "seasonNumber": 2,
                        "path": "/media/tv/Severance/ep2.mkv",
                        "size": 1_400_000_000_u64,
                        "releaseGroup": "FLUX",
                        "quality": { "quality": { "id": 3, "name": "WEBDL-1080p" } }
                    }),
                ]),
                deleted_ep_files: Mutex::new(Vec::new()),
                resumed_hashes: Mutex::new(Vec::new()),
                blocklisted_transfers: Mutex::new(Vec::new()),
                upserted_qds: Mutex::new(Vec::new()),
                upserted_cfs: Mutex::new(Vec::new()),
                deleted_cfs: Mutex::new(Vec::new()),
                upserted_delays: Mutex::new(Vec::new()),
                patched_configs: Mutex::new(Vec::new()),
                notification_channels: Mutex::new(vec![json!({
                    "id": "notif-1",
                    "name": "Ops Hook",
                    "kind": "webhook",
                    "target": "https://hooks.example.test/notify?token=super-secret-tok",
                    "enabled": true,
                    "events": ["grab", "import"],
                    "webhook_secret": "hmac-top-secret"
                })]),
                exclusions: Mutex::new(vec![json!({
                    "id": "excl-1",
                    "external_id": "tvdb:9911",
                    "title": "Excluded Show"
                })]),
                root_folders: Mutex::new(vec![
                    json!({ "id": 1, "path": media_str, "accessible": true, "freeSpace": 1000_u64, "totalSpace": 2000_u64 }),
                    json!({ "id": 2, "path": "/media/tv-extra", "accessible": true, "freeSpace": 1000_u64, "totalSpace": 2000_u64 }),
                ]),
                config_value: Mutex::new(json!({
                    "general": {
                        "instance_name": "MonarrTest",
                        "data_dir": data_dir.to_string_lossy(),
                        "log_level": "info"
                    },
                    "storage": {
                        "media_roots": [media_root.to_string_lossy(), "/media/tv-extra"],
                        "download_roots": []
                    },
                    "media": {
                        "tv_root": media_root.to_string_lossy(),
                        "auto_import_on_complete": true,
                        "rss_sync_interval_secs": 900
                    },
                    "clients": {
                        "qbittorrent": {
                            "id": "qbit-main",
                            "url": "http://10.0.0.5:8080",
                            "username": "admin",
                            "path_mappings": [
                                { "remote_prefix": "/downloads", "local_prefix": "/mnt/downloads" }
                            ]
                        },
                        "qbittorrent_instances": []
                    }
                })),
                custom_filters: Mutex::new(HashMap::new()),
                indexers: Mutex::new(vec![json!({
                    "id": "idx-btn",
                    "name": "BTN",
                    "protocol": "torrent",
                    "kind": "BroadcastheNet",
                    "enabled": true,
                    "url": "https://api.broadcasthe.net/?apikey=secret-btn-key",
                    "priority": 10
                })]),
                import_lists: Mutex::new(vec![json!({
                    "id": "il-1",
                    "name": "My Trakt",
                    "provider": "trakt_list",
                    "enabled": true,
                    "root_path": "/media/tv"
                })]),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for ExtendedSonarrControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true, "runtime_mutations_locked": false }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::ModuleUnavailable("mock".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(self.config_value.lock().unwrap().clone())
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            self.patched_configs.lock().unwrap().push(patch.clone());
            let mut cfg = self.config_value.lock().unwrap();
            if let Some(roots) = patch
                .pointer("/storage/media_roots")
                .and_then(Value::as_array)
            {
                cfg["storage"]["media_roots"] = Value::Array(roots.clone());
                let mut rf = self.root_folders.lock().unwrap();
                *rf = roots
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        json!({
                            "id": (i as u64) + 1,
                            "path": p,
                            "accessible": true,
                            "freeSpace": 1000_u64,
                            "totalSpace": 2000_u64
                        })
                    })
                    .collect();
            }
            if let Some(lvl) = patch.pointer("/general/log_level") {
                cfg["general"]["log_level"] = lvl.clone();
            }
            if let Some(secs) = patch.pointer("/media/rss_sync_interval_secs") {
                cfg["media"]["rss_sync_interval_secs"] = secs.clone();
            }
            if let Some(ai) = patch.pointer("/media/auto_import_on_complete") {
                cfg["media"]["auto_import_on_complete"] = ai.clone();
            }
            if let Some(pm) = patch.pointer("/clients/qbittorrent/path_mappings") {
                cfg["clients"]["qbittorrent"]["path_mappings"] = pm.clone();
            }
            if let Some(insts) = patch.pointer("/clients/qbittorrent_instances") {
                cfg["clients"]["qbittorrent_instances"] = insts.clone();
            }
            Ok(patch)
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(Vec::new())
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
                status: "continuing".into(),
                metadata_json: json!({ "tvdb_id": 371980 }),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }])
        }
        async fn sonarr_compat_series_get(&self, id: u64) -> Result<Value> {
            if id != 10 {
                return Err(MonarrError::NotFound(format!("series {id} not found")));
            }
            Ok(json!({
                "id": 10,
                "title": "Severance",
                "sortTitle": "severance",
                "path": "/media/tv/Severance",
                "tvdbId": 371980,
                "tags": [7]
            }))
        }
        async fn sonarr_compat_series_list(&self, _tvdb_id: Option<u64>) -> Result<Value> {
            Ok(json!([{
                "id": 10,
                "title": "Severance",
                "sortTitle": "severance",
                "path": "/media/tv/Severance",
                "tvdbId": 371980,
                "tags": [7]
            }]))
        }
        async fn sonarr_compat_series_add(&self, body: Value) -> Result<Value> {
            self.added_series.lock().unwrap().push(body.clone());
            Ok(json!({
                "id": 11,
                "title": body.get("title").cloned().unwrap_or_else(|| json!("Imported")),
                "path": body.get("path").cloned().unwrap_or_else(|| json!("/media/tv/Imported"))
            }))
        }
        async fn sonarr_compat_series_update(&self, id: u64, body: Value) -> Result<Value> {
            self.updated_series.lock().unwrap().push((id, body));
            Ok(json!({ "id": id, "monitored": true }))
        }
        async fn tv_apply_monitoring(&self, item_id: &str, monitor_type: &str) -> Result<Value> {
            self.applied_monitoring
                .lock()
                .unwrap()
                .push((item_id.to_string(), monitor_type.to_string()));
            Ok(json!({ "item_id": item_id, "monitor": monitor_type }))
        }
        async fn sonarr_compat_episodes(
            &self,
            _series_id: Option<u64>,
            ep_ids: Option<Vec<u64>>,
            _file_id: Option<u64>,
            _include_file: bool,
        ) -> Result<Value> {
            let all = vec![json!({
                "id": 201,
                "seriesId": 10,
                "seasonNumber": 2,
                "episodeNumber": 1,
                "episodeFileId": 501,
                "title": "Hello, Ms. Cobel",
                "airDate": "2025-01-17"
            })];
            if let Some(ids) = ep_ids {
                let filtered: Vec<Value> = all
                    .into_iter()
                    .filter(|e| {
                        e.get("id")
                            .and_then(Value::as_u64)
                            .is_some_and(|id| ids.contains(&id))
                    })
                    .collect();
                return Ok(Value::Array(filtered));
            }
            Ok(Value::Array(all))
        }
        async fn sonarr_compat_episode_files(
            &self,
            _series_id: Option<u64>,
            file_ids: Option<Vec<u64>>,
        ) -> Result<Value> {
            let all = self.episode_files.lock().unwrap().clone();
            if let Some(ids) = file_ids {
                let filtered: Vec<Value> = all
                    .into_iter()
                    .filter(|f| {
                        f.get("id")
                            .and_then(Value::as_u64)
                            .is_some_and(|id| ids.contains(&id))
                    })
                    .collect();
                return Ok(Value::Array(filtered));
            }
            Ok(Value::Array(all))
        }
        async fn sonarr_compat_episode_file_update_batch(
            &self,
            updates: Vec<(u64, Value)>,
        ) -> Result<Value> {
            let mut guard = self.episode_files.lock().unwrap();
            let mut staged = guard.clone();
            let mut results = Vec::with_capacity(updates.len());
            for (fid, patch) in updates {
                let Some(slot) = staged
                    .iter_mut()
                    .find(|ef| ef.get("id").and_then(Value::as_u64) == Some(fid))
                else {
                    return Err(MonarrError::NotFound(format!(
                        "episodefile {fid} not found"
                    )));
                };
                if let (Some(dst), Some(src)) = (slot.as_object_mut(), patch.as_object()) {
                    for key in [
                        "releaseGroup",
                        "sceneName",
                        "quality",
                        "languages",
                        "indexerFlags",
                    ] {
                        if let Some(v) = src.get(key) {
                            if !v.is_null() {
                                dst.insert(key.to_string(), v.clone());
                            }
                        }
                    }
                }
                results.push(slot.clone());
            }
            *guard = staged;
            Ok(Value::Array(results))
        }
        async fn arr_compat_custom_filters(
            &self,
            domain: &str,
            principal: &str,
            op: Value,
        ) -> Result<Value> {
            let key = format!("{domain}:{principal}");
            let mut map = self.custom_filters.lock().unwrap();
            let entry = map.entry(key).or_insert_with(|| (1, Vec::new()));
            let action = op.get("action").and_then(Value::as_str).unwrap_or("list");
            match action {
                "list" => Ok(Value::Array(entry.1.clone())),
                "upsert" => {
                    let mut filter = op.get("filter").cloned().unwrap_or_else(|| json!({}));
                    if let Some(id) = op.get("id").and_then(Value::as_i64) {
                        let Some(slot) = entry
                            .1
                            .iter_mut()
                            .find(|r| r.get("id").and_then(Value::as_i64) == Some(id))
                        else {
                            return Err(MonarrError::NotFound(format!("filter {id} not found")));
                        };
                        if let Some(obj) = filter.as_object_mut() {
                            obj.insert("id".to_string(), json!(id));
                        }
                        *slot = filter.clone();
                        Ok(filter)
                    } else {
                        let id = entry.0;
                        entry.0 += 1;
                        if let Some(obj) = filter.as_object_mut() {
                            obj.insert("id".to_string(), json!(id));
                        }
                        entry.1.push(filter.clone());
                        Ok(filter)
                    }
                }
                "delete" => {
                    let id = op.get("id").and_then(Value::as_i64).unwrap_or(0);
                    let before = entry.1.len();
                    entry
                        .1
                        .retain(|r| r.get("id").and_then(Value::as_i64) != Some(id));
                    Ok(json!({ "deleted": entry.1.len() < before, "id": id }))
                }
                _ => Err(MonarrError::Parse(format!("unsupported action {action}"))),
            }
        }
        async fn sonarr_compat_episode_file_delete(&self, file_id: u64) -> Result<Value> {
            self.deleted_ep_files.lock().unwrap().push(file_id);
            Ok(json!({ "id": file_id, "deleted": true }))
        }
        async fn rename_preview(&self, _item_id: &str) -> Result<Value> {
            Ok(json!({
                "items": [{
                    "current_path": "/media/tv/Severance/old.mkv",
                    "proposed_path": "/media/tv/Severance/Season 02/Severance - S02E01.mkv"
                }]
            }))
        }
        async fn sonarr_compat_wanted(&self, cutoff: bool, _page_size: usize) -> Result<Value> {
            if cutoff {
                Ok(
                    json!({ "records": [{ "id": 302, "seriesId": 10, "seasonNumber": 2, "episodeNumber": 2 }] }),
                )
            } else {
                Ok(
                    json!({ "records": [{ "id": 301, "seriesId": 10, "seasonNumber": 2, "episodeNumber": 3 }] }),
                )
            }
        }
        async fn calendar_events(
            &self,
            _start: Option<&str>,
            _end: Option<&str>,
            _include_unmonitored: bool,
            _horizon_overlay: Option<&str>,
        ) -> Result<Value> {
            Ok(json!({
                "items": [{
                    "kind": "tv",
                    "event_type": "episode_air",
                    "series_compat_id": 10,
                    "episode_compat_id": 201,
                    "series_title": "Severance",
                    "title": "Hello\r\nInjected;Comma,Title",
                    "season": 2,
                    "episode": 1,
                    "air_date_utc": "2026-12-15T02:00:00Z"
                }]
            }))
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
                    "downloadId": "HASH42AABBCC",
                    "trackedDownloadState": "importBlocked",
                    "trackedDownloadStatus": "warning",
                    "errorMessage": "Needs manual episode mapping"
                }]
            }))
        }
        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            assert_eq!(action, TransferAction::Resume);
            self.resumed_hashes
                .lock()
                .unwrap()
                .push(info_hash.to_string());
            Ok(())
        }
        async fn sonarr_compat_history(&self, _page_size: usize) -> Result<Value> {
            Ok(json!({
                "records": [
                    { "id": 701, "downloadId": "BADHASH701", "sourceTitle": "Bad.Release.S02E01" },
                    { "id": 702, "sourceTitle": "No.Hash.Event" }
                ]
            }))
        }
        async fn blocklist_transfer(&self, info_hash: &str, reason: &str) -> Result<Value> {
            self.blocklisted_transfers
                .lock()
                .unwrap()
                .push((info_hash.to_string(), reason.to_string()));
            Ok(json!({ "blocklisted": true, "info_hash": info_hash }))
        }
        async fn arr_compat_quality_definitions(&self, _kind: MediaKind) -> Result<Value> {
            Ok(json!([{
                "id": 3,
                "quality": { "id": 3, "name": "WEBDL-1080p" },
                "title": "WEBDL-1080p",
                "minSize": 2.0,
                "maxSize": 100.0,
                "preferredSize": 50.0
            }]))
        }
        async fn quality_definition_upsert(&self, body: Value) -> Result<Value> {
            self.upserted_qds.lock().unwrap().push(body.clone());
            Ok(body)
        }
        async fn arr_compat_custom_formats(&self, _kind: MediaKind) -> Result<Value> {
            Ok(json!([{
                "id": 5,
                "name": "HDR",
                "includeCustomFormatWhenRenaming": false,
                "specifications": []
            }]))
        }
        async fn custom_formats_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!([{
                "id": "tv:5",
                "name": "HDR",
                "include_when_renaming": false,
                "specs_json": []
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
                { "id": "sonarr:dp:1", "name": "First", "order_index": 1, "profile_json": {} },
                { "id": "sonarr:dp:2", "name": "Second", "order_index": 2, "profile_json": {} }
            ]))
        }
        async fn upsert_delay_profile(&self, req: Value) -> Result<Value> {
            self.upserted_delays.lock().unwrap().push(req.clone());
            Ok(req)
        }
        async fn arr_compat_tags(&self, _domain: &str) -> Result<Value> {
            Ok(json!([{ "id": 7, "label": "4k-hdr" }]))
        }
        async fn sonarr_compat_root_folders(&self) -> Result<Value> {
            Ok(Value::Array(self.root_folders.lock().unwrap().clone()))
        }
        async fn notification_list_channels(&self) -> Result<Value> {
            Ok(json!({ "channels": self.notification_channels.lock().unwrap().clone() }))
        }
        async fn notification_upsert_channel(&self, mut req: Value) -> Result<Value> {
            let mut guard = self.notification_channels.lock().unwrap();
            let id = req
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("notif-{}", guard.len() + 1));
            if let Some(obj) = req.as_object_mut() {
                obj.insert("id".to_string(), json!(id));
            }
            if let Some(slot) = guard
                .iter_mut()
                .find(|c| c.get("id").and_then(Value::as_str) == Some(id.as_str()))
            {
                *slot = req.clone();
            } else {
                guard.push(req.clone());
            }
            Ok(req)
        }
        async fn notification_delete_channel(&self, id: &str) -> Result<Value> {
            let mut guard = self.notification_channels.lock().unwrap();
            guard.retain(|c| c.get("id").and_then(Value::as_str) != Some(id));
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn notification_test_channel(&self, id: &str) -> Result<Value> {
            Ok(json!({ "tested": id, "ok": true }))
        }
        async fn send_test_notification(&self, _req: Value) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_indexers(&self) -> Result<Value> {
            Ok(json!({
                "indexers": self.indexers.lock().unwrap().clone()
            }))
        }
        async fn test_indexer(&self, id: &str) -> Result<String> {
            Ok(format!("indexer {id} reachable"))
        }
        async fn upsert_native_indexer(&self, mut req: Value) -> Result<Value> {
            let mut guard = self.indexers.lock().unwrap();
            let id = req
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("idx-{}", guard.len() + 1));
            if let Some(obj) = req.as_object_mut() {
                obj.insert("id".to_string(), json!(id));
            }
            if let Some(slot) = guard
                .iter_mut()
                .find(|i| i.get("id").and_then(Value::as_str) == Some(id.as_str()))
            {
                *slot = req.clone();
            } else {
                guard.push(req.clone());
            }
            Ok(req)
        }
        async fn patch_runtime_indexer(&self, id: &str, patch: Value) -> Result<Value> {
            let mut guard = self.indexers.lock().unwrap();
            let Some(slot) = guard
                .iter_mut()
                .find(|i| i.get("id").and_then(Value::as_str) == Some(id))
            else {
                return Err(MonarrError::NotFound(format!("indexer {id} not found")));
            };
            if let (Some(dst), Some(src)) = (slot.as_object_mut(), patch.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
            Ok(slot.clone())
        }
        async fn delete_native_indexer(&self, id: &str) -> Result<Value> {
            let mut guard = self.indexers.lock().unwrap();
            guard.retain(|i| i.get("id").and_then(Value::as_str) != Some(id));
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn sync_indexers(&self) -> Result<Value> {
            Ok(json!({ "synced": true }))
        }
        async fn reset_indexer_circuit(&self, id: &str) -> Result<Value> {
            Ok(json!({ "id": id, "reset": true }))
        }
        async fn list_import_lists(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!({
                "items": self.import_lists.lock().unwrap().clone()
            }))
        }
        async fn upsert_import_list(&self, mut req: Value) -> Result<Value> {
            let mut guard = self.import_lists.lock().unwrap();
            let id = req
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("il-{}", guard.len() + 1));
            if let Some(obj) = req.as_object_mut() {
                obj.insert("id".to_string(), json!(id));
            }
            if let Some(slot) = guard
                .iter_mut()
                .find(|i| i.get("id").and_then(Value::as_str) == Some(id.as_str()))
            {
                *slot = req.clone();
            } else {
                guard.push(req.clone());
            }
            Ok(req)
        }
        async fn sync_import_list(&self, id: &str) -> Result<Value> {
            Ok(json!({ "id": id, "synced": true }))
        }
        async fn delete_import_list(&self, id: &str) -> Result<Value> {
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn artwork_signed(
            &self,
            _item_id: &str,
            kind: &str,
            _season: i32,
            _source: Option<&str>,
            _exp: i64,
            _sig: &str,
        ) -> Result<(Vec<u8>, String)> {
            Ok((format!("img:{kind}").into_bytes(), "image/jpeg".to_string()))
        }
        async fn list_import_exclusions(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!({ "items": self.exclusions.lock().unwrap().clone() }))
        }
        async fn add_import_exclusion(&self, mut req: Value) -> Result<Value> {
            let mut guard = self.exclusions.lock().unwrap();
            if let Some(obj) = req.as_object_mut() {
                obj.insert("id".to_string(), json!("excl-updated"));
            }
            guard.push(req.clone());
            Ok(req)
        }
        async fn delete_import_exclusion(&self, id: &str) -> Result<Value> {
            let mut guard = self.exclusions.lock().unwrap();
            guard.retain(|e| e.get("id").and_then(Value::as_str) != Some(id));
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn preview_naming(&self, _kind: MediaKind, _patch: Value) -> Result<Value> {
            Ok(json!({
                "examples": {
                    "standard_episode": "Severance - S01E01 - Good News About Hell WEBDL-1080p",
                    "series_folder": "Severance (2022)"
                }
            }))
        }
        async fn arr_compat_commands_list(&self, _domain: &str) -> Result<Value> {
            Ok(json!([{
                "id": 42,
                "name": "RssSync",
                "status": "completed",
                "ended": "2026-12-13T10:00:00Z"
            }]))
        }
        async fn arr_compat_command_get(&self, _domain: &str, id: u64) -> Result<Value> {
            if id == 42 {
                Ok(json!({ "id": 42, "name": "RssSync", "status": "completed" }))
            } else {
                Err(MonarrError::NotFound(format!("command {id} not found")))
            }
        }
        async fn activity_history(&self, _item_id: Option<&str>, _limit: usize) -> Result<Value> {
            Ok(json!({
                "items": [{
                    "level": "info",
                    "module": "tv",
                    "message": "Fetched https://tracker.test/dl?passkey=abcdef1234567890",
                    "created_at": "2026-12-13T11:00:00Z"
                }]
            }))
        }
    }

    fn build_extended_app(ctrl: Arc<ExtendedSonarrControl>) -> Router {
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
        router()
            .layer(Extension(Arc::new(WebReadCache::new())))
            .with_state(state)
    }

    #[tokio::test]
    async fn sonarr_unmatched_routes_require_auth_fail_closed() {
        let tmp = std::env::temp_dir().join(format!("monarr-sonarr-auth-{}", uuid::Uuid::new_v4()));
        let ctrl = Arc::new(ExtendedSonarrControl::new(&tmp, &tmp));
        let app = build_extended_app(ctrl);

        for (method, uri) in [
            (Method::GET, "/api/v3/series/10/folder"),
            (Method::POST, "/api/v3/series/import"),
            (Method::POST, "/api/v3/seasonpass"),
            (Method::GET, "/api/v3/parse?title=Severance.S02E01.1080p"),
            (Method::GET, "/api/v3/rename/bulk?seriesIds=10"),
            (Method::POST, "/api/v3/queue/grab/bulk"),
            (Method::POST, "/api/v3/history/failed/701"),
            (Method::GET, "/feed/v3/calendar/Sonarr.ics"),
            (Method::GET, "/api/v3/indexer"),
            (Method::GET, "/api/v3/filesystem?path=/etc"),
            (Method::GET, "/api/v3/log/file"),
        ] {
            let body = if method == Method::POST {
                Body::from("{}")
            } else {
                Body::empty()
            };
            let mut req = Request::builder().method(method.clone()).uri(uri);
            if method == Method::POST {
                req = req.header("content-type", "application/json");
            }
            let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "uri={uri}");
        }
    }

    #[tokio::test]
    async fn sonarr_series_folder_import_seasonpass_and_episodefile_bulk() {
        let tmp =
            std::env::temp_dir().join(format!("monarr-sonarr-series-{}", uuid::Uuid::new_v4()));
        let ctrl = Arc::new(ExtendedSonarrControl::new(&tmp, &tmp));
        let app = build_extended_app(ctrl.clone());

        // 1. GET /series/10/folder
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/series/10/folder")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 65536).await.unwrap())
                .unwrap();
        assert_eq!(v["folder"], "Severance");

        // 2. POST /series/import rejects traversal path
        let bad_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/series/import")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!([{ "title": "Evil", "path": "/media/tv/../../etc" }]).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

        // 3. POST /series/import valid
        let ok_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/series/import")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!([{ "title": "Andor", "tvdbId": 393189, "path": "/media/tv/Andor" }])
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(ctrl.added_series.lock().unwrap().len(), 1);

        // 4. POST /seasonpass updates series and applies monitoring
        let sp_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/seasonpass")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "series": [{ "id": 10, "monitored": true }],
                            "monitoringOptions": { "monitor": "future" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sp_resp.status(), StatusCode::OK);
        assert_eq!(ctrl.updated_series.lock().unwrap().len(), 1);
        assert_eq!(
            ctrl.applied_monitoring.lock().unwrap().as_slice(),
            &[("sonarr:10".to_string(), "future".to_string())]
        );

        // 5. PUT /episodefile/501 persists metadata updates, rejects path/size tampering (400), and bulk/editor is atomic
        let ef_tamper = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v3/episodefile/501")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "path": "/etc/passwd", "releaseGroup": "NEWGRP" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ef_tamper.status(), StatusCode::BAD_REQUEST);

        let ef_mut = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v3/episodefile/501")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "releaseGroup": "NEWGRP" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ef_mut.status(), StatusCode::OK);
        let ef_updated: Value = serde_json::from_slice(
            &axum::body::to_bytes(ef_mut.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ef_updated["releaseGroup"], "NEWGRP");

        // Atomic bulk failure when one ID is missing leaves 501 unchanged
        let ef_bulk_fail = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v3/episodefile/editor")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "episodeFileIds": [501, 999], "releaseGroup": "SHOULDNOTAPPLY" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ef_bulk_fail.status(), StatusCode::NOT_FOUND);

        // Readback confirms 501 stayed "NEWGRP"
        let ef_readback = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/episodefile/501")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ef_readback.status(), StatusCode::OK);
        let ef_rb_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(ef_readback.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ef_rb_json["releaseGroup"], "NEWGRP");

        // Valid bulk editor updates both 501 and 502 atomically
        let ef_bulk_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v3/episodefile/editor")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "episodeFileIds": [501, 502], "releaseGroup": "BULKGRP" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ef_bulk_ok.status(), StatusCode::OK);
        let ef_bulk_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(ef_bulk_ok.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ef_bulk_json.as_array().unwrap().len(), 2);
        assert_eq!(ef_bulk_json[1]["releaseGroup"], "BULKGRP");

        let ef_missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v3/episodefile/999")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ef_missing.status(), StatusCode::NOT_FOUND);

        // 6. DELETE /episodefile/bulk
        let ef_del = app
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v3/episodefile/bulk")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "episodeFileIds": [501] }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ef_del.status(), StatusCode::OK);
        assert_eq!(ctrl.deleted_ep_files.lock().unwrap().as_slice(), &[501]);
    }

    #[tokio::test]
    async fn sonarr_parse_rename_bulk_wanted_calendar_ics_queue_grab_and_history_failed() {
        let tmp =
            std::env::temp_dir().join(format!("monarr-sonarr-parse-{}", uuid::Uuid::new_v4()));
        let ctrl = Arc::new(ExtendedSonarrControl::new(&tmp, &tmp));
        let app = build_extended_app(ctrl.clone());

        // 1. GET /parse uses real monarr_scoring::parse_release and matches library series + episode
        let parse_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/parse?title=Severance.S02E01.1080p.WEB-DL-NTb.mkv")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(parse_resp.status(), StatusCode::OK);
        let parsed: Value = serde_json::from_slice(
            &axum::body::to_bytes(parse_resp.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(parsed["parsedEpisodeInfo"]["seasonNumber"], 2);
        assert_eq!(parsed["parsedEpisodeInfo"]["episodeNumbers"], json!([1]));
        assert_eq!(parsed["series"]["id"], 10);
        assert_eq!(parsed["episodes"][0]["id"], 201);

        // 2. GET /rename/bulk
        let ren_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/rename/bulk?seriesIds=10")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ren_resp.status(), StatusCode::OK);
        let ren: Value = serde_json::from_slice(
            &axum::body::to_bytes(ren_resp.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ren[0]["seriesId"], 10);

        // 3. Wanted missing/cutoff /{id} + calendar /{id} + Sonarr.ics
        let wm = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/wanted/missing/301")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wm.status(), StatusCode::OK);

        let wc = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/wanted/cutoff/302")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wc.status(), StatusCode::OK);

        let cal_item = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/calendar/201")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cal_item.status(), StatusCode::OK);

        let ics_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/feed/v3/calendar/Sonarr.ics")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ics_resp.status(), StatusCode::OK);
        let ics_body = String::from_utf8(
            axum::body::to_bytes(ics_resp.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(ics_body.contains("BEGIN:VCALENDAR\r\n"));
        assert!(ics_body.contains("BEGIN:VEVENT\r\n"));
        assert!(ics_body.contains("Hello  Injected\\;Comma\\,Title"));

        // 4. Queue hold visibility + queue/grab/bulk + history/failed/{id}
        let q_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/queue")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(q_resp.status(), StatusCode::OK);
        let qv: Value = serde_json::from_slice(
            &axum::body::to_bytes(q_resp.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(qv["records"][0]["trackedDownloadState"], "importBlocked");
        assert_eq!(
            qv["records"][0]["statusMessages"][0]["messages"][0],
            "Needs manual episode mapping"
        );

        let grab_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/queue/grab/bulk")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "ids": [42] }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(grab_resp.status(), StatusCode::OK);
        assert_eq!(
            ctrl.resumed_hashes.lock().unwrap().as_slice(),
            &["HASH42AABBCC"]
        );

        let fail_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/history/failed/701")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fail_resp.status(), StatusCode::OK);
        assert_eq!(ctrl.blocklisted_transfers.lock().unwrap().len(), 1);

        let no_hash_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/history/failed/702")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_hash_resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn sonarr_quality_definitions_custom_formats_delay_reorder_languages_and_tag_details() {
        let tmp = std::env::temp_dir().join(format!("monarr-sonarr-prof-{}", uuid::Uuid::new_v4()));
        let ctrl = Arc::new(ExtendedSonarrControl::new(&tmp, &tmp));
        let app = build_extended_app(ctrl.clone());

        // Inverted qualitydefinition bounds rejected with 400
        let bad_qd = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v3/qualitydefinition/3")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "minSize": 100.0, "maxSize": 10.0 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_qd.status(), StatusCode::BAD_REQUEST);

        let ok_qd = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v3/qualitydefinition/3")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "minSize": 10.0, "maxSize": 90.0, "preferredSize": 50.0 })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_qd.status(), StatusCode::OK);
        assert_eq!(ctrl.upserted_qds.lock().unwrap()[0]["kind"], "tv");

        // CustomFormat bulk update + delete
        let cf_put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v3/customformat/bulk")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "ids": [5], "includeCustomFormatWhenRenaming": true }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cf_put.status(), StatusCode::OK);
        assert_eq!(ctrl.upserted_cfs.lock().unwrap().len(), 1);

        let cf_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v3/customformat/bulk")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "ids": [5] }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cf_del.status(), StatusCode::OK);
        assert_eq!(ctrl.deleted_cfs.lock().unwrap().as_slice(), &["tv:5"]);

        // DelayProfile reorder
        let dp_reorder = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v3/delayprofile/reorder/2?after=0")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dp_reorder.status(), StatusCode::OK);
        {
            let delays = ctrl.upserted_delays.lock().unwrap();
            assert_eq!(delays.len(), 2);
            assert_eq!(delays[0]["id"], "sonarr:dp:2");
            assert_eq!(delays[0]["order_index"], 1);
        }

        // Languages + Tag details
        let lang_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/language/1")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lang_ok.status(), StatusCode::OK);
        let lv: Value = serde_json::from_slice(
            &axum::body::to_bytes(lang_ok.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(lv["name"], "English");

        let tag_det = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/tag/detail/7")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tag_det.status(), StatusCode::OK);
        let tv: Value = serde_json::from_slice(
            &axum::body::to_bytes(tag_det.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(tv["seriesIds"], json!([10]));
    }

    #[tokio::test]
    async fn sonarr_rootfolder_remotepath_notifications_downloadclient_indexer_and_importlist_parity(
    ) {
        let tmp = std::env::temp_dir().join(format!("monarr-sonarr-rf-{}", uuid::Uuid::new_v4()));
        let ctrl = Arc::new(ExtendedSonarrControl::new(&tmp, &tmp));
        let app = build_extended_app(ctrl.clone());

        // Rootfolder traversal rejected (400), primary tv_root delete refused (409), extra root delete succeeds
        let bad_rf = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/rootfolder")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "path": "/media/tv/../etc" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_rf.status(), StatusCode::BAD_REQUEST);

        for bad_path in ["/", "/etc", "/tmp/outside-root"] {
            let escape_rf = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/v3/rootfolder")
                        .header("X-Api-Key", "sonarr-test-key")
                        .header("content-type", "application/json")
                        .body(Body::from(json!({ "path": bad_path }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(
                matches!(
                    escape_rf.status(),
                    StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN
                ),
                "rootfolder must reject {bad_path}, got {}",
                escape_rf.status()
            );
        }

        let create_rf = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/rootfolder")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "path": "/media/tv-extra/archive" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_rf.status(), StatusCode::CREATED);

        let del_primary = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v3/rootfolder/1")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_primary.status(), StatusCode::CONFLICT);

        let del_extra = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v3/rootfolder/2")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_extra.status(), StatusCode::OK);
        assert_eq!(ctrl.patched_configs.lock().unwrap().len(), 2);

        // RemotePathMapping
        let rpm = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/remotepathmapping/1")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rpm.status(), StatusCode::OK);
        let rv: Value =
            serde_json::from_slice(&axum::body::to_bytes(rpm.into_body(), 65536).await.unwrap())
                .unwrap();
        assert_eq!(rv["remotePath"], "/downloads");
        assert_eq!(rv["localPath"], "/mnt/downloads");

        // Notifications redact secrets
        let notifs = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/notification")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(notifs.status(), StatusCode::OK);
        let ntext = String::from_utf8(
            axum::body::to_bytes(notifs.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!ntext.contains("super-secret-tok"), "token leaked: {ntext}");
        assert!(
            !ntext.contains("hmac-top-secret"),
            "webhook secret leaked: {ntext}"
        );

        // Indexers redact apikey and test works
        let idx_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/indexer")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(idx_resp.status(), StatusCode::OK);
        let itext = String::from_utf8(
            axum::body::to_bytes(idx_resp.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            !itext.contains("secret-btn-key"),
            "indexer apikey leaked: {itext}"
        );

        let idx_test = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/indexer/test")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "name": "BTN" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(idx_test.status(), StatusCode::OK);

        // DownloadClient get + test + ImportList action
        let dc_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/downloadclient/1")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_get.status(), StatusCode::OK);

        let il_bad = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/importlist/action/invalid")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(il_bad.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn sonarr_config_tasks_command_delete_logs_and_filesystem_confinement() {
        let tmp = std::env::temp_dir().join(format!("monarr-sonarr-fs-{}", uuid::Uuid::new_v4()));
        let logs_dir = tmp.join("data").join("logs");
        let media_dir = tmp.join("tv");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::create_dir_all(&media_dir).unwrap();
        std::fs::write(
            logs_dir.join("monarr.log"),
            "INFO fetched https://tracker.test/dl?apikey=topsecret123456\n",
        )
        .unwrap();
        std::fs::write(media_dir.join("Show.S01E01.mkv"), b"video").unwrap();
        std::fs::write(media_dir.join("notes.txt"), b"text").unwrap();

        let ctrl = Arc::new(ExtendedSonarrControl::new(&tmp.join("data"), &media_dir));
        let app = build_extended_app(ctrl);

        // Config sub-sections & examples
        let naming_ex = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/config/naming/examples")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(naming_ex.status(), StatusCode::OK);

        let cfg_404 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/config/ui/2")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cfg_404.status(), StatusCode::NOT_FOUND);

        // System task & command delete (409 on completed)
        let task_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/system/task/1")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(task_resp.status(), StatusCode::OK);

        let cmd_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v3/command/42")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cmd_del.status(), StatusCode::CONFLICT);

        // Log file read redacts secrets & traversal rejected with 400
        let log_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/log/file/monarr.log")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(log_ok.status(), StatusCode::OK);
        let log_text = String::from_utf8(
            axum::body::to_bytes(log_ok.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            !log_text.contains("topsecret123456"),
            "log secret leaked: {log_text}"
        );

        let log_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/log/file/not-a-log.txt")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(log_bad.status(), StatusCode::BAD_REQUEST);

        // Filesystem confinement: symlink rejected (400), canonical non-symlink outside root forbidden (403),
        // configured root allowed (200).
        let outside_dir = tmp.join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let canonical_outside = std::fs::canonicalize(&outside_dir).unwrap();
        #[cfg(unix)]
        {
            let symlink_dir = tmp.join("symlink-tv");
            std::os::unix::fs::symlink(&media_dir, &symlink_dir).unwrap();
            let fs_symlink = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!(
                            "/api/v3/filesystem?path={}",
                            symlink_dir.to_string_lossy()
                        ))
                        .header("X-Api-Key", "sonarr-test-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(fs_symlink.status(), StatusCode::BAD_REQUEST);
        }

        let canonical_etc = std::fs::canonicalize("/etc").ok();
        let etc_is_symlink =
            std::fs::symlink_metadata("/etc").is_ok_and(|m| m.file_type().is_symlink());
        let fs_etc = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/filesystem?path=/etc")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            fs_etc.status(),
            if etc_is_symlink {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::FORBIDDEN
            }
        );

        if let Some(etc_canon) = canonical_etc {
            let fs_etc_canon = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!(
                            "/api/v3/filesystem?path={}",
                            etc_canon.to_string_lossy()
                        ))
                        .header("X-Api-Key", "sonarr-test-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(fs_etc_canon.status(), StatusCode::FORBIDDEN);
        }

        let fs_outside = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/api/v3/filesystem?path={}",
                        canonical_outside.to_string_lossy()
                    ))
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fs_outside.status(), StatusCode::FORBIDDEN);

        let media_uri = format!(
            "/api/v3/filesystem/mediafiles?path={}",
            media_dir.to_string_lossy()
        );
        let fs_media = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(&media_uri)
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fs_media.status(), StatusCode::OK);
        let mf: Value = serde_json::from_slice(
            &axum::body::to_bytes(fs_media.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(mf.as_array().unwrap().len(), 1);
        assert_eq!(mf[0]["name"], "Show.S01E01.mkv");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn sonarr_wave16_autotagging_customfilter_languageprofile_metadata_and_mediacover() {
        let tmp = std::env::temp_dir().join(format!("monarr-sonarr-w16a-{}", uuid::Uuid::new_v4()));
        let ctrl = Arc::new(ExtendedSonarrControl::new(&tmp, &tmp));
        let app = build_extended_app(ctrl);

        // 1. CustomFilter CRUD (principal-scoped durable ControlPlane)
        let cf_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/customfilter")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "type": "series", "label": "Monitored Sci-Fi", "filters": [] })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cf_create.status(), StatusCode::CREATED);
        let cf_v: Value = serde_json::from_slice(
            &axum::body::to_bytes(cf_create.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        let cf_id = cf_v["id"].as_i64().unwrap();
        assert_eq!(cf_v["label"], "Monitored Sci-Fi");

        let cf_put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri(format!("/api/v3/customfilter/{cf_id}"))
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "type": "series", "label": "Updated Filter", "filters": [] })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cf_put.status(), StatusCode::OK);

        let cf_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/v3/customfilter/{cf_id}"))
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cf_del.status(), StatusCode::OK);

        // 2. AutoTagging CRUD + schema
        let at_schema = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/autotagging/schema")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(at_schema.status(), StatusCode::OK);

        let at_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/autotagging")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "name": "Anime Rule", "tags": [7], "specifications": [] })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(at_create.status(), StatusCode::CREATED);

        // 3. LanguageProfile CRUD + built-in English protection (409)
        let lp_del_builtin = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v3/languageprofile/1")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lp_del_builtin.status(), StatusCode::CONFLICT);

        let lp_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/languageprofile")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "name": "Japanese", "cutoff": { "id": 8 } }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lp_create.status(), StatusCode::CREATED);
        let lp_v: Value = serde_json::from_slice(
            &axum::body::to_bytes(lp_create.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(lp_v["id"], 2);
        assert_eq!(lp_v["cutoff"]["name"], "Japanese");

        // 4. Metadata CRUD + test + action
        let md_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/metadata")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "name": "Kodi NFO", "enable": true, "implementation": "XbmcMetadata" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(md_create.status(), StatusCode::CREATED);

        let md_bad_act = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/metadata/action/nope")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(md_bad_act.status(), StatusCode::BAD_REQUEST);

        // 5. MediaCover valid + traversal guard
        let mc_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/mediacover/10/poster.jpg")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mc_ok.status(), StatusCode::OK);
        let mc_bytes = axum::body::to_bytes(mc_ok.into_body(), 65536)
            .await
            .unwrap();
        assert_eq!(&mc_bytes[..], b"img:poster");

        let mc_bad = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/mediacover/10/..%2Fsecret.jpg")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mc_bad.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn sonarr_wave16_downloadclient_indexer_importlist_remotepath_config_puts_and_routes() {
        let tmp = std::env::temp_dir().join(format!("monarr-sonarr-w16b-{}", uuid::Uuid::new_v4()));
        let ctrl = Arc::new(ExtendedSonarrControl::new(&tmp, &tmp));
        let app = build_extended_app(ctrl);

        // 1. DownloadClient create + delete + action
        let dc_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/downloadclient")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "name": "qbit-secondary",
                            "implementation": "QBittorrent",
                            "fields": [
                                { "name": "host", "value": "10.0.0.9" },
                                { "name": "port", "value": 8081 },
                                { "name": "password", "value": "topsecret-qb-pass" }
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_create.status(), StatusCode::CREATED);
        let dc_body = String::from_utf8(
            axum::body::to_bytes(dc_create.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            !dc_body.contains("topsecret-qb-pass"),
            "qbit password leaked"
        );

        let dc_act = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/downloadclient/action/getCategories")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_act.status(), StatusCode::OK);

        // 2. Indexer create + action + bulk delete
        let idx_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/indexer")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "name": "NewTorznab",
                            "protocol": "torrent",
                            "implementation": "Torznab",
                            "fields": [
                                { "name": "baseUrl", "value": "https://idx.example.test/api?apikey=secret99" },
                                { "name": "apiKey", "value": "secret99" }
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(idx_create.status(), StatusCode::CREATED);
        let idx_text = String::from_utf8(
            axum::body::to_bytes(idx_create.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!idx_text.contains("secret99"), "indexer key leaked");

        let idx_act = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/indexer/action/resetCircuit")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(idx_act.status(), StatusCode::OK);

        // 3. RemotePathMapping create (reject traversal, accept canonical)
        let rpm_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/remotepathmapping")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "host": "10.0.0.5", "remotePath": "/dl/../etc", "localPath": "/mnt/dl" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rpm_bad.status(), StatusCode::BAD_REQUEST);

        let rpm_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/remotepathmapping")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "host": "10.0.0.5", "remotePath": "/data/tv", "localPath": "/mnt/tv" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rpm_ok.status(), StatusCode::CREATED);

        // 4. Config PUT validation + persistence + localization/{id} + system/routes/duplicate
        let cfg_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v3/config/indexer/1")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "rssSyncInterval": 2 }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cfg_bad.status(), StatusCode::BAD_REQUEST);

        let cfg_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v3/config/indexer/1")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "rssSyncInterval": 30 }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cfg_ok.status(), StatusCode::OK);
        let cfg_v: Value = serde_json::from_slice(
            &axum::body::to_bytes(cfg_ok.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cfg_v["rssSyncInterval"], 30);

        let loc_1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/localization/1")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(loc_1.status(), StatusCode::OK);

        let routes_dup = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v3/system/routes/duplicate")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(routes_dup.status(), StatusCode::OK);
        let dups: Value = serde_json::from_slice(
            &axum::body::to_bytes(routes_dup.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(dups, json!([]));
    }

    #[tokio::test]
    async fn sonarr_wave17_malformed_or_failed_config_causes_zero_patch_config_and_readback_miss_returns_502_no_secret_echo(
    ) {
        struct FaultyConfigControl {
            mode: Mutex<&'static str>,
            patch_calls: Mutex<usize>,
        }

        #[async_trait]
        impl ControlPlane for FaultyConfigControl {
            async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
                Ok(())
            }
            async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
                Ok(())
            }
            async fn status_json(&self) -> Result<Value> {
                Ok(json!({ "ok": true, "runtime_mutations_locked": false }))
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
                match *self.mode.lock().unwrap() {
                    "err" => Err(MonarrError::Internal("config store offline".into())),
                    "malformed_clients" => Ok(json!({
                        "clients": { "qbittorrent_instances": "corrupt-non-array" },
                        "storage": { "media_roots": "corrupt-non-array" }
                    })),
                    "readback_miss" => Ok(json!({
                        "clients": {
                            "qbittorrent": { "id": "qbit-main", "url": "http://10.0.0.5:8080" },
                            "qbittorrent_instances": []
                        }
                    })),
                    _ => Ok(json!({})),
                }
            }
            async fn patch_config(&self, patch: Value) -> Result<Value> {
                *self.patch_calls.lock().unwrap() += 1;
                Ok(patch)
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(Vec::new())
            }
            async fn sonarr_compat_root_folders(&self) -> Result<Value> {
                Ok(json!([{ "id": 1, "path": "/media/tv" }]))
            }
        }

        let ctrl = Arc::new(FaultyConfigControl {
            mode: Mutex::new("err"),
            patch_calls: Mutex::new(0),
        });
        let cfg = WebConfig {
            sonarr_compat_api_key: Some(SecretString::new("sonarr-test-key")),
            ..Default::default()
        };
        let state = WebAppState {
            cfg,
            control: ctrl.clone(),
            mcp: None,
            events: EventBus::default(),
        };
        let app = router()
            .layer(Extension(Arc::new(WebReadCache::new())))
            .with_state(state);

        let dc_payload = json!({
            "name": "qbit-extra",
            "implementation": "QBittorrent",
            "fields": [
                { "name": "host", "value": "10.0.0.9" },
                { "name": "port", "value": 8081 },
                { "name": "password", "value": "SONARR-CANARY-SECRET-882" }
            ]
        })
        .to_string();

        // 1. Failed get_redacted_config on POST /downloadclient and POST /rootfolder -> 0 patch_config calls
        for (uri, payload) in [
            ("/api/v3/downloadclient", dc_payload.clone()),
            (
                "/api/v3/rootfolder",
                json!({ "path": "/media/tv-new" }).to_string(),
            ),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(uri)
                        .header("X-Api-Key", "sonarr-test-key")
                        .header("content-type", "application/json")
                        .body(Body::from(payload))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(
                resp.status().is_server_error(),
                "uri={uri} status={}",
                resp.status()
            );
            assert_eq!(*ctrl.patch_calls.lock().unwrap(), 0, "uri={uri}");
        }

        // 2. Malformed non-array config field -> 502 Bad Gateway with 0 patch_config calls
        *ctrl.mode.lock().unwrap() = "malformed_clients";
        for (uri, payload) in [
            ("/api/v3/downloadclient", dc_payload.clone()),
            (
                "/api/v3/rootfolder",
                json!({ "path": "/media/tv-new" }).to_string(),
            ),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(uri)
                        .header("X-Api-Key", "sonarr-test-key")
                        .header("content-type", "application/json")
                        .body(Body::from(payload))
                        .unwrap(),
                )
                .await
                .unwrap();
            if uri == "/api/v3/rootfolder" {
                // WEB-P0-02: malformed/unreadable storage.media_roots fails closed (403 or 502).
                assert!(
                    matches!(
                        resp.status(),
                        StatusCode::FORBIDDEN | StatusCode::BAD_GATEWAY
                    ),
                    "uri={uri} got {}",
                    resp.status()
                );
            } else {
                assert_eq!(resp.status(), StatusCode::BAD_GATEWAY, "uri={uri}");
            }
            assert_eq!(*ctrl.patch_calls.lock().unwrap(), 0, "uri={uri}");
        }

        // 3. Readback miss after patch_config -> 502 Bad Gateway, ZERO raw body / secret canary echo
        *ctrl.mode.lock().unwrap() = "readback_miss";
        let miss_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/downloadclient")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(dc_payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(miss_resp.status(), StatusCode::BAD_GATEWAY);
        let miss_text = String::from_utf8(
            axum::body::to_bytes(miss_resp.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            !miss_text.contains("SONARR-CANARY-SECRET-882"),
            "canary leaked on readback miss: {miss_text}"
        );
    }

    #[tokio::test]
    async fn sonarr_wave17_deep_field_secret_scrubbing_and_ping_api_routes() {
        let tmp = std::env::temp_dir().join(format!("monarr-sonarr-w17-{}", uuid::Uuid::new_v4()));
        let ctrl = Arc::new(ExtendedSonarrControl::new(&tmp, &tmp));
        let app = build_extended_app(ctrl.clone());

        // 1. Nested *arr field secrets scrubbed BEFORE persisting sys_metadata AND in HTTP response
        let md_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v3/metadata")
                    .header("X-Api-Key", "sonarr-test-key")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "name": "Kodi Secret Test",
                            "enable": true,
                            "implementation": "XbmcMetadata",
                            "fields": [
                                { "name": "password", "value": "SONARR-CANARY-SECRET-882" },
                                { "name": "customCredentialField", "type": "password", "value": "SONARR-CANARY-TYPE-882" },
                                { "name": "customKeyField", "privacy": "apiKey", "defaultValue": "SONARR-CANARY-PRIV-882" },
                                { "name": "seriesMetadata", "value": true }
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(md_resp.status(), StatusCode::CREATED);
        let md_text = String::from_utf8(
            axum::body::to_bytes(md_resp.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        for canary in [
            "SONARR-CANARY-SECRET-882",
            "SONARR-CANARY-TYPE-882",
            "SONARR-CANARY-PRIV-882",
        ] {
            assert!(
                !md_text.contains(canary),
                "response leaked {canary}: {md_text}"
            );
        }
        let stored_blob = serde_json::to_string(&*ctrl.custom_filters.lock().unwrap()).unwrap();
        for canary in [
            "SONARR-CANARY-SECRET-882",
            "SONARR-CANARY-TYPE-882",
            "SONARR-CANARY-PRIV-882",
        ] {
            assert!(
                !stored_blob.contains(canary),
                "persisted sys_metadata leaked {canary}: {stored_blob}"
            );
        }

        // 2. P00-B GET /ping, HEAD /ping, and authenticated GET /api
        let ping_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ping_get.status(), StatusCode::OK);
        let ping_v: Value = serde_json::from_slice(
            &axum::body::to_bytes(ping_get.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ping_v["status"], "OK");

        let ping_head = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ping_head.status(), StatusCode::OK);

        let api_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(api_unauth.status(), StatusCode::UNAUTHORIZED);

        let api_ok = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api")
                    .header("X-Api-Key", "sonarr-test-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(api_ok.status(), StatusCode::OK);
        let api_v: Value = serde_json::from_slice(
            &axum::body::to_bytes(api_ok.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(api_v["current"], "v3");
    }

    #[tokio::test]
    async fn sonarr_manualimport_rejects_traversal_relative_and_symlink_paths() {
        let ctrl = Arc::new(MockSonarrControl::new());
        let app = test_app(ctrl);
        let dir = std::env::temp_dir().join(format!("monarr-sonarr-mi-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let sym_dir = dir.join("link-inbox");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&dir, &sym_dir).unwrap();

        let mut bad_queries = vec![
            "/api/v3/manualimport?folder=/downloads/../etc".to_string(),
            "/api/v3/manualimport?folder=relative/inbox".to_string(),
            "/api/v3/manualimport?folder=C:%5Cdownloads%5Cinbox".to_string(),
        ];
        #[cfg(unix)]
        bad_queries.push(format!(
            "/api/v3/manualimport?folder={}",
            sym_dir.to_string_lossy()
        ));

        for uri in bad_queries {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(&uri)
                        .header("X-Api-Key", "sonarr-test-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "GET {uri}");
        }

        for body in [
            json!([{ "path": "/downloads/../etc/passwd" }]),
            json!([{ "path": "relative/ep.mkv" }]),
            json!([{ "folder": "/downloads/../secret" }]),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/v3/manualimport")
                        .header("X-Api-Key", "sonarr-test-key")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "POST {body}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
