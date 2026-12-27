//! Prowlarr v1 REST compatibility routes, Torznab XML proxy routes, and
//! native indexer telemetry/circuit/edit endpoints (Parity 03).

mod compat_bulk;
mod history;
mod newznab;
pub mod parity_ext;

use crate::{
    check_auth, err_status, json_control_result, json_err, monarr_err_response, WebAppState,
};
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use monarr_core::{prowlarr_stable_id, redact_url_secrets, MediaKind, SearchQuery, SecretString};
use monarr_core::{IndexerResource, IndexerResourceAction};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;

pub fn indexer_parity_router() -> Router<WebAppState> {
    Router::new()
        .route("/api/v1/indexers/telemetry", get(api_indexers_telemetry))
        .route("/api/v1/indexers/test-all", post(api_indexers_test_all))
        .route("/api/v1/indexers/{id}/download", get(api_indexers_download))
        .route(
            "/api/v1/indexers/{id}/reset-circuit",
            post(api_indexers_reset_circuit),
        )
}

pub fn torznab_router() -> Router<WebAppState> {
    Router::new()
        .route("/torznab", get(torznab_all_api))
        .route("/torznab/all/api", get(torznab_all_api))
        .route(
            "/torznab/swarm/api",
            get(parity_ext::swarm_torznab_api_handler),
        )
        .route(
            "/torznab/swarm/download/{token}",
            get(parity_ext::swarm_torznab_download_handler),
        )
        .route("/torznab/{indexer_id}/api", get(torznab_indexer_api))
        .route(
            "/torznab/api/v2.0/indexers/{indexer_id}/results/torznab",
            get(torznab_indexer_api),
        )
        .route(
            "/torznab/api/v2.0/indexers/{indexer_id}/results/torznab/api",
            get(torznab_indexer_api),
        )
        .route(
            "/api/v2.0/indexers/{indexer_id}/results/torznab",
            get(torznab_indexer_api),
        )
        .route(
            "/api/v2.0/indexers/{indexer_id}/results/torznab/api",
            get(torznab_indexer_api),
        )
        .route(
            "/torznab/{indexer_id}/download",
            get(torznab_indexer_download),
        )
        .route(
            "/nzbhydra/api",
            get(parity_ext::nzbhydra_api_handler).post(parity_ext::nzbhydra_api_handler),
        )
        .route(
            "/nzbhydra/torznab/api",
            get(parity_ext::nzbhydra_api_handler).post(parity_ext::nzbhydra_api_handler),
        )
        .route(
            "/nzbhydra/getnzb/api/{id}",
            get(parity_ext::nzbhydra_download_handler),
        )
        .route(
            "/nzbhydra/gettorrent/api/{id}",
            get(parity_ext::nzbhydra_download_handler),
        )
        .route(
            "/prowlarr/{indexer_id}/api",
            get(prowlarr_torznab_indexer_api).post(prowlarr_torznab_indexer_api),
        )
        .route(
            "/prowlarr/{indexer_id}/download",
            get(prowlarr_torznab_indexer_download),
        )
}

pub fn prowlarr_router() -> Router<WebAppState> {
    Router::new()
        .route(
            "/prowlarr/ping",
            get(parity_ext::prowlarr_ping).head(parity_ext::prowlarr_ping),
        )
        .route("/prowlarr/api", get(prowlarr_api_versions))
        .route(
            "/prowlarr/api/v1/system/status",
            get(prowlarr_system_status),
        )
        .route("/prowlarr/api/v1/health", get(prowlarr_health))
        .route(
            "/prowlarr/api/v1/indexer",
            get(prowlarr_indexers_list).post(prowlarr_indexers_upsert),
        )
        .route(
            "/prowlarr/api/v1/indexer/{id}",
            get(prowlarr_indexer_get)
                .put(prowlarr_indexer_update)
                .delete(prowlarr_indexer_delete),
        )
        .route(
            "/prowlarr/api/v1/indexer/categories",
            get(newznab::get_categories),
        )
        .route(
            "/prowlarr/api/v1/indexer/{id}/newznab",
            get(newznab::get_newznab),
        )
        .route(
            "/prowlarr/api/v1/indexer/{id}/download",
            get(compat_bulk::prowlarr_indexer_download),
        )
        .route(
            "/prowlarr/api/v1/indexer/test",
            post(prowlarr_indexer_test_body),
        )
        .route(
            "/prowlarr/api/v1/indexer/testall",
            post(compat_bulk::prowlarr_indexer_test_all),
        )
        .route(
            "/prowlarr/api/v1/indexer/action/{name}",
            post(compat_bulk::prowlarr_indexer_action),
        )
        .route(
            "/prowlarr/api/v1/indexer/bulk",
            put(compat_bulk::prowlarr_indexer_bulk_update)
                .delete(compat_bulk::prowlarr_indexer_bulk_delete),
        )
        .route(
            "/prowlarr/api/v1/indexer/{id}/test",
            post(prowlarr_indexer_test_id),
        )
        .route(
            "/prowlarr/api/v1/indexerstatus",
            get(prowlarr_indexer_status),
        )
        .route("/prowlarr/api/v1/indexerstats", get(prowlarr_indexer_stats))
        .route("/prowlarr/api/v1/history", get(history::get_history))
        .route("/prowlarr/api/v1/history/since", get(history::get_history))
        .route(
            "/prowlarr/api/v1/history/indexer",
            get(history::get_history),
        )
        .route(
            "/prowlarr/api/v1/search",
            get(prowlarr_search).post(prowlarr_grab),
        )
        .route("/prowlarr/api/v1/search/bulk", post(prowlarr_grab))
        .route(
            "/prowlarr/api/v1/downloadclient",
            get(parity_ext::prowlarr_download_clients_list_or_get)
                .post(parity_ext::prowlarr_download_client_create),
        )
        .route(
            "/prowlarr/api/v1/downloadclient/{id}",
            get(parity_ext::prowlarr_download_clients_list_or_get)
                .put(parity_ext::prowlarr_download_client_update)
                .delete(parity_ext::prowlarr_download_client_delete),
        )
        .route(
            "/prowlarr/api/v1/downloadclient/bulk",
            put(parity_ext::prowlarr_download_client_bulk_update)
                .delete(parity_ext::prowlarr_download_client_bulk_delete),
        )
        .route(
            "/prowlarr/api/v1/downloadclient/action/{name}",
            post(parity_ext::prowlarr_download_client_action),
        )
        .route(
            "/prowlarr/api/v1/downloadclient/test",
            post(compat_bulk::prowlarr_download_client_test),
        )
        .route(
            "/prowlarr/api/v1/downloadclient/testall",
            post(compat_bulk::prowlarr_download_client_test_all),
        )
        .route(
            "/prowlarr/api/v1/download/{indexer_id}/{guid}",
            get(prowlarr_download),
        )
        .route(
            "/prowlarr/api/v1/applications/{id}/sync",
            post(prowlarr_sync_application),
        )
        .route(
            "/prowlarr/api/v1/tag",
            get(prowlarr_tags_list).post(prowlarr_tags_create),
        )
        .route(
            "/prowlarr/api/v1/tag/{id}",
            get(prowlarr_tag_read)
                .put(prowlarr_tag_update)
                .delete(prowlarr_tag_delete),
        )
        .route(
            "/prowlarr/api/v1/applications",
            get(prowlarr_apps_list).post(prowlarr_apps_upsert),
        )
        .route(
            "/prowlarr/api/v1/applications/{id}",
            get(prowlarr_apps_read)
                .put(prowlarr_apps_update)
                .delete(prowlarr_apps_delete),
        )
        .route(
            "/prowlarr/api/v1/applications/bulk",
            put(parity_ext::prowlarr_applications_bulk_update)
                .delete(parity_ext::prowlarr_applications_bulk_delete),
        )
        .route(
            "/prowlarr/api/v1/applications/test",
            post(compat_bulk::prowlarr_applications_test),
        )
        .route(
            "/prowlarr/api/v1/applications/testall",
            post(compat_bulk::prowlarr_applications_test_all),
        )
        .route(
            "/prowlarr/api/v1/applications/action/{name}",
            post(compat_bulk::prowlarr_applications_action),
        )
        .route(
            "/prowlarr/api/v1/indexerproxy",
            get(prowlarr_proxies_list).post(prowlarr_proxies_upsert),
        )
        .route(
            "/prowlarr/api/v1/indexerproxy/{id}",
            get(prowlarr_proxies_read)
                .put(prowlarr_proxies_update)
                .delete(prowlarr_proxies_delete),
        )
        .route(
            "/prowlarr/api/v1/indexerproxy/test",
            post(compat_bulk::prowlarr_proxy_test),
        )
        .route(
            "/prowlarr/api/v1/indexerproxy/testall",
            post(compat_bulk::prowlarr_proxy_test_all),
        )
        .route(
            "/prowlarr/api/v1/indexerproxy/action/{name}",
            post(parity_ext::prowlarr_proxy_action),
        )
        .route(
            "/prowlarr/api/v1/indexerProxy",
            get(prowlarr_proxies_list).post(prowlarr_proxies_upsert),
        )
        .route(
            "/prowlarr/api/v1/indexerProxy/{id}",
            get(prowlarr_proxies_read)
                .put(prowlarr_proxies_update)
                .delete(prowlarr_proxies_delete),
        )
        .route(
            "/prowlarr/api/v1/indexerProxy/schema",
            get(prowlarr_indexer_proxy_schema),
        )
        .route(
            "/prowlarr/api/v1/indexerProxy/test",
            post(compat_bulk::prowlarr_proxy_test),
        )
        .route(
            "/prowlarr/api/v1/indexerProxy/testall",
            post(compat_bulk::prowlarr_proxy_test_all),
        )
        .route(
            "/prowlarr/api/v1/indexerProxy/action/{name}",
            post(parity_ext::prowlarr_proxy_action),
        )
        .route(
            "/prowlarr/api/v1/notification",
            get(prowlarr_notifications_list).post(prowlarr_notifications_upsert),
        )
        .route(
            "/prowlarr/api/v1/notification/{id}",
            get(compat_bulk::prowlarr_notification_get)
                .put(prowlarr_notifications_update)
                .delete(prowlarr_notifications_delete),
        )
        .route(
            "/prowlarr/api/v1/notification/test",
            post(compat_bulk::prowlarr_notification_test),
        )
        .route(
            "/prowlarr/api/v1/notification/testall",
            post(compat_bulk::prowlarr_notification_test_all),
        )
        .route(
            "/prowlarr/api/v1/notification/action/{name}",
            post(parity_ext::prowlarr_notification_action),
        )
        .route(
            "/prowlarr/api/v1/appprofile",
            get(parity_ext::prowlarr_app_profiles_list_all)
                .post(parity_ext::prowlarr_app_profile_create),
        )
        .route(
            "/prowlarr/api/v1/appprofile/schema",
            get(parity_ext::prowlarr_app_profile_schema),
        )
        .route(
            "/prowlarr/api/v1/appprofile/{id}",
            get(parity_ext::prowlarr_app_profile_get_one)
                .put(parity_ext::prowlarr_app_profile_update)
                .delete(parity_ext::prowlarr_app_profile_delete),
        )
        .route(
            "/prowlarr/api/v1/customfilter",
            get(compat_bulk::prowlarr_custom_filters_list_scoped)
                .post(compat_bulk::prowlarr_custom_filter_create),
        )
        .route(
            "/prowlarr/api/v1/customfilter/{id}",
            get(compat_bulk::prowlarr_custom_filter_get)
                .put(compat_bulk::prowlarr_custom_filter_update)
                .delete(compat_bulk::prowlarr_custom_filter_delete),
        )
        .route("/prowlarr/api/v1/config/host", get(prowlarr_config_host))
        .route(
            "/prowlarr/api/v1/config/host/{id}",
            get(parity_ext::prowlarr_config_host_get_id)
                .put(parity_ext::prowlarr_config_host_update),
        )
        .route(
            "/prowlarr/api/v1/config/downloadclient",
            get(parity_ext::prowlarr_config_downloadclient_get),
        )
        .route(
            "/prowlarr/api/v1/config/downloadclient/{id}",
            get(parity_ext::prowlarr_config_downloadclient_get_id)
                .put(parity_ext::prowlarr_config_downloadclient_update),
        )
        .route(
            "/prowlarr/api/v1/config/ui",
            get(parity_ext::prowlarr_config_ui_get),
        )
        .route(
            "/prowlarr/api/v1/config/ui/{id}",
            get(parity_ext::prowlarr_config_ui_get_id).put(parity_ext::prowlarr_config_ui_update),
        )
        .route(
            "/prowlarr/api/v1/config/development",
            get(parity_ext::prowlarr_config_development_get),
        )
        .route(
            "/prowlarr/api/v1/config/development/{id}",
            get(parity_ext::prowlarr_config_development_get_id)
                .put(parity_ext::prowlarr_config_development_update),
        )
        .route(
            "/prowlarr/api/v1/filesystem",
            get(parity_ext::prowlarr_filesystem_browse),
        )
        .route(
            "/prowlarr/api/v1/filesystem/type",
            get(parity_ext::prowlarr_filesystem_type),
        )
        .route("/prowlarr/api/v1/log", get(parity_ext::prowlarr_log_list))
        .route(
            "/prowlarr/api/v1/log/file",
            get(parity_ext::prowlarr_log_files_list),
        )
        .route(
            "/prowlarr/api/v1/log/file/{filename}",
            get(parity_ext::prowlarr_log_file_read),
        )
        .route(
            "/prowlarr/api/v1/log/file/update",
            get(parity_ext::prowlarr_log_update_files_list),
        )
        .route(
            "/prowlarr/api/v1/log/file/update/{filename}",
            get(parity_ext::prowlarr_log_update_file_read),
        )
        .route(
            "/prowlarr/api/v1/localization",
            get(parity_ext::prowlarr_localization),
        )
        .route(
            "/prowlarr/api/v1/localization/options",
            get(parity_ext::prowlarr_localization_options),
        )
        .route(
            "/prowlarr/api/v1/update",
            get(parity_ext::prowlarr_update_list),
        )
        .route("/prowlarr/api/v1/tag/detail", get(prowlarr_tag_detail_list))
        .route(
            "/prowlarr/api/v1/tag/detail/{id}",
            get(prowlarr_tag_detail_get),
        )
        .route(
            "/prowlarr/api/v1/indexer/schema",
            get(prowlarr_indexer_schema),
        )
        .route(
            "/prowlarr/api/v1/applications/schema",
            get(prowlarr_applications_schema),
        )
        .route(
            "/prowlarr/api/v1/indexerproxy/schema",
            get(prowlarr_indexer_proxy_schema),
        )
        .route(
            "/prowlarr/api/v1/notification/schema",
            get(prowlarr_notification_schema),
        )
        .route(
            "/prowlarr/api/v1/downloadclient/schema",
            get(prowlarr_download_client_schema),
        )
        .route(
            "/prowlarr/api/v1/command",
            get(prowlarr_command_list).post(prowlarr_command_execute),
        )
        .route(
            "/prowlarr/api/v1/command/{id}",
            get(prowlarr_command_get).delete(compat_bulk::prowlarr_command_delete),
        )
        .route(
            "/prowlarr/api/v1/system/task",
            get(compat_bulk::prowlarr_system_task_list),
        )
        .route(
            "/prowlarr/api/v1/system/task/{id}",
            get(compat_bulk::prowlarr_system_task_get),
        )
        .route(
            "/prowlarr/api/v1/system/routes",
            get(parity_ext::prowlarr_system_routes),
        )
        .route(
            "/prowlarr/api/v1/system/routes/duplicate",
            get(parity_ext::prowlarr_system_routes_duplicate),
        )
        .route(
            "/prowlarr/api/v1/system/backup",
            get(prowlarr_system_backup_list),
        )
}

async fn api_indexers_telemetry(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.indexer_telemetry_summary().await)
}

pub(crate) async fn api_indexers_patch(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.patch_runtime_indexer(&id, body).await)
}

async fn api_indexers_reset_circuit(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.reset_indexer_circuit(&id).await)
}

async fn api_indexers_test_all(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let raw = match st.control.list_indexers().await {
        Ok(v) if v.is_array() || v.get("indexers").is_some_and(Value::is_array) => v,
        Ok(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "malformed indexer inventory from control plane",
            )
        }
        Err(e) => return monarr_err_response(&e),
    };
    let indexers = compat_bulk::extract_indexers_array(&raw);
    let mut results = Vec::new();
    let mut passed = 0usize;
    let mut failed = 0usize;
    for ix in indexers {
        if ix.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(mid) = ix.get("id").and_then(Value::as_str) else {
            continue;
        };
        let name = ix.get("name").and_then(Value::as_str).unwrap_or(mid);
        match st.control.test_indexer(mid).await {
            Ok(msg) => {
                passed += 1;
                results.push(json!({
                    "id": mid,
                    "name": name,
                    "ok": true,
                    "message": monarr_core::redact_audit_detail(&redact_url_secrets(&msg))
                }));
            }
            Err(e) => {
                failed += 1;
                let safe_err =
                    monarr_core::redact_audit_detail(&redact_url_secrets(&e.to_string()));
                results.push(json!({
                    "id": mid,
                    "name": name,
                    "ok": false,
                    "error": safe_err
                }));
            }
        }
    }
    Json(json!({
        "tested": results.len(),
        "passed": passed,
        "failed": failed,
        "results": results
    }))
    .into_response()
}

fn native_download_sanitize_filename(
    hint: Option<&str>,
    fallback: &str,
    content_type: &str,
) -> String {
    let is_nzb = content_type
        .split(';')
        .next()
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/x-nzb"));
    let ext = if is_nzb { ".nzb" } else { ".torrent" };
    let candidate = hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback);
    let safe: String = candidate
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let trimmed = safe.trim_matches('.');
    if trimmed.is_empty() {
        return format!("release{ext}");
    }
    let lowered = trimmed.to_ascii_lowercase();
    if lowered.ends_with(".torrent") || lowered.ends_with(".nzb") {
        let stem = trimmed
            .rsplit_once('.')
            .map(|(s, _)| s)
            .unwrap_or(trimmed)
            .trim_matches('.');
        if stem.is_empty() {
            format!("release{ext}")
        } else {
            format!("{stem}{ext}")
        }
    } else {
        format!("{trimmed}{ext}")
    }
}

