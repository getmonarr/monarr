pub mod arr_compat;
mod assets;
mod assistant_proxy;
pub mod auth;
mod cache;
mod dashboard;
pub mod globe;
mod handlers_core;
mod handlers_ecosystem;
mod handlers_media;
mod handlers_transfers;
pub mod lidarr_compat;
pub mod livetv_routes;
mod mcp_http;
mod middleware;
pub mod parity_routes;
mod plex_history;
pub mod prowlarr_routes;
pub mod radarr_compat;
pub mod seerr_compat;
pub mod sonarr_compat;
mod swarm_routes;
mod telemetry;
pub mod transfer_ops;
mod usenet_compat;
mod ws;

pub use assistant_proxy::diagnostics::{
    builtin_assessment, local_assessment, scrub as scrub_diagnostic, BUILTIN_DIAGNOSIS_VERSION,
};
pub use auth::{internal_plex_pin_sentinel, internal_session_auth_header};
pub use middleware::{
    internal_lan_bypass_header, validate_web_bind_security, validate_web_bind_security_with_users,
    INTERNAL_AUTH_FAILED_HEADER,
};

pub(crate) use cache::*;
pub(crate) use handlers_media::{
    apply_plex_enrichment_to_value, enrich_library_item_value, sanitize_unsigned_artwork_urls,
};
pub(crate) use middleware::{
    bytes_json_response, check_auth, check_ws_query_token, err_status, json_control_result,
    json_err, monarr_err_response, parse_optional_json_body, torznab_xml_unavailable_response,
    validate_torznab_api_key, EffectiveWebConfig, TorznabGateVerified, INTERNAL_LAN_BYPASS_HEADER,
    LAN_BYPASS_NONCE,
};
pub(crate) use telemetry::WebTelemetryState;
pub(crate) use ws::{
    send_ws_with_timeout, WsActiveGuard, WsKind, WS_IDLE_TIMEOUT, WS_PING_INTERVAL,
};

use crate::assistant_proxy::{
    api_assistant_auth_start, api_assistant_auth_status, api_assistant_auth_submit,
    api_assistant_auto_remediate, api_assistant_config_get, api_assistant_config_set,
    api_assistant_diagnose, api_assistant_incidents, api_assistant_incidents_dismiss,
    api_assistant_incidents_merge, api_assistant_incidents_retry,
    api_assistant_incidents_verification, api_assistant_install, api_assistant_install_status,
    api_assistant_ollama_pull, api_assistant_repair, api_assistant_status, api_tv_alerts_clear,
    api_tv_alerts_clear_all, api_tv_alerts_create, api_tv_alerts_list, resolved_assistant_url,
};
use crate::handlers_core::{
    api_config_get, api_config_patch, api_cutover_readiness, api_invites_create, api_invites_list,
    api_invites_redeem, api_mediaserver_status, api_metrics, api_module_toggle, api_modules_list,
    api_notifications_list, api_notifications_test, api_secrets_delete,
    api_secrets_extract_passkey, api_secrets_list, api_secrets_set, api_secrets_test,
    api_secrets_visibility_set, api_status, api_storage_scan, api_storage_stats,
    api_telemetry_record, api_telemetry_summary, asset_monarr_boot_js, asset_monarr_ui_css,
    asset_monarr_ui_js, asset_monarr_ui_wasm, favicon_svg, healthz, index_html,
    manifest_webmanifest,
};
use crate::handlers_ecosystem::{
    api_arr_discover, api_arr_port, api_ecosystem, api_email_config, api_email_provision,
    api_email_send, api_email_status, api_email_test, api_horizon_audit, api_horizon_conflicts,
    api_horizon_curate, api_horizon_next, api_horizon_premieres, api_horizon_recent,
    api_horizon_resolve_conflict, api_horizon_set_title_state, api_horizon_status,
    api_horizon_sync, api_horizon_track_title, api_livetv_channel_upsert, api_livetv_channels,
    api_livetv_import_m3u, api_livetv_m3u, api_livetv_xmltv, api_onboarding_irc_bridge,
    api_onboarding_provision_irc_bridge, api_onboarding_status, api_onboarding_test_summary,
    api_transition_artifacts, api_transition_cutover, api_transition_discover,
    api_transition_parity, api_transition_rollback, api_transition_secrets, api_transition_shadow,
    api_transition_status, api_youtube_channel_add, api_youtube_channel_delete,
    api_youtube_channel_grab_all, api_youtube_channel_poll_one, api_youtube_channel_update,
    api_youtube_channels_bulk_select, api_youtube_channels_list, api_youtube_grab,
    api_youtube_grab_wanted, api_youtube_oauth_config, api_youtube_oauth_device_poll,
    api_youtube_oauth_device_start, api_youtube_oauth_disconnect, api_youtube_oauth_web_callback,
    api_youtube_oauth_web_start, api_youtube_poll_all, api_youtube_queue_run,
    api_youtube_search_wanted, api_youtube_status, api_youtube_sync_subscriptions,
    api_youtube_video_action, api_youtube_video_channel, api_youtube_videos_list,
    asset_oauth_callback_js,
};
use crate::handlers_media::{
    api_activity_blocklist, api_activity_blocklist_delete, api_activity_history,
    api_activity_queue, api_artwork_candidates, api_artwork_pin, api_buckets_create,
    api_buckets_delete, api_buckets_list, api_buckets_update, api_calendar, api_calendar_ics,
    api_collections, api_collections_sync_plex, api_hunt_run, api_hygiene_evaluate,
    api_integrity_scan, api_library_add, api_library_discover, api_library_external_id_add,
    api_library_grab, api_library_interactive_search, api_library_list, api_library_node_add,
    api_library_node_monitor, api_library_nodes, api_library_provenance, api_library_rename_apply,
    api_library_rename_preview, api_library_search, api_manual_import_execute,
    api_manual_import_preview, api_metadata_lookup, api_metadata_refresh, api_metadata_status,
    api_movie_detail, api_movie_update, api_movies_collection_delete, api_movies_collection_update,
    api_movies_collections, api_movies_exclusion_add, api_movies_exclusion_delete,
    api_movies_exclusions_list, api_movies_refresh_metadata, api_movies_rss_sync, api_naming_get,
    api_naming_set, api_plex_artwork_signed, api_plex_auth_pin_apply, api_plex_auth_pin_check,
    api_plex_auth_pin_create, api_plex_drift, api_plex_drift_ignore, api_plex_drift_link,
    api_plex_item_match_apply, api_plex_item_matches, api_plex_item_refresh, api_plex_scan,
    api_plex_section_empty_trash, api_plex_sessions, api_plex_status, api_plex_sync, api_plex_test,
    api_policy_bundles, api_policy_sync, api_profiles_cf_list, api_profiles_cf_upsert,
    api_profiles_delay_list, api_profiles_quality_definitions_list,
    api_profiles_quality_definitions_upsert, api_profiles_quality_list,
    api_profiles_quality_upsert, api_profiles_release_list, api_request_approve,
    api_request_decline, api_request_delete, api_requests_list, api_requests_submit,
    api_retention_evaluate, api_retention_queue_execute, api_retention_queue_list,
    api_retention_queue_restore, api_retention_rule_delete, api_retention_rule_upsert,
    api_retention_rules_list, api_scoring_explain, api_subtitles_scan, api_transcode_execute,
    api_transcode_plan, api_tv_detail, api_tv_monitor, api_tv_refresh_metadata,
    api_tv_release_metrics, api_tv_rss_sync, api_unified_search, api_unified_search_add,
    api_wanted_cutoff, api_wanted_cutoff_search, api_wanted_missing, api_wanted_missing_search,
    api_wanted_unreleased,
};
use crate::handlers_transfers::{
    api_crossseed_btn_hashes, api_guardian_audit, api_guardian_btn_account, api_guardian_btn_intel,
    api_guardian_btn_sync, api_guardian_history, api_guardian_prune, api_indexer_test,
    api_indexers_delete, api_indexers_list, api_indexers_presets, api_indexers_sync,
    api_indexers_upsert, api_library_node_priority, api_racer_filter_delete,
    api_racer_filter_upsert, api_racer_filters_list, api_racer_status, api_search,
    api_transfer_add, api_transfer_attempts, api_transfer_badges, api_transfer_ban_peers,
    api_transfer_bindings, api_transfer_blocklist, api_transfer_control, api_transfer_diagnose,
    api_transfer_file_priority, api_transfer_inspect, api_transfer_limits_get,
    api_transfer_limits_set, api_transfer_location, api_transfer_migrate, api_transfer_routing_get,
    api_transfer_routing_set, api_transfer_staging_receipt_restore,
    api_transfer_staging_receipts_list, api_transfer_trackers, api_transfer_tune,
    api_transfers_list, api_transfers_wall,
};
use crate::mcp_http::{api_events_recent, api_mcp_audit_list, mcp_http_handler};
use crate::middleware::{
    arr_compat_gate_middleware, lidarr_compat_gate_middleware, local_lan_auth_middleware,
    prowlarr_gate_middleware, require_module_middleware, security_headers_middleware,
    seerr_compat_gate_middleware, torznab_gate_middleware, AuthRateLimiter, CompatRouterGateState,
};
use crate::telemetry::{
    api_web_errors_config, api_web_errors_dismiss, api_web_errors_list, api_web_errors_remediate,
    api_web_telemetry, api_web_telemetry_client_error, web_telemetry_middleware,
};
use crate::ws::ws_events;
use async_trait::async_trait;
use axum::extract::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::delete;
use axum::routing::get;
use axum::routing::patch;
use axum::routing::post;
use axum::routing::put;
use axum::Router;
use monarr_core::config::WebConfig;
use monarr_core::EventBus;
use monarr_core::Module;
use monarr_core::ModuleId;
use monarr_core::MonarrError;
use monarr_core::MonarrEvent;
use monarr_core::Result;
use monarr_kernel::ControlPlane;
use monarr_kernel::McpHttpBridge;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tower::Layer as _;
use tracing::info;
use tracing::warn;