fn native_validate_release_bytes(bytes: &[u8]) -> std::result::Result<bool, &'static str> {
    if bytes.is_empty() {
        return Err("downloaded payload is empty");
    }
    let sample = String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]);
    let low = sample.trim_start().to_ascii_lowercase();
    if low.starts_with("<!doctype")
        || low.starts_with("<html")
        || low.starts_with("<head")
        || low.starts_with("<script")
    {
        return Err("upstream returned HTML instead of torrent/NZB payload");
    }
    if bytes.first() == Some(&b'd')
        && bytes.get(1).is_some_and(u8::is_ascii_digit)
        && bytes.last() == Some(&b'e')
    {
        return Ok(true);
    }
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    let mut trimmed = text.trim_start();
    while trimmed.starts_with("<?") || trimmed.starts_with("<!") {
        if let Some(end) = trimmed.find('>') {
            trimmed = trimmed[end + 1..].trim_start();
        } else {
            break;
        }
    }
    let root_low = trimmed.to_ascii_lowercase();
    if root_low.starts_with("<nzb")
        && root_low
            .as_bytes()
            .get(4)
            .is_some_and(|b| matches!(b, b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n'))
    {
        return Ok(false);
    }
    Err("downloaded payload is neither a bencoded torrent nor an NZB document")
}

async fn api_indexers_download(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !check_auth(cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let principal =
        prowlarr_principal(cfg, &headers, None).unwrap_or_else(|| "native-admin".into());

    let raw_q = raw_query.as_deref().unwrap_or_default();
    let mut guid_param: Option<String> = None;
    let mut token_param: Option<String> = None;
    let mut link_param: Option<String> = None;
    let mut file_param: Option<String> = None;
    for (k, v) in url::form_urlencoded::parse(raw_q.as_bytes()) {
        match k.to_ascii_lowercase().as_str() {
            "guid" => {
                if guid_param.is_some() {
                    return json_err(StatusCode::BAD_REQUEST, "duplicate parameter 'guid'");
                }
                guid_param = Some(v.into_owned());
            }
            "token" => {
                if token_param.is_some() {
                    return json_err(StatusCode::BAD_REQUEST, "duplicate parameter 'token'");
                }
                token_param = Some(v.into_owned());
            }
            "link" => {
                if link_param.is_some() {
                    return json_err(StatusCode::BAD_REQUEST, "duplicate parameter 'link'");
                }
                link_param = Some(v.into_owned());
            }
            "file" => {
                if file_param.is_some() {
                    return json_err(StatusCode::BAD_REQUEST, "duplicate parameter 'file'");
                }
                file_param = Some(v.into_owned());
            }
            _ => return json_err(StatusCode::BAD_REQUEST, "unsupported query parameter"),
        }
    }
    if file_param.as_deref().is_some_and(|f| {
        let t = f.trim();
        t.is_empty()
            || t.len() > 255
            || t.contains('/')
            || t.contains('\\')
            || t.contains("..")
            || t.chars().any(char::is_control)
    }) {
        return json_err(StatusCode::BAD_REQUEST, "invalid file parameter");
    }

    let raw_indexers = match st.control.list_indexers().await {
        Ok(v) if v.is_array() || v.get("indexers").is_some_and(Value::is_array) => v,
        Ok(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "malformed indexer inventory from control plane",
            )
        }
        Err(e) => return monarr_err_response(&e),
    };
    let Some(resolved_id) = unique_prowlarr_id(&raw_indexers, &id) else {
        return json_err(StatusCode::NOT_FOUND, "unknown indexer");
    };
    let owner_ix = compat_bulk::extract_indexers_array(&raw_indexers)
        .into_iter()
        .find(|ix| ix.get("id").and_then(Value::as_str) == Some(resolved_id.as_str()));
    if owner_ix
        .as_ref()
        .and_then(|ix| ix.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return json_err(StatusCode::NOT_FOUND, "indexer is disabled");
    }

    if let Some(guid) = guid_param
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return match st
            .control
            .prowlarr_download(&principal, &resolved_id, guid)
            .await
        {
            Ok((bytes, mime, filename)) => {
                let final_name =
                    native_download_sanitize_filename(file_param.as_deref(), &filename, &mime);
                attachment_response(bytes, mime, final_name)
            }
            Err(e) => json_err(err_status(&e), "release unavailable"),
        };
    }

    if let Some(token) = token_param
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return match st
            .control
            .torznab_download_request(&resolved_id, token)
            .await
        {
            Ok((bytes, mime, filename)) => {
                let final_name =
                    native_download_sanitize_filename(file_param.as_deref(), &filename, &mime);
                attachment_response(bytes, mime, final_name)
            }
            Err(e) => json_err(err_status(&e), "release unavailable"),
        };
    }

    let Some(raw_link) = link_param
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required parameter 'guid', 'token', or 'link'",
        );
    };
    if raw_link.chars().any(char::is_control) {
        return json_err(StatusCode::BAD_REQUEST, "invalid download link");
    }
    if raw_link
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "magnet URI is not supported for binary download",
        );
    }

    let host_port = |u: &url::Url| -> Option<(String, u16)> {
        let h = u.host_str()?.trim_matches(['[', ']']).to_ascii_lowercase();
        (!h.is_empty()).then(|| (h, u.port_or_known_default().unwrap_or(0)))
    };
    let owner_origin = owner_ix
        .as_ref()
        .and_then(|ix| {
            ix.get("redacted_url")
                .or_else(|| ix.get("url"))
                .and_then(Value::as_str)
        })
        .and_then(|raw| url::Url::parse(raw.trim()).ok())
        .and_then(|u| host_port(&u));

    let validate_hop = |raw_url: &str,
                        allow_owner_private: bool|
     -> std::result::Result<(url::Url, bool), (StatusCode, &'static str)> {
        let parsed = url::Url::parse(raw_url.trim())
            .map_err(|_| (StatusCode::BAD_REQUEST, "invalid download URL"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err((StatusCode::FORBIDDEN, "download URL scheme not permitted"));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err((
                StatusCode::FORBIDDEN,
                "download URL contains embedded credentials",
            ));
        }
        let matches_owner =
            allow_owner_private && owner_origin.is_some() && host_port(&parsed) == owner_origin;
        let policy = if matches_owner {
            monarr_kernel::http::IpScopePolicy::AllowPrivateButBlockMetadata
        } else {
            monarr_kernel::http::IpScopePolicy::PublicOnly
        };
        let validated = monarr_kernel::http::validate_http_url_with_policy(raw_url.trim(), policy)
            .map_err(|_| {
                (
                    StatusCode::FORBIDDEN,
                    "download target blocked by SSRF policy",
                )
            })?;
        Ok((validated, matches_owner))
    };

    let (mut current_url, mut allow_private_hop) = match validate_hop(raw_link, true) {
        Ok(pair) => pair,
        Err((status, msg)) => return json_err(status, msg),
    };
    let pool = match monarr_kernel::http::HttpClientPool::try_shared() {
        Ok(p) => p,
        Err(_) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, "http client unavailable"),
    };

    let mut final_resp = None;
    for hop in 0..=3usize {
        let client = if allow_private_hop {
            pool.no_redirect_lan_safe()
        } else {
            pool.no_redirect_ssrf()
        };
        // Never forward caller Authorization / Cookie / X-Api-Key headers upstream.
        let resp = match client
            .get(current_url.as_str())
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => return json_err(StatusCode::BAD_GATEWAY, "upstream download request failed"),
        };
        if resp.status().is_redirection() {
            if hop >= 3 {
                return json_err(StatusCode::BAD_GATEWAY, "too many download redirects");
            }
            let Some(loc) = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return json_err(StatusCode::BAD_GATEWAY, "redirect missing Location header");
            };
            let next_url = match current_url.join(loc.trim()) {
                Ok(u) => u,
                Err(_) => return json_err(StatusCode::FORBIDDEN, "invalid redirect target"),
            };
            match validate_hop(next_url.as_str(), allow_private_hop) {
                Ok((validated, next_allow_private)) => {
                    current_url = validated;
                    allow_private_hop = next_allow_private;
                    continue;
                }
                Err((status, msg)) => return json_err(status, msg),
            }
        }
        final_resp = Some(resp);
        break;
    }

    let Some(resp) = final_resp else {
        return json_err(StatusCode::BAD_GATEWAY, "download redirect loop terminated");
    };
    if !resp.status().is_success() {
        return json_err(
            StatusCode::BAD_GATEWAY,
            format!(
                "upstream download failed with HTTP {}",
                resp.status().as_u16()
            ),
        );
    }
    let bytes = match monarr_kernel::http::read_bounded_bytes(resp, 8 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return json_err(err_status(&e), "download payload rejected"),
    };
    let is_torrent = match native_validate_release_bytes(&bytes) {
        Ok(t) => t,
        Err(reason) => return json_err(StatusCode::BAD_GATEWAY, reason),
    };
    let mime = if is_torrent {
        "application/x-bittorrent".to_string()
    } else {
        "application/x-nzb".to_string()
    };
    let fallback = if is_torrent {
        "release.torrent"
    } else {
        "release.nzb"
    };
    let final_name = native_download_sanitize_filename(file_param.as_deref(), fallback, &mime);
    attachment_response(bytes, mime, final_name)
}

// ---------------------------------------------------------------------------
// Torznab XML Proxy
// ---------------------------------------------------------------------------

pub(crate) fn torznab_unauth_xml() -> Response {
    let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"100\" description=\"Incorrect user credentials\"/>";
    (
        StatusCode::UNAUTHORIZED,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        body,
    )
        .into_response()
}

async fn torznab_dispatch(
    st: &WebAppState,
    cfg: &monarr_core::config::WebConfig,
    indexer_id: Option<&str>,
    headers: &HeaderMap,
    connect_info: Option<SocketAddr>,
    gate_verified: Option<Extension<crate::TorznabGateVerified>>,
    mut params: BTreeMap<String, String>,
) -> Response {
    let verified = match gate_verified {
        Some(Extension(verified)) => verified,
        None => {
            let Some(verified) = crate::validate_torznab_api_key(
                cfg,
                &st.control,
                headers,
                params.get("apikey").map(String::as_str),
                connect_info,
            )
            .await
            else {
                return torznab_unauth_xml();
            };
            verified
        }
    };
    // Never turn a header credential or an unverified parameter into a download URL.
    if !verified.include_link_key {
        params.remove("apikey");
    }
    torznab_proxy_result_response(
        st.control
            .torznab_proxy_request_scoped(indexer_id, params, verified.principal.as_deref())
            .await,
    )
}

pub(super) fn torznab_proxy_result_response(res: monarr_core::Result<Value>) -> Response {
    match res {
        Ok(v) => {
            let status_code = v
                .get("status_code")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok())
                .and_then(|c| StatusCode::from_u16(c).ok())
                .unwrap_or(StatusCode::OK);
            let content_type = v
                .get("content_type")
                .and_then(Value::as_str)
                .unwrap_or("application/xml; charset=utf-8")
                .to_string();
            let body = v
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut resp_headers = HeaderMap::new();
            if let Ok(hv) = content_type.parse() {
                resp_headers.insert(header::CONTENT_TYPE, hv);
            }
            if let Some(retry) = v.get("retry_after_secs").and_then(Value::as_u64) {
                if let Ok(hv) = retry.to_string().parse() {
                    resp_headers.insert(header::RETRY_AFTER, hv);
                }
            }
            (status_code, resp_headers, body).into_response()
        }
        Err(e) => {
            if e.is_module_unavailable() {
                return crate::torznab_xml_unavailable_response(&e);
            }
            let status = err_status(&e);
            let raw_msg = e.to_string();
            let lower = raw_msg.to_ascii_lowercase();
            let has_url_or_secret_param = raw_msg.contains("://")
                || lower.contains("magnet:")
                || lower.contains("apikey=")
                || lower.contains("api_key=")
                || lower.contains("passkey=")
                || lower.contains("password=")
                || lower.contains("token=")
                || lower.contains("secret=")
                || lower.contains("authkey=");
            let redacted = if has_url_or_secret_param {
                redact_url_secrets(&raw_msg)
            } else {
                raw_msg
            };
            let safe_msg = redacted
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;");
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"500\" description=\"{safe_msg}\"/>"
            );
            let mut resp = (
                status,
                [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                body,
            )
                .into_response();
            if let monarr_core::MonarrError::RateLimited { retry_after_ms } = e {
                let seconds = retry_after_ms.div_ceil(1_000).max(1);
                if let Ok(hv) = seconds.to_string().parse() {
                    resp.headers_mut().insert(header::RETRY_AFTER, hv);
                }
            }
            resp
        }
    }
}

async fn torznab_all_api(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    gate_verified: Option<Extension<crate::TorznabGateVerified>>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(params): Query<BTreeMap<String, String>>,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    torznab_dispatch(
        &st,
        cfg,
        Some("all"),
        &headers,
        connect_info.map(|Extension(ConnectInfo(sa))| sa),
        gate_verified,
        params,
    )
    .await
}

async fn torznab_indexer_api(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    gate_verified: Option<Extension<crate::TorznabGateVerified>>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(indexer_id): AxumPath<String>,
    Query(params): Query<BTreeMap<String, String>>,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    torznab_dispatch(
        &st,
        cfg,
        Some(&indexer_id),
        &headers,
        connect_info.map(|Extension(ConnectInfo(sa))| sa),
        gate_verified,
        params,
    )
    .await
}

#[derive(Debug, Default, Deserialize)]
struct TorznabDownloadQuery {
    token: Option<String>,
    apikey: Option<String>,
}

async fn torznab_download_execute(st: &WebAppState, indexer_id: &str, token: &str) -> Response {
    match st.control.torznab_download_request(indexer_id, token).await {
        Ok((bytes, content_type, filename)) => attachment_response(bytes, content_type, filename),
        Err(e) => {
            if e.is_module_unavailable()
                || matches!(e, monarr_core::MonarrError::RateLimited { .. })
            {
                monarr_err_response(&e)
            } else {
                json_err(err_status(&e), redact_url_secrets(&e.to_string()))
            }
        }
    }
}

async fn torznab_indexer_download(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    gate_verified: Option<Extension<crate::TorznabGateVerified>>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(indexer_id): AxumPath<String>,
    Query(q): Query<TorznabDownloadQuery>,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if gate_verified.is_none()
        && crate::validate_torznab_api_key(
            cfg,
            &st.control,
            &headers,
            q.apikey.as_deref(),
            connect_info.map(|Extension(ConnectInfo(sa))| sa),
        )
        .await
        .is_none()
    {
        return torznab_unauth_xml();
    }
    let Some(token) = q.token.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"200\" description=\"Missing required parameter 'token'\"/>",
        )
            .into_response();
    };
    torznab_download_execute(&st, &indexer_id, token).await
}

async fn authorize_prowlarr_proxy(
    st: &WebAppState,
    cfg: &monarr_core::config::WebConfig,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
    connect_info: Option<SocketAddr>,
) -> Option<crate::TorznabGateVerified> {
    if !cfg.enable_torznab_proxy {
        return None;
    }
    if let Some(qk) = query_apikey {
        crate::validate_torznab_api_key(
            cfg,
            &st.control,
            &HeaderMap::new(),
            Some(qk),
            connect_info,
        )
        .await
        .as_ref()?;
    }
    if let Some(verified) =
        crate::validate_torznab_api_key(cfg, &st.control, headers, query_apikey, connect_info).await
    {
        return Some(verified);
    }
    let torznab_key_unset = cfg
        .torznab_api_key
        .as_ref()
        .is_none_or(|k| k.expose_secret().trim().is_empty());
    if torznab_key_unset && query_apikey.is_none() {
        if let Some(principal) = prowlarr_principal(cfg, headers, None) {
            return Some(crate::TorznabGateVerified {
                principal: Some(principal),
                include_link_key: false,
            });
        }
    }
    None
}

fn torznab_proxy_disabled_response() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"200\" description=\"Torznab proxy is disabled\"/>",
    )
        .into_response()
}

async fn resolve_prowlarr_proxy_target(
    st: &WebAppState,
    indexer_id: &str,
    xml_errors: bool,
) -> std::result::Result<String, Response> {
    let trimmed = indexer_id.trim();
    if trimmed.is_empty() {
        return Err(if xml_errors {
            (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"201\" description=\"Invalid indexer ID\"/>",
            )
                .into_response()
        } else {
            json_err(StatusCode::BAD_REQUEST, "invalid indexer ID")
        });
    }
    let err_not_found = || {
        if xml_errors {
            (
                StatusCode::NOT_FOUND,
                [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"203\" description=\"No matching indexer\"/>",
            )
                .into_response()
        } else {
            json_err(StatusCode::NOT_FOUND, "unknown provider")
        }
    };
    let is_disabled = |raw: &Value, mid: &str| {
        compat_bulk::extract_indexers_array(raw)
            .into_iter()
            .find(|ix| ix.get("id").and_then(Value::as_str) == Some(mid))
            .and_then(|ix| ix.get("enabled").and_then(Value::as_bool))
            == Some(false)
    };
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if trimmed.parse::<i64>().ok().is_none_or(|n| n <= 0) {
            return Err(if xml_errors {
                (
                    StatusCode::BAD_REQUEST,
                    [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"201\" description=\"Invalid indexer ID: positive integer required\"/>",
                )
                    .into_response()
            } else {
                json_err(StatusCode::BAD_REQUEST, "invalid indexer ID")
            });
        }
        let raw = match st.control.list_indexers().await {
            Ok(v) => v,
            Err(_) => {
                return Err(if xml_errors {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"500\" description=\"Indexer inventory unavailable\"/>",
                    )
                        .into_response()
                } else {
                    json_err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "indexer inventory unavailable",
                    )
                });
            }
        };
        let Some(mid) = unique_prowlarr_id(&raw, trimmed) else {
            return Err(err_not_found());
        };
        if is_disabled(&raw, &mid) {
            return Err(err_not_found());
        }
        return Ok(mid);
    }
    let is_filter_or_all = trimmed.eq_ignore_ascii_case("all")
        || trimmed.contains(':')
        || trimmed.contains(',')
        || trimmed.contains('+')
        || trimmed.starts_with('!');
    if !is_filter_or_all {
        if let Ok(raw) = st.control.list_indexers().await {
            if is_disabled(&raw, trimmed) {
                return Err(err_not_found());
            }
        }
    }
    Ok(trimmed.to_string())
}

type TorznabApiExtensions = (
    Option<Extension<ConnectInfo<SocketAddr>>>,
    Option<Extension<crate::TorznabGateVerified>>,
    Option<Extension<crate::EffectiveWebConfig>>,
);

async fn prowlarr_torznab_indexer_api(
    State(st): State<WebAppState>,
    (connect_info, gate_verified, live): TorznabApiExtensions,
    headers: HeaderMap,
    AxumPath(indexer_id): AxumPath<String>,
    Query(mut params): Query<BTreeMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if !body.is_empty() && body.len() <= 16 * 1024 {
        for (k, v) in url::form_urlencoded::parse(&body) {
            params
                .entry(k.into_owned())
                .or_insert_with(|| v.into_owned());
        }
    } else if body.len() > 16 * 1024 {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"201\" description=\"Request body too large\"/>",
        )
            .into_response();
    }
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !cfg.enable_torznab_proxy {
        return torznab_proxy_disabled_response();
    }
    let peer = connect_info.as_ref().map(|Extension(ConnectInfo(sa))| *sa);
    let verified = match gate_verified {
        Some(Extension(verified)) => verified,
        None => {
            let Some(verified) = authorize_prowlarr_proxy(
                &st,
                cfg,
                &headers,
                params.get("apikey").map(String::as_str),
                peer,
            )
            .await
            else {
                return torznab_unauth_xml();
            };
            verified
        }
    };
    let resolved_id = match resolve_prowlarr_proxy_target(&st, &indexer_id, true).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    torznab_dispatch(
        &st,
        cfg,
        Some(&resolved_id),
        &headers,
        peer,
        Some(Extension(verified)),
        params,
    )
    .await
}

async fn prowlarr_torznab_indexer_download(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    gate_verified: Option<Extension<crate::TorznabGateVerified>>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(indexer_id): AxumPath<String>,
    Query(q): Query<TorznabDownloadQuery>,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if !cfg.enable_torznab_proxy {
        return torznab_proxy_disabled_response();
    }
    let peer = connect_info.as_ref().map(|Extension(ConnectInfo(sa))| *sa);
    if gate_verified.is_none()
        && authorize_prowlarr_proxy(&st, cfg, &headers, q.apikey.as_deref(), peer)
            .await
            .is_none()
    {
        return torznab_unauth_xml();
    }
    let Some(token) = q.token.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"200\" description=\"Missing required parameter 'token'\"/>",
        )
            .into_response();
    };
    let resolved_id = match resolve_prowlarr_proxy_target(&st, &indexer_id, false).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    torznab_download_execute(&st, &resolved_id, token).await
}

fn attachment_response(bytes: Vec<u8>, content_type: String, filename: String) -> Response {
    let safe_name: String = filename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let final_name = if safe_name.trim_matches('.').is_empty() {
        if content_type
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/x-nzb"))
        {
            "release.nzb".to_string()
        } else {
            "release.torrent".to_string()
        }
    } else {
        safe_name
    };
    let mut resp_headers = HeaderMap::new();
    if let Ok(hv) = content_type.parse() {
        resp_headers.insert(header::CONTENT_TYPE, hv);
    }
    if let Ok(hv) = format!("attachment; filename=\"{final_name}\"").parse() {
        resp_headers.insert(header::CONTENT_DISPOSITION, hv);
    }
    (StatusCode::OK, resp_headers, bytes).into_response()
}

// ---------------------------------------------------------------------------
// Prowlarr v1 REST Compatibility (`/prowlarr/api/v1/*`)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ProwlarrApiKeyQuery {
    apikey: Option<String>,
    revision: Option<u64>,
    #[serde(default, rename = "requireRevision")]
    require_revision: bool,
}

fn check_prowlarr_auth(
    st: &WebAppState,
    live: Option<&Extension<crate::EffectiveWebConfig>>,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> bool {
    let cfg = live.map(|Extension(c)| c.0.as_ref()).unwrap_or(&st.cfg);
    let expected = cfg
        .auth_token
        .as_ref()
        .filter(|s| !s.expose_secret().trim().is_empty());
    let Some(expected) = expected else {
        return true;
    };
    if let Some(qk) = query_apikey {
        if SecretString::new(qk.trim().to_string()) != *expected {
            return false;
        }
    }
    if check_auth(cfg, headers) {
        return true;
    }
    if let Some(hdr) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        if SecretString::new(hdr.trim().to_string()) == *expected {
            return true;
        }
    }
    if let Some(qk) = query_apikey {
        if SecretString::new(qk.trim().to_string()) == *expected {
            return true;
        }
    }
    false
}

fn prowlarr_unauth() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "message": "Unauthorized" })),
    )
        .into_response()
}

fn map_indexer_to_prowlarr(ix: &Value) -> Value {
    let monarr_id = ix
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let name = ix
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&monarr_id)
        .to_string();
    let kind = ix
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("torznab")
        .to_string();
    let cats: Vec<Value> = ix
        .get("categories")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .map(|id| json!({ "id": id, "name": id.to_string(), "subCategories": [] }))
                .collect()
        })
        .unwrap_or_default();
    json!({
        "id": prowlarr_stable_id(&monarr_id),
        "monarrId": monarr_id,
        "name": name,
        "definitionName": kind,
        "implementation": kind,
        "implementationName": kind,
        "configContract": format!("{kind}Settings"),
        "protocol": ix.get("protocol").and_then(Value::as_str).unwrap_or("torrent"),
        "privacy": ix.get("privacy").and_then(Value::as_str).unwrap_or("private"),
        "enable": ix.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        "redirect": false,
        "supportsRss": true,
        "supportsSearch": true,
        "supportsRedirect": false,
        "appProfileId": 1,
        "priority": ix.get("priority").and_then(Value::as_i64).unwrap_or(25),
        "tags": ix.get("tags").cloned().unwrap_or_else(||json!([])),
        "fields": [
            {
                "name": "baseUrl",
                "label": "Base URL",
                "value": ix.get("redacted_url").or_else(|| ix.get("url")).cloned().unwrap_or(Value::Null),
                "type": "textbox"
            }
        ],
        "capabilities": {
            "limitsMax": 250,
            "limitsDefault": 100,
            "categories": cats,
            "supportsRawSearch": true,
            "searchParams": ["q"],
            "tvSearchParams": ["q", "tvdbId", "season", "ep"],
            "movieSearchParams": ["q", "imdbId", "tmdbId"],
            "musicSearchParams": ["q"],
            "bookSearchParams": ["q"]
        },
        "sortName": name.to_ascii_lowercase(),
    })
}