#[derive(Clone)]
pub struct WebAppState {
    pub cfg: WebConfig,
    pub control: Arc<dyn ControlPlane>,
    pub mcp: Option<Arc<dyn McpHttpBridge>>,
    pub events: EventBus,
}

pub fn build_router(state: WebAppState, extra_media_router: Option<Router>) -> Router {
    build_router_with_livetv(state, extra_media_router, None)
}

pub fn build_router_with_swarm_torznab(
    state: WebAppState,
    extra_media_router: Option<Router>,
    swarm_torznab: Option<Arc<dyn prowlarr_routes::parity_ext::SwarmTorznabProvider>>,
) -> Router {
    let web_tel = Arc::new(WebTelemetryState::with_runtime(
        state.events.clone(),
        resolved_assistant_url(&state.cfg),
    ));
    build_router_with_telemetry_live_config_and_livetv_and_swarm(
        state,
        extra_media_router,
        None,
        web_tel,
        None,
        None,
        swarm_torznab,
    )
}

pub fn build_router_with_livetv(
    state: WebAppState,
    extra_media_router: Option<Router>,
    extra_livetv_router: Option<Router>,
) -> Router {
    let web_tel = Arc::new(WebTelemetryState::with_runtime(
        state.events.clone(),
        resolved_assistant_url(&state.cfg),
    ));
    build_router_with_telemetry_live_config_and_livetv(
        state,
        extra_media_router,
        extra_livetv_router,
        web_tel,
        None,
        None,
    )
}

pub fn build_router_with_live_config(
    state: WebAppState,
    extra_media_router: Option<Router>,
    live_web_cfg: Arc<tokio::sync::RwLock<WebConfig>>,
) -> Router {
    let web_tel = Arc::new(WebTelemetryState::with_runtime(
        state.events.clone(),
        resolved_assistant_url(&state.cfg),
    ));
    build_router_with_telemetry_live_config_and_livetv(
        state,
        extra_media_router,
        None,
        web_tel,
        Some(live_web_cfg),
        None,
    )
}

#[cfg(test)]
pub(crate) fn build_router_with_telemetry(
    state: WebAppState,
    extra_media_router: Option<Router>,
    web_tel: Arc<WebTelemetryState>,
) -> Router {
    build_router_with_telemetry_live_config_and_livetv(
        state,
        extra_media_router,
        None,
        web_tel,
        None,
        None,
    )
}

/// Only literal paths outside existing namespaces can bypass session auth for MCP.
pub fn validate_mcp_path(path: &str) -> Result<()> {
    let invalid =
        || monarr_core::MonarrError::Config(format!("invalid or reserved mcp.http_path: {path}"));
    let segments = path.strip_prefix('/').ok_or_else(invalid)?;
    if segments.split('/').any(|s| {
        s.is_empty()
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    }) || matches!(
        segments.split('/').next(),
        Some(
            "api"
                | "assets"
                | "media"
                | "hdhr"
                | "xc"
                | "livetv"
                | "torznab"
                | "sabnzbd"
                | "nzbget"
                | "prowlarr"
                | "radarr"
                | "sonarr"
                | "lidarr"
                | "seerr"
                | "ws"
                | "healthz"
                | "livez"
                | "readyz"
                | "library"
                | "requests"
                | "overview"
                | "ops"
                | "settings"
                | "globe"
                | "calendar"
                | "schedule"
                | "pipeline"
        )
    ) {
        return Err(invalid());
    }
    Ok(())
}

fn build_router_with_telemetry_live_config_and_livetv(
    state: WebAppState,
    extra_media_router: Option<Router>,
    extra_livetv_router: Option<Router>,
    web_tel: Arc<WebTelemetryState>,
    live_web_cfg: Option<Arc<tokio::sync::RwLock<WebConfig>>>,
    reaper_cancel: Option<CancellationToken>,
) -> Router {
    build_router_with_telemetry_live_config_and_livetv_and_swarm(
        state,
        extra_media_router,
        extra_livetv_router,
        web_tel,
        live_web_cfg,
        reaper_cancel,
        None,
    )
}

fn build_router_with_telemetry_live_config_and_livetv_and_swarm(
    state: WebAppState,
    extra_media_router: Option<Router>,
    extra_livetv_router: Option<Router>,
    web_tel: Arc<WebTelemetryState>,
    live_web_cfg: Option<Arc<tokio::sync::RwLock<WebConfig>>>,
    reaper_cancel: Option<CancellationToken>,
    swarm_torznab: Option<Arc<dyn prowlarr_routes::parity_ext::SwarmTorznabProvider>>,
) -> Router {
    if state.cfg.assistant_native_incidents || state.cfg.assistant_builtin_diagnosis {
        let _ = web_tel.native_incidents.set(Arc::downgrade(&state.control));
    }
    let mut app = Router::new()
        .route("/livez", get(|| async { "ok" }))
        .route("/readyz", get(handlers_core::readyz))
        .route("/healthz", get(healthz))
        .route("/favicon.ico", get(favicon_svg))
        .route("/manifest.webmanifest", get(manifest_webmanifest))
        .route(
            "/requests/manifest.webmanifest",
            get(handlers_core::requests_manifest_webmanifest),
        )
        .route("/requests/sw.js", get(handlers_core::requests_sw_js))
        .route(
            "/requests/icon-192.png",
            get(handlers_core::requests_icon_192_png),
        )
        .route(
            "/requests/icon-512.png",
            get(handlers_core::requests_icon_512_png),
        )
        .route(
            "/requests/apple-touch-icon.png",
            get(handlers_core::requests_apple_touch_icon_png),
        )
        .route("/api/v1/health", get(healthz))
        .route("/api/v1/dashboard/health", get(dashboard::health))
        .route("/", get(index_html))
        .route("/overview", get(index_html))
        .route("/library", get(index_html))
        .route("/library/{*rest}", get(index_html))
        .route("/calendar", get(index_html))
        .route("/schedule", get(index_html))
        .route("/schedule/{*rest}", get(index_html))
        .route("/requests", get(index_html))
        .route("/requests/{*rest}", get(index_html))
        .route("/pipeline", get(index_html))
        .route("/pipeline/{*rest}", get(index_html))
        .route("/globe", get(index_html))
        .route("/ops", get(index_html))
        .route("/ops/{*rest}", get(index_html))
        .route("/settings", get(index_html))
        .route("/settings/{*rest}", get(index_html))
        .route("/assets/monarr-ui.css", get(asset_monarr_ui_css))
        .route("/assets/monarr-ui.js", get(asset_monarr_ui_js))
        .route("/assets/monarr-ui.wasm", get(asset_monarr_ui_wasm))
        .route(
            "/assets/monarr-admin.wasm",
            get(handlers_core::asset_monarr_admin_wasm),
        )
        .route(
            "/assets/monarr-settings.wasm",
            get(handlers_core::asset_monarr_settings_wasm),
        )
        .route("/assets/monarr-boot.js", get(asset_monarr_boot_js))
        .route("/assets/monarr-player.js", get(assets::player_js))
        .route("/assets/monarr-reader.js", get(assets::reader_js))
        .route("/assets/monarr-backlog.js", get(assets::backlog_js))
        .route("/assets/monarr-workflows.js", get(assets::workflows_js))
        .route("/assets/oauth-callback.js", get(asset_oauth_callback_js))
        .route(
            "/assets/oauth-callback.css",
            get(handlers_ecosystem::asset_oauth_callback_css),
        )
        .route("/api/v1/status", get(api_status))
        .route(
            "/api/v1/system/cutover-readiness",
            get(api_cutover_readiness),
        )
        .route("/api/v1/modules", get(api_modules_list))
        .route("/api/v1/modules/{id}/toggle", post(api_module_toggle))
        .route("/api/v1/config", get(api_config_get))
        .route("/api/v1/config", patch(api_config_patch))
        .route(
            "/api/v1/indexers",
            get(api_indexers_list).post(api_indexers_upsert),
        )
        .route("/api/v1/indexers/presets", get(api_indexers_presets))
        .route("/api/v1/indexers/sync", post(api_indexers_sync))
        .route(
            "/api/v1/indexers/{id}",
            patch(prowlarr_routes::api_indexers_patch).delete(api_indexers_delete),
        )
        .route("/api/v1/indexers/{id}/test", post(api_indexer_test))
        .route("/api/v1/search", get(api_search))
        .route("/api/v1/search/unified", get(api_unified_search))
        .route("/api/v1/search/add", post(api_unified_search_add))
        .route(
            "/api/v1/buckets",
            get(api_buckets_list).post(api_buckets_create),
        )
        .route(
            "/api/v1/buckets/{id}",
            patch(api_buckets_update).delete(api_buckets_delete),
        )
        .route("/api/v1/transfers", get(api_transfers_list))
        .route("/api/v1/transfers/badges", get(api_transfer_badges))
        .route("/api/v1/transfers/wall", get(api_transfers_wall))
        .route(
            "/api/v1/transfers",
            post(api_transfer_add).layer(axum::extract::DefaultBodyLimit::max(12 * 1024 * 1024)),
        )
        .route(
            "/api/v1/transfers/limits",
            get(api_transfer_limits_get)
                .put(api_transfer_limits_set)
                .post(api_transfer_limits_set),
        )
        .route("/api/v1/transfers/routing", get(api_transfer_routing_get))
        .route("/api/v1/transfers/routing", post(api_transfer_routing_set))
        .route("/api/v1/transfers/migrate", post(api_transfer_migrate))
        .route("/api/v1/transfers/ban-peers", post(api_transfer_ban_peers))
        .route(
            "/api/v1/transfers/staging-receipts",
            get(api_transfer_staging_receipts_list),
        )
        .route(
            "/api/v1/transfers/staging-receipts/{receipt_id}/restore",
            post(api_transfer_staging_receipt_restore),
        )
        .route("/api/v1/transfers/{hash}", get(api_transfer_inspect))
        .route(
            "/api/v1/transfers/{hash}/attempts",
            get(api_transfer_attempts),
        )
        .route(
            "/api/v1/transfers/{hash}/usenet/{instance}",
            get(handlers_transfers::api_usenet_job).post(handlers_transfers::api_usenet_edit),
        )
        .route(
            "/api/v1/transfers/{hash}/diagnose",
            get(api_transfer_diagnose),
        )
        .route("/api/v1/metrics", get(api_metrics))
        .route(
            "/api/v1/transfers/{hash}/control",
            post(api_transfer_control),
        )
        .route("/api/v1/transfers/{hash}/tune", patch(api_transfer_tune))
        .route(
            "/api/v1/transfers/{hash}/location",
            post(api_transfer_location),
        )
        .route(
            "/api/v1/transfers/{hash}/file-priority",
            post(api_transfer_file_priority),
        )
        .route(
            "/api/v1/transfers/{hash}/bindings",
            put(api_transfer_bindings),
        )
        .route(
            "/api/v1/transfers/{hash}/trackers",
            post(api_transfer_trackers),
        )
        .route(
            "/api/v1/library/quality",
            get(handlers_media::api_library_quality),
        )
        .route(
            "/api/v1/library/duplicates",
            post(handlers_media::api_library_duplicates),
        )
        .route(
            "/api/v1/library/cleanup",
            get(handlers_media::api_library_cleanup)
                .post(handlers_media::api_library_cleanup_action),
        )
        .route(
            "/api/v1/library/storage",
            get(handlers_media::api_library_storage)
                .post(handlers_media::api_library_storage_review),
        )
        .route("/api/v1/library", get(api_library_list))
        .route("/api/v1/library", post(api_library_add))
        .route(
            "/api/v1/library/bulk/monitor",
            post(handlers_media::api_library_monitor_selection),
        )
        .route("/api/v1/library/discover", post(api_library_discover))
        .route("/api/v1/storage/stats", get(api_storage_stats))
        .route("/api/v1/storage/scan", post(api_storage_scan))
        .route(
            "/api/v1/library/{id}/provenance",
            get(api_library_provenance),
        )
        .route("/api/v1/library/{id}/search", post(api_library_search))
        .route("/api/v1/library/{id}/grab", post(api_library_grab))
        .route("/api/v1/library/{id}/nodes", get(api_library_nodes))
        .route("/api/v1/library/{id}/nodes", post(api_library_node_add))
        .route(
            "/api/v1/library/{id}/nodes/{node_id}/priority",
            post(api_library_node_priority),
        )
        .route(
            "/api/v1/library/{id}/external-ids",
            post(api_library_external_id_add),
        )
        .route(
            "/api/v1/transfers/{hash}/blocklist",
            post(api_transfer_blocklist),
        )
        .route("/api/v1/ecosystem", get(api_ecosystem))
        .route("/api/v1/hunt/run", post(api_hunt_run))
        .route("/api/v1/hygiene/evaluate", post(api_hygiene_evaluate))
        .route("/api/v1/subtitles/scan", post(api_subtitles_scan))
        .route("/api/v1/transcode/plan", post(api_transcode_plan))
        .route("/api/v1/transcode/execute", post(api_transcode_execute))
        .route("/api/v1/integrity/scan", post(api_integrity_scan))
        .route("/api/v1/collections", get(api_collections))
        .route(
            "/api/v1/collections/sync-plex",
            post(api_collections_sync_plex),
        )
        .route("/api/v1/policy/bundles", get(api_policy_bundles))
        .route("/api/v1/policy/sync", post(api_policy_sync))
        .route("/api/v1/requests", get(api_requests_list))
        .route("/api/v1/requests", post(api_requests_submit))
        .route(
            "/api/v1/requests/{id}",
            get(auth::api_seerr_request_get)
                .patch(auth::api_seerr_request_edit)
                .put(auth::api_seerr_request_edit)
                .delete(api_request_delete),
        )
        .route("/api/v1/requests/{id}/approve", post(api_request_approve))
        .route("/api/v1/requests/{id}/decline", post(api_request_decline))
        .route("/api/v1/retention/evaluate", post(api_retention_evaluate))
        .route(
            "/api/v1/retention/rules",
            get(api_retention_rules_list).post(api_retention_rule_upsert),
        )
        .route(
            "/api/v1/retention/rules/{id}",
            delete(api_retention_rule_delete),
        )
        .route("/api/v1/retention/queue", get(api_retention_queue_list))
        .route(
            "/api/v1/retention/queue/execute",
            post(api_retention_queue_execute),
        )
        .route(
            "/api/v1/retention/queue/{operation}/restore",
            post(api_retention_queue_restore),
        )
        .route(
            "/api/v1/retention/execute",
            post(api_retention_queue_execute),
        )
        .route("/api/v1/telemetry", get(api_telemetry_summary))
        .route("/api/v1/telemetry/events", post(api_telemetry_record))
        .route(
            "/api/v1/notifications",
            get(api_notifications_list).post(auth::api_notif_channel_upsert),
        )
        .route("/api/v1/notifications/test", post(api_notifications_test))
        .route("/api/v1/invites", get(api_invites_list))
        .route("/api/v1/invites", post(api_invites_create))
        .route("/api/v1/invites/redeem", post(api_invites_redeem))
        .route("/api/v1/livetv/channels", get(api_livetv_channels))
        .route("/api/v1/livetv/channels", post(api_livetv_channel_upsert))
        .route("/api/v1/livetv/import-m3u", post(api_livetv_import_m3u))
        .route("/api/v1/livetv/playlist.m3u", get(api_livetv_m3u))
        .route("/api/v1/livetv/epg.xml", get(api_livetv_xmltv))
        .route("/api/v1/arr/discover", get(api_arr_discover))
        .route("/api/v1/arr/port", post(api_arr_port))
        .route("/api/v1/transition/status", get(api_transition_status))
        .route("/api/v1/transition/discover", post(api_transition_discover))
        .route("/api/v1/transition/secrets", post(api_transition_secrets))
        .route("/api/v1/transition/shadow", post(api_transition_shadow))
        .route("/api/v1/transition/parity", post(api_transition_parity))
        .route("/api/v1/transition/cutover", post(api_transition_cutover))
        .route("/api/v1/transition/rollback", post(api_transition_rollback))
        .route(
            "/api/v1/transition/artifacts",
            get(api_transition_artifacts),
        )
        .route("/api/v1/calendar", get(api_calendar))
        .route("/api/v1/calendar.ics", get(api_calendar_ics))
        .route(
            "/api/v1/feeds/rss/prune",
            post(parity_routes::api_rss_feeds_prune),
        )
        .route("/api/v1/scoring/explain", get(api_scoring_explain))
        .route(
            "/api/v1/tv/{id}",
            get(api_tv_detail)
                .patch(parity_routes::api_tv_update)
                .delete(parity_routes::api_library_delete),
        )
        .route("/api/v1/tv/{id}/monitor", post(api_tv_monitor))
        .route(
            "/api/v1/library/{id}/nodes/{node_id}",
            patch(api_library_node_monitor),
        )
        .route("/api/v1/movies/rss-sync", post(api_movies_rss_sync))
        .route(
            "/api/v1/movies/refresh-metadata",
            post(api_movies_refresh_metadata),
        )
        .route("/api/v1/movies/collections", get(api_movies_collections))
        .route(
            "/api/v1/movies/collections/{id}",
            get(parity_routes::api_movies_collection_detail)
                .patch(api_movies_collection_update)
                .delete(api_movies_collection_delete),
        )
        .route(
            "/api/v1/movies/exclusions",
            get(api_movies_exclusions_list).post(api_movies_exclusion_add),
        )
        .route(
            "/api/v1/movies/exclusions/{id}",
            delete(api_movies_exclusion_delete),
        )
        .route(
            "/api/v1/movies/{id}",
            get(api_movie_detail)
                .patch(api_movie_update)
                .delete(parity_routes::api_library_delete),
        )
        .route(
            "/api/v1/library/{id}/interactive-search",
            post(api_library_interactive_search),
        )
        .route(
            "/api/v1/manual-import",
            get(api_manual_import_preview).post(api_manual_import_execute),
        )
        .route("/api/v1/wanted/missing", get(api_wanted_missing))
        .route(
            "/api/v1/wanted/missing/search",
            post(api_wanted_missing_search),
        )
        .route("/api/v1/wanted/unreleased", get(api_wanted_unreleased))
        .route("/api/v1/wanted/cutoff", get(api_wanted_cutoff))
        .route(
            "/api/v1/wanted/cutoff/search",
            post(api_wanted_cutoff_search),
        )
        .route("/api/v1/activity/queue", get(api_activity_queue))
        .route("/api/v1/activity/history", get(api_activity_history))
        .route("/api/v1/activity/blocklist", get(api_activity_blocklist))
        .route(
            "/api/v1/activity/blocklist/{id}",
            delete(api_activity_blocklist_delete),
        )
        .route(
            "/api/v1/library/{id}/rename-preview",
            get(api_library_rename_preview),
        )
        .route(
            "/api/v1/library/{id}/rename-apply",
            post(api_library_rename_apply),
        )
        .route(
            "/api/v1/profiles/quality",
            get(api_profiles_quality_list).post(api_profiles_quality_upsert),
        )
        .route(
            "/api/v1/profiles/quality-definitions",
            get(api_profiles_quality_definitions_list).put(api_profiles_quality_definitions_upsert),
        )
        .route(
            "/api/v1/profiles/custom-formats",
            get(api_profiles_cf_list).post(api_profiles_cf_upsert),
        )
        .route(
            "/api/v1/profiles/delay",
            get(api_profiles_delay_list).post(parity_routes::api_delay_profile_upsert),
        )
        .route(
            "/api/v1/profiles/release",
            get(api_profiles_release_list).post(parity_routes::api_release_profile_upsert),
        )
        .route(
            "/api/v1/naming/{kind}",
            get(api_naming_get)
                .put(api_naming_set)
                .patch(api_naming_set),
        )
        .route("/api/v1/guardian/audit", get(api_guardian_audit))
        .route("/api/v1/guardian/prune", post(api_guardian_prune))
        .route("/api/v1/guardian/history", get(api_guardian_history))
        .route(
            "/api/v1/guardian/btn-account",
            get(api_guardian_btn_account),
        )
        .route("/api/v1/guardian/btn-sync", post(api_guardian_btn_sync))
        .route("/api/v1/guardian/btn-intel", get(api_guardian_btn_intel))
        .route(
            "/api/v1/crossseed/btn-hashes",
            post(api_crossseed_btn_hashes),
        )
        .route("/api/v1/secrets", get(api_secrets_list))
        .route(
            "/api/v1/secrets/visibility",
            post(api_secrets_visibility_set),
        )
        .route(
            "/api/v1/secrets/extract-passkey",
            post(api_secrets_extract_passkey)
                .layer(axum::extract::DefaultBodyLimit::max(12 * 1024 * 1024)),
        )
        .route(
            "/api/v1/secrets/{key}",
            post(api_secrets_set).delete(api_secrets_delete),
        )
        .route("/api/v1/secrets/{key}/test", post(api_secrets_test))
        .route("/api/v1/mediaserver/status", get(api_mediaserver_status))
        .route("/api/v1/plex/status", get(api_plex_status))
        .route("/api/v1/plex/sessions", get(api_plex_sessions))
        .route("/api/v1/plex/drift", get(api_plex_drift))
        .route("/api/v1/plex/drift/link", post(api_plex_drift_link))
        .route("/api/v1/plex/drift/ignore", post(api_plex_drift_ignore))
        .route(
            "/api/v1/plex/items/{rating_key}/matches",
            get(api_plex_item_matches),
        )
        .route(
            "/api/v1/plex/items/{rating_key}/match",
            post(api_plex_item_match_apply),
        )
        .route(
            "/api/v1/plex/items/{rating_key}/refresh",
            post(api_plex_item_refresh),
        )
        .route(
            "/api/v1/plex/sections/{section_key}/empty-trash",
            post(api_plex_section_empty_trash),
        )
        .route("/api/v1/plex/sync", post(api_plex_sync))
        .route("/api/v1/plex/scan", post(api_plex_scan))
        .route("/api/v1/plex/test", post(api_plex_test))
        .route("/api/v1/plex/auth/pin", post(api_plex_auth_pin_create))
        .route("/api/v1/plex/auth/pin/{id}", get(api_plex_auth_pin_check))
        .route(
            "/api/v1/plex/auth/pin/{id}/apply",
            post(api_plex_auth_pin_apply),
        )
        .route(
            "/api/v1/plex/history/aggregate",
            get(plex_history::api_plex_history_aggregate),
        )
        .route(
            "/api/v1/plex/history/combined",
            get(plex_history::api_plex_history_combined),
        )
        .route(
            "/api/v1/plex/history/combined/export",
            get(plex_history::api_plex_history_combined_export),
        )
        .route(
            "/api/v1/plex/history/export",
            get(plex_history::api_plex_history_export),
        )
        .route("/api/v1/artwork/{item_id}", get(api_plex_artwork_signed))
        .route("/api/v1/metadata/status", get(api_metadata_status))
        .route("/api/v1/metadata/lookup", get(api_metadata_lookup))
        .route("/api/v1/metadata/refresh", post(api_metadata_refresh))
        .route(
            "/api/v1/library/{id}/artwork/candidates",
            get(api_artwork_candidates),
        )
        .route("/api/v1/library/{id}/artwork/pin", post(api_artwork_pin))
        .route("/api/v1/horizon/status", get(api_horizon_status))
        .route("/api/v1/horizon/recent", get(api_horizon_recent))
        .route("/api/v1/horizon/premieres", get(api_horizon_premieres))
        .route("/api/v1/horizon/next", get(api_horizon_next))
        .route("/api/v1/horizon/conflicts", get(api_horizon_conflicts))
        .route("/api/v1/horizon/audit", get(api_horizon_audit))
        .route("/api/v1/horizon/sync", post(api_horizon_sync))
        .route("/api/v1/horizon/curate", post(api_horizon_curate))
        .route(
            "/api/v1/horizon/conflicts/{id}/resolve",
            post(api_horizon_resolve_conflict),
        )
        .route(
            "/api/v1/horizon/titles/{id}/track",
            post(api_horizon_track_title),
        )
        .route(
            "/api/v1/horizon/titles/{id}/state",
            post(api_horizon_set_title_state),
        )
        .route("/api/v1/events/recent", get(api_events_recent))
        .route("/api/v1/assistant/status", get(api_assistant_status))
        .route(
            "/api/v1/assistant/config",
            get(api_assistant_config_get).post(api_assistant_config_set),
        )
        .route("/api/v1/assistant/install", post(api_assistant_install))
        .route(
            "/api/v1/assistant/install/status",
            get(api_assistant_install_status),
        )
        .route(
            "/api/v1/assistant/auth/start",
            post(api_assistant_auth_start),
        )
        .route(
            "/api/v1/assistant/auth/submit",
            post(api_assistant_auth_submit),
        )
        .route(
            "/api/v1/assistant/auth/status",
            get(api_assistant_auth_status),
        )
        .route(
            "/api/v1/assistant/ollama/pull",
            post(api_assistant_ollama_pull),
        )
        .route("/api/v1/assistant/diagnose", post(api_assistant_diagnose))
        .route("/api/v1/assistant/repair", post(api_assistant_repair))
        .route("/api/v1/assistant/incidents", get(api_assistant_incidents))
        .route(
            "/api/v1/assistant/auto-remediate",
            post(api_assistant_auto_remediate),
        )
        .route(
            "/api/v1/assistant/incidents/dismiss",
            post(api_assistant_incidents_dismiss),
        )
        .route(
            "/api/v1/assistant/incidents/retry",
            post(api_assistant_incidents_retry),
        )
        .route(
            "/api/v1/assistant/incidents/{id}/verification",
            post(api_assistant_incidents_verification),
        )
        .route(
            "/api/v1/assistant/incidents/{id}/merge",
            post(api_assistant_incidents_merge),
        )
        .route(
            "/api/v1/tv-alerts",
            get(api_tv_alerts_list).post(api_tv_alerts_create),
        )
        .route("/api/v1/tv-alerts/clear-all", post(api_tv_alerts_clear_all))
        .route("/api/v1/tv-alerts/{id}/clear", post(api_tv_alerts_clear))
        .route("/api/v1/tv/rss-sync", post(api_tv_rss_sync))
        .route("/api/v1/tv/refresh-metadata", post(api_tv_refresh_metadata))
        .route("/api/v1/tv/release-metrics", get(api_tv_release_metrics))
        .route("/api/v1/racer/status", get(api_racer_status))
        .route(
            "/api/v1/racer/filters",
            get(api_racer_filters_list).post(api_racer_filter_upsert),
        )
        .route(
            "/api/v1/racer/filters/{id}",
            delete(api_racer_filter_delete),
        )
        .route("/api/v1/email/status", get(api_email_status))
        .route("/api/v1/email/config", put(api_email_config))
        .route("/api/v1/email/provision", post(api_email_provision))
        .route("/api/v1/email/test", post(api_email_test))
        .route("/api/v1/email/send", post(api_email_send))
        .route("/api/v1/onboarding/status", get(api_onboarding_status))
        .route(
            "/api/v1/onboarding/irc-bridge",
            put(api_onboarding_irc_bridge),
        )
        .route(
            "/api/v1/onboarding/irc-bridge/provision",
            post(api_onboarding_provision_irc_bridge),
        )
        .route(
            "/api/v1/onboarding/test-summary",
            post(api_onboarding_test_summary),
        )
        .route("/api/v1/youtube/status", get(api_youtube_status))
        .route(
            "/api/v1/youtube/oauth/config",
            post(api_youtube_oauth_config),
        )
        .route(
            "/api/v1/youtube/oauth/device/start",
            post(api_youtube_oauth_device_start),
        )
        .route(
            "/api/v1/youtube/oauth/device/poll",
            post(api_youtube_oauth_device_poll),
        )
        .route(
            "/api/v1/youtube/oauth/start",
            post(api_youtube_oauth_web_start),
        )
        .route(
            "/api/v1/youtube/oauth/callback",
            get(api_youtube_oauth_web_callback),
        )
        .route(
            "/api/v1/youtube/oauth/disconnect",
            post(api_youtube_oauth_disconnect),
        )
        .route(
            "/api/v1/youtube/subscriptions/sync",
            post(api_youtube_sync_subscriptions),
        )
        .route(
            "/api/v1/youtube/channels",
            get(api_youtube_channels_list).post(api_youtube_channel_add),
        )
        .route(
            "/api/v1/youtube/channels/bulk-select",
            post(api_youtube_channels_bulk_select),
        )
        .route(
            "/api/v1/youtube/channels/{id}",
            patch(api_youtube_channel_update).delete(api_youtube_channel_delete),
        )
        .route(
            "/api/v1/youtube/channels/{id}/poll",
            post(api_youtube_channel_poll_one),
        )
        .route(
            "/api/v1/youtube/channels/{id}/grab-all",
            post(api_youtube_channel_grab_all),
        )
        .route("/api/v1/youtube/poll", post(api_youtube_poll_all))
        .route("/api/v1/youtube/videos", get(api_youtube_videos_list))
        .route(
            "/api/v1/youtube/videos/{id}/channel",
            get(api_youtube_video_channel),
        )
        .route("/api/v1/youtube/grab", post(api_youtube_grab))
        .route(
            "/api/v1/youtube/search-wanted",
            post(api_youtube_search_wanted),
        )
        .route("/api/v1/youtube/grab-wanted", post(api_youtube_grab_wanted))
        .route(
            "/api/v1/youtube/videos/{id}/action",
            post(api_youtube_video_action),
        )
        .route("/api/v1/youtube/queue/run", post(api_youtube_queue_run))
        .route("/assets/world-land.bin", get(globe::asset_world_land))
        .route("/assets/world-borders.bin", get(globe::asset_world_borders))
        .route("/assets/world-fiber.bin", get(globe::asset_world_fiber))
        .route("/assets/globe.js", get(globe::asset_globe_js))
        .route("/assets/monarr-globe.js", get(globe::asset_geometry_js))
        .route("/assets/monarr-globe.wasm", get(globe::asset_geometry_wasm))
        .route("/assets/monarr-swarm.css", get(assets::swarm_css))
        .route("/assets/monarr-swarm.js", get(assets::swarm_js))
        .route("/assets/monarr-swarm.wasm", get(assets::swarm_wasm))
        .route("/api/v1/globe/status", get(globe::api_globe_status))
        .route("/api/v1/globe/snapshot", get(globe::api_globe_snapshot))
        .route("/api/v1/globe/history", get(globe::api_globe_history))
        .route("/api/v1/globe/ban-peer", post(globe::api_globe_ban_peer))
        .route("/api/v1/globe/home", post(globe::api_globe_set_home))
        .route("/api/v1/globe/geocode", get(globe::api_globe_geocode))
        .route(
            "/api/v1/globe/atlas/download",
            post(globe::api_globe_download_atlas),
        )
        .route("/ws/globe", get(globe::ws_globe))
        .route("/ws/events", get(ws_events))
        .route("/api/v1/web/telemetry", get(api_web_telemetry))
        .route(
            "/api/v1/web/telemetry/client-error",
            post(api_web_telemetry_client_error),
        )
        .route("/api/v1/web/errors", get(api_web_errors_list))
        .route("/api/v1/web/errors/config", post(api_web_errors_config))
        .route(
            "/api/v1/web/errors/{fingerprint}/remediate",
            post(api_web_errors_remediate),
        )
        .route(
            "/api/v1/web/errors/{fingerprint}/dismiss",
            post(api_web_errors_dismiss),
        )
        .route("/api/v1/mcp/audit", get(api_mcp_audit_list))
        .route(
            state.mcp.as_ref().map_or("/mcp", |m| m.http_path()),
            post(mcp_http_handler).layer(axum::extract::DefaultBodyLimit::max(
                state
                    .mcp
                    .as_ref()
                    .map(|m| m.max_message_bytes())
                    .unwrap_or(24 * 1024 * 1024),
            )),
        )
        .with_state(state.clone());

    let compat_gate = CompatRouterGateState {
        boot_cfg: state.cfg.clone(),
        control: Arc::clone(&state.control),
        live_web_cfg: live_web_cfg.clone(),
    };
    app = app
        .merge(auth::router().with_state(state.clone()))
        .merge(transfer_ops::router().with_state(state.clone()))
        .merge(radarr_compat::native_transfer_path_mappings_router().with_state(state.clone()))
        .merge(seerr_compat::native_requests_extensions_router().with_state(state.clone()))
        .merge(usenet_compat::router().with_state(state.clone()))
        .merge(prowlarr_routes::indexer_parity_router().with_state(state.clone()))
        .merge(
            prowlarr_routes::prowlarr_router()
                .with_state(state.clone())
                .layer(axum::middleware::from_fn_with_state(
                    compat_gate.clone(),
                    prowlarr_gate_middleware,
                )),
        )
        .merge(parity_routes::router().with_state(state.clone()))
        .merge(livetv_routes::router().with_state(state.clone()))
        .merge(swarm_routes::router(state.clone()).with_state(state.clone()))
        .merge({
            let mut torznab = prowlarr_routes::torznab_router().with_state(state.clone());
            if let Some(prov) = swarm_torznab {
                torznab = torznab.layer(Extension(prov));
            }
            torznab.layer(axum::middleware::from_fn_with_state(
                compat_gate.clone(),
                torznab_gate_middleware,
            ))
        })
        .nest(
            "/sonarr",
            sonarr_compat::router()
                .with_state(state.clone())
                .layer(axum::middleware::from_fn_with_state(
                    (Arc::clone(&state.control), ModuleId::MediaTv),
                    require_module_middleware,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    (compat_gate.clone(), arr_compat::ArrCompatDomain::Sonarr),
                    arr_compat_gate_middleware,
                )),
        )
        .nest(
            "/radarr",
            radarr_compat::router()
                .with_state(state.clone())
                .layer(axum::middleware::from_fn_with_state(
                    (Arc::clone(&state.control), ModuleId::MediaMovies),
                    require_module_middleware,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    (compat_gate.clone(), arr_compat::ArrCompatDomain::Radarr),
                    arr_compat_gate_middleware,
                )),
        )
        .nest(
            "/lidarr",
            lidarr_compat::router()
                .with_state(state.clone())
                .layer(axum::middleware::from_fn_with_state(
                    (Arc::clone(&state.control), ModuleId::MediaMusic),
                    require_module_middleware,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    compat_gate.clone(),
                    lidarr_compat_gate_middleware,
                )),
        )
        .nest(
            "/seerr",
            seerr_compat::router()
                .with_state(state.clone())
                .layer(axum::middleware::from_fn_with_state(
                    (Arc::clone(&state.control), ModuleId::Requests),
                    require_module_middleware,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    compat_gate,
                    seerr_compat_gate_middleware,
                )),
        );

    let layer_state = state;

    if let Some(media_router) = extra_media_router {
        let media_ctrl = Arc::clone(&layer_state.control);
        app = app.nest(
            "/media",
            media_router
                .fallback(|| async { StatusCode::NOT_FOUND })
                .layer(axum::middleware::from_fn_with_state(
                    media_ctrl,
                    |State(ctrl): State<Arc<dyn monarr_kernel::ControlPlane>>,
                     req: axum::extract::Request,
                     next: axum::middleware::Next| async move {
                        let p = req.uri().path().as_bytes();
                        let module = if p
                            .get(..7)
                            .is_some_and(|b| b.eq_ignore_ascii_case(b"/livetv"))
                            && matches!(p.get(7), None | Some(b'/'))
                        {
                            ModuleId::LiveTv
                        } else {
                            ModuleId::MediaServer
                        };
                        if let Err(e) = ctrl.require_module_enabled(module).await {
                            return monarr_err_response(&e);
                        }
                        next.run(req).await
                    },
                )),
        );
    } else {
        let uncompiled_media = Router::new()
            .fallback(|State(st): State<WebAppState>| async move {
                match st
                    .control
                    .require_module_enabled(ModuleId::MediaServer)
                    .await
                {
                    Err(e) => monarr_err_response(&e),
                    Ok(()) => {
                        monarr_err_response(&MonarrError::ModuleNotCompiled(ModuleId::MediaServer))
                    }
                }
            })
            .with_state(layer_state.clone());
        app = app.nest("/media", uncompiled_media);
    }
    if let Some(livetv_router) = extra_livetv_router {
        let livetv_router = if livetv_router.has_routes() {
            livetv_router.route_layer(axum::middleware::from_fn_with_state(
                (Arc::clone(&layer_state.control), ModuleId::LiveTv),
                require_module_middleware,
            ))
        } else {
            livetv_router
        };
        app = app.merge(livetv_router);
    }

    let drain_token = handlers_core::ReadinessDrainToken(reaper_cancel.clone());
    let read_cache = Arc::new(WebReadCache::new());
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        spawn_read_cache_lifecycle_task(&handle, &read_cache, &layer_state.events, reaper_cancel);
    }
    let auth_limiter = Arc::new(AuthRateLimiter::new(
        layer_state.cfg.auth_max_failures,
        layer_state.cfg.auth_ban_secs,
    ));
    let auth_ip_limiter = Arc::new(auth::AuthIpLimiter::new());
    let plex_pin_poll_limiter = Arc::new(auth::PlexPinPollLimiter::new());
    let ws_tickets = Arc::new(auth::WsTicketStore::new());
    let tel_state = (
        Arc::clone(&web_tel),
        layer_state.cfg.clone(),
        live_web_cfg.clone(),
    );
    app.layer(Extension(drain_token))
        .layer(Extension(read_cache))
        .layer(Extension(Arc::clone(&web_tel)))
        .layer(axum::middleware::from_fn_with_state(
            layer_state.clone(),
            auth::session_rbac_middleware,
        ))
        .layer(Extension(ws_tickets))
        .layer(Extension(Arc::new(auth::PlaybackTickets::default())))
        .layer(axum::middleware::from_fn_with_state(
            (layer_state, live_web_cfg),
            local_lan_auth_middleware,
        ))
        .layer(Extension(auth_limiter))
        .layer(Extension(auth_ip_limiter))
        .layer(Extension(plex_pin_poll_limiter))
        .layer(axum::middleware::from_fn_with_state(
            tel_state,
            web_telemetry_middleware,
        ))
        .layer(axum::middleware::from_fn(security_headers_middleware))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadCacheInvalidation {
    None,
    Transfers,
    GuardianAndTransfers,
    CatalogAndWanted,
}