async fn resolve_prowlarr_indexer_id(st: &WebAppState, id_or_num: &str) -> Option<String> {
    let raw = st.control.list_indexers().await.ok()?;
    unique_prowlarr_id(&raw, id_or_num)
}

fn unique_prowlarr_id(raw: &Value, id_or_num: &str) -> Option<String> {
    let arr = raw
        .get("indexers")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())?;
    let num = id_or_num.parse::<i64>().ok();
    let mut matches = arr
        .iter()
        .filter_map(|ix| ix["id"].as_str())
        .filter(|mid| *mid == id_or_num || num == Some(prowlarr_stable_id(mid)));
    let first = matches.next()?;
    matches.next().is_none().then(|| first.to_owned())
}

async fn prowlarr_api_versions(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    Json(json!({ "current": "v1", "deprecated": [] })).into_response()
}

async fn prowlarr_system_status(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    Json(json!({
        "appName": "Monarr (Prowlarr v1 Compat)",
        "version": env!("CARGO_PKG_VERSION"),
        "startupPath": "/",
        "appData": "/data",
        "osName": std::env::consts::OS,
        "branch": "main",
        "authentication": "apiKey",
        "sqliteVersion": "3",
        "urlBase": "",
    }))
    .into_response()
}

async fn prowlarr_health(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let Ok(raw) = st.control.list_indexers().await else {
        return Json(json!([])).into_response();
    };
    let arr = raw
        .get("indexers")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();
    let health: Vec<Value> = arr
        .into_iter()
        .filter_map(|ix| {
            let fails = ix
                .get("consecutive_failures")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let open = ix.get("circuit_open_until").is_some_and(|v| !v.is_null());
            if open || fails >= 2 {
                Some(json!({
                    "source": format!("IndexerHealthCheck ({})", ix.get("name").and_then(Value::as_str).unwrap_or("indexer")),
                    "type": if open { "error" } else { "warning" },
                    "message": crate::arr_compat::redact_multiline_log_text(
                        ix.get("last_error")
                            .and_then(Value::as_str)
                            .unwrap_or("Indexer experiencing repeated failures"),
                    ),
                    "wikiUrl": Value::Null,
                }))
            } else {
                None
            }
        })
        .collect();
    Json(Value::Array(health)).into_response()
}

async fn prowlarr_indexers_list(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    match st.control.list_indexers().await {
        Ok(raw) => {
            let arr = raw
                .get("indexers")
                .and_then(Value::as_array)
                .or_else(|| raw.as_array())
                .cloned()
                .unwrap_or_default();
            let mapped: Vec<Value> = arr.iter().map(map_indexer_to_prowlarr).collect();
            Json(Value::Array(mapped)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_indexer_get(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let Some(mid) = resolve_prowlarr_indexer_id(&st, &id).await else {
        return json_err(StatusCode::NOT_FOUND, format!("indexer '{id}' not found"));
    };
    let Ok(raw) = st.control.list_indexers().await else {
        return json_err(StatusCode::NOT_FOUND, format!("indexer '{id}' not found"));
    };
    let arr = raw
        .get("indexers")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();
    match arr
        .iter()
        .find(|ix| ix.get("id").and_then(Value::as_str) == Some(mid.as_str()))
    {
        Some(ix) => Json(map_indexer_to_prowlarr(ix)).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("indexer '{id}' not found")),
    }
}

fn is_masked_secret(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.is_empty()
        || trimmed == "***"
        || trimmed.eq_ignore_ascii_case("[REDACTED]")
        || trimmed.chars().all(|c| matches!(c, '*' | '•'))
}

fn validate_prowlarr_url(raw: &str) -> std::result::Result<url::Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("indexer url must not be empty".to_string());
    }
    let parsed = monarr_kernel::validate_http_url_with_policy(
        trimmed,
        monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
    )
    .map_err(|_| "invalid or disallowed indexer url".to_string())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("indexer url must not contain embedded credentials".to_string());
    }
    for (k, _) in parsed.query_pairs() {
        let kl = k.to_ascii_lowercase();
        if matches!(
            kl.as_str(),
            "apikey" | "api_key" | "passkey" | "password" | "token" | "secret" | "authkey"
        ) {
            return Err("indexer url must not contain api key or secret parameters".to_string());
        }
    }
    Ok(parsed)
}

fn url_origin(u: &url::Url) -> Option<(String, String, u16)> {
    let scheme = u.scheme().to_ascii_lowercase();
    let host = u.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let port = u.port_or_known_default()?;
    Some((scheme, host, port))
}

fn parse_numeric_categories(
    val: &Value,
    allow_objects: bool,
) -> std::result::Result<Vec<u32>, String> {
    let arr = val
        .as_array()
        .ok_or_else(|| "categories must be an array".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        if let Some(n) = entry.as_u64() {
            let id = u32::try_from(n)
                .ok()
                .filter(|&id| id > 0)
                .ok_or_else(|| "category ID must be a positive 32-bit integer".to_string())?;
            if !out.contains(&id) {
                out.push(id);
            }
        } else if allow_objects && entry.is_object() {
            let n = entry
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| "category object must have a numeric id".to_string())?;
            let id = u32::try_from(n)
                .ok()
                .filter(|&id| id > 0)
                .ok_or_else(|| "category ID must be a positive 32-bit integer".to_string())?;
            if !out.contains(&id) {
                out.push(id);
            }
            if let Some(subs) = entry.get("subCategories").filter(|v| !v.is_null()) {
                for sub_id in parse_numeric_categories(subs, true)? {
                    if !out.contains(&sub_id) {
                        out.push(sub_id);
                    }
                }
            }
        } else {
            return Err("categories must contain positive integer IDs".to_string());
        }
    }
    Ok(out)
}

#[derive(Default)]
struct ProwlarrIndexerInput {
    id_override: Option<String>,
    name: Option<String>,
    enable: Option<bool>,
    priority: Option<i32>,
    url: Option<url::Url>,
    api_key: Option<String>,
    saw_api_key_field: bool,
    categories: Option<Vec<u32>>,
}

fn parse_prowlarr_indexer_input(
    body: &Value,
    id_override: Option<&str>,
) -> std::result::Result<ProwlarrIndexerInput, String> {
    let obj = body
        .as_object()
        .ok_or_else(|| "expected JSON object".to_string())?;

    let mut out = ProwlarrIndexerInput::default();

    if let Some(monarr_id_val) = obj.get("monarrId").filter(|v| !v.is_null()) {
        let mid = monarr_id_val
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "monarrId must be a non-empty string".to_string())?;
        if let Some(expected) = id_override {
            if mid != expected {
                return Err("conflicting monarrId in request body".to_string());
            }
        }
        out.id_override = Some(mid.to_string());
    }

    if let Some(id_val) = obj.get("id").filter(|v| !v.is_null()) {
        if let Some(expected) = id_override {
            let matches_expected = match id_val {
                Value::Number(n) => n.as_i64() == Some(prowlarr_stable_id(expected)),
                Value::String(s) => {
                    let trimmed = s.trim();
                    !trimmed.is_empty()
                        && (trimmed == expected
                            || trimmed == prowlarr_stable_id(expected).to_string())
                }
                _ => false,
            };
            if !matches_expected {
                return Err("conflicting id in request body".to_string());
            }
        } else if out.id_override.is_none() {
            match id_val {
                Value::Number(n) => {
                    if n.as_i64() != Some(0) {
                        return Err("numeric id cannot be specified on indexer create".to_string());
                    }
                }
                Value::String(s) => {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() && trimmed != "0" {
                        out.id_override = Some(trimmed.to_string());
                    }
                }
                _ => return Err("invalid id field".to_string()),
            }
        }
    }
    if let Some(expected) = id_override {
        out.id_override = Some(expected.to_string());
    }

    if let Some(name_val) = obj.get("name").filter(|v| !v.is_null()) {
        let name = name_val
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "name must be a non-empty string".to_string())?;
        out.name = Some(name.to_string());
    }

    let en_prowlarr = match obj.get("enable").filter(|v| !v.is_null()) {
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| "enable must be a boolean".to_string())?,
        ),
        None => None,
    };
    let en_native = match obj.get("enabled").filter(|v| !v.is_null()) {
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| "enabled must be a boolean".to_string())?,
        ),
        None => None,
    };
    if let (Some(a), Some(b)) = (en_prowlarr, en_native) {
        if a != b {
            return Err("conflicting enable and enabled values".to_string());
        }
    }
    out.enable = en_prowlarr.or(en_native);

    if let Some(prio_val) = obj.get("priority").filter(|v| !v.is_null()) {
        let prio = prio_val
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| "priority must be a 32-bit integer".to_string())?;
        out.priority = Some(prio);
    }

    let mut field_url: Option<url::Url> = None;
    let mut field_api_key: Option<String> = None;
    let mut field_cats: Option<Vec<u32>> = None;

    if let Some(fields_val) = obj.get("fields").filter(|v| !v.is_null()) {
        let arr = fields_val
            .as_array()
            .ok_or_else(|| "fields must be an array".to_string())?;
        for f in arr {
            let fobj = f
                .as_object()
                .ok_or_else(|| "each fields entry must be an object".to_string())?;
            let fname = fobj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "fields entry must have a non-empty string name".to_string())?
                .to_ascii_lowercase();
            let Some(val) = fobj.get("value").filter(|v| !v.is_null()) else {
                if matches!(fname.as_str(), "apikey" | "api_key") {
                    out.saw_api_key_field = true;
                }
                continue;
            };
            match fname.as_str() {
                "baseurl" => {
                    let s = val
                        .as_str()
                        .ok_or_else(|| "fields baseUrl value must be a string".to_string())?;
                    let parsed = validate_prowlarr_url(s)?;
                    if let Some(ref prev) = field_url {
                        if prev.as_str().trim_end_matches('/')
                            != parsed.as_str().trim_end_matches('/')
                        {
                            return Err("conflicting baseUrl entries in fields".to_string());
                        }
                    } else {
                        field_url = Some(parsed);
                    }
                }
                "apikey" | "api_key" => {
                    out.saw_api_key_field = true;
                    let s = val
                        .as_str()
                        .ok_or_else(|| "fields apiKey value must be a string".to_string())?;
                    if !is_masked_secret(s) {
                        let trimmed = s.trim().to_string();
                        if let Some(ref prev) = field_api_key {
                            if prev != &trimmed {
                                return Err("conflicting apiKey entries in fields".to_string());
                            }
                        } else {
                            field_api_key = Some(trimmed);
                        }
                    }
                }
                "categories" => {
                    let cats = parse_numeric_categories(val, false)?;
                    if let Some(ref prev) = field_cats {
                        if prev != &cats {
                            return Err("conflicting categories entries in fields".to_string());
                        }
                    } else {
                        field_cats = Some(cats);
                    }
                }
                "password" | "passkey" | "cookie" | "apiuser" | "api_user" | "username"
                | "rsskey" | "rss_key"
                    if val.as_str().is_some_and(|s| !is_masked_secret(s)) =>
                {
                    return Err(format!("unsupported credential field '{fname}'"));
                }
                _ => {}
            }
        }
    }

    let top_url = match obj.get("url").filter(|v| !v.is_null()) {
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| "url must be a string".to_string())?;
            Some(validate_prowlarr_url(s)?)
        }
        None => None,
    };
    out.url = match (top_url, field_url) {
        (Some(u1), Some(u2)) => {
            if u1.as_str().trim_end_matches('/') != u2.as_str().trim_end_matches('/') {
                return Err("conflicting url and fields baseUrl".to_string());
            }
            Some(u1)
        }
        (Some(u), None) | (None, Some(u)) => Some(u),
        (None, None) => None,
    };

    let mut raw_api_keys: Vec<String> = Vec::new();
    if let Some(k) = field_api_key {
        raw_api_keys.push(k);
    }
    for key_name in ["api_key", "apiKey"] {
        if let Some(v) = obj.get(key_name).filter(|v| !v.is_null()) {
            out.saw_api_key_field = true;
            let s = v
                .as_str()
                .ok_or_else(|| format!("{key_name} must be a string"))?;
            if !is_masked_secret(s) {
                raw_api_keys.push(s.trim().to_string());
            }
        }
    }
    if let Some(creds) = obj.get("credentials").filter(|v| !v.is_null()) {
        let cobj = creds
            .as_object()
            .ok_or_else(|| "credentials must be an object".to_string())?;
        for key_name in ["api_key", "apiKey"] {
            if let Some(v) = cobj.get(key_name).filter(|v| !v.is_null()) {
                out.saw_api_key_field = true;
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("credentials.{key_name} must be a string"))?;
                if !is_masked_secret(s) {
                    raw_api_keys.push(s.trim().to_string());
                }
            }
        }
    }
    if let Some(first) = raw_api_keys.first() {
        if raw_api_keys.iter().any(|k| k != first) {
            return Err("conflicting apiKey values".to_string());
        }
        out.api_key = Some(first.clone());
    }

    let top_cats = match obj.get("categories").filter(|v| !v.is_null()) {
        Some(v) => Some(parse_numeric_categories(v, false)?),
        None => None,
    };
    let explicit_cats = match (top_cats, field_cats) {
        (Some(c1), Some(c2)) => {
            if c1 != c2 {
                return Err("conflicting categories and fields categories".to_string());
            }
            Some(c1)
        }
        (Some(c), None) | (None, Some(c)) => Some(c),
        (None, None) => None,
    };
    let caps_cats = match body
        .pointer("/capabilities/categories")
        .filter(|v| !v.is_null())
    {
        Some(v) => Some(parse_numeric_categories(v, true)?),
        None => None,
    };
    out.categories = explicit_cats.or(caps_cats);

    Ok(out)
}

fn resolve_prowlarr_create_kind(body: &Value) -> std::result::Result<String, String> {
    let protocol = match body.get("protocol").filter(|v| !v.is_null()) {
        Some(v) => {
            let s = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "protocol must be a non-empty string".to_string())?
                .to_ascii_lowercase();
            if !matches!(s.as_str(), "torrent" | "usenet") {
                return Err(format!("unsupported protocol '{s}'"));
            }
            Some(s)
        }
        None => None,
    };

    let raw_kind = body
        .get("kind")
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "kind must be a non-empty string".to_string())
        })
        .transpose()?;

    let raw_impl = body
        .get("implementation")
        .or_else(|| body.get("definitionName"))
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "implementation must be a non-empty string".to_string())
        })
        .transpose()?;

    let kind = if let Some(k) = raw_kind {
        let kl = k.to_ascii_lowercase();
        match kl.as_str() {
            "torznab" | "newznab" | "unit3d" | "gazelle" | "btn_json_rpc" | "btn" | "ptp"
            | "hdbits" | "beyond_hd" | "bhd" | "filelist" | "avistaz" | "torrent_rss" | "rss"
            | "nyaa" => kl,
            _ => return Err(format!("unsupported indexer kind '{k}'")),
        }
    } else if let Some(im) = raw_impl {
        match im.to_ascii_lowercase().as_str() {
            "torznab" | "generictorznab" => "torznab".to_string(),
            "newznab" | "genericnewznab" => "newznab".to_string(),
            "unit3d" => "unit3d".to_string(),
            "gazelle" => "gazelle".to_string(),
            "btn" | "btn_json_rpc" | "broadcasthenet" => "btn_json_rpc".to_string(),
            "ptp" | "passthepopcorn" => "ptp".to_string(),
            "hdbits" => "hdbits".to_string(),
            "bhd" | "beyond_hd" | "beyondhd" => "beyond_hd".to_string(),
            "filelist" => "filelist".to_string(),
            "avistaz" => "avistaz".to_string(),
            "rss" | "torrent_rss" | "torrentrss" => "torrent_rss".to_string(),
            "nyaa" => "nyaa".to_string(),
            _ => return Err(format!("unsupported indexer implementation '{im}'")),
        }
    } else if protocol.as_deref() == Some("usenet") {
        "newznab".to_string()
    } else {
        "torznab".to_string()
    };

    if let Some(proto) = protocol {
        let is_usenet_kind = kind == "newznab";
        if (proto == "usenet" && !is_usenet_kind) || (proto == "torrent" && is_usenet_kind) {
            return Err("conflicting protocol and indexer kind".to_string());
        }
    }

    Ok(kind)
}

fn prowlarr_body_to_native_create_req(
    body: &Value,
    id_override: Option<&str>,
) -> std::result::Result<Value, String> {
    let input = parse_prowlarr_indexer_input(body, id_override)?;
    let name = input
        .name
        .ok_or_else(|| "indexer name is required".to_string())?;
    let url = input
        .url
        .ok_or_else(|| "indexer baseUrl or url is required".to_string())?;
    let kind = resolve_prowlarr_create_kind(body)?;

    let mut out = json!({
        "name": name,
        "kind": kind,
        "url": url.as_str(),
        "enabled": input.enable.unwrap_or(true),
        "priority": input.priority.unwrap_or(25),
    });
    if let Some(obj) = out.as_object_mut() {
        if let Some(id) = input.id_override {
            obj.insert("id".to_string(), json!(id));
        }
        if let Some(cats) = input.categories {
            obj.insert("categories".to_string(), json!(cats));
        }
        if let Some(api_key) = input.api_key {
            obj.insert("credentials".to_string(), json!({ "api_key": api_key }));
        }
    }
    Ok(out)
}

fn prowlarr_body_to_native_patch_req(
    body: &Value,
    id: &str,
    existing_ix: Option<&Value>,
) -> std::result::Result<Value, (StatusCode, String)> {
    let input = parse_prowlarr_indexer_input(body, Some(id))
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;

    if let Some(ref new_url) = input.url {
        if let Some(ix) = existing_ix {
            let existing_url_str = ix
                .get("redacted_url")
                .or_else(|| ix.get("url"))
                .and_then(Value::as_str);
            let existing_origin = existing_url_str
                .and_then(|raw| url::Url::parse(raw.trim()).ok())
                .and_then(|u| url_origin(&u));
            let new_origin = url_origin(new_url);
            let creds = ix.get("configured_credentials");
            let has_api_key = creds
                .and_then(|c| c.get("api_key"))
                .and_then(Value::as_bool)
                .unwrap_or(existing_url_str.is_some());
            let has_other_creds = ["api_user", "passkey", "cookie"].iter().any(|k| {
                creds
                    .and_then(|c| c.get(*k))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            });
            let origin_changed = match (existing_origin, new_origin) {
                (Some(a), Some(b)) => a != b,
                (None, _) => has_api_key || has_other_creds,
                (_, None) => true,
            };
            if origin_changed {
                if has_other_creds {
                    return Err((
                        StatusCode::FORBIDDEN,
                        "changing indexer origin with existing credentials requires native credential rebinding".to_string(),
                    ));
                }
                if has_api_key && input.api_key.is_none() {
                    return Err((
                        StatusCode::FORBIDDEN,
                        "changing indexer origin requires explicit apiKey rebinding".to_string(),
                    ));
                }
            }
        }
    }

    let mut patch = serde_json::Map::new();
    if let Some(name) = input.name {
        patch.insert("name".to_string(), json!(name));
    }
    if let Some(url) = input.url {
        patch.insert("url".to_string(), json!(url.as_str()));
    }
    if let Some(enabled) = input.enable {
        patch.insert("enabled".to_string(), json!(enabled));
    }
    if let Some(priority) = input.priority {
        patch.insert("priority".to_string(), json!(priority));
    }
    if let Some(categories) = input.categories {
        patch.insert("categories".to_string(), json!(categories));
    }
    if let Some(api_key) = input.api_key {
        patch.insert("api_key".to_string(), json!(api_key));
    }

    if patch.is_empty() && !input.saw_api_key_field {
        return Err((
            StatusCode::BAD_REQUEST,
            "no valid indexer fields to update".to_string(),
        ));
    }

    Ok(Value::Object(patch))
}

async fn prowlarr_indexers_upsert(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let req = match prowlarr_body_to_native_create_req(&body, None) {
        Ok(req) => req,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    match st.control.upsert_native_indexer(req).await {
        Ok(v) => {
            let ix = v.get("indexer").unwrap_or(&v);
            (StatusCode::CREATED, Json(map_indexer_to_prowlarr(ix))).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_indexer_update(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let raw = match st.control.list_indexers().await {
        Ok(raw) => raw,
        Err(e) => return monarr_err_response(&e),
    };
    let Some(resolved) = unique_prowlarr_id(&raw, &id) else {
        return json_err(StatusCode::NOT_FOUND, format!("indexer '{id}' not found"));
    };
    let existing_ix = raw
        .get("indexers")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|ix| ix.get("id").and_then(Value::as_str) == Some(resolved.as_str()))
        });
    let patch = match prowlarr_body_to_native_patch_req(&body, &resolved, existing_ix) {
        Ok(patch) => patch,
        Err((status, msg)) => return json_err(status, msg),
    };
    match st.control.patch_runtime_indexer(&resolved, patch).await {
        Ok(v) => Json(map_indexer_to_prowlarr(&v)).into_response(),
        Err(e) if e.is_module_unavailable() => {
            if let Ok(req) = prowlarr_body_to_native_create_req(&body, Some(&resolved)) {
                match st.control.upsert_native_indexer(req).await {
                    Ok(v) => Json(map_indexer_to_prowlarr(v.get("indexer").unwrap_or(&v)))
                        .into_response(),
                    Err(e2) => monarr_err_response(&e2),
                }
            } else {
                monarr_err_response(&e)
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_indexer_delete(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let resolved = resolve_prowlarr_indexer_id(&st, &id).await.unwrap_or(id);
    json_control_result(st.control.delete_native_indexer(&resolved).await)
}

async fn prowlarr_indexer_test_body(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let raw_id = body
        .get("monarrId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            body.get("id")
                .and_then(Value::as_i64)
                .map(|n| n.to_string())
        })
        .or_else(|| {
            body.get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default();
    let resolved = resolve_prowlarr_indexer_id(&st, &raw_id)
        .await
        .unwrap_or(raw_id);
    match st.control.test_indexer(&resolved).await {
        Ok(msg) => Json(json!({
            "ok": true,
            "message": crate::arr_compat::redact_multiline_log_text(&msg)
        }))
        .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_indexer_test_id(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let resolved = resolve_prowlarr_indexer_id(&st, &id).await.unwrap_or(id);
    match st.control.test_indexer(&resolved).await {
        Ok(msg) => Json(json!({
            "ok": true,
            "message": crate::arr_compat::redact_multiline_log_text(&msg)
        }))
        .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_indexer_status(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let Ok(raw) = st.control.list_indexers().await else {
        return Json(json!([])).into_response();
    };
    let arr = raw
        .get("indexers")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();
    let statuses: Vec<Value> = arr
        .into_iter()
        .filter_map(|ix| {
            let fails = ix
                .get("consecutive_failures")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let open = ix.get("circuit_open_until").cloned().unwrap_or(Value::Null);
            if fails > 0 || !open.is_null() {
                let mid = ix.get("id").and_then(Value::as_str).unwrap_or("");
                Some(json!({
                    "indexerId": prowlarr_stable_id(mid),
                    "monarrId": mid,
                    "escalationLevel": fails,
                    "disabledTill": open,
                    "lastError": match ix.get("last_error") {
                        Some(Value::String(s)) => Value::String(crate::arr_compat::redact_multiline_log_text(s)),
                        _ => Value::Null,
                    },
                }))
            } else {
                None
            }
        })
        .collect();
    Json(Value::Array(statuses)).into_response()
}

fn stats_query(raw: &str) -> Option<monarr_core::IndexerStatsQuery> {
    let mut query = monarr_core::IndexerStatsQuery::default();
    let mut seen = std::collections::HashSet::new();
    for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
        let key = key.to_ascii_lowercase();
        let value = value.trim();
        if !seen.insert(key.clone()) || value.is_empty() {
            return None;
        }
        match key.as_str() {
            "apikey" => {}
            "startdate" | "enddate" => {
                let when = chrono::DateTime::parse_from_rfc3339(value).ok()?.to_utc();
                if key == "startdate" {
                    query.start = Some(when);
                } else {
                    query.end = Some(when);
                }
            }
            "indexers" | "protocols" | "tags" => {
                for entry in value.split(',').map(str::trim) {
                    if entry.is_empty() {
                        return None;
                    }
                    match key.as_str() {
                        "indexers" => query.indexers.push(history::provider(entry)?),
                        "tags" => query.tags.push(entry.to_owned()),
                        _ if entry.eq_ignore_ascii_case("usenet")
                            || entry.eq_ignore_ascii_case("torrent") =>
                        {
                            query.protocols.push(entry.to_owned())
                        }
                        _ => return None,
                    }
                }
            }
            _ => return None,
        }
    }
    if query.start.zip(query.end).is_some_and(|(a, b)| a > b) {
        return None;
    }
    Some(query)
}

async fn prowlarr_indexer_stats(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none() {
        return prowlarr_unauth();
    }
    let Some(query) = stats_query(uri.query().unwrap_or_default()) else {
        return json_err(StatusCode::BAD_REQUEST, "invalid statistics filters");
    };
    json_control_result(st.control.prowlarr_stats(query).await)
}

#[derive(Debug, Default, Deserialize)]
struct ProwlarrSearchParams {
    #[serde(rename = "walkId")]
    walk_id: Option<String>,
    #[serde(alias = "q")]
    query: Option<String>,
    #[serde(rename = "type")]
    search_type: Option<String>,
    #[serde(rename = "applicationId")]
    application: Option<i64>,
    #[serde(alias = "imdbId")]
    imdbid: Option<String>,
    #[serde(alias = "tvdbId")]
    tvdbid: Option<u64>,
    #[serde(alias = "tmdbId")]
    tmdbid: Option<u64>,
    season: Option<u32>,
    ep: Option<u32>,
    limit: Option<usize>,
    offset: Option<usize>,
    apikey: Option<String>,
}

// Existing open/LAN search may return public metadata. Issuing or using a
// download/grab reference always requires an explicit credential.
fn prowlarr_principal(
    cfg: &monarr_core::config::WebConfig,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Option<String> {
    let key = cfg
        .auth_token
        .as_ref()
        .filter(|k| !k.expose_secret().trim().is_empty())?;
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    let api_key = headers.get("x-api-key").and_then(|h| h.to_str().ok());
    [bearer, api_key, query]
        .into_iter()
        .flatten()
        .find(|s| SecretString::new(s.trim()) == *key)
        .map(|_| hex::encode(Sha256::digest(key.expose_secret().as_bytes())))
}

async fn prowlarr_search(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    Query(q): Query<ProwlarrSearchParams>,
) -> Response {
    let principal = prowlarr_principal(&live, &headers, q.apikey.as_deref()).unwrap_or_default();
    if principal.is_empty() && !check_auth(&live, &headers) {
        return prowlarr_unauth();
    }
    let kind = match q
        .search_type
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("tvsearch") | Some("tv") => Some(MediaKind::Tv),
        Some("movie") => Some(MediaKind::Movie),
        Some("music") => Some(MediaKind::Music),
        Some("book") => Some(MediaKind::Book),
        Some("search") | None => None,
        _ => return json_err(StatusCode::BAD_REQUEST, "invalid search type"),
    };
    let mut categories = Vec::new();
    let mut selectors = Vec::new();
    for (key, value) in url::form_urlencoded::parse(raw.as_deref().unwrap_or("").as_bytes()) {
        match key.as_ref() {
            "indexerIds" | "indexerIds[]" | "indexerId" => {
                selectors.extend(value.split(',').map(|s| s.trim().to_string()))
            }
            "categories" | "categories[]" | "cat" => {
                for part in value.split(',') {
                    let Some(id) = part
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .filter(|&id| id > 0 && !(6000..7000).contains(&id))
                    else {
                        return json_err(StatusCode::BAD_REQUEST, "invalid search categories");
                    };
                    categories.push(id);
                }
            }
            _ => {}
        }
    }
    if selectors.len() > 256 || categories.len() > 256 {
        return json_err(StatusCode::BAD_REQUEST, "too many selectors");
    }
    let mut indexer_ids = Vec::new();
    if !selectors.is_empty() {
        let raw = match st.control.list_indexers().await {
            Ok(raw) => raw,
            Err(e) => return monarr_err_response(&e),
        };
        for selector in selectors {
            let Some(id) = unique_prowlarr_id(&raw, &selector) else {
                return json_err(StatusCode::BAD_REQUEST, "unknown or ambiguous indexer");
            };
            if !indexer_ids.contains(&id) {
                indexer_ids.push(id);
            }
        }
    }
    let sq = SearchQuery {
        text: q.query,
        kind,
        categories,
        indexer_ids,
        imdb_id: q.imdbid,
        tvdb_id: q.tvdbid,
        tmdb_id: q.tmdbid,
        season: q.season,
        episode: q.ep,
        // Keep the provider window constant while sorting and paging globally.
        limit: Some(250),
        ..Default::default()
    };
    let offset = q.offset.unwrap_or_default();
    let page = offset..offset.saturating_add(q.limit.unwrap_or(100).min(250));
    let v = match st
        .control
        .prowlarr_search(sq, &principal, q.application, page, q.walk_id.as_deref())
        .await
    {
        Ok(v) => v,
        Err(monarr_core::MonarrError::Policy(reason))
            if reason == "search walk expired or changed" =>
        {
            return json_err(StatusCode::CONFLICT, &reason);
        }
        Err(e) => return monarr_err_response(&e),
    };
    let failures = v["errors"].as_object();
    let failed = failures
        .map(|f| {
            f.keys()
                .map(|id| prowlarr_stable_id(id).to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut results = v["results"].as_array().cloned().unwrap_or_default();
    if !failed.is_empty()
        && results.is_empty()
        && !v["queried_indexers"].as_array().is_some_and(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .any(|id| failures.is_some_and(|f| !f.contains_key(id)))
        })
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"message":"all providers unavailable","indexerIds":failed})),
        )
            .into_response();
    }
    for c in &mut results {
        *c = project_release(c, &principal);
    }
    let total = v["total"].as_u64().unwrap_or(results.len() as u64);
    let mut response = Json(results).into_response();
    if let Ok(value) = total.to_string().parse() {
        response.headers_mut().insert("x-total-count", value);
    }
    if !failed.is_empty() {
        if let Ok(value) = failed.join(",").parse() {
            response.headers_mut().insert("x-failed-indexers", value);
        }
    }
    response
}

fn project_release(c: &Value, principal: &str) -> Value {
    let protocol = c["protocol"].as_str().unwrap_or("torrent");
    let title = c["title"].as_str().unwrap_or("").to_owned();
    let size = c["size_bytes"].as_u64().unwrap_or_default();
    let hash = c["info_hash"].as_str().filter(|s| !s.is_empty());
    let (group, normalized) = monarr_core::prowlarr_release_group(&title, protocol, size, hash);
    let mid = c["indexer_id"].as_str().unwrap_or_default();
    let guid = c["id"]
        .as_str()
        .filter(|v| {
            !principal.is_empty() && v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit())
        })
        .unwrap_or_default();
    let provider = prowlarr_stable_id(mid);
    let download = if guid.is_empty() {
        String::new()
    } else {
        format!("/prowlarr/api/v1/download/{provider}/{guid}")
    };
    json!({"guid":guid,"groupId":group,
        "indexerId":provider,"monarrIndexerId":mid,"indexer":c["indexer_name"],
        "title":title,"sortTitle":normalized,"size":size,"downloadUrl":download,
        "infoHash":hash,"seeders":c["seeders"],"leechers":c["leechers"],
        "protocol":protocol,"publishDate":c["published_at"]
    })
}

async fn prowlarr_download(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath((id, guid)): AxumPath<(String, String)>,
) -> Response {
    let Some(principal) = prowlarr_principal(&live, &headers, q.apikey.as_deref()) else {
        return prowlarr_unauth();
    };
    let Some(indexer) = resolve_prowlarr_indexer_id(&st, &id).await else {
        return json_err(StatusCode::NOT_FOUND, "unknown provider");
    };
    match st
        .control
        .prowlarr_download(&principal, &indexer, &guid)
        .await
    {
        Ok((bytes, mime, filename)) => attachment_response(bytes, mime, filename),
        Err(e) => json_err(err_status(&e), "release unavailable"),
    }
}

async fn prowlarr_grab(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    let Some(principal) = prowlarr_principal(&live, &headers, q.apikey.as_deref()) else {
        return prowlarr_unauth();
    };
    let bulk = body.is_array();
    let rows = body
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(&body));
    if rows.is_empty() || rows.len() > 100 {
        return json_err(StatusCode::BAD_REQUEST, "expected 1 to 100 releases");
    }
    // A misspelled catalog, client, or policy selector must not silently turn
    // into permission to download an unbound release on the default client.
    for row in rows {
        let Some(fields) = row.as_object() else {
            return json_err(StatusCode::BAD_REQUEST, "invalid release");
        };
        for key in fields.keys() {
            if matches!(
                key.as_str(),
                "catalogItemId" | "nodeIds" | "downloadClientId" | "policyRevision"
            ) {
                continue;
            }
            let normalized = key.replace(['_', '-', ' '], "").to_ascii_lowercase();
            if matches!(
                normalized.as_str(),
                "catalogitemid"
                    | "nodeids"
                    | "downloadclientid"
                    | "instanceid"
                    | "nodeid"
                    | "itemid"
            ) {
                return json_err(StatusCode::BAD_REQUEST, "unsupported release target");
            }
            if matches!(
                normalized.as_str(),
                "policyrevision" | "policyrev" | "policyversion"
            ) {
                return json_err(StatusCode::BAD_REQUEST, "unsupported release policy");
            }
        }
        if let Some(rev) = row.get("policyRevision") {
            if row.get("catalogItemId").is_none() {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "policyRevision requires catalogItemId",
                );
            }
            if !rev
                .as_str()
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return json_err(StatusCode::BAD_REQUEST, "invalid policyRevision");
            }
        }
        if row.get("nodeIds").is_some() && row.get("catalogItemId").is_none() {
            return json_err(StatusCode::BAD_REQUEST, "nodeIds requires catalogItemId");
        }
        if let Some(cat) = row.get("category") {
            if cat.as_str().map(str::trim).is_none_or(|s| s.is_empty()) {
                return json_err(StatusCode::BAD_REQUEST, "invalid category");
            }
        }
    }
    // Catalog batches expose per-item receipts and failures. A v1 standalone
    // batch returns only accepted releases. Reject mixed batches before I/O.
    let catalog = |row: &Value| {
        row.get("catalogItemId").is_some()
            || row.get("nodeIds").is_some()
            || row.get("policyRevision").is_some()
    };
    let bound = catalog(&rows[0]);
    let standalone = !bound;
    if rows.iter().any(|row| catalog(row) != bound) {
        return json_err(StatusCode::BAD_REQUEST, "mixed release targets");
    }
    let raw = match st.control.list_indexers().await {
        Ok(raw) => raw,
        Err(e) => return monarr_err_response(&e),
    };
    let mut outcomes = Vec::new();
    for row in rows {
        let id = row["indexerId"]
            .as_i64()
            .map(|n| n.to_string())
            .or_else(|| row["indexerId"].as_str().map(str::to_owned))
            .unwrap_or_default();
        let guid = row["guid"]
            .as_str()
            .filter(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()));
        let (status, outcome) = match (unique_prowlarr_id(&raw, &id), guid) {
            (Some(indexer), Some(reference)) => {
                // A present but invalid catalog target must never become a standalone add.
                let mut request = json!({});
                for key in [
                    "catalogItemId",
                    "downloadClientId",
                    "nodeIds",
                    "protocol",
                    "category",
                    "policyRevision",
                ] {
                    if let Some(v) = row.get(key) {
                        request[key] = v.clone();
                    }
                }
                match st
                    .control
                    .prowlarr_grab(&principal, &indexer, reference, request)
                    .await
                {
                    Ok(mut receipt) => {
                        let mut outcome = match receipt
                            .as_object_mut()
                            .and_then(|map| map.remove("release"))
                        {
                            Some(c) if standalone => project_release(&c, &principal),
                            _ => json!({}),
                        };
                        if standalone {
                            outcome["downloadClientId"] = receipt["downloadClientId"].clone();
                        }
                        outcome["accepted"] = json!(true);
                        outcome["receipt"] = receipt;
                        (StatusCode::OK, outcome)
                    }
                    Err(e) => (
                        match err_status(&e) {
                            StatusCode::BAD_GATEWAY if standalone => StatusCode::CONFLICT,
                            status => status,
                        },
                        json!({"accepted":false,"message":"release rejected"}),
                    ),
                }
            }
            _ => (
                StatusCode::BAD_REQUEST,
                json!({"accepted":false,"message":"invalid release or provider"}),
            ),
        };
        if !bulk {
            return (status, Json(outcome)).into_response();
        }
        if !standalone {
            outcomes
                .push(json!({"index":outcomes.len(),"status":status.as_u16(),"outcome":outcome}));
        } else if status.is_success() {
            outcomes.push(outcome);
        }
    }
    if outcomes.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "no releases accepted");
    }
    Json(outcomes).into_response()
}

fn extract_expected_revision(
    headers: &HeaderMap,
    query_rev: Option<u64>,
    body: Option<&Value>,
) -> std::result::Result<Option<u64>, Response> {
    let mut revision = query_rev;
    if let Some(value) = body
        .and_then(|row| row.get("revision"))
        .filter(|v| !v.is_null())
    {
        let Some(expected) = value.as_u64() else {
            return Err(json_err(StatusCode::BAD_REQUEST, "invalid revision"));
        };
        if revision.is_some_and(|r| r != expected) {
            return Err(json_err(
                StatusCode::PRECONDITION_FAILED,
                "inconsistent resource revisions",
            ));
        }
        revision = Some(expected);
    }
    if let Some(tag) = headers.get(header::IF_MATCH) {
        let Some(expected) = tag
            .to_str()
            .ok()
            .and_then(|v| v.strip_prefix('"')?.strip_suffix('"'))
            .and_then(|v| v.parse::<u64>().ok().filter(|n| n.to_string() == v))
            .filter(|_| headers.get_all(header::IF_MATCH).iter().count() == 1)
        else {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "expected one strong revision tag",
            ));
        };
        if revision.is_some_and(|r| r != expected) {
            return Err(json_err(
                StatusCode::PRECONDITION_FAILED,
                "inconsistent resource revisions",
            ));
        }
        revision = Some(expected);
    }
    Ok(revision)
}

async fn prowlarr_sync_application(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<i64>,
    Json(mut body): Json<Value>,
) -> Response {
    if prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none() {
        return prowlarr_unauth();
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "expected a sync request object");
    }
    let expected = match extract_expected_revision(&headers, q.revision, Some(&body)) {
        Ok(rev) => rev,
        Err(resp) => return resp,
    };
    if let Some(rev) = expected {
        body["revision"] = json!(rev);
    }
    match st.control.prowlarr_sync_application(id, body).await {
        Err(monarr_core::MonarrError::Policy(reason))
            if reason == "indexer resource revision conflict" =>
        {
            json_err(StatusCode::PRECONDITION_FAILED, "stale resource revision")
        }
        res => json_control_result(res),
    }
}

fn resource_response(result: monarr_core::Result<Value>) -> Response {
    if let Err(monarr_core::MonarrError::Policy(reason)) = &result {
        if reason == "indexer resource revision conflict" {
            return json_err(StatusCode::PRECONDITION_FAILED, "stale resource revision");
        }
    }
    let revision = result
        .as_ref()
        .ok()
        .and_then(|row| row["revision"].as_u64());
    let mut response = json_control_result(result);
    if let Some(revision) = revision {
        if let Ok(tag) = format!(r#""{revision}""#).parse() {
            response.headers_mut().insert(header::ETAG, tag);
        }
    }
    response
}

async fn change_resource(
    st: &WebAppState,
    headers: &HeaderMap,
    query: &ProwlarrApiKeyQuery,
    kind: IndexerResource,
    id: i64,
    body: Option<Value>,
) -> Response {
    let revision = match extract_expected_revision(headers, query.revision, body.as_ref()) {
        Ok(rev) => rev,
        Err(resp) => return resp,
    };
    let revision = match revision {
        Some(r) => r,
        None if query.require_revision => {
            return json_err(StatusCode::PRECONDITION_REQUIRED, "revision required")
        }
        // Existing Prowlarr clients can omit revisions. Guard the interval
        // between a server-side read and the transaction in that case.
        None => match st
            .control
            .indexer_resource(kind, IndexerResourceAction::Read(id))
            .await
        {
            Ok(row) => row["revision"].as_u64().unwrap_or(0),
            Err(e) => return monarr_err_response(&e),
        },
    };
    let action = if let Some(mut row) = body {
        if !row.is_object() {
            return json_err(StatusCode::BAD_REQUEST, "expected a resource object");
        }
        row["revision"] = json!(revision);
        IndexerResourceAction::Replace(id, row)
    } else {
        IndexerResourceAction::Delete(id, revision)
    };
    resource_response(st.control.indexer_resource(kind, action).await)
}

async fn prowlarr_tags_list(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    let result = st
        .control
        .indexer_resource(IndexerResource::Tag, IndexerResourceAction::List)
        .await;
    json_control_result(result)
}

async fn prowlarr_tag_read(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    let result = st
        .control
        .indexer_resource(IndexerResource::Tag, IndexerResourceAction::Read(id))
        .await;
    resource_response(result)
}

async fn prowlarr_tags_create(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    let result = st
        .control
        .indexer_resource(IndexerResource::Tag, IndexerResourceAction::Create(body))
        .await;
    match result {
        Ok(row) => (StatusCode::CREATED, Json(row)).into_response(),
        Err(error) => monarr_err_response(&error),
    }
}