fn classify_read_cache_invalidation(event: &MonarrEvent) -> ReadCacheInvalidation {
    match event {
        MonarrEvent::TransferBound { .. }
        | MonarrEvent::FileImported { .. }
        | MonarrEvent::MediaFileDeleted { .. }
        | MonarrEvent::FileRenamed { .. }
        | MonarrEvent::CatalogItemAdded { .. }
        | MonarrEvent::CatalogItemDeleted { .. }
        | MonarrEvent::PlexLibrarySynced { .. }
        | MonarrEvent::ReleaseBlocklisted { .. } => ReadCacheInvalidation::CatalogAndWanted,
        MonarrEvent::GuardianAutomationCompleted { .. } => {
            ReadCacheInvalidation::GuardianAndTransfers
        }
        MonarrEvent::TransferAdded { .. }
        | MonarrEvent::TransferCompleted { .. }
        | MonarrEvent::TransferFailed { .. } => ReadCacheInvalidation::Transfers,
        _ => ReadCacheInvalidation::None,
    }
}

fn spawn_read_cache_lifecycle_task(
    handle: &tokio::runtime::Handle,
    read_cache: &Arc<WebReadCache>,
    events: &EventBus,
    reaper_cancel: Option<CancellationToken>,
) {
    let cache_weak = Arc::downgrade(read_cache);
    let mut events_rx = events.subscribe();
    handle.spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let cancel_fut = async {
            if let Some(tok) = reaper_cancel.as_ref() {
                tok.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(cancel_fut);
        let mut events_open = true;
        loop {
            tokio::select! {
                _ = &mut cancel_fut => break,
                _ = interval.tick() => {
                    let Some(cache) = cache_weak.upgrade() else {
                        break;
                    };
                    cache.prune_expired().await;
                }
                res = events_rx.recv(), if events_open => {
                    match res {
                        Ok(ev) => {
                            match classify_read_cache_invalidation(&ev) {
                                ReadCacheInvalidation::None => {}
                                ReadCacheInvalidation::Transfers => {
                                    let Some(cache) = cache_weak.upgrade() else {
                                        break;
                                    };
                                    cache.invalidate_transfers().await;
                                }
                                ReadCacheInvalidation::GuardianAndTransfers => {
                                    let Some(cache) = cache_weak.upgrade() else {
                                        break;
                                    };
                                    cache.invalidate_guardian_and_transfers().await;
                                }
                                ReadCacheInvalidation::CatalogAndWanted => {
                                    let Some(cache) = cache_weak.upgrade() else {
                                        break;
                                    };
                                    cache.invalidate_library_and_wanted().await;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let Some(cache) = cache_weak.upgrade() else {
                                break;
                            };
                            cache.invalidate_library_and_wanted().await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            events_open = false;
                        }
                    }
                }
            }
        }
    });
}

pub struct WebServerModule {
    listener: tokio::sync::Mutex<Option<tokio::net::TcpListener>>,
    state: WebAppState,
    media_router: Option<Router>,
    live_web_cfg: Option<Arc<tokio::sync::RwLock<WebConfig>>>,
    livetv_router: Option<Router>,
    swarm_torznab: Option<Arc<dyn prowlarr_routes::parity_ext::SwarmTorznabProvider>>,
}

impl WebServerModule {
    pub fn new(state: WebAppState, media_router: Option<Router>) -> Self {
        Self {
            state,
            media_router,
            live_web_cfg: None,
            livetv_router: None,
            swarm_torznab: None,
            listener: tokio::sync::Mutex::new(None),
        }
    }

    pub fn with_live_config(
        state: WebAppState,
        media_router: Option<Router>,
        live_web_cfg: Arc<tokio::sync::RwLock<WebConfig>>,
    ) -> Self {
        Self {
            state,
            media_router,
            live_web_cfg: Some(live_web_cfg),
            livetv_router: None,
            swarm_torznab: None,
            listener: tokio::sync::Mutex::new(None),
        }
    }

    pub fn with_listener(mut self, listener: Option<tokio::net::TcpListener>) -> Self {
        self.listener = tokio::sync::Mutex::new(listener);
        self
    }

    pub fn with_livetv_router(mut self, router: Option<Router>) -> Self {
        self.livetv_router = router;
        self
    }

    pub fn with_swarm_torznab_provider(
        mut self,
        provider: Option<Arc<dyn prowlarr_routes::parity_ext::SwarmTorznabProvider>>,
    ) -> Self {
        self.swarm_torznab = provider;
        self
    }
}

#[async_trait]
impl Module for WebServerModule {
    fn id(&self) -> ModuleId {
        ModuleId::Web
    }

    fn display_name(&self) -> &'static str {
        "Web UI & REST/WS API"
    }

    fn description(&self) -> &'static str {
        "Embedded zero-Node.js pure-Rust dashboard, REST API, live event WebSocket, and Streamable HTTP /mcp"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let has_enabled_admin = match self.state.control.seerr_auth_check().await {
            Ok(v) => v
                .get("enabled_admins_total")
                .or_else(|| v.get("admins_total"))
                .and_then(serde_json::Value::as_u64)
                .is_some_and(|n| n > 0),
            Err(_) => false,
        };
        validate_web_bind_security_with_users(&self.state.cfg, has_enabled_admin)?;
        if let Some(mcp) = &self.state.mcp {
            validate_mcp_path(mcp.http_path())?;
        }
        let listener = match self.listener.lock().await.take() {
            Some(listener) => listener,
            None => tokio::net::TcpListener::bind(&self.state.cfg.bind_addr).await?,
        };
        let addr = listener.local_addr()?;
        let web_tel = Arc::new(WebTelemetryState::with_runtime(
            self.state.events.clone(),
            resolved_assistant_url(&self.state.cfg),
        ));
        let tel_listener = Arc::clone(&web_tel);
        let mut rx = self.state.events.subscribe();
        let cancel_ev = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_ev.cancelled() => break,
                    res = rx.recv() => {
                        match res {
                            // Keep active_errors synchronized with EventBus triage outcomes without
                            // duplicating ModuleStateChanged / IndexerHealthChanged dispatch (handled
                            // canonically by bin/monarr/src/auto_triage.rs).
                            Ok(MonarrEvent::AutoRemediationUpdated {
                                fingerprint,
                                stage,
                                summary,
                                plan_excerpt,
                                branch,
                                pr_url,
                                ..
                            }) => {
                                let mut guard = tel_listener
                                    .buffers
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if let Some(cur) = guard
                                    .active_errors
                                    .iter_mut()
                                    .find(|it| it.fingerprint == fingerprint)
                                {
                                    cur.remediation_stage = stage;
                                    cur.summary = Some(summary);
                                    if plan_excerpt.is_some() {
                                        cur.plan = plan_excerpt;
                                    }
                                    if branch.is_some() {
                                        cur.branch = branch;
                                    }
                                    if pr_url.is_some() {
                                        cur.pr_url = pr_url;
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });
        let app = build_router_with_telemetry_live_config_and_livetv_and_swarm(
            self.state.clone(),
            self.media_router.clone(),
            self.livetv_router.clone(),
            web_tel,
            self.live_web_cfg.clone(),
            Some(cancel.child_token()),
            self.swarm_torznab.clone(),
        );
        info!(bind = %addr, "monarr web server listening");
        if let Err(e) = serve_with_linger(listener, app, cancel).await {
            warn!(error = %e, "web server exited with error");
        }
        Ok(())
    }
}

const MAX_LINGER_DRAIN_BYTES: usize = 64 * 1024 * 1024;
const LINGER_IDLE_TIMEOUT: Duration = Duration::from_millis(500);
const LINGER_MAX_DURATION: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_LINGER_CONNECTIONS: usize = 64;
const LINGER_SCRATCH_BYTES: usize = 16 * 1024;
const MAX_LINGER_CHUNKS_PER_POLL: usize = 64;

struct LingerConfig {
    max_drain_bytes: usize,
    idle_timeout: Duration,
    max_duration: Duration,
}

impl Default for LingerConfig {
    fn default() -> Self {
        Self {
            max_drain_bytes: MAX_LINGER_DRAIN_BYTES,
            idle_timeout: LINGER_IDLE_TIMEOUT,
            max_duration: LINGER_MAX_DURATION,
        }
    }
}

struct LingerState {
    _permit: OwnedSemaphorePermit,
    drained_bytes: usize,
    total_deadline: tokio::time::Instant,
    idle_sleep: Pin<Box<tokio::time::Sleep>>,
    cancel_fut: Pin<Box<WaitForCancellationFutureOwned>>,
}

/// RFC 9112 §9.6 TCP half-close drain wrapper.
///
/// After the server writes and flushes an early connection-closing response
/// (such as `413 Payload Too Large`) and sends `FIN` via `shutdown(Write)`,
/// lingering reads discard remaining unread request body bytes within strict
/// byte, idle, time, and concurrency bounds so clients read the HTTP response
/// cleanly without triggering a kernel TCP `RST`.
struct LingeringTcpStream {
    inner: TcpStream,
    peer_eof: bool,
    wrote_bytes: bool,
    write_shut_down: bool,
    cancel: CancellationToken,
    linger_slots: Arc<Semaphore>,
    config: LingerConfig,
    linger: Option<LingerState>,
}

impl LingeringTcpStream {
    fn new(
        inner: TcpStream,
        cancel: CancellationToken,
        linger_slots: Arc<Semaphore>,
        config: LingerConfig,
    ) -> Self {
        Self {
            inner,
            peer_eof: false,
            wrote_bytes: false,
            write_shut_down: false,
            cancel,
            linger_slots,
            config,
            linger: None,
        }
    }
}

impl AsyncRead for LingeringTcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before_remaining = buf.remaining();
        let before_filled = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        match &res {
            Poll::Ready(Ok(())) if before_remaining > 0 && buf.filled().len() == before_filled => {
                self.peer_eof = true;
            }
            Poll::Ready(Err(_)) => {
                self.peer_eof = true;
            }
            _ => {}
        }
        res
    }
}

impl AsyncWrite for LingeringTcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = res {
            if n > 0 {
                self.wrote_bytes = true;
            }
        }
        res
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = res {
            if n > 0 {
                self.wrote_bytes = true;
            }
        }
        res
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if !self.write_shut_down {
            ready!(Pin::new(&mut self.inner).poll_shutdown(cx))?;
            self.write_shut_down = true;
        }
        if self.peer_eof || !self.wrote_bytes || self.cancel.is_cancelled() {
            return Poll::Ready(Ok(()));
        }
        if self.linger.is_none() {
            let Ok(permit) = self.linger_slots.clone().try_acquire_owned() else {
                return Poll::Ready(Ok(()));
            };
            let now = tokio::time::Instant::now();
            let total_deadline = now + self.config.max_duration;
            let first_idle = std::cmp::min(now + self.config.idle_timeout, total_deadline);
            self.linger = Some(LingerState {
                _permit: permit,
                drained_bytes: 0,
                total_deadline,
                idle_sleep: Box::pin(tokio::time::sleep_until(first_idle)),
                cancel_fut: Box::pin(self.cancel.clone().cancelled_owned()),
            });
        }
        let idle_timeout = self.config.idle_timeout;
        let max_drain_bytes = self.config.max_drain_bytes;
        let cancel_token = self.cancel.clone();
        let Self {
            ref mut inner,
            ref mut peer_eof,
            ref mut linger,
            ..
        } = *self;
        let Some(linger_state) = linger.as_mut() else {
            return Poll::Ready(Ok(()));
        };

        if cancel_token.is_cancelled() || linger_state.cancel_fut.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Ok(()));
        }
        if tokio::time::Instant::now() >= linger_state.total_deadline {
            return Poll::Ready(Ok(()));
        }

        let mut buf = [0u8; LINGER_SCRATCH_BYTES];
        for _ in 0..MAX_LINGER_CHUNKS_PER_POLL {
            let mut read_buf = ReadBuf::new(&mut buf);
            match Pin::new(&mut *inner).poll_read(cx, &mut read_buf) {
                Poll::Ready(Ok(())) => {
                    let n = read_buf.filled().len();
                    if n == 0 {
                        *peer_eof = true;
                        return Poll::Ready(Ok(()));
                    }
                    linger_state.drained_bytes = linger_state.drained_bytes.saturating_add(n);
                    if linger_state.drained_bytes >= max_drain_bytes {
                        return Poll::Ready(Ok(()));
                    }
                    let now = tokio::time::Instant::now();
                    if now >= linger_state.total_deadline {
                        return Poll::Ready(Ok(()));
                    }
                    let next_idle = std::cmp::min(now + idle_timeout, linger_state.total_deadline);
                    linger_state.idle_sleep.as_mut().reset(next_idle);
                }
                Poll::Ready(Err(_)) => {
                    *peer_eof = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Pending => {
                    if linger_state.idle_sleep.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(Ok(()));
                    }
                    return Poll::Pending;
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

struct LingeringTcpListener {
    inner: TcpListener,
    cancel: CancellationToken,
    linger_slots: Arc<Semaphore>,
}

impl axum::serve::Listener for LingeringTcpListener {
    type Io = LingeringTcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, addr) = <TcpListener as axum::serve::Listener>::accept(&mut self.inner).await;
        (
            LingeringTcpStream::new(
                stream,
                self.cancel.clone(),
                Arc::clone(&self.linger_slots),
                LingerConfig::default(),
            ),
            addr,
        )
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

async fn serve_with_linger(
    listener: TcpListener,
    app: Router,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    let lingering = LingeringTcpListener {
        inner: listener,
        cancel: cancel.clone(),
        linger_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_LINGER_CONNECTIONS)),
    };
    let make_svc = tower::service_fn(
        move |stream: axum::serve::IncomingStream<'_, LingeringTcpListener>| {
            let svc = axum::Extension(axum::extract::ConnectInfo(*stream.remote_addr()))
                .layer(app.clone());
            std::future::ready(Ok::<_, std::convert::Infallible>(svc))
        },
    );
    axum::serve(lingering, make_svc)
        .with_graceful_shutdown(async move {
            cancel.cancelled().await;
        })
        .await
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod parity_tests;

#[cfg(test)]
mod compat_settings_tests;

#[cfg(test)]
mod read_cache_listener_tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::MediaKind;
    use serde_json::json;
    use std::path::PathBuf;

    async fn seed_wanted_slot(slot: &SingleFlightCache<serde_json::Value>) {
        let val = slot
            .get_or_fetch(|| async { Ok(json!({ "v": 1 })) })
            .await
            .unwrap();
        assert_eq!(val["v"], 1);
    }

    async fn wait_until_invalidated(slot: &SingleFlightCache<serde_json::Value>) {
        for _ in 0..50 {
            let probe = slot
                .get_or_fetch(|| async { Ok(json!({ "v": 2 })) })
                .await
                .unwrap();
            if probe["v"] == 2 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("expected cache slot to be invalidated");
    }

    #[tokio::test]
    async fn p13a_read_cache_listener_invalidates_on_visibility_events_and_lag_without_packet_churn(
    ) {
        let events = EventBus::new(64);
        let cache = Arc::new(WebReadCache::new());
        let cancel = CancellationToken::new();
        let handle = tokio::runtime::Handle::current();

        spawn_read_cache_lifecycle_task(&handle, &cache, &events, Some(cancel.clone()));

        let slot =
            WebReadCache::slot_for_key(&cache.wanted_missing, "all", Duration::from_secs(60));
        seed_wanted_slot(&slot).await;

        // High-frequency packet/delta events must not churn the cache.
        events.publish(MonarrEvent::TransferDelta {
            instance_id: "qbit-1".to_string(),
            updated: Vec::new(),
            removed: Vec::new(),
            server_state: None,
            at: Utc::now(),
        });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        let still_cached = slot
            .get_or_fetch(|| async { panic!("TransferDelta should not invalidate cache") })
            .await
            .unwrap();
        assert_eq!(still_cached["v"], 1);

        let visibility_events = vec![
            MonarrEvent::TransferBound {
                info_hash: "abc".to_string(),
                catalog_item_id: "item-1".to_string(),
                indexer_id: None,
                state: "bound".to_string(),
                at: Utc::now(),
            },
            MonarrEvent::FileImported {
                catalog_item_id: "item-1".to_string(),
                kind: MediaKind::Movie,
                source_path: PathBuf::from("/src/a.mkv"),
                dest_path: PathBuf::from("/dst/a.mkv"),
                hardlinked: true,
                media_file_id: None,
                is_upgrade: false,
                quality_label: None,
                release_group: None,
                custom_format_score: None,
                season: None,
                episode: None,
                at: Utc::now(),
            },
            MonarrEvent::MediaFileDeleted {
                catalog_item_id: "item-1".to_string(),
                media_file_id: "mf-1".to_string(),
                old_path: "/dst/a.mkv".to_string(),
                replaced_by_upgrade: false,
                at: Utc::now(),
            },
            MonarrEvent::CatalogItemAdded {
                catalog_item_id: "item-2".to_string(),
                kind: MediaKind::Movie,
                title: "Example".to_string(),
                external_id: None,
                at: Utc::now(),
            },
            MonarrEvent::CatalogItemDeleted {
                catalog_item_id: "item-2".to_string(),
                kind: MediaKind::Movie,
                title: "Example".to_string(),
                deleted_files: 0,
                added_exclusion: false,
                at: Utc::now(),
            },
        ];

        for ev in visibility_events {
            cache.invalidate_library_and_wanted().await;
            seed_wanted_slot(&slot).await;
            events.publish(ev);
            wait_until_invalidated(&slot).await;
        }

        // Broadcast lag must also trigger dependent invalidation.
        cache.invalidate_library_and_wanted().await;
        seed_wanted_slot(&slot).await;
        for idx in 0..80 {
            events.publish(MonarrEvent::NotificationDispatched {
                channel: "test".to_string(),
                event_kind: format!("ev-{idx}"),
                dry_run: true,
                tier: None,
                severity: None,
                at: Utc::now(),
            });
        }
        wait_until_invalidated(&slot).await;

        // Dropping the EventBus (channel closed) must not busy-loop or hold a strong cache ref.
        drop(events);
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        let weak = Arc::downgrade(&cache);
        drop(slot);
        drop(cache);
        assert_eq!(weak.strong_count(), 0);
        cancel.cancel();
    }

    #[tokio::test]
    async fn transfer_only_events_do_not_wipe_catalog_and_wanted_caches() {
        let events = EventBus::new(64);
        let cache = Arc::new(WebReadCache::new());
        let cancel = CancellationToken::new();
        let handle = tokio::runtime::Handle::current();

        spawn_read_cache_lifecycle_task(&handle, &cache, &events, Some(cancel.clone()));

        let slot =
            WebReadCache::slot_for_key(&cache.wanted_missing, "all", Duration::from_secs(60));
        seed_wanted_slot(&slot).await;

        let transfer_events = [
            MonarrEvent::TransferAdded {
                info_hash: "h1".to_string(),
                name: "t1".to_string(),
                backend: monarr_core::TransferBackendKind::Qbittorrent,
                at: Utc::now(),
            },
            MonarrEvent::TransferCompleted {
                info_hash: "h1".to_string(),
                name: "t1".to_string(),
                backend: monarr_core::TransferBackendKind::Qbittorrent,
                save_path: PathBuf::from("/dl/t1"),
                at: Utc::now(),
            },
            MonarrEvent::TransferFailed {
                info_hash: "h2".to_string(),
                catalog_item_id: None,
                node_ids: Vec::new(),
                kind: None,
                release_title: "t2".to_string(),
                category: None,
                verdict: "failed".to_string(),
                reason: "err".to_string(),
                should_blocklist: false,
                already_blocklisted: false,
                auto_retry: false,
                at: Utc::now(),
            },
            MonarrEvent::GuardianAutomationCompleted {
                tags_added: 1,
                tags_removed: 0,
                categories_updated: 0,
                share_limits_updated: 0,
                dry_run: false,
                at: Utc::now(),
            },
        ];

        for ev in transfer_events {
            assert_ne!(
                classify_read_cache_invalidation(&ev),
                ReadCacheInvalidation::CatalogAndWanted
            );
            events.publish(ev);
        }
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let still_cached = slot
            .get_or_fetch(|| async { panic!("transfer-only event wiped wanted_missing cache") })
            .await
            .unwrap();
        assert_eq!(still_cached["v"], 1);
        cancel.cancel();
    }
}