async fn prowlarr_tag_update(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<i64>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    change_resource(&st, &headers, &q, IndexerResource::Tag, id, Some(body)).await
}

async fn prowlarr_tag_delete(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    change_resource(&st, &headers, &q, IndexerResource::Tag, id, None).await
}

async fn prowlarr_apps_list(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    let result = st
        .control
        .indexer_resource(IndexerResource::Application, IndexerResourceAction::List)
        .await;
    json_control_result(result)
}

async fn prowlarr_apps_read(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    let result = st
        .control
        .indexer_resource(
            IndexerResource::Application,
            IndexerResourceAction::Read(id),
        )
        .await;
    resource_response(result)
}

async fn prowlarr_apps_upsert(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    let result = st
        .control
        .indexer_resource(
            IndexerResource::Application,
            IndexerResourceAction::Create(body),
        )
        .await;
    match result {
        Ok(row) => (StatusCode::CREATED, Json(row)).into_response(),
        Err(error) => monarr_err_response(&error),
    }
}

async fn prowlarr_apps_update(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<i64>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    change_resource(
        &st,
        &headers,
        &q,
        IndexerResource::Application,
        id,
        Some(body),
    )
    .await
}

async fn prowlarr_apps_delete(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    change_resource(&st, &headers, &q, IndexerResource::Application, id, None).await
}

async fn prowlarr_proxies_list(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    let result = st
        .control
        .indexer_resource(IndexerResource::Proxy, IndexerResourceAction::List)
        .await;
    json_control_result(result)
}

async fn prowlarr_proxies_read(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    let result = st
        .control
        .indexer_resource(IndexerResource::Proxy, IndexerResourceAction::Read(id))
        .await;
    resource_response(result)
}

async fn prowlarr_proxies_upsert(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    let result = st
        .control
        .indexer_resource(IndexerResource::Proxy, IndexerResourceAction::Create(body))
        .await;
    match result {
        Ok(row) => (StatusCode::CREATED, Json(row)).into_response(),
        Err(error) => monarr_err_response(&error),
    }
}

async fn prowlarr_proxies_update(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<i64>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    change_resource(&st, &headers, &q, IndexerResource::Proxy, id, Some(body)).await
}

async fn prowlarr_proxies_delete(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !check_auth(&live, &headers)
        && prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none()
    {
        return prowlarr_unauth();
    }
    change_resource(&st, &headers, &q, IndexerResource::Proxy, id, None).await
}

fn redact_notification_target(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        if matches!(parsed.scheme(), "http" | "https") {
            if let Some(host) = parsed.host_str() {
                let port_suffix = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
                let has_sensitive = parsed.path().len() > 1
                    || parsed.query().is_some()
                    || parsed.fragment().is_some()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some();
                return if has_sensitive {
                    format!("{}://{host}{port_suffix}/[REDACTED]", parsed.scheme())
                } else {
                    format!("{}://{host}{port_suffix}", parsed.scheme())
                };
            }
        }
        return "[REDACTED]".to_string();
    }
    if trimmed.contains(':') || trimmed.contains('/') {
        return "[REDACTED]".to_string();
    }
    monarr_core::redact_audit_detail(&monarr_core::redact_embedded_urls(trimmed))
}

fn redact_prowlarr_notification_channel(mut ch: Value) -> Value {
    if let Some(obj) = ch.as_object_mut() {
        obj.remove("vault_secret_key");
        if let Some(target_val) = obj.get_mut("target") {
            if let Some(raw) = target_val.as_str() {
                *target_val = Value::String(redact_notification_target(raw));
            }
        }
        if let Some(err_val) = obj.get_mut("last_error") {
            if let Some(raw) = err_val.as_str() {
                *err_val = Value::String(monarr_core::redact_audit_detail(
                    &monarr_core::redact_embedded_urls(raw),
                ));
            }
        }
        if let Some(cfg_val) = obj.get_mut("config_json") {
            monarr_core::secret::redact_json_secrets(cfg_val);
        }
    }
    monarr_core::secret::redact_json_secrets(&mut ch);
    ch
}

async fn prowlarr_notifications_list(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    match st.control.notification_list_channels().await {
        Ok(v) => {
            let arr: Vec<Value> = v
                .get("channels")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .cloned()
                        .map(redact_prowlarr_notification_channel)
                        .collect()
                })
                .unwrap_or_default();
            Json(Value::Array(arr)).into_response()
        }
        Err(_) => Json(json!([])).into_response(),
    }
}

async fn prowlarr_notifications_upsert(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    crate::auth::notif_channel_upsert_normalized(&st, body, None).await
}

async fn prowlarr_notifications_update(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    crate::auth::notif_channel_upsert_normalized(&st, body, Some(&id)).await
}

async fn prowlarr_notifications_delete(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !check_prowlarr_auth(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    json_control_result(st.control.notification_delete_channel(&id).await)
}

fn authorize_prowlarr_v1(
    st: &WebAppState,
    live: Option<&Extension<crate::EffectiveWebConfig>>,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> bool {
    let cfg = live.map(|Extension(c)| c.0.as_ref()).unwrap_or(&st.cfg);
    if query_apikey.is_some_and(|qk| prowlarr_principal(cfg, &HeaderMap::new(), Some(qk)).is_none())
    {
        return false;
    }
    prowlarr_principal(cfg, headers, query_apikey).is_some()
}

fn standard_app_profile() -> Value {
    json!({
        "id": 1,
        "name": "Standard",
        "enableRss": true,
        "enableAutomaticSearch": true,
        "enableInteractiveSearch": true,
        "minimumSeeders": 1
    })
}

async fn prowlarr_config_host(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let cfg_val = match st.control.get_redacted_config().await {
        Ok(v) if v.is_object() => v,
        Ok(_) => return json_err(StatusCode::BAD_GATEWAY, "malformed configuration snapshot"),
        Err(e) => return monarr_err_response(&e),
    };
    let instance_name = cfg_val
        .pointer("/general/instance_name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|s| format!("{s} (Prowlarr Compat)"))
        .unwrap_or_else(|| "Monarr (Prowlarr Compat)".to_string());
    let (bind_addr, port) = cfg
        .bind_addr
        .rsplit_once(':')
        .map(|(h, p)| {
            (
                if h.is_empty() { "*" } else { h },
                p.parse::<u16>().unwrap_or(8787),
            )
        })
        .unwrap_or(("*", 8787));
    let auth_method = if cfg
        .auth_token
        .as_ref()
        .is_some_and(|t| !t.expose_secret().trim().is_empty())
    {
        "forms"
    } else {
        "none"
    };
    let auth_required = if auth_method == "none" || cfg.auth_bypass_local_lan {
        "disabledForLocalAddresses"
    } else {
        "enabled"
    };
    let log_level = cfg_val
        .pointer("/general/log_level")
        .and_then(Value::as_str)
        .unwrap_or("info");
    Json(json!({
        "id": 1,
        "bindAddress": bind_addr,
        "port": port,
        "sslPort": 9696,
        "enableSsl": false,
        "launchBrowser": false,
        "authenticationMethod": auth_method,
        "authenticationRequired": auth_required,
        "analyticsEnabled": false,
        "username": "",
        "password": "",
        "passwordConfirmation": "",
        "logLevel": log_level,
        "consoleLogLevel": "",
        "branch": "main",
        "apiKey": "[REDACTED]",
        "sslCertPath": "",
        "sslCertPassword": "",
        "urlBase": "/prowlarr",
        "instanceName": instance_name,
        "applicationUrl": "",
        "updateAutomatically": false,
        "updateMechanism": "docker",
        "updateScriptPath": "",
        "proxyEnabled": false,
        "proxyType": "http",
        "proxyHostname": "",
        "proxyPort": 8080,
        "proxyUsername": "",
        "proxyPassword": "",
        "proxyBypassFilter": "",
        "proxyBypassLocalAddresses": true,
        "certificateValidation": "enabled",
        "backupFolder": "Backups",
        "backupInterval": 7,
        "backupRetention": 28,
        "historyCleanupDays": 365
    }))
    .into_response()
}

fn linked_resource_ids_for_tag(rows: &[Value], tag_id: i64) -> Vec<i64> {
    let mut ids = BTreeSet::new();
    for row in rows {
        let has_tag = row
            .get("tags")
            .and_then(Value::as_array)
            .is_some_and(|tags| tags.iter().any(|t| t.as_i64() == Some(tag_id)));
        if has_tag {
            if let Some(id) = row.get("id").and_then(Value::as_i64) {
                ids.insert(id);
            }
        }
    }
    ids.into_iter().collect()
}

fn build_tag_detail(
    tag: &Value,
    indexers: &[Value],
    apps: &[Value],
    proxies: &[Value],
    notifications: &[Value],
) -> Value {
    let tag_id = tag.get("id").and_then(Value::as_i64).unwrap_or_default();
    let mut indexer_ids = BTreeSet::new();
    if let Some(arr) = tag.get("indexerIds").and_then(Value::as_array) {
        for entry in arr {
            if let Some(n) = entry.as_i64() {
                indexer_ids.insert(n);
            } else if let Some(s) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                indexer_ids.insert(prowlarr_stable_id(s));
            }
        }
    }
    for ix in indexers {
        let has_tag = ix
            .get("tags")
            .and_then(Value::as_array)
            .is_some_and(|tags| tags.iter().any(|t| t.as_i64() == Some(tag_id)));
        if has_tag {
            if let Some(mid) = ix.get("id").and_then(Value::as_str) {
                indexer_ids.insert(prowlarr_stable_id(mid));
            }
        }
    }
    json!({
        "id": tag_id,
        "label": tag.get("label").and_then(Value::as_str).unwrap_or_default(),
        "indexerIds": indexer_ids.into_iter().collect::<Vec<_>>(),
        "notificationIds": linked_resource_ids_for_tag(notifications, tag_id),
        "indexerProxyIds": linked_resource_ids_for_tag(proxies, tag_id),
        "applicationIds": linked_resource_ids_for_tag(apps, tag_id),
    })
}

async fn load_tag_link_targets(
    st: &WebAppState,
) -> (Vec<Value>, Vec<Value>, Vec<Value>, Vec<Value>) {
    let list_res = |kind: IndexerResource| async move {
        st.control
            .indexer_resource(kind, IndexerResourceAction::List)
            .await
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    };
    let indexers = st
        .control
        .list_indexers()
        .await
        .ok()
        .and_then(|raw| {
            raw.get("indexers")
                .and_then(Value::as_array)
                .or_else(|| raw.as_array())
                .cloned()
        })
        .unwrap_or_default();
    let (apps, proxies, notifications) = tokio::join!(
        list_res(IndexerResource::Application),
        list_res(IndexerResource::Proxy),
        list_res(IndexerResource::Notification),
    );
    (indexers, apps, proxies, notifications)
}

async fn prowlarr_tag_detail_list(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let tags = match st
        .control
        .indexer_resource(IndexerResource::Tag, IndexerResourceAction::List)
        .await
    {
        Ok(v) => v.as_array().cloned().unwrap_or_default(),
        Err(e) => return monarr_err_response(&e),
    };
    let (indexers, apps, proxies, notifications) = load_tag_link_targets(&st).await;
    let details: Vec<Value> = tags
        .iter()
        .map(|tag| build_tag_detail(tag, &indexers, &apps, &proxies, &notifications))
        .collect();
    Json(Value::Array(details)).into_response()
}

async fn prowlarr_tag_detail_get(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let tag = match st
        .control
        .indexer_resource(IndexerResource::Tag, IndexerResourceAction::Read(id))
        .await
    {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let (indexers, apps, proxies, notifications) = load_tag_link_targets(&st).await;
    Json(build_tag_detail(
        &tag,
        &indexers,
        &apps,
        &proxies,
        &notifications,
    ))
    .into_response()
}

fn schema_field(name: &str, label: &str, field_type: &str) -> Value {
    json!({
        "name": name,
        "label": label,
        "type": field_type,
        "value": Value::Null
    })
}

async fn prowlarr_indexer_schema(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let templates: Vec<Value> = [
        ("Torznab", "Torznab", "TorznabSettings", "torrent"),
        ("Newznab", "Newznab", "NewznabSettings", "usenet"),
        ("Unit3d", "Unit3d", "Unit3dSettings", "torrent"),
        ("Gazelle", "Gazelle", "GazelleSettings", "torrent"),
        ("TorrentRss", "Torrent RSS", "TorrentRssSettings", "torrent"),
    ]
    .into_iter()
    .map(|(imp, name, contract, protocol)| {
        json!({
            "id": 0,
            "name": name,
            "definitionName": imp.to_ascii_lowercase(),
            "implementation": imp,
            "implementationName": name,
            "configContract": contract,
            "protocol": protocol,
            "privacy": "private",
            "enable": true,
            "redirect": false,
            "supportsRss": true,
            "supportsSearch": true,
            "supportsRedirect": false,
            "appProfileId": 1,
            "priority": 25,
            "tags": [],
            "fields": [
                schema_field("baseUrl", "Base URL", "textbox"),
                schema_field("apiKey", "API Key", "password"),
                schema_field("categories", "Categories", "select"),
            ]
        })
    })
    .collect();
    Json(Value::Array(templates)).into_response()
}

async fn prowlarr_applications_schema(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let templates: Vec<Value> = [
        ("Sonarr", "SonarrSettings", [5000]),
        ("Radarr", "RadarrSettings", [2000]),
        ("Lidarr", "LidarrSettings", [3000]),
        ("Readarr", "ReadarrSettings", [7000]),
    ]
    .into_iter()
    .map(|(imp, contract, cats)| {
        json!({
            "id": 0,
            "name": imp,
            "syncLevel": "fullSync",
            "enable": true,
            "implementation": imp,
            "implementationName": imp,
            "configContract": contract,
            "tags": [],
            "fields": [
                schema_field("prowlarrUrl", "Prowlarr Server", "textbox"),
                schema_field("baseUrl", "Application Server", "textbox"),
                schema_field("apiKey", "API Key", "password"),
                {
                    "name": "syncCategories",
                    "label": "Sync Categories",
                    "type": "select",
                    "value": cats
                }
            ]
        })
    })
    .collect();
    Json(Value::Array(templates)).into_response()
}

async fn prowlarr_indexer_proxy_schema(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let mut templates: Vec<Value> = [
        ("Http", "HTTP Proxy", "HttpSettings"),
        ("Socks4", "SOCKS4 Proxy", "Socks4Settings"),
        ("Socks5", "SOCKS5 Proxy", "Socks5Settings"),
    ]
    .into_iter()
    .map(|(imp, label, contract)| {
        json!({
            "id": 0,
            "name": label,
            "implementation": imp,
            "implementationName": label,
            "configContract": contract,
            "enable": true,
            "tags": [],
            "fields": [
                schema_field("host", "Host", "textbox"),
                schema_field("port", "Port", "number"),
                schema_field("username", "Username", "textbox"),
                schema_field("password", "Password", "password"),
            ]
        })
    })
    .collect();
    templates.push(json!({
        "id": 0,
        "name": "FlareSolverr",
        "implementation": "FlareSolverr",
        "implementationName": "FlareSolverr",
        "configContract": "FlareSolverrSettings",
        "enable": true,
        "tags": [],
        "fields": [
            schema_field("host", "Host", "textbox"),
            schema_field("requestTimeout", "Request Timeout", "number"),
        ]
    }));
    Json(Value::Array(templates)).into_response()
}

async fn prowlarr_notification_schema(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let templates: Vec<Value> = [
        ("Webhook", "WebhookSettings", "url"),
        ("Discord", "DiscordSettings", "webHookUrl"),
        ("Slack", "SlackSettings", "webHookUrl"),
        ("Gotify", "GotifySettings", "server"),
        ("Ntfy", "NtfySettings", "serverUrl"),
    ]
    .into_iter()
    .map(|(imp, contract, endpoint_field)| {
        json!({
            "id": 0,
            "name": imp,
            "implementation": imp,
            "implementationName": imp,
            "configContract": contract,
            "enable": true,
            "onGrab": false,
            "onHealthIssue": false,
            "tags": [],
            "fields": [
                schema_field(endpoint_field, "Endpoint", "textbox"),
            ]
        })
    })
    .collect();
    Json(Value::Array(templates)).into_response()
}

async fn prowlarr_download_client_schema(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let templates: Vec<Value> = [
        (
            "QBittorrent",
            "qBittorrent",
            "QBittorrentSettings",
            "torrent",
        ),
        ("Sabnzbd", "SABnzbd", "SabnzbdSettings", "usenet"),
        ("Nzbget", "NZBGet", "NzbgetSettings", "usenet"),
    ]
    .into_iter()
    .map(|(imp, name, contract, protocol)| {
        json!({
            "id": 0,
            "name": name,
            "implementation": imp,
            "implementationName": name,
            "configContract": contract,
            "protocol": protocol,
            "enable": true,
            "priority": 1,
            "tags": [],
            "fields": [
                schema_field("host", "Host", "textbox"),
                schema_field("port", "Port", "number"),
                schema_field("username", "Username", "textbox"),
                schema_field("password", "Password", "password"),
            ]
        })
    })
    .collect();
    Json(Value::Array(templates)).into_response()
}

fn parse_requested_application_ids(body: &Value) -> std::result::Result<Vec<i64>, String> {
    let mut ids = Vec::new();
    if let Some(id_val) = body.get("applicationId").filter(|v| !v.is_null()) {
        let id = id_val
            .as_i64()
            .filter(|&n| n > 0)
            .ok_or_else(|| "applicationId must be a positive integer".to_string())?;
        ids.push(id);
    }
    if let Some(arr_val) = body.get("applicationIds").filter(|v| !v.is_null()) {
        let arr = arr_val
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or_else(|| "applicationIds must be a non-empty array".to_string())?;
        for item in arr {
            let id = item
                .as_i64()
                .filter(|&n| n > 0)
                .ok_or_else(|| "applicationIds must contain positive integers".to_string())?;
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    Ok(ids)
}

async fn prowlarr_command_list(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    json_control_result(st.control.prowlarr_commands_list().await)
}

async fn prowlarr_command_get(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<u64>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    match st.control.prowlarr_command_get(id).await {
        Ok(Some(row)) => Json(row).into_response(),
        Ok(None) => json_err(StatusCode::NOT_FOUND, format!("command {id} not found")),
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_command_execute(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "expected a command object");
    }
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(StatusCode::BAD_REQUEST, "command name is required");
    };
    let (canonical, message, synced_indexers, local_apps) = match name.to_ascii_lowercase().as_str()
    {
        "applicationindexersync" => {
            let requested_apps = match parse_requested_application_ids(&body) {
                Ok(ids) => ids,
                Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
            };
            let indexers = match st.control.list_indexers().await {
                Ok(raw) => raw
                    .get("indexers")
                    .and_then(Value::as_array)
                    .or_else(|| raw.as_array())
                    .map_or(0, Vec::len),
                Err(e) => return monarr_err_response(&e),
            };
            let apps = match st
                .control
                .indexer_resource(IndexerResource::Application, IndexerResourceAction::List)
                .await
            {
                Ok(v) => v.as_array().cloned().unwrap_or_default(),
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => Vec::new(),
                Err(e) => return monarr_err_response(&e),
            };
            for app_id in &requested_apps {
                if !apps
                    .iter()
                    .any(|app| app.get("id").and_then(Value::as_i64) == Some(*app_id))
                {
                    return json_err(
                        StatusCode::NOT_FOUND,
                        format!("application {app_id} not found"),
                    );
                }
            }
            (
                "ApplicationIndexerSync",
                "No external sync performed; reconciled local application profiles only",
                indexers,
                apps.len(),
            )
        }
        "healthcheck" => {
            let indexers = match st.control.list_indexers().await {
                Ok(raw) => raw
                    .get("indexers")
                    .and_then(Value::as_array)
                    .or_else(|| raw.as_array())
                    .map_or(0, Vec::len),
                Err(e) => return monarr_err_response(&e),
            };
            (
                "HealthCheck",
                "Completed read-only local indexer health check",
                indexers,
                0,
            )
        }
        _ => return json_err(StatusCode::BAD_REQUEST, "unsupported or disallowed command"),
    };
    let now = chrono::Utc::now().to_rfc3339();
    let entry = json!({
        "name": canonical,
        "commandName": canonical,
        "message": message,
        "body": {
            "name": canonical,
            "sendUpdatesToClient": false
        },
        "priority": "normal",
        "status": "completed",
        "result": "successful",
        "queued": now,
        "started": now,
        "ended": now,
        "trigger": "manual",
        "localOnly": true,
        "externalCalls": 0,
        "syncedIndexerCount": synced_indexers,
        "localApplicationCount": local_apps
    });
    match st.control.prowlarr_command_record(entry).await {
        Ok(saved) => (StatusCode::CREATED, Json(saved)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn prowlarr_system_backup_list(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    (
        StatusCode::OK,
        [(
            "x-monarr-notice",
            "backup management is not exposed via Prowlarr compat; use native Monarr backup endpoints",
        )],
        Json(json!([])),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, MonarrError, Result};
    use monarr_kernel::ControlPlane;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    type TorznabCallRecord = (Option<String>, BTreeMap<String, String>, Option<String>);
    type TorznabDownloadPayload = (Vec<u8>, String, String);

    #[derive(Default)]
    struct MockProwlarrControl {
        list_indexers_calls: AtomicUsize,
        indexers_override: Mutex<Option<Value>>,
        config_override: Mutex<Option<Value>>,
        tags_override: Mutex<Option<Vec<Value>>>,
        apps_override: Mutex<Option<Vec<Value>>>,
        proxies_override: Mutex<Option<Vec<Value>>>,
        notifications_override: Mutex<Option<Vec<Value>>>,
        sync_calls: Mutex<Vec<(i64, Value)>>,
        sync_result: Mutex<Option<Result<Value>>>,
        upsert_calls: Mutex<Vec<Value>>,
        patch_calls: Mutex<Vec<(String, Value)>>,
        grabs: Mutex<Vec<(String, String, String, Value)>>,
        torznab_calls: Mutex<Vec<TorznabCallRecord>>,
        torznab_result: Mutex<Option<Result<Value>>>,
        torznab_download_calls: Mutex<Vec<(String, String)>>,
        torznab_download_result: Mutex<Option<Result<TorznabDownloadPayload>>>,
        prowlarr_commands: Mutex<(u64, Vec<Value>)>,
        prowlarr_custom_filters: Mutex<(i64, HashMap<String, Vec<Value>>)>,
        test_fail_ids: Mutex<Vec<String>>,
        tested_indexers: Mutex<Vec<String>>,
        prowlarr_download_calls: Mutex<Vec<(String, String, String)>>,
    }

    #[async_trait]
    impl ControlPlane for MockProwlarrControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn reset_indexer_circuit(&self, id: &str) -> Result<Value> {
            Ok(json!({ "id": id, "reset": true }))
        }
        async fn indexer_telemetry_summary(&self) -> Result<Value> {
            Ok(json!({ "indexers": [] }))
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::ModuleDisabled(id))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            if let Some(ref v) = *self.config_override.lock().unwrap() {
                return Ok(v.clone());
            }
            Ok(json!({}))
        }
        async fn indexer_resource(
            &self,
            kind: IndexerResource,
            action: IndexerResourceAction,
        ) -> Result<Value> {
            let slot = match kind {
                IndexerResource::Tag => &self.tags_override,
                IndexerResource::Application => &self.apps_override,
                IndexerResource::Proxy => &self.proxies_override,
                IndexerResource::Notification => &self.notifications_override,
            };
            let Some(rows) = slot.lock().unwrap().clone() else {
                return Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers));
            };
            match action {
                IndexerResourceAction::List => Ok(Value::Array(rows)),
                IndexerResourceAction::Read(id) => rows
                    .into_iter()
                    .find(|row| row.get("id").and_then(Value::as_i64) == Some(id))
                    .ok_or_else(|| MonarrError::NotFound("indexer resource not found".into())),
                _ => Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers)),
            }
        }
        async fn prowlarr_sync_application(&self, id: i64, request: Value) -> Result<Value> {
            self.sync_calls.lock().unwrap().push((id, request.clone()));
            match self.sync_result.lock().unwrap().take() {
                Some(res) => res,
                None => Ok(json!({ "revision": request["revision"], "writes": 0, "changes": [] })),
            }
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            Ok(patch)
        }
        async fn list_indexers(&self) -> Result<Value> {
            self.list_indexers_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(ref v) = *self.indexers_override.lock().unwrap() {
                return Ok(v.clone());
            }
            Ok(json!([{ "id": "idx1", "name": "MockNZB", "protocol": "usenet", "enabled": true }]))
        }
        async fn test_indexer(&self, id: &str) -> Result<String> {
            self.tested_indexers.lock().unwrap().push(id.to_string());
            if self.test_fail_ids.lock().unwrap().iter().any(|x| x == id) {
                return Err(MonarrError::Indexer {
                    indexer: id.to_string(),
                    message: "HTTP 502 from https://tracker.internal/api?passkey=native-secret-777"
                        .to_string(),
                });
            }
            Ok("ok".to_string())
        }
        async fn prowlarr_download(
            &self,
            principal: &str,
            indexer: &str,
            reference: &str,
        ) -> Result<(Vec<u8>, String, String)> {
            self.prowlarr_download_calls.lock().unwrap().push((
                principal.to_string(),
                indexer.to_string(),
                reference.to_string(),
            ));
            Ok((
                b"d4:infod1:ai1eee".to_vec(),
                "application/x-bittorrent".to_string(),
                "native-release.torrent".to_string(),
            ))
        }
        async fn upsert_native_indexer(&self, req: Value) -> Result<Value> {
            self.upsert_calls.lock().unwrap().push(req.clone());
            Ok(json!({
                "ok": true,
                "id": req.get("id").and_then(Value::as_str).unwrap_or("created-ix"),
                "indexer": {
                    "id": req.get("id").and_then(Value::as_str).unwrap_or("created-ix"),
                    "name": req["name"],
                    "kind": req["kind"],
                    "redacted_url": req["url"],
                    "enabled": req["enabled"],
                    "priority": req["priority"],
                    "categories": req.get("categories").cloned().unwrap_or_else(|| json!([])),
                    "protocol": if req["kind"] == "newznab" { "usenet" } else { "torrent" }
                }
            }))
        }
        async fn patch_runtime_indexer(&self, id: &str, patch: Value) -> Result<Value> {
            self.patch_calls
                .lock()
                .unwrap()
                .push((id.to_string(), patch.clone()));
            Ok(json!({
                "id": id,
                "name": patch.get("name").and_then(Value::as_str).unwrap_or("MockNZB"),
                "kind": "torznab",
                "redacted_url": patch.get("url").and_then(Value::as_str).unwrap_or("https://tracker-a.test/api"),
                "enabled": patch.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                "priority": patch.get("priority").and_then(Value::as_i64).unwrap_or(25),
                "categories": patch.get("categories").cloned().unwrap_or_else(|| json!([2000])),
                "protocol": "torrent"
            }))
        }
        async fn prowlarr_grab(
            &self,
            principal: &str,
            indexer: &str,
            reference: &str,
            request: Value,
        ) -> Result<Value> {
            self.grabs.lock().unwrap().push((
                principal.to_string(),
                indexer.to_string(),
                reference.to_string(),
                request.clone(),
            ));
            if request.get("policyRevision").and_then(Value::as_str)
                == Some("f".repeat(64).as_str())
            {
                return Err(MonarrError::Policy(
                    "scoring policy changed, review the release again".into(),
                ));
            }
            Ok(json!({
                "jobId": "job-1",
                "protocol": "usenet",
                "downloadClientId": request["downloadClientId"],
                "instanceId": "sab-main",
                "release": {
                    "id": reference,
                    "indexer_id": indexer,
                    "indexer_name": "MockNZB",
                    "title": "Standalone.Release",
                    "protocol": "usenet",
                    "size_bytes": 100
                }
            }))
        }
        async fn torznab_proxy_request_scoped(
            &self,
            indexer_id: Option<&str>,
            query_params: BTreeMap<String, String>,
            principal: Option<&str>,
        ) -> Result<Value> {
            self.torznab_calls.lock().unwrap().push((
                indexer_id.map(str::to_owned),
                query_params,
                principal.map(str::to_owned),
            ));
            match self.torznab_result.lock().unwrap().take() {
                Some(res) => res,
                None => Ok(json!({
                    "status_code": 200,
                    "content_type": "application/xml; charset=utf-8",
                    "body": "<rss/>"
                })),
            }
        }
        async fn torznab_download_request(
            &self,
            indexer_id: &str,
            token: &str,
        ) -> Result<(Vec<u8>, String, String)> {
            self.torznab_download_calls
                .lock()
                .unwrap()
                .push((indexer_id.to_owned(), token.to_owned()));
            match self.torznab_download_result.lock().unwrap().take() {
                Some(res) => res,
                None => Ok((
                    b"default-torrent".to_vec(),
                    "application/x-bittorrent".to_string(),
                    "release.torrent".to_string(),
                )),
            }
        }
        async fn prowlarr_custom_filters_list(&self, principal_key: &str) -> Result<Value> {
            let store = self.prowlarr_custom_filters.lock().unwrap();
            let rows = store.1.get(principal_key).cloned().unwrap_or_default();
            Ok(Value::Array(rows))
        }
        async fn prowlarr_custom_filter_upsert(
            &self,
            principal_key: &str,
            id: Option<i64>,
            mut filter: Value,
        ) -> Result<Value> {
            let mut store = self.prowlarr_custom_filters.lock().unwrap();
            match id {
                None => {
                    store.0 = store.0.saturating_add(1);
                    let new_id = store.0;
                    filter["id"] = json!(new_id);
                    store
                        .1
                        .entry(principal_key.to_string())
                        .or_default()
                        .push(filter.clone());
                    Ok(filter)
                }
                Some(target_id) => {
                    let rows = store.1.get_mut(principal_key).ok_or_else(|| {
                        MonarrError::NotFound(format!("custom filter {target_id} not found"))
                    })?;
                    let slot = rows
                        .iter_mut()
                        .find(|r| r.get("id").and_then(Value::as_i64) == Some(target_id))
                        .ok_or_else(|| {
                            MonarrError::NotFound(format!("custom filter {target_id} not found"))
                        })?;
                    filter["id"] = json!(target_id);
                    *slot = filter.clone();
                    Ok(filter)
                }
            }
        }
        async fn prowlarr_custom_filter_delete(
            &self,
            principal_key: &str,
            id: i64,
        ) -> Result<bool> {
            let mut store = self.prowlarr_custom_filters.lock().unwrap();
            let Some(rows) = store.1.get_mut(principal_key) else {
                return Ok(false);
            };
            let before = rows.len();
            rows.retain(|r| r.get("id").and_then(Value::as_i64) != Some(id));
            Ok(rows.len() != before)
        }
        async fn prowlarr_commands_list(&self) -> Result<Value> {
            let store = self.prowlarr_commands.lock().unwrap();
            let rows: Vec<Value> = store.1.iter().rev().cloned().collect();
            Ok(Value::Array(rows))
        }
        async fn prowlarr_command_get(&self, id: u64) -> Result<Option<Value>> {
            let store = self.prowlarr_commands.lock().unwrap();
            Ok(store
                .1
                .iter()
                .find(|row| row.get("id").and_then(Value::as_u64) == Some(id))
                .cloned())
        }
        async fn prowlarr_command_record(&self, mut entry: Value) -> Result<Value> {
            let mut store = self.prowlarr_commands.lock().unwrap();
            store.0 = store.0.saturating_add(1);
            let id = store.0;
            entry["id"] = json!(id);
            if store.1.len() >= 256 {
                store.1.remove(0);
            }
            store.1.push(entry.clone());
            Ok(entry)
        }
        async fn prowlarr_command_delete(&self, id: u64) -> Result<bool> {
            let mut store = self.prowlarr_commands.lock().unwrap();
            let before = store.1.len();
            store
                .1
                .retain(|row| row.get("id").and_then(Value::as_u64) != Some(id));
            Ok(store.1.len() != before)
        }
    }

    fn test_app(control: Arc<MockProwlarrControl>) -> Router {
        let cfg = WebConfig {
            auth_token: Some(SecretString::new("test-prowlarr-key")),
            enable_torznab_proxy: true,
            ..Default::default()
        };
        let state = WebAppState {
            cfg: cfg.clone(),
            control,
            mcp: None,
            events: EventBus::new(16),
        };
        prowlarr_router()
            .merge(torznab_router())
            .with_state(state)
            .layer(Extension(crate::EffectiveWebConfig(cfg.into())))
    }

    async fn post_search(app: Router, path: &str, body: Value) -> StatusCode {
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header("x-api-key", "test-prowlarr-key")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        app.oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn prowlarr_grab_forwards_canonical_catalog_fields_and_strips_overrides() {
        let ctrl = Arc::new(MockProwlarrControl::default());
        let rev = "0123456789abcdef".repeat(4);
        let guid = "a".repeat(32);
        let status = post_search(
            test_app(Arc::clone(&ctrl)),
            "/prowlarr/api/v1/search",
            json!({
                "indexerId": "idx1",
                "guid": guid,
                "downloadClientId": 42,
                "catalogItemId": "tv-1",
                "nodeIds": ["ep-1"],
                "protocol": "usenet",
                "category": "tv",
                "policyRevision": rev,
                "force": true,
                "profile": "override-profile",
                "candidate": { "title": "forged" }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let grabs = ctrl.grabs.lock().unwrap();
        assert_eq!(grabs.len(), 1);
        let forwarded = &grabs[0].3;
        assert_eq!(forwarded["indexerId"], Value::Null);
        assert_eq!(forwarded["downloadClientId"], 42);
        assert_eq!(forwarded["catalogItemId"], "tv-1");
        assert_eq!(forwarded["nodeIds"], json!(["ep-1"]));
        assert_eq!(forwarded["protocol"], "usenet");
        assert_eq!(forwarded["category"], "tv");
        assert_eq!(forwarded["policyRevision"], rev);
        assert!(forwarded.get("force").is_none());
        assert!(forwarded.get("profile").is_none());
        assert!(forwarded.get("candidate").is_none());
    }

    #[tokio::test]
    async fn prowlarr_grab_rejects_invalid_lookalike_untargeted_and_mixed_without_delivery() {
        let ctrl = Arc::new(MockProwlarrControl::default());
        let guid = "b".repeat(32);
        let valid_rev = "0123456789abcdef".repeat(4);

        let bad_cases = [
            // policyRevision without catalog target
            (
                "/prowlarr/api/v1/search",
                json!({ "indexerId": "idx1", "guid": guid, "policyRevision": valid_rev }),
            ),
            // malformed policyRevision (wrong length / non-hex)
            (
                "/prowlarr/api/v1/search",
                json!({ "indexerId": "idx1", "guid": guid, "catalogItemId": "tv-1", "policyRevision": "bad-rev" }),
            ),
            // lookalike misspelled policy and targeting keys
            (
                "/prowlarr/api/v1/search",
                json!({ "indexerId": "idx1", "guid": guid, "catalogItemId": "tv-1", "policy_revision": valid_rev }),
            ),
            (
                "/prowlarr/api/v1/search",
                json!({ "indexerId": "idx1", "guid": guid, "catalog_item_id": "tv-1" }),
            ),
            // invalid category
            (
                "/prowlarr/api/v1/search",
                json!({ "indexerId": "idx1", "guid": guid, "catalogItemId": "tv-1", "category": "  " }),
            ),
            // mixed standalone + catalog batch
            (
                "/prowlarr/api/v1/search/bulk",
                json!([
                    { "indexerId": "idx1", "guid": guid, "protocol": "usenet" },
                    { "indexerId": "idx1", "guid": guid, "catalogItemId": "tv-1", "policyRevision": valid_rev }
                ]),
            ),
            // batch with one valid row and one invalid policyRevision fails before I/O
            (
                "/prowlarr/api/v1/search/bulk",
                json!([
                    { "indexerId": "idx1", "guid": guid, "catalogItemId": "tv-1", "policyRevision": valid_rev },
                    { "indexerId": "idx1", "guid": guid, "catalogItemId": "tv-2", "policyRevision": "short" }
                ]),
            ),
        ];

        for (path, body) in bad_cases {
            let status = post_search(test_app(Arc::clone(&ctrl)), path, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        assert_eq!(ctrl.list_indexers_calls.load(Ordering::SeqCst), 0);
        assert!(ctrl.grabs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn prowlarr_grab_preserves_standalone_and_maps_stale_policy_revision() {
        let ctrl = Arc::new(MockProwlarrControl::default());
        let guid = "c".repeat(32);

        let standalone_status = post_search(
            test_app(Arc::clone(&ctrl)),
            "/prowlarr/api/v1/search",
            json!({
                "indexerId": "idx1",
                "guid": guid,
                "downloadClientId": 42,
                "protocol": "usenet",
                "category": "tv"
            }),
        )
        .await;
        assert_eq!(standalone_status, StatusCode::OK);

        let stale_status = post_search(
            test_app(Arc::clone(&ctrl)),
            "/prowlarr/api/v1/search",
            json!({
                "indexerId": "idx1",
                "guid": guid,
                "downloadClientId": 42,
                "catalogItemId": "tv-1",
                "protocol": "usenet",
                "category": "tv",
                "policyRevision": "f".repeat(64)
            }),
        )
        .await;
        assert_ne!(stale_status, StatusCode::OK);
        assert_eq!(ctrl.grabs.lock().unwrap().len(), 2);
    }

    fn torznab_test_app(control: Arc<MockProwlarrControl>) -> Router {
        let cfg = WebConfig {
            torznab_api_key: Some(SecretString::new("test-torznab-key")),
            ..Default::default()
        };
        let state = WebAppState {
            cfg,
            control,
            mcp: None,
            events: EventBus::new(16),
        };
        torznab_router().with_state(state)
    }

    async fn read_response(resp: Response) -> (StatusCode, HeaderMap, Vec<u8>) {
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, headers, bytes)
    }

    #[tokio::test]
    async fn torznab_aggregated_search_strips_key_unless_verified_and_denies_unauth() {
        let ctrl = Arc::new(MockProwlarrControl::default());

        // Missing credentials -> 401 XML error, no control-plane call.
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab?t=search&q=dune")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, bytes) = read_response(resp).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/xml; charset=utf-8")
        );
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"100\" description=\"Incorrect user credentials\"/>"
        );

        // Wrong query apikey -> 401 XML error, no control-plane call.
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab/all/api?t=search&apikey=wrong-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(ctrl.torznab_calls.lock().unwrap().is_empty());

        // Header auth with unverified query apikey -> !verified.include_link_key strips apikey.
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab?t=search&q=dune&apikey=unverified-query-key")
                    .header("x-api-key", "test-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, bytes) = read_response(resp).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/xml; charset=utf-8")
        );
        assert_eq!(bytes, b"<rss/>");
        {
            let calls = ctrl.torznab_calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0.as_deref(), Some("all"));
            assert!(!calls[0].1.contains_key("apikey"));
            assert_eq!(calls[0].1.get("q").map(String::as_str), Some("dune"));
            assert!(calls[0].2.is_some());
        }

        // Gate extension with include_link_key=false strips even a matching query apikey.
        let mut req = Request::builder()
            .uri("/torznab/all/api?t=search&q=arrival&apikey=test-torznab-key")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(crate::TorznabGateVerified {
            principal: Some("gate-principal".to_string()),
            include_link_key: false,
        });
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        {
            let calls = ctrl.torznab_calls.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[1].0.as_deref(), Some("all"));
            assert!(!calls[1].1.contains_key("apikey"));
            assert_eq!(calls[1].2.as_deref(), Some("gate-principal"));
        }

        // Valid query apikey -> include_link_key=true preserves apikey.
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab/all/api?t=search&q=matrix&apikey=test-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        {
            let calls = ctrl.torznab_calls.lock().unwrap();
            assert_eq!(calls.len(), 3);
            assert_eq!(
                calls[2].1.get("apikey").map(String::as_str),
                Some("test-torznab-key")
            );
        }
    }

    #[tokio::test]
    async fn torznab_aggregated_search_forwards_retry_after_and_redacts_errors() {
        let ctrl = Arc::new(MockProwlarrControl::default());

        // Ok payload with explicit status_code and retry_after_secs.
        *ctrl.torznab_result.lock().unwrap() = Some(Ok(json!({
            "status_code": 429,
            "content_type": "application/xml; charset=utf-8",
            "body": "<error code=\"429\" description=\"slow down\"/>",
            "retry_after_secs": 12
        })));
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab/all/api?t=search&q=dune")
                    .header("x-api-key", "test-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, bytes) = read_response(resp).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/xml; charset=utf-8")
        );
        assert_eq!(
            headers
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("12")
        );
        assert_eq!(bytes, b"<error code=\"429\" description=\"slow down\"/>");

        // MonarrError::RateLimited sets 429 + Retry-After header.
        *ctrl.torznab_result.lock().unwrap() = Some(Err(MonarrError::RateLimited {
            retry_after_ms: 2_500,
        }));
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab?t=search&q=dune")
                    .header("x-api-key", "test-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, bytes) = read_response(resp).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            headers
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("3")
        );
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/xml; charset=utf-8")
        );
        let body = String::from_utf8(bytes).unwrap();
        assert!(body.contains("<error code=\"500\""), "{body}");

        // Upstream URL error with query secrets redacts the entire description to [REDACTED_URL].
        *ctrl.torznab_result.lock().unwrap() = Some(Err(MonarrError::Network(
            "upstream https://tracker.test/api?apikey=supersecret&passkey=abc123 failed <bad>"
                .into(),
        )));
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab?t=search")
                    .header("x-api-key", "test-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, bytes) = read_response(resp).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(headers.get(header::RETRY_AFTER).is_none());
        let body = String::from_utf8(bytes).unwrap();
        assert!(body.contains("[REDACTED_URL]"), "{body}");
        assert!(!body.contains("upstream"), "{body}");
        assert!(!body.contains("supersecret"), "{body}");
        assert!(!body.contains("abc123"), "{body}");
        assert!(!body.contains("<bad>"), "{body}");

        // Non-URL error escapes XML entities (<, >, &, ").
        *ctrl.torznab_result.lock().unwrap() = Some(Err(MonarrError::Network(
            "upstream failed <bad> & \"quoted\"".into(),
        )));
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab?t=search")
                    .header("x-api-key", "test-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, bytes) = read_response(resp).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(headers.get(header::RETRY_AFTER).is_none());
        let body = String::from_utf8(bytes).unwrap();
        assert!(body.contains("&lt;bad&gt;"), "{body}");
        assert!(body.contains("&amp;"), "{body}");
        assert!(body.contains("&quot;quoted&quot;"), "{body}");
        assert!(!body.contains("<bad>"), "{body}");

        // ModuleDisabled maps to 503 Torznab XML unavailable response.
        *ctrl.torznab_result.lock().unwrap() =
            Some(Err(MonarrError::ModuleDisabled(ModuleId::Indexers)));
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab?t=search")
                    .header("x-api-key", "test-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, bytes) = read_response(resp).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            headers
                .get("x-monarr-module-unavailable")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert_eq!(
            headers
                .get("x-monarr-module-state")
                .and_then(|v| v.to_str().ok()),
            Some("disabled")
        );
        let body = String::from_utf8(bytes).unwrap();
        assert!(body.contains("<error code=\"203\""), "{body}");
    }

    #[tokio::test]
    async fn torznab_download_enforces_auth_attachment_headers_and_error_handling() {
        let ctrl = Arc::new(MockProwlarrControl::default());

        // Unauthenticated request -> 401 XML error, no control-plane call.
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab/idx1/download?token=tok1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, bytes) = read_response(resp).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/xml; charset=utf-8")
        );
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"100\" description=\"Incorrect user credentials\"/>"
        );
        assert!(ctrl.torznab_download_calls.lock().unwrap().is_empty());

        // Blank token -> 400 XML error, no control-plane call.
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab/idx1/download?token=%20%20")
                    .header("x-api-key", "test-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, bytes) = read_response(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/xml; charset=utf-8")
        );
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"200\" description=\"Missing required parameter 'token'\"/>"
        );
        assert!(ctrl.torznab_download_calls.lock().unwrap().is_empty());

        // Valid download -> exact bytes, content-type, and sanitized content-disposition.
        let payload = b"d8:announce19:https://tracker.test".to_vec();
        *ctrl.torznab_download_result.lock().unwrap() = Some(Ok((
            payload.clone(),
            "application/x-bittorrent".to_string(),
            "../My Release\"2026.torrent".to_string(),
        )));
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab/idx1/download?token=tok-123")
                    .header("x-api-key", "test-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, bytes) = read_response(resp).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/x-bittorrent")
        );
        assert_eq!(
            headers
                .get(header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok()),
            Some("attachment; filename=\"..MyRelease2026.torrent\"")
        );
        assert_eq!(bytes, payload);
        assert_eq!(
            ctrl.torznab_download_calls.lock().unwrap().as_slice(),
            &[("idx1".to_string(), "tok-123".to_string())]
        );

        // Dots/slashes-only filename falls back to release.nzb for application/x-nzb.
        *ctrl.torznab_download_result.lock().unwrap() = Some(Ok((
            b"<nzb/>".to_vec(),
            "application/x-nzb; charset=utf-8".to_string(),
            "...///...".to_string(),
        )));
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab/idx1/download?token=tok-nzb")
                    .header("x-api-key", "test-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, bytes) = read_response(resp).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/x-nzb; charset=utf-8")
        );
        assert_eq!(
            headers
                .get(header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok()),
            Some("attachment; filename=\"release.nzb\"")
        );
        assert_eq!(bytes, b"<nzb/>");

        // RateLimited error -> 429 + Retry-After header.
        *ctrl.torznab_download_result.lock().unwrap() = Some(Err(MonarrError::RateLimited {
            retry_after_ms: 4_200,
        }));
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab/idx1/download?token=tok-429")
                    .header("x-api-key", "test-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, _) = read_response(resp).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            headers
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("5")
        );

        // Upstream error redacts URL secrets.
        *ctrl.torznab_download_result.lock().unwrap() = Some(Err(MonarrError::Network(
            "https://tracker.test/dl?apikey=topsecretkey".into(),
        )));
        let resp = torznab_test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab/idx1/download?token=tok-502")
                    .header("x-api-key", "test-torznab-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, headers, bytes) = read_response(resp).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(headers.get(header::RETRY_AFTER).is_none());
        let body = String::from_utf8(bytes).unwrap();
        assert!(!body.contains("topsecretkey"), "{body}");
    }

    async fn send_prowlarr_json(
        app: Router,
        method: &str,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("x-api-key", "test-prowlarr-key")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, parsed)
    }

    #[tokio::test]
    async fn prowlarr_post_translates_fields_categories_defaults_and_preserves_secrets() {
        let ctrl = Arc::new(MockProwlarrControl::default());

        let (status, resp) = send_prowlarr_json(
            test_app(Arc::clone(&ctrl)),
            "POST",
            "/prowlarr/api/v1/indexer",
            json!({
                "name": "MyUsenet",
                "protocol": "usenet",
                "implementation": "Newznab",
                "enable": false,
                "priority": 10,
                "categories": [5000, 5040],
                "fields": [
                    { "name": "baseUrl", "value": "https://nzb.test/api" },
                    { "name": "apiKey", "value": "secret-post-key" }
                ]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(resp["enable"], false);
        assert_eq!(resp["priority"], 10);

        // Defaults on create + masked apiKey not forwarded + private LAN URL allowed.
        let (status2, _) = send_prowlarr_json(
            test_app(Arc::clone(&ctrl)),
            "POST",
            "/prowlarr/api/v1/indexer",
            json!({
                "name": "LocalJackett",
                "fields": [
                    { "name": "baseUrl", "value": "http://192.168.1.10:9117/api" },
                    { "name": "apiKey", "value": "***" }
                ]
            }),
        )
        .await;
        assert_eq!(status2, StatusCode::CREATED);

        let calls = ctrl.upsert_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["name"], "MyUsenet");
        assert_eq!(calls[0]["kind"], "newznab");
        assert_eq!(calls[0]["enabled"], false);
        assert_eq!(calls[0]["priority"], 10);
        assert_eq!(calls[0]["url"], "https://nzb.test/api");
        assert_eq!(calls[0]["categories"], json!([5000, 5040]));
        assert_eq!(calls[0]["credentials"]["api_key"], "secret-post-key");

        assert_eq!(calls[1]["name"], "LocalJackett");
        assert_eq!(calls[1]["kind"], "torznab");
        assert_eq!(calls[1]["enabled"], true);
        assert_eq!(calls[1]["priority"], 25);
        assert_eq!(calls[1]["url"], "http://192.168.1.10:9117/api");
        assert!(calls[1].get("credentials").is_none());
    }

    #[tokio::test]
    async fn prowlarr_put_partial_edit_translates_fields_and_preserves_masked_secrets() {
        let ctrl = Arc::new(MockProwlarrControl::default());
        *ctrl.indexers_override.lock().unwrap() = Some(json!([{
            "id": "idx1",
            "name": "TrackerA",
            "protocol": "torrent",
            "redacted_url": "https://tracker-a.test/api",
            "enabled": true,
            "configured_credentials": { "api_key": true, "api_user": false, "passkey": false, "cookie": false }
        }]));

        // Partial edit only sends enable -> no default name/url/priority/categories injected.
        let (status, _) = send_prowlarr_json(
            test_app(Arc::clone(&ctrl)),
            "PUT",
            "/prowlarr/api/v1/indexer/idx1",
            json!({ "enable": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Full Prowlarr edit on same origin with masked apiKey preserves stored secret.
        let (status2, _) = send_prowlarr_json(
            test_app(Arc::clone(&ctrl)),
            "PUT",
            "/prowlarr/api/v1/indexer/idx1",
            json!({
                "id": prowlarr_stable_id("idx1"),
                "monarrId": "idx1",
                "name": "TrackerA Renamed",
                "enable": true,
                "priority": 15,
                "categories": [2000, 2040],
                "fields": [
                    { "name": "baseUrl", "value": "https://tracker-a.test/v2/api" },
                    { "name": "apiKey", "value": "***" }
                ]
            }),
        )
        .await;
        assert_eq!(status2, StatusCode::OK);

        // Same origin with explicit unmasked apiKey forwards api_key.
        let (status3, _) = send_prowlarr_json(
            test_app(Arc::clone(&ctrl)),
            "PUT",
            "/prowlarr/api/v1/indexer/idx1",
            json!({
                "fields": [
                    { "name": "baseUrl", "value": "https://tracker-a.test/api" },
                    { "name": "apiKey", "value": "rotated-secret" }
                ]
            }),
        )
        .await;
        assert_eq!(status3, StatusCode::OK);

        let patches = ctrl.patch_calls.lock().unwrap();
        assert_eq!(patches.len(), 3);
        assert_eq!(patches[0].1, json!({ "enabled": false }));
        assert_eq!(
            patches[1].1,
            json!({
                "name": "TrackerA Renamed",
                "url": "https://tracker-a.test/v2/api",
                "enabled": true,
                "priority": 15,
                "categories": [2000, 2040]
            })
        );
        assert!(patches[1].1.get("api_key").is_none());
        assert_eq!(
            patches[2].1,
            json!({
                "url": "https://tracker-a.test/api",
                "api_key": "rotated-secret"
            })
        );
    }

    #[tokio::test]
    async fn prowlarr_put_blocks_credential_propagation_on_origin_change() {
        let ctrl = Arc::new(MockProwlarrControl::default());
        *ctrl.indexers_override.lock().unwrap() = Some(json!([
            {
                "id": "idx1",
                "name": "TrackerA",
                "redacted_url": "https://tracker-a.test/api",
                "configured_credentials": { "api_key": true, "api_user": false, "passkey": false, "cookie": false }
            },
            {
                "id": "idx2",
                "name": "PasskeyTracker",
                "redacted_url": "https://tracker-p.test/api",
                "configured_credentials": { "api_key": false, "api_user": false, "passkey": true, "cookie": false }
            }
        ]));

        // Origin change without apiKey or with masked apiKey -> 403 Forbidden.
        for body in [
            json!({ "fields": [{ "name": "baseUrl", "value": "https://evil.test/api" }] }),
            json!({ "fields": [{ "name": "baseUrl", "value": "https://evil.test/api" }, { "name": "apiKey", "value": "***" }] }),
            json!({ "fields": [{ "name": "baseUrl", "value": "http://tracker-a.test/api" }] }),
        ] {
            let (status, _) = send_prowlarr_json(
                test_app(Arc::clone(&ctrl)),
                "PUT",
                "/prowlarr/api/v1/indexer/idx1",
                body,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        assert!(ctrl.patch_calls.lock().unwrap().is_empty());

        // Non-apiKey credentials (passkey) cannot be rebound via Prowlarr PUT -> 403 Forbidden even with apiKey.
        let (status_passkey, _) = send_prowlarr_json(
            test_app(Arc::clone(&ctrl)),
            "PUT",
            "/prowlarr/api/v1/indexer/idx2",
            json!({
                "fields": [
                    { "name": "baseUrl", "value": "https://other.test/api" },
                    { "name": "apiKey", "value": "new-key" }
                ]
            }),
        )
        .await;
        assert_eq!(status_passkey, StatusCode::FORBIDDEN);
        assert!(ctrl.patch_calls.lock().unwrap().is_empty());

        // Origin change with explicit unmasked apiKey on api_key-only indexer -> 200 OK.
        let (status_ok, _) = send_prowlarr_json(
            test_app(Arc::clone(&ctrl)),
            "PUT",
            "/prowlarr/api/v1/indexer/idx1",
            json!({
                "fields": [
                    { "name": "baseUrl", "value": "https://tracker-b.test/api" },
                    { "name": "apiKey", "value": "new-key-for-b" }
                ]
            }),
        )
        .await;
        assert_eq!(status_ok, StatusCode::OK);
        assert_eq!(ctrl.patch_calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn prowlarr_post_and_put_reject_invalid_conflicting_key_in_url_and_never_leak() {
        let ctrl = Arc::new(MockProwlarrControl::default());

        let bad_posts = [
            // Missing name / missing url
            json!({ "fields": [{ "name": "baseUrl", "value": "https://tracker.test/api" }] }),
            json!({ "name": "NoUrl" }),
            // Key in URL / userinfo in URL
            json!({ "name": "KeyInUrl", "fields": [{ "name": "baseUrl", "value": "https://tracker.test/api?apikey=supersecret123" }] }),
            json!({ "name": "CredInUrl", "fields": [{ "name": "baseUrl", "value": "https://user:supersecretpass@tracker.test/api" }] }),
            // Metadata IP / disallowed scheme
            json!({ "name": "Meta", "fields": [{ "name": "baseUrl", "value": "http://169.254.169.254/latest" }] }),
            json!({ "name": "Ftp", "fields": [{ "name": "baseUrl", "value": "ftp://tracker.test/api" }] }),
            // Conflicting enable/enabled, url/baseUrl, apiKey, protocol/implementation
            json!({ "name": "ConfEn", "enable": true, "enabled": false, "url": "https://tracker.test/api" }),
            json!({ "name": "ConfUrl", "url": "https://a.test/api", "fields": [{ "name": "baseUrl", "value": "https://b.test/api" }] }),
            json!({ "name": "ConfKey", "url": "https://a.test/api", "apiKey": "k1", "fields": [{ "name": "apiKey", "value": "k2" }] }),
            json!({ "name": "ConfProto", "protocol": "usenet", "implementation": "Torznab", "url": "https://a.test/api" }),
            json!({ "name": "BadCats", "url": "https://a.test/api", "categories": ["tv"] }),
            json!({ "name": "ZeroCat", "url": "https://a.test/api", "categories": [0] }),
            json!({ "name": "BadImpl", "implementation": "UnsupportedTracker", "url": "https://a.test/api" }),
        ];

        for body in bad_posts {
            let (status, resp) = send_prowlarr_json(
                test_app(Arc::clone(&ctrl)),
                "POST",
                "/prowlarr/api/v1/indexer",
                body,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let serialized = resp.to_string();
            assert!(!serialized.contains("supersecret123"));
            assert!(!serialized.contains("supersecretpass"));
        }

        let bad_puts = [
            json!({}),
            json!({ "monarrId": "other-idx", "enable": true }),
            json!({ "id": 999999, "enable": true }),
            json!({ "fields": [{ "name": "baseUrl", "value": "https://tracker.test/api?apikey=supersecret123" }] }),
            json!({ "fields": [{ "name": "passkey", "value": "supersecretpass" }] }),
            json!({ "categories": ["invalid"] }),
        ];

        for body in bad_puts {
            let (status, resp) = send_prowlarr_json(
                test_app(Arc::clone(&ctrl)),
                "PUT",
                "/prowlarr/api/v1/indexer/idx1",
                body,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let serialized = resp.to_string();
            assert!(!serialized.contains("supersecret123"));
            assert!(!serialized.contains("supersecretpass"));
        }

        assert!(ctrl.upsert_calls.lock().unwrap().is_empty());
        assert!(ctrl.patch_calls.lock().unwrap().is_empty());
    }

    fn test_app_with_cfg(cfg: WebConfig, control: Arc<MockProwlarrControl>) -> Router {
        let state = WebAppState {
            cfg: cfg.clone(),
            control,
            mcp: None,
            events: EventBus::new(16),
        };
        prowlarr_router()
            .merge(torznab_router())
            .with_state(state)
            .layer(Extension(crate::EffectiveWebConfig(cfg.into())))
    }

    #[tokio::test]
    async fn prowlarr_proxy_aliases_delegate_auth_numeric_ids_filters_and_downloads() {
        let ctrl = Arc::new(MockProwlarrControl::default());
        *ctrl.indexers_override.lock().unwrap() = Some(json!([
            { "id": "idx1", "name": "MockNZB", "protocol": "usenet", "enabled": true }
        ]));
        let stable_id = prowlarr_stable_id("idx1");

        // Unauthenticated requests -> 401 XML, zero control-plane calls.
        for uri in [
            "/prowlarr/idx1/api?t=search&q=dune",
            "/prowlarr/idx1/download?token=tok-1",
        ] {
            let resp = test_app(Arc::clone(&ctrl))
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        // Wrong query apikey even with valid header -> 401 XML.
        let resp = test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/idx1/api?t=search&apikey=wrong")
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(ctrl.torznab_calls.lock().unwrap().is_empty());
        assert!(ctrl.torznab_download_calls.lock().unwrap().is_empty());

        // String ID, filter scope, and numeric Prowlarr ID all resolve and delegate properly.
        let stable_api_uri = format!("/prowlarr/{stable_id}/api?t=caps");
        for (uri, expected_target, expected_key) in [
            ("/prowlarr/idx1/api?t=search&q=dune&cat=5000", "idx1", None),
            (
                "/prowlarr/tag:private/api?t=tvsearch&q=severance&apikey=test-prowlarr-key",
                "tag:private",
                Some("test-prowlarr-key"),
            ),
            (stable_api_uri.as_str(), "idx1", None),
        ] {
            let mut builder = Request::builder().uri(uri);
            if expected_key.is_none() {
                builder = builder.header("x-api-key", "test-prowlarr-key");
            }
            let resp = test_app(Arc::clone(&ctrl))
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "uri={uri}");
            let calls = ctrl.torznab_calls.lock().unwrap();
            let last = calls.last().unwrap();
            assert_eq!(last.0.as_deref(), Some(expected_target));
            assert_eq!(last.1.get("apikey").map(String::as_str), expected_key);
        }

        // Unknown numeric ID -> 404 XML; non-positive numeric ID -> 400 XML.
        let unknown_resp = test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/999999/api?t=caps")
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown_resp.status(), StatusCode::NOT_FOUND);
        let zero_resp = test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/0/api?t=caps")
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(zero_resp.status(), StatusCode::BAD_REQUEST);

        // Dedicated torznab_api_key rejects Bearer auth_token on proxy alias.
        let tz_cfg = WebConfig {
            auth_token: Some(SecretString::new("test-prowlarr-key")),
            torznab_api_key: Some(SecretString::new("dedicated-tz-key")),
            enable_torznab_proxy: true,
            ..Default::default()
        };
        let denied_bearer = test_app_with_cfg(tz_cfg, Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/idx1/api?t=caps")
                    .header("authorization", "Bearer test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied_bearer.status(), StatusCode::UNAUTHORIZED);

        // Download proxy alias: missing token -> 400 XML, numeric & string IDs -> attachment bytes.
        let bad_dl = test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/idx1/download?token=%20")
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_dl.status(), StatusCode::BAD_REQUEST);

        *ctrl.torznab_download_result.lock().unwrap() = Some(Ok((
            b"<nzb/>".to_vec(),
            "application/x-nzb".to_string(),
            "../Release.nzb".to_string(),
        )));
        let dl_resp = test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri(format!("/prowlarr/{stable_id}/download?token=opaque-tok"))
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (dl_status, dl_headers, dl_bytes) = read_response(dl_resp).await;
        assert_eq!(dl_status, StatusCode::OK);
        assert_eq!(dl_bytes, b"<nzb/>");
        assert_eq!(
            dl_headers
                .get(header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok()),
            Some("attachment; filename=\"..Release.nzb\"")
        );
        assert_eq!(
            ctrl.torznab_download_calls.lock().unwrap().as_slice(),
            &[("idx1".to_string(), "opaque-tok".to_string())]
        );
    }

    #[tokio::test]
    async fn prowlarr_v1_operational_read_and_schema_routes_require_auth_and_redact_secrets() {
        let ctrl = Arc::new(MockProwlarrControl::default());
        *ctrl.config_override.lock().unwrap() = Some(json!({
            "general": {
                "instance_name": "MonarrHome",
                "log_level": "debug",
                "data_dir": "/secret/host/path"
            },
            "web": {
                "auth_token": "[REDACTED]"
            }
        }));
        *ctrl.indexers_override.lock().unwrap() = Some(json!([
            { "id": "idx1", "name": "MockNZB", "tags": [1], "enabled": true }
        ]));
        *ctrl.tags_override.lock().unwrap() = Some(vec![
            json!({ "id": 1, "label": "series", "indexerIds": ["idx1"], "revision": 2 }),
        ]);
        *ctrl.apps_override.lock().unwrap() = Some(vec![
            json!({ "id": 5, "name": "Sonarr", "tags": [1] }),
            json!({ "id": 6, "name": "Radarr", "tags": [2] }),
        ]);
        *ctrl.proxies_override.lock().unwrap() =
            Some(vec![json!({ "id": 8, "name": "Socks", "tags": [1] })]);
        *ctrl.notifications_override.lock().unwrap() =
            Some(vec![json!({ "id": 11, "name": "Webhook", "tags": [1] })]);

        let endpoints = [
            "/prowlarr/api/v1/appprofile",
            "/prowlarr/api/v1/appprofile/1",
            "/prowlarr/api/v1/customfilter",
            "/prowlarr/api/v1/config/host",
            "/prowlarr/api/v1/config/ui",
            "/prowlarr/api/v1/config/development",
            "/prowlarr/api/v1/tag/detail",
            "/prowlarr/api/v1/tag/detail/1",
            "/prowlarr/api/v1/indexer/schema",
            "/prowlarr/api/v1/applications/schema",
            "/prowlarr/api/v1/indexerproxy/schema",
            "/prowlarr/api/v1/notification/schema",
            "/prowlarr/api/v1/downloadclient/schema",
            "/prowlarr/api/v1/command",
            "/prowlarr/api/v1/system/backup",
        ];

        // Fail-closed 401 when unauthenticated or when auth_token is unset.
        let unconfigured_cfg = WebConfig::default();
        for path in endpoints {
            let unauth = test_app(Arc::clone(&ctrl))
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "path={path}");

            let unset = test_app_with_cfg(unconfigured_cfg.clone(), Arc::clone(&ctrl))
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                unset.status(),
                StatusCode::UNAUTHORIZED,
                "unset path={path}"
            );
        }

        let get_ok = |path: &str| {
            let ctrl = Arc::clone(&ctrl);
            let path = path.to_owned();
            async move {
                let resp = test_app(ctrl)
                    .oneshot(
                        Request::builder()
                            .uri(path)
                            .header("x-api-key", "test-prowlarr-key")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let val: Value = serde_json::from_slice(&bytes).unwrap();
                (status, val)
            }
        };

        let (st_prof, profs) = get_ok("/prowlarr/api/v1/appprofile").await;
        assert_eq!(st_prof, StatusCode::OK);
        assert_eq!(profs[0]["id"], 1);
        assert_eq!(profs[0]["name"], "Standard");

        let (st_prof1, prof1) = get_ok("/prowlarr/api/v1/appprofile/1").await;
        assert_eq!(st_prof1, StatusCode::OK);
        assert_eq!(prof1["minimumSeeders"], 1);

        let (st_prof2, _) = get_ok("/prowlarr/api/v1/appprofile/2").await;
        assert_eq!(st_prof2, StatusCode::NOT_FOUND);

        let (st_cf, cf) = get_ok("/prowlarr/api/v1/customfilter").await;
        assert_eq!(st_cf, StatusCode::OK);
        assert_eq!(cf, json!([]));

        let (st_host, host) = get_ok("/prowlarr/api/v1/config/host").await;
        assert_eq!(st_host, StatusCode::OK);
        assert_eq!(host["apiKey"], "[REDACTED]");
        assert_eq!(host["instanceName"], "MonarrHome (Prowlarr Compat)");
        assert_eq!(host["logLevel"], "debug");
        assert!(!host.to_string().contains("test-prowlarr-key"));
        assert!(!host.to_string().contains("/secret/host/path"));

        let (st_ui, ui) = get_ok("/prowlarr/api/v1/config/ui").await;
        assert_eq!(st_ui, StatusCode::OK);
        assert_eq!(ui["id"], 1);

        let (st_dev, dev) = get_ok("/prowlarr/api/v1/config/development").await;
        assert_eq!(st_dev, StatusCode::OK);
        assert_eq!(dev["id"], 1);
        assert_eq!(dev["logSql"], false);

        let (st_td, td) = get_ok("/prowlarr/api/v1/tag/detail").await;
        assert_eq!(st_td, StatusCode::OK);
        assert_eq!(
            td,
            json!([{
                "id": 1,
                "label": "series",
                "indexerIds": [prowlarr_stable_id("idx1")],
                "notificationIds": [11],
                "indexerProxyIds": [8],
                "applicationIds": [5]
            }])
        );

        let (st_td1, td1) = get_ok("/prowlarr/api/v1/tag/detail/1").await;
        assert_eq!(st_td1, StatusCode::OK);
        assert_eq!(td1["applicationIds"], json!([5]));

        let (st_td_missing, _) = get_ok("/prowlarr/api/v1/tag/detail/999").await;
        assert_eq!(st_td_missing, StatusCode::NOT_FOUND);

        for schema_path in [
            "/prowlarr/api/v1/indexer/schema",
            "/prowlarr/api/v1/applications/schema",
            "/prowlarr/api/v1/indexerproxy/schema",
            "/prowlarr/api/v1/notification/schema",
            "/prowlarr/api/v1/downloadclient/schema",
        ] {
            let (st_s, s_val) = get_ok(schema_path).await;
            assert_eq!(st_s, StatusCode::OK, "schema={schema_path}");
            assert!(!s_val.as_array().unwrap().is_empty());
        }

        let (st_bk, bk) = get_ok("/prowlarr/api/v1/system/backup").await;
        assert_eq!(st_bk, StatusCode::OK);
        assert_eq!(bk, json!([]));
    }

    #[tokio::test]
    async fn prowlarr_command_supports_local_sync_without_external_traffic_and_rejects_disallowed_commands(
    ) {
        let ctrl = Arc::new(MockProwlarrControl::default());
        *ctrl.apps_override.lock().unwrap() = Some(vec![
            json!({ "id": 5, "name": "Sonarr", "implementation": "Sonarr" }),
        ]);

        // Unauthenticated POST -> 401.
        let unauth = test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/prowlarr/api/v1/command")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"ApplicationIndexerSync"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Local ApplicationIndexerSync succeeds with zero external sync calls.
        let (status, created) = send_prowlarr_json(
            test_app(Arc::clone(&ctrl)),
            "POST",
            "/prowlarr/api/v1/command",
            json!({ "name": "ApplicationIndexerSync", "applicationIds": [5] }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(created["name"], "ApplicationIndexerSync");
        assert_eq!(created["status"], "completed");
        assert_eq!(created["result"], "successful");
        assert_eq!(created["localOnly"], true);
        assert_eq!(created["externalCalls"], 0);
        assert_eq!(created["syncedIndexerCount"], 1);
        assert_eq!(created["localApplicationCount"], 1);
        assert!(ctrl.sync_calls.lock().unwrap().is_empty());

        let cmd_id = created["id"].as_u64().unwrap();
        let get_resp = test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri(format!("/prowlarr/api/v1/command/{cmd_id}"))
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);

        let list_resp = test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/api/v1/command")
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);

        let missing_resp = test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/api/v1/command/99999999")
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);

        // HealthCheck also succeeds read-only.
        let (hc_status, hc_val) = send_prowlarr_json(
            test_app(Arc::clone(&ctrl)),
            "POST",
            "/prowlarr/api/v1/command",
            json!({ "name": "HealthCheck" }),
        )
        .await;
        assert_eq!(hc_status, StatusCode::CREATED);
        assert_eq!(hc_val["name"], "HealthCheck");

        // Unsupported / destructive / process commands are rejected fail-closed with 400.
        for bad_body in [
            json!({}),
            json!({ "name": "" }),
            json!({ "name": "Backup" }),
            json!({ "name": "RestoreBackup" }),
            json!({ "name": "Shutdown" }),
            json!({ "name": "Restart" }),
            json!({ "name": "ApplicationUpdate" }),
            json!({ "name": "ResetApiKey" }),
            json!({ "name": "UnknownCommand" }),
        ] {
            let (bad_status, _) = send_prowlarr_json(
                test_app(Arc::clone(&ctrl)),
                "POST",
                "/prowlarr/api/v1/command",
                bad_body,
            )
            .await;
            assert_eq!(bad_status, StatusCode::BAD_REQUEST);
        }
        assert!(ctrl.sync_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn prowlarr_sync_application_enforces_auth_and_if_match_revision_guards() {
        let ctrl = Arc::new(MockProwlarrControl::default());

        // Malformed If-Match -> 400 before calling control plane.
        let bad_tag = test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/prowlarr/api/v1/applications/5/sync")
                    .header("x-api-key", "test-prowlarr-key")
                    .header("content-type", "application/json")
                    .header(header::IF_MATCH, "not-a-strong-tag")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_tag.status(), StatusCode::BAD_REQUEST);

        // Conflicting If-Match vs body revision -> 412 before calling control plane.
        let conflict_tag = test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/prowlarr/api/v1/applications/5/sync")
                    .header("x-api-key", "test-prowlarr-key")
                    .header("content-type", "application/json")
                    .header(header::IF_MATCH, "\"3\"")
                    .body(Body::from(r#"{"revision":2}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(conflict_tag.status(), StatusCode::PRECONDITION_FAILED);
        assert!(ctrl.sync_calls.lock().unwrap().is_empty());

        // Revision conflict returned by control plane -> 412 Precondition Failed.
        *ctrl.sync_result.lock().unwrap() = Some(Err(MonarrError::Policy(
            "indexer resource revision conflict".into(),
        )));
        let stale_resp = test_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/prowlarr/api/v1/applications/5/sync")
                    .header("x-api-key", "test-prowlarr-key")
                    .header("content-type", "application/json")
                    .header(header::IF_MATCH, "\"7\"")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale_resp.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(
            ctrl.sync_calls.lock().unwrap().as_slice(),
            &[(5, json!({ "revision": 7 }))]
        );
    }

    #[tokio::test]
    async fn native_indexers_test_all_and_download_work_with_prowlarr_compat_disabled() {
        let ctrl = Arc::new(MockProwlarrControl::default());
        *ctrl.indexers_override.lock().unwrap() = Some(json!([
            { "id": "idx-ok", "name": "HealthyIx", "redacted_url": "https://a.example/api", "enabled": true },
            { "id": "idx-fail", "name": "FlakyIx", "redacted_url": "https://b.example/api", "enabled": true },
            { "id": "idx-disabled", "name": "DisabledIx", "redacted_url": "https://c.example/api", "enabled": false }
        ]));
        *ctrl.test_fail_ids.lock().unwrap() = vec!["idx-fail".to_string()];

        let cfg = WebConfig {
            auth_token: Some(SecretString::new("native-admin-token")),
            enable_torznab_proxy: false,
            ..Default::default()
        };
        let native_app = |control: Arc<MockProwlarrControl>| {
            let state = WebAppState {
                cfg: cfg.clone(),
                control,
                mcp: None,
                events: EventBus::new(16),
            };
            indexer_parity_router()
                .with_state(state)
                .layer(Extension(crate::EffectiveWebConfig(cfg.clone().into())))
        };

        // 1. Unauthenticated & query-only apikey requests fail closed with 401.
        for (method, uri) in [
            ("POST", "/api/v1/indexers/test-all"),
            ("POST", "/api/v1/indexers/test-all?apikey=native-admin-token"),
            ("GET", "/api/v1/indexers/idx-ok/download?guid=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            ("GET", "/api/v1/indexers/idx-ok/download?guid=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&apikey=native-admin-token"),
        ] {
            let resp = native_app(Arc::clone(&ctrl))
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
        assert!(ctrl.tested_indexers.lock().unwrap().is_empty());
        assert!(ctrl.prowlarr_download_calls.lock().unwrap().is_empty());

        // 2. Authenticated POST /api/v1/indexers/test-all tests enabled indexers only and redacts secrets.
        let test_resp = native_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/indexers/test-all")
                    .header("authorization", "Bearer native-admin-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(test_resp.status(), StatusCode::OK);
        let test_bytes = axum::body::to_bytes(test_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let test_val: Value = serde_json::from_slice(&test_bytes).unwrap();
        assert_eq!(test_val["tested"], 2);
        assert_eq!(test_val["passed"], 1);
        assert_eq!(test_val["failed"], 1);
        assert!(!test_val.to_string().contains("native-secret-777"));
        assert_eq!(
            ctrl.tested_indexers.lock().unwrap().as_slice(),
            &["idx-ok", "idx-fail"]
        );

        // 3. Disabled and missing indexers fail closed with 404 on native download.
        for bad_id in ["idx-disabled", "no-such-indexer"] {
            let r = native_app(Arc::clone(&ctrl))
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/api/v1/indexers/{bad_id}/download?guid=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                        ))
                        .header("authorization", "Bearer native-admin-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "bad_id={bad_id}");
        }
        assert!(ctrl.prowlarr_download_calls.lock().unwrap().is_empty());

        // 4. SSRF private/metadata and embedded credential links fail closed with 403 and zero secret leaks.
        for bad_link in [
            "http://169.254.169.254/latest/meta-data?passkey=canary-imds-secret",
            "http://10.0.0.10/release.torrent?apikey=canary-lan-secret",
            "http://user:canary-cred-secret@a.example/file.torrent",
        ] {
            let encoded =
                url::form_urlencoded::byte_serialize(bad_link.as_bytes()).collect::<String>();
            let r = native_app(Arc::clone(&ctrl))
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/v1/indexers/idx-ok/download?link={encoded}"))
                        .header("authorization", "Bearer native-admin-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "bad_link={bad_link}");
            let body = String::from_utf8(
                axum::body::to_bytes(r.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(!body.contains("canary-"), "leaked secret in {body}");
        }

        // 5. Authenticated native GUID download serves .torrent attachment cleanly without compat router.
        let dl_resp = native_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/api/v1/indexers/idx-ok/download?guid=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&file=Show.S01E01")
                    .header("authorization", "Bearer native-admin-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dl_resp.status(), StatusCode::OK);
        assert_eq!(
            dl_resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/x-bittorrent")
        );
        assert_eq!(
            dl_resp
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok()),
            Some("attachment; filename=\"Show.S01E01.torrent\"")
        );
        assert_eq!(ctrl.prowlarr_download_calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn prowlarr_v1_and_native_indexers_honor_rotated_runtime_token() {
        let mock = Arc::new(MockProwlarrControl::default());
        *mock.tags_override.lock().unwrap() = Some(vec![]);
        let ctrl: Arc<dyn ControlPlane> = mock;
        let boot_cfg = WebConfig {
            auth_token: Some(SecretString::new("boot-tok-1")),
            ..Default::default()
        };
        let rotated_cfg = WebConfig {
            auth_token: Some(SecretString::new("rotated-tok-2")),
            ..Default::default()
        };
        let live_cfg = Arc::new(tokio::sync::RwLock::new(rotated_cfg.clone()));
        let gate = crate::middleware::CompatRouterGateState {
            boot_cfg: boot_cfg.clone(),
            control: Arc::clone(&ctrl),
            live_web_cfg: Some(Arc::clone(&live_cfg)),
        };
        let state = WebAppState {
            cfg: boot_cfg.clone(),
            control: Arc::clone(&ctrl),
            mcp: None,
            events: EventBus::new(16),
        };
        let app = Router::new()
            .merge(prowlarr_router().with_state(state.clone()).layer(
                axum::middleware::from_fn_with_state(
                    gate,
                    crate::middleware::prowlarr_gate_middleware,
                ),
            ))
            .merge(
                indexer_parity_router()
                    .with_state(state.clone())
                    .layer(Extension(crate::EffectiveWebConfig(Arc::new(
                        rotated_cfg.clone(),
                    )))),
            )
            .route(
                "/api/v1/indexers/{id}",
                axum::routing::patch(api_indexers_patch),
            )
            .with_state(state)
            .layer(Extension(crate::EffectiveWebConfig(Arc::new(rotated_cfg))));

        for (method, uri, body) in [
            ("GET", "/prowlarr/api/v1/system/status", None),
            ("GET", "/prowlarr/api/v1/health", None),
            ("GET", "/prowlarr/api/v1/indexer", None),
            ("GET", "/prowlarr/api/v1/indexer/idx1", None),
            ("GET", "/prowlarr/api/v1/indexerstatus", None),
            ("GET", "/prowlarr/api/v1/notification", None),
            ("GET", "/prowlarr/api/v1/tag", None),
            ("GET", "/prowlarr/api/v1/config/host", None),
            ("GET", "/api/v1/indexers/telemetry", None),
            ("POST", "/api/v1/indexers/idx1/reset-circuit", None),
            (
                "PATCH",
                "/api/v1/indexers/idx1",
                Some(json!({ "enabled": false })),
            ),
        ] {
            let mut stale_req = Request::builder()
                .method(method)
                .uri(uri)
                .header("x-api-key", "boot-tok-1")
                .header("authorization", "Bearer boot-tok-1");
            if body.is_some() {
                stale_req = stale_req.header("content-type", "application/json");
            }
            let stale_resp = app
                .clone()
                .oneshot(
                    stale_req
                        .body(
                            body.as_ref()
                                .map(|v| Body::from(v.to_string()))
                                .unwrap_or_else(Body::empty),
                        )
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                stale_resp.status(),
                StatusCode::UNAUTHORIZED,
                "stale boot token must be rejected for {method} {uri}"
            );

            let mut rot_req = Request::builder().method(method).uri(uri);
            if uri.starts_with("/prowlarr/") {
                rot_req = rot_req.header("x-api-key", "rotated-tok-2");
            } else {
                rot_req = rot_req.header("authorization", "Bearer rotated-tok-2");
            }
            if body.is_some() {
                rot_req = rot_req.header("content-type", "application/json");
            }
            let rot_resp = app
                .clone()
                .oneshot(
                    rot_req
                        .body(
                            body.as_ref()
                                .map(|v| Body::from(v.to_string()))
                                .unwrap_or_else(Body::empty),
                        )
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(
                rot_resp.status().is_success(),
                "rotated token must succeed for {method} {uri}, got {}",
                rot_resp.status()
            );
        }
    }

    #[test]
    fn web_p0_03_prowlarr_notification_scrubs_secrets() {
        let scrubbed = redact_prowlarr_notification_channel(json!({
            "id": "ch-1",
            "name": "Discord",
            "kind": "discord",
            "target": "https://discord.com/api/webhooks/12345/SECRET_TOKEN_XYZ",
            "vault_secret_key": "notif.channel.ch-1.target",
            "config_json": { "bot_token": "BOT_SECRET_999", "channel": "alerts" },
            "last_error": "POST https://api.example.com/hook?token=ERR_SECRET failed"
        }));
        let text = scrubbed.to_string();
        assert!(
            !text.contains("SECRET_TOKEN_XYZ"),
            "webhook token leaked: {text}"
        );
        assert!(
            !text.contains("BOT_SECRET_999"),
            "config_json secret leaked: {text}"
        );
        assert!(
            !text.contains("ERR_SECRET"),
            "last_error secret leaked: {text}"
        );
        assert!(
            scrubbed.get("vault_secret_key").is_none(),
            "vault_secret_key leaked: {text}"
        );
        assert_eq!(scrubbed["config_json"]["channel"], "alerts");
    }

    #[tokio::test]
    async fn web_p0_04_prowlarr_torznab_proxy_lives_under_torznab_router_and_honors_flag() {
        let ctrl = Arc::new(MockProwlarrControl::default());
        let prowlarr_only = prowlarr_router().with_state(WebAppState {
            cfg: monarr_core::config::WebConfig {
                enable_torznab_proxy: true,
                auth_token: Some(SecretString::new("admin-tok")),
                torznab_api_key: Some(SecretString::new("tz-tok")),
                ..Default::default()
            },
            control: Arc::clone(&ctrl) as Arc<dyn monarr_kernel::ControlPlane>,
            mcp: None,
            events: crate::EventBus::default(),
        });
        let r_missing = prowlarr_only
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/all/api?t=caps&apikey=tz-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_missing.status(), StatusCode::NOT_FOUND);

        let tz_disabled = torznab_router().with_state(WebAppState {
            cfg: monarr_core::config::WebConfig {
                enable_torznab_proxy: false,
                auth_token: Some(SecretString::new("admin-tok")),
                torznab_api_key: Some(SecretString::new("tz-tok")),
                ..Default::default()
            },
            control: Arc::clone(&ctrl) as Arc<dyn monarr_kernel::ControlPlane>,
            mcp: None,
            events: crate::EventBus::default(),
        });
        let r_dis = tz_disabled
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/all/api?t=caps&apikey=admin-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_dis.status(), StatusCode::NOT_FOUND);

        let tz_enabled = torznab_router().with_state(WebAppState {
            cfg: monarr_core::config::WebConfig {
                enable_torznab_proxy: true,
                auth_token: Some(SecretString::new("admin-tok")),
                torznab_api_key: Some(SecretString::new("tz-tok")),
                ..Default::default()
            },
            control: ctrl as Arc<dyn monarr_kernel::ControlPlane>,
            mcp: None,
            events: crate::EventBus::default(),
        });
        let r_wrong = tz_enabled
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/all/api?t=caps&apikey=admin-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_wrong.status(), StatusCode::UNAUTHORIZED);

        let r_ok = tz_enabled
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/all/api?t=caps&apikey=tz-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ok.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn compat_p2_01_health_and_indexer_status_redact_secrets() {
        let ctrl = Arc::new(MockProwlarrControl::default());
        *ctrl.indexers_override.lock().unwrap() = Some(json!({
            "indexers": [{
                "id": "idx-1",
                "name": "SecretIdx",
                "enabled": true,
                "consecutive_failures": 3,
                "circuit_open_until": "2099-01-01T00:00:00Z",
                "last_error": "Authorization: Bearer tok987 https://idx.example/api?apikey=key654 failed"
            }]
        }));
        let app = test_app(ctrl);
        for uri in ["/prowlarr/api/v1/health", "/prowlarr/api/v1/indexerstatus"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-api-key", "test-prowlarr-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = String::from_utf8(
                axum::body::to_bytes(resp.into_body(), 1024 * 64)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(!body.contains("tok987"), "{uri} leaked bearer: {body}");
            assert!(!body.contains("key654"), "{uri} leaked apikey: {body}");
        }
    }
}
