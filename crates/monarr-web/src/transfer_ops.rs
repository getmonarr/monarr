//! Deep qBittorrent Fleet & Transfer Operations REST surface (`/api/v1/qbit/*`,
//! `/api/v1/transfers/*`, additive `/api/v1/bt/{categories,tags}` aliases, and
//! `410 Gone` deprecation handlers for legacy `/api/v1/transfers/bt-*` routes).

use crate::{
    check_auth, json_control_result, json_err, monarr_err_response, parse_optional_json_body,
    WebAppState, WebReadCache,
};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post};
use axum::{Json, Router};
use monarr_core::secret::redact_json_secrets;
use monarr_core::{
    is_valid_qbit_api_key, is_valid_share_limit_action, is_valid_share_limits_mode,
    redact_embedded_urls, validate_qbit_instance_url, validate_safe_qbit_preferences_json,
    MonarrError, QbitBatchTransferAction, QbitCategoryOptions, QbitCategoryWriteMode,
    QbitQueuePriorityAction, QbitSpeedLimitsV2,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Component, Path};
use std::sync::Arc;

pub(crate) const NATIVE_BT_GONE_MESSAGE: &str = "native_bt removed; monarr now integrates qBittorrent exclusively — see https://github.com/getmonarr/monarr-bt";

/// Strict upper bound for raw HMAC-authenticated qBittorrent `AutoRun` webhook bodies (`64 KiB`).
pub(crate) const QBIT_HOOK_MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_TRANSFER_COMMENT_BYTES: usize = 16 * 1024;
const MAX_WEBSEEDS_PER_MUTATION: usize = 128;
const MAX_PEERS_PER_ADD: usize = 256;

pub(crate) fn native_bt_gone_response() -> Response {
    (
        StatusCode::GONE,
        Json(json!({ "error": NATIVE_BT_GONE_MESSAGE })),
    )
        .into_response()
}

pub(crate) async fn api_native_bt_gone(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    native_bt_gone_response()
}

pub fn router() -> Router<WebAppState> {
    Router::new()
        // Batch transfer control & torrent creator
        .route("/api/v1/transfers/batch", post(api_transfers_batch))
        .route(
            "/api/v1/transfers/create-torrent",
            post(api_transfer_create_torrent),
        )
        // Canonical categories & tags + additive /api/v1/bt/* aliases
        .route(
            "/api/v1/transfers/categories",
            get(api_bt_categories_list).post(api_bt_category_upsert),
        )
        .route(
            "/api/v1/transfers/categories/{name}",
            delete(api_bt_category_delete),
        )
        .route(
            "/api/v1/transfers/tags",
            get(api_bt_tags_list).post(api_bt_tags_create),
        )
        .route("/api/v1/transfers/tags/{tag}", delete(api_bt_tag_delete))
        .route(
            "/api/v1/bt/categories",
            get(api_bt_categories_list).post(api_bt_category_upsert),
        )
        .route(
            "/api/v1/bt/categories/{name}",
            delete(api_bt_category_delete),
        )
        .route(
            "/api/v1/bt/tags",
            get(api_bt_tags_list).post(api_bt_tags_create),
        )
        .route("/api/v1/bt/tags/{tag}", delete(api_bt_tag_delete))
        // Legacy native-BT routes -> 410 Gone
        .route("/api/v1/transfers/bt-telemetry", any(api_native_bt_gone))
        .route(
            "/api/v1/transfers/bt-telemetry/windows",
            any(api_native_bt_gone),
        )
        .route("/api/v1/transfers/bt-diagnose", any(api_native_bt_gone))
        .route("/api/v1/transfers/bt-rl", any(api_native_bt_gone))
        .route("/api/v1/transfers/bt-dials", any(api_native_bt_gone))
        .route("/api/v1/transfers/bt-dials/commit", any(api_native_bt_gone))
        .route(
            "/api/v1/transfers/bt-dials/rollback",
            any(api_native_bt_gone),
        )
        .route("/api/v1/transfers/bt-strict-mode", any(api_native_bt_gone))
        .route("/api/v1/transfers/bt-banned-ips", any(api_native_bt_gone))
        .route("/api/v1/bt/queue-prefs", any(api_native_bt_gone))
        // Per-transfer deep qBit operations
        .route("/api/v1/transfers/{hash}/pieces", get(api_transfer_pieces))
        .route(
            "/api/v1/transfers/{hash}/priority",
            post(api_transfer_priority),
        )
        .route("/api/v1/transfers/{hash}/rename", post(api_transfer_rename))
        .route(
            "/api/v1/transfers/{hash}/rename-file",
            post(api_transfer_rename_file),
        )
        .route(
            "/api/v1/transfers/{hash}/rename-folder",
            post(api_transfer_rename_folder),
        )
        .route(
            "/api/v1/transfers/{hash}/webseeds",
            get(api_transfer_webseeds).post(api_transfer_webseeds_mutate),
        )
        .route(
            "/api/v1/transfers/{hash}/comment",
            post(api_transfer_set_comment),
        )
        .route(
            "/api/v1/transfers/{hash}/piece-availability",
            get(api_transfer_piece_availability),
        )
        .route(
            "/api/v1/transfers/{hash}/peers",
            post(api_transfer_add_peers),
        )
        .route("/api/v1/transfers/{hash}/export", get(api_transfer_export))
        .route(
            "/api/v1/transfers/{hash}/file-prio",
            post(api_transfer_file_prio),
        )
        .route(
            "/api/v1/transfers/{hash}/sequential",
            post(api_transfer_sequential),
        )
        .route(
            "/api/v1/transfers/{hash}/first-last",
            post(api_transfer_first_last),
        )
        .route(
            "/api/v1/transfers/{hash}/share-limits",
            post(api_transfer_share_limits),
        )
        .route(
            "/api/v1/transfers/{hash}/reannounce",
            post(api_transfer_reannounce),
        )
        // Deep qBittorrent fleet endpoints
        .route("/api/v1/qbit/instances", get(api_qbit_instances_list))
        .route("/api/v1/qbit/instances/test", post(api_qbit_instance_test))
        .route(
            "/api/v1/qbit/instances/{id}/preferences",
            get(api_qbit_preferences_get).patch(api_qbit_preferences_patch),
        )
        .route("/api/v1/qbit/instances/{id}/logs", get(api_qbit_logs))
        .route(
            "/api/v1/qbit/instances/{id}/verify-paths",
            post(api_qbit_verify_paths),
        )
        .route(
            "/api/v1/qbit/instances/{id}/diagnose",
            get(api_qbit_diagnose),
        )
        .route(
            "/api/v1/qbit/instances/{id}/network-interfaces",
            get(api_qbit_network_interfaces),
        )
        // qBittorrent v5.3.1 tight integration fleet endpoints
        .route("/api/v1/qbit/fleet/ip-audit", get(api_qbit_fleet_ip_audit))
        .route(
            "/api/v1/qbit/instances/{id}/session",
            post(api_qbit_session_control),
        )
        .route(
            "/api/v1/qbit/instances/{id}/speed-limits",
            get(api_qbit_speed_limits_get).put(api_qbit_speed_limits_put),
        )
        .route(
            "/api/v1/qbit/instances/{id}/free-space",
            get(api_qbit_free_space),
        )
        .route(
            "/api/v1/qbit/instances/{id}/rotate-api-key",
            post(api_qbit_rotate_api_key),
        )
        .route(
            "/api/v1/qbit/instances/{id}/db/health",
            get(api_qbit_db_health),
        )
        .route(
            "/api/v1/qbit/instances/{id}/db/backup",
            post(api_qbit_db_backup),
        )
        .route(
            "/api/v1/qbit/instances/{id}/db/compact",
            post(api_qbit_db_compact),
        )
        .route(
            "/api/v1/qbit/instances/{id}/managed",
            get(api_qbit_managed_status).post(api_qbit_managed_action),
        )
        .route(
            "/api/v1/qbit/instances/{id}/hook",
            post(api_qbit_hook).layer(DefaultBodyLimit::max(QBIT_HOOK_MAX_BODY_BYTES)),
        )
        .route(
            "/api/v1/qbit/instances/{id}/tuner",
            get(api_qbit_tuner_status).post(api_qbit_tuner_control),
        )
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct InstanceQuery {
    pub(crate) instance_id: Option<String>,
}

fn clean_opt_str(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

pub(crate) fn validate_safe_rel_or_abs_path(
    raw: &str,
    field: &str,
) -> std::result::Result<String, Response> {
    if raw.contains('\0') {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' contains forbidden NUL byte"),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("missing '{field}'"),
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' contains forbidden control characters"),
        ));
    }
    for comp in Path::new(trimmed).components() {
        if matches!(comp, Component::ParentDir) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' cannot contain '..' traversal segments"),
            ));
        }
    }
    Ok(trimmed.to_string())
}

async fn api_transfers_batch(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "batch request must be a JSON object",
        );
    };
    let hashes: Vec<String> = obj
        .get("hashes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if hashes.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing or empty 'hashes' array for batch transfer control",
        );
    }
    let instance_id =
        clean_opt_str(obj.get("instance_id").and_then(Value::as_str)).map(ToOwned::to_owned);
    let explicit_dry_run = match obj.get("dry_run") {
        None => None,
        Some(v) => match v.as_bool() {
            Some(b) => Some(b),
            None => {
                return json_err(StatusCode::BAD_REQUEST, "'dry_run' must be a boolean");
            }
        },
    };

    let action_val = match obj.get("action") {
        Some(v) if v.is_object() => v.clone(),
        Some(v) if v.is_string() => body.clone(),
        _ => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "missing 'action' in batch transfer request",
            );
        }
    };
    let parsed_action: QbitBatchTransferAction = match serde_json::from_value(action_val) {
        Ok(a) => a,
        Err(e) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid batch transfer 'action': {e}"),
            );
        }
    };
    let dry_run = explicit_dry_run.unwrap_or(matches!(
        parsed_action,
        QbitBatchTransferAction::Remove { .. }
    ));
    match parsed_action {
        QbitBatchTransferAction::SetLocation { ref location } => {
            if let Err(resp) = validate_safe_rel_or_abs_path(location, "location") {
                return resp;
            }
        }
        QbitBatchTransferAction::SetShareLimits {
            ref share_limits_mode,
            ref share_limit_action,
            ratio_limit,
            ..
        } => {
            if let Some(r) = ratio_limit {
                if !r.is_finite() {
                    return json_err(
                        StatusCode::BAD_REQUEST,
                        "'ratio_limit' must be a finite number",
                    );
                }
            }
            if let Some(mode) = share_limits_mode.as_deref() {
                if !is_valid_share_limits_mode(mode) {
                    return json_err(
                        StatusCode::BAD_REQUEST,
                        format!(
                            "invalid 'share_limits_mode' '{mode}'; expected Default, MatchAny, or MatchAll"
                        ),
                    );
                }
            }
            if let Some(act) = share_limit_action.as_deref() {
                if !is_valid_share_limit_action(act) {
                    return json_err(
                        StatusCode::BAD_REQUEST,
                        format!(
                            "invalid 'share_limit_action' '{act}'; expected Default, Stop, or EnableSuperSeeding"
                        ),
                    );
                }
                if act.eq_ignore_ascii_case("Remove")
                    || act.eq_ignore_ascii_case("RemoveWithContent")
                {
                    return json_err(
                        StatusCode::FORBIDDEN,
                        "share_limit_action 'Remove' and 'RemoveWithContent' are blocked on HTTP transfer endpoints; use Stop or Guardian-reviewed removal",
                    );
                }
            }
        }
        _ => {}
    }

    let review_digest = match obj.get("review_digest") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(_) => {
            return json_err(StatusCode::BAD_REQUEST, "'review_digest' must be a string");
        }
    };
    let policy_digest = match obj.get("policy_digest") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(_) => {
            return json_err(StatusCode::BAD_REQUEST, "'policy_digest' must be a string");
        }
    };
    let attempt = obj.get("attempt").cloned().filter(|v| !v.is_null());
    let principal = crate::handlers_transfers::derive_web_principal(&st.cfg, &headers);

    let normalized = json!({
        "hashes": hashes,
        "instance_id": instance_id,
        "action": parsed_action,
        "dry_run": dry_run,
        "principal": principal,
        "review_digest": review_digest,
        "policy_digest": policy_digest,
        "attempt": attempt,
    });
    match st.control.transfer_batch_control(normalized).await {
        Ok(v) => {
            if !dry_run {
                cache.invalidate_guardian_and_transfers().await;
            }
            Json(v).into_response()
        }
        Err(ref e) => crate::handlers_transfers::review_conflict_or_err(e),
    }
}

async fn api_bt_categories_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<InstanceQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st
        .control
        .bt_list_categories(clean_opt_str(q.instance_id.as_deref()))
        .await
    {
        Ok(Value::Array(arr)) => Json(json!({ "categories": arr })).into_response(),
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

#[derive(Debug, Deserialize)]
struct UpsertCategoryReq {
    instance_id: Option<String>,
    name: String,
    #[serde(default)]
    write_mode: QbitCategoryWriteMode,
    expected_current: Option<monarr_core::QbitCategory>,
    #[serde(default)]
    save_path: String,
    download_path: Option<String>,
    download_path_enabled: Option<bool>,
    ratio_limit: Option<f64>,
    #[serde(alias = "seeding_time_limit_mins")]
    seeding_time_limit: Option<i64>,
    #[serde(alias = "inactive_seeding_time_limit_mins")]
    inactive_seeding_time_limit: Option<i64>,
    share_limits_mode: Option<String>,
    share_limit_action: Option<String>,
}

async fn api_bt_category_upsert(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<InstanceQuery>,
    Json(body): Json<UpsertCategoryReq>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let name = body.name.trim();
    if name.is_empty() || name.chars().any(|c| c.is_control()) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing or invalid category 'name'",
        );
    }
    if let Some(expected) = &body.expected_current {
        if body.write_mode != QbitCategoryWriteMode::Edit || expected.name != name {
            return json_err(
                StatusCode::BAD_REQUEST,
                "The original category must match the category being edited.",
            );
        }
    }
    let save_path = body.save_path.trim();
    if !save_path.is_empty() {
        if let Err(resp) = validate_safe_rel_or_abs_path(save_path, "save_path") {
            return resp;
        }
    }
    let download_path = match body.download_path.as_deref().map(str::trim) {
        Some(dp) if !dp.is_empty() => match validate_safe_rel_or_abs_path(dp, "download_path") {
            Ok(clean) => Some(clean),
            Err(resp) => return resp,
        },
        _ => None,
    };
    if let Some(r) = body.ratio_limit {
        if !r.is_finite() {
            return json_err(
                StatusCode::BAD_REQUEST,
                "'ratio_limit' must be a finite number",
            );
        }
    }
    let share_limits_mode = match clean_opt_str(body.share_limits_mode.as_deref()) {
        Some(m) if is_valid_share_limits_mode(m) => Some(m.to_string()),
        Some(m) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "invalid 'share_limits_mode' '{m}'; expected Default, MatchAny, or MatchAll"
                ),
            );
        }
        None => None,
    };
    let share_limit_action = match clean_opt_str(body.share_limit_action.as_deref()) {
        Some(a)
            if a.eq_ignore_ascii_case("Remove") || a.eq_ignore_ascii_case("RemoveWithContent") =>
        {
            return json_err(
                StatusCode::FORBIDDEN,
                "share_limit_action 'Remove' and 'RemoveWithContent' are blocked on HTTP transfer endpoints; use Stop or Guardian-reviewed removal",
            );
        }
        Some(a) if is_valid_share_limit_action(a) => Some(a.to_string()),
        Some(a) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "invalid 'share_limit_action' '{a}'; expected Default, Stop, or EnableSuperSeeding"
                ),
            );
        }
        None => None,
    };
    let instance_id = clean_opt_str(body.instance_id.as_deref())
        .or_else(|| clean_opt_str(q.instance_id.as_deref()));
    let has_extended_opts = body.write_mode != QbitCategoryWriteMode::Upsert
        || body.download_path_enabled.is_some()
        || body.ratio_limit.is_some()
        || body.seeding_time_limit.is_some()
        || body.inactive_seeding_time_limit.is_some()
        || share_limits_mode.is_some()
        || share_limit_action.is_some();
    let res = if has_extended_opts {
        let opts = QbitCategoryOptions {
            write_mode: body.write_mode,
            expected_current: body.expected_current,
            save_path: save_path.to_string(),
            download_path,
            download_path_enabled: body.download_path_enabled,
            ratio_limit: body.ratio_limit,
            seeding_time_limit: body.seeding_time_limit,
            inactive_seeding_time_limit: body.inactive_seeding_time_limit,
            share_limits_mode,
            share_limit_action,
        };
        st.control
            .bt_upsert_category_with_options(instance_id, name, opts)
            .await
    } else {
        st.control
            .bt_upsert_category(instance_id, name, save_path, download_path.as_deref())
            .await
    };
    match res {
        Err(MonarrError::Policy(message)) if message == QbitCategoryOptions::EDIT_CONFLICT => {
            cache.invalidate_transfers().await;
            json_err(StatusCode::CONFLICT, message)
        }
        Err(MonarrError::Transfer { backend, message })
            if backend == "qbittorrent"
                && body.write_mode != QbitCategoryWriteMode::Upsert
                && message.contains("HTTP 409") =>
        {
            cache.invalidate_transfers().await;
            json_err(
                StatusCode::CONFLICT,
                if body.write_mode == QbitCategoryWriteMode::Create {
                    "The category already exists. Refresh the list and choose Edit."
                } else {
                    "The category could not be edited. Refresh the list to check whether it still exists."
                },
            )
        }
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_bt_category_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<InstanceQuery>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st
        .control
        .bt_remove_categories(clean_opt_str(q.instance_id.as_deref()), vec![name])
        .await
    {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_bt_tags_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<InstanceQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st
        .control
        .bt_list_tags(clean_opt_str(q.instance_id.as_deref()))
        .await
    {
        Ok(Value::Array(arr)) => Json(json!({ "tags": arr })).into_response(),
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_bt_tags_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<InstanceQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let tags: Vec<String> = if let Some(arr) = body.get("tags").and_then(Value::as_array) {
        arr.iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else if let Some(s) = body
        .get("tags")
        .or_else(|| body.get("tag"))
        .or_else(|| body.get("name"))
        .and_then(Value::as_str)
    {
        s.split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect()
    } else {
        Vec::new()
    };
    if tags.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'tags'");
    }
    let instance_id = clean_opt_str(body.get("instance_id").and_then(Value::as_str))
        .or_else(|| clean_opt_str(q.instance_id.as_deref()));
    match st.control.bt_create_tags(instance_id, tags).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_bt_tag_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<InstanceQuery>,
    AxumPath(tag): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st
        .control
        .bt_delete_tags(clean_opt_str(q.instance_id.as_deref()), vec![tag])
        .await
    {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_pieces(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.bt_piece_states(&id).await {
        Ok(Value::Array(arr)) => Json(json!({ "states": arr })).into_response(),
        Ok(Value::Object(mut obj)) => {
            if !obj.contains_key("states") {
                if let Some(pieces) = obj.get("pieces").cloned() {
                    obj.insert("states".to_string(), pieces);
                }
            }
            Json(Value::Object(obj)).into_response()
        }
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_rename(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_control()))
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'name'");
    };
    match st.control.transfer_rename(&id, name).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_rename_file(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let old_path = match validate_safe_rel_or_abs_path(
        body.get("old_path").and_then(Value::as_str).unwrap_or(""),
        "old_path",
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let new_path = match validate_safe_rel_or_abs_path(
        body.get("new_path").and_then(Value::as_str).unwrap_or(""),
        "new_path",
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match st.control.bt_rename_file(&id, &old_path, &new_path).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_rename_folder(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let old_path = match validate_safe_rel_or_abs_path(
        body.get("old_path").and_then(Value::as_str).unwrap_or(""),
        "old_path",
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let new_path = match validate_safe_rel_or_abs_path(
        body.get("new_path").and_then(Value::as_str).unwrap_or(""),
        "new_path",
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match st.control.bt_rename_folder(&id, &old_path, &new_path).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_webseeds(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.transfer_webseeds(&id).await {
        Ok(mut v) => {
            redact_json_secrets(&mut v);
            match v {
                Value::Array(arr) => Json(json!({ "webseeds": arr })).into_response(),
                other => Json(other).into_response(),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_export(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let safe_name: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect();
    let filename = if safe_name.is_empty() {
        "transfer.torrent".to_string()
    } else {
        format!("{safe_name}.torrent")
    };
    match st.control.bt_export_torrent(&id).await {
        Ok(bytes) => {
            let mut resp = (StatusCode::OK, bytes).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/x-bittorrent"),
            );
            if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
                resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
            }
            resp
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_file_prio(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let indices: Option<Vec<usize>> = body
        .get("file_indices")
        .or_else(|| body.get("file_ids"))
        .or_else(|| body.get("indices"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .map(|v| v.as_u64().and_then(|n| usize::try_from(n).ok()))
                .collect()
        });
    let Some(indices) = indices.filter(|v| !v.is_empty()) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "file_indices must be a non-empty array of file index numbers",
        );
    };
    let prio = match body
        .get("priority")
        .filter(|v| !v.is_null())
        .map(Value::as_u64)
    {
        // An omitted priority has always meant "normal" here.
        None => 1u8,
        Some(Some(p @ (0 | 1 | 6 | 7))) => p as u8,
        Some(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "priority must be 0 (skip), 1 (normal), 6 (high) or 7 (maximal)",
            )
        }
    };
    match st.control.bt_set_file_priority(&id, indices, prio).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_sequential(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.bt_toggle_sequential(&id).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_first_last(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.bt_toggle_first_last(&id).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_share_limits(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    // -1 is "no limit" and -2 "use the global limit"; no other negative value means anything.
    let ratio_field = body.get("ratio_limit").filter(|v| !v.is_null());
    let ratio_limit = ratio_field
        .and_then(Value::as_f64)
        .filter(|r| *r >= 0.0 || *r == -1.0 || *r == -2.0);
    let time_field = body
        .get("seeding_time_limit_mins")
        .or_else(|| body.get("seed_time_mins"))
        .filter(|v| !v.is_null());
    let seed_time_mins = time_field.and_then(Value::as_i64).filter(|m| *m >= -2);
    if ratio_field.is_some() != ratio_limit.is_some()
        || time_field.is_some() != seed_time_mins.is_some()
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "ratio_limit and seeding_time_limit_mins must be numbers: 0 or more, -1 (no limit) or -2 (global limit)",
        );
    }
    if ratio_limit.is_none() && seed_time_mins.is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "ratio_limit or seeding_time_limit_mins is required",
        );
    }
    match st
        .control
        .bt_set_share_limits(&id, ratio_limit, seed_time_mins)
        .await
    {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_reannounce(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.bt_reannounce(&id).await)
}

async fn api_transfer_priority(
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
    let raw_op = payload
        .get("op")
        .or_else(|| payload.get("queue_op"))
        .and_then(Value::as_str)
        .unwrap_or("increase");
    let parsed = match QbitQueuePriorityAction::parse(raw_op) {
        Ok(a) => a,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    match st.control.bt_set_queue_priority(&id, parsed.as_str()).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(MonarrError::Parse(msg)) => json_err(StatusCode::BAD_REQUEST, msg),
        Err(e) => monarr_err_response(&e),
    }
}

// -----------------------------------------------------------------------------
// Deep qBittorrent Fleet Endpoints (`/api/v1/qbit/instances*`)
// -----------------------------------------------------------------------------

async fn api_qbit_instances_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.qbit_instances_list().await {
        Ok(mut v) => {
            redact_json_secrets(&mut v);
            match v {
                Value::Array(arr) => Json(json!({ "instances": arr })).into_response(),
                other => Json(other).into_response(),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_instance_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(raw_url) = body.get("url").and_then(Value::as_str) {
        if let Err(e) = validate_qbit_instance_url(raw_url) {
            return json_err(StatusCode::BAD_REQUEST, e.to_string());
        }
    }
    match st.control.qbit_instance_test(body).await {
        Ok(mut v) => {
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_preferences_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.qbit_instance_preferences_get(&id).await {
        Ok(mut v) => {
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_preferences_patch(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "preferences patch payload must be a JSON object",
        );
    };
    let dry_run = match obj.get("dry_run") {
        None => true,
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => {
                return json_err(StatusCode::BAD_REQUEST, "'dry_run' must be a boolean");
            }
        },
    };
    let raw_patch = if let Some(inner) = obj.get("patch") {
        inner.clone()
    } else {
        let mut cloned = obj.clone();
        cloned.remove("dry_run");
        cloned.remove("expected_current");
        Value::Object(cloned)
    };
    let validated = match validate_safe_qbit_preferences_json(&raw_patch) {
        Ok(p) => p,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let validated_json = match serde_json::to_value(&validated) {
        Ok(v) => v,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let mut payload = json!({
        "patch": validated_json,
        "dry_run": dry_run,
    });
    if let Some(expected) = obj.get("expected_current") {
        if !expected.is_object() {
            return json_err(
                StatusCode::BAD_REQUEST,
                "expected_current must be an object",
            );
        }
        payload["expected_current"] = expected.clone();
    }
    match st
        .control
        .qbit_instance_preferences_patch(&id, payload)
        .await
    {
        Ok(mut v) => {
            if !dry_run {
                cache.invalidate_transfers().await;
            }
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

#[derive(Debug, Default, Deserialize)]
struct QbitLogsQuery {
    kind: Option<String>,
    last_known_id: Option<i64>,
    limit: Option<usize>,
}

async fn api_qbit_logs(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<QbitLogsQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = q
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("main")
        .to_ascii_lowercase();
    if !matches!(kind.as_str(), "main" | "peers") {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid log kind '{kind}'; expected 'main' or 'peers'"),
        );
    }
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    match st
        .control
        .qbit_instance_logs(&id, &kind, q.last_known_id, limit)
        .await
    {
        Ok(mut v) => {
            redact_json_secrets(&mut v);
            match v {
                Value::Array(arr) => Json(json!({ "entries": arr })).into_response(),
                other => Json(other).into_response(),
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_verify_paths(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.qbit_instance_verify_paths(&id).await)
}

async fn api_qbit_diagnose(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.qbit_instance_diagnose(&id).await {
        Ok(mut v) => {
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_network_interfaces(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.qbit_instance_network_interfaces(&id).await {
        Ok(Value::Array(arr)) => Json(json!({ "interfaces": arr })).into_response(),
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

/// Scrub any raw `qbt_<28 alphanum>` API keys embedded in a string.
fn scrub_qbit_api_key_tokens(raw: &str) -> String {
    let bytes = raw.as_bytes();
    if bytes.len() < 32 {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i..].starts_with("qbt_") && i + 32 <= raw.len() {
            if let Some(candidate) = raw.get(i..i + 32) {
                if is_valid_qbit_api_key(candidate) {
                    out.push_str("[REDACTED]");
                    i += 32;
                    continue;
                }
            }
        }
        let Some(ch) = raw[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Defense-in-depth removal of raw API key / hook secret fields and `qbt_*` tokens
/// before returning qBittorrent management or key-rotation payloads to HTTP clients.
pub(crate) fn strip_qbit_sensitive_fields(value: &mut Value) {
    fn walk(v: &mut Value) {
        match v {
            Value::Object(map) => {
                map.retain(|k, val| {
                    let lk = k.to_ascii_lowercase();
                    if lk == "vault_key" {
                        return val.as_str().is_none_or(|s| !s.trim().starts_with("qbt_"));
                    }
                    !matches!(
                        lk.as_str(),
                        "api_key"
                            | "apikey"
                            | "raw_api_key"
                            | "raw_key"
                            | "new_api_key"
                            | "old_api_key"
                            | "previous_api_key"
                            | "key"
                            | "secret"
                            | "hook_secret"
                            | "password"
                            | "new_password"
                            | "token"
                            | "auth_token"
                            | "bearer_token"
                    )
                });
                for val in map.values_mut() {
                    walk(val);
                }
            }
            Value::Array(items) => {
                for item in items.iter_mut() {
                    walk(item);
                }
            }
            Value::String(s) if s.contains("qbt_") => {
                *s = scrub_qbit_api_key_tokens(s);
            }
            _ => {}
        }
    }
    walk(value);
    redact_json_secrets(value);
}

fn validate_http_url_field(raw: &str, field: &str) -> std::result::Result<String, Response> {
    if raw.contains('\0') {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' contains forbidden NUL byte"),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' must be a valid http:// or https:// URL"),
        ));
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' is not a valid URL"),
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("'{field}' must use http:// or https:// with a host"),
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_optional_path_field(
    obj: &serde_json::Map<String, Value>,
    field: &str,
) -> std::result::Result<(), Response> {
    if let Some(val) = obj.get(field) {
        if val.is_null() {
            return Ok(());
        }
        let Some(raw) = val.as_str() else {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' must be a string path"),
            ));
        };
        if !raw.trim().is_empty() {
            validate_safe_rel_or_abs_path(raw, field)?;
        }
    }
    Ok(())
}

async fn api_qbit_session_control(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(action.as_str(), "pause" | "resume") {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid or missing 'action'; expected 'pause' or 'resume'",
        );
    }
    match st.control.qbit_session_control(&id, &action).await {
        Ok(mut v) => {
            cache.invalidate_transfers().await;
            cache.invalidate_status().await;
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_speed_limits_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.qbit_speed_limits_v2(&id, None).await)
}

#[derive(Deserialize)]
struct SpeedLimitsUpdate {
    #[serde(flatten)]
    limits: QbitSpeedLimitsV2,
    #[serde(default)]
    expected_current: Option<QbitSpeedLimitsV2>,
}

async fn api_qbit_speed_limits_put(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(SpeedLimitsUpdate {
        limits,
        expected_current,
    }): Json<SpeedLimitsUpdate>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if limits.dl_limit < 0
        || limits.up_limit < 0
        || limits.alt_dl_limit < 0
        || limits.alt_up_limit < 0
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "speed limits must be non-negative integers (use 0 for unlimited)",
        );
    }
    let mut payload = match serde_json::to_value(limits) {
        Ok(v) => v,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    // The runtime compares these values under its per-client preference lock.
    // Existing clients may still submit the original four-field request.
    if let Some(expected) = expected_current {
        payload["expected_current"] = serde_json::json!(expected);
    }
    match st.control.qbit_speed_limits_v2(&id, Some(payload)).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            cache.invalidate_status().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

#[derive(Debug, Default, Deserialize)]
struct FreeSpaceQuery {
    path: Option<String>,
}

async fn api_qbit_free_space(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<FreeSpaceQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let path = match validate_safe_rel_or_abs_path(q.path.as_deref().unwrap_or(""), "path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    json_control_result(st.control.qbit_free_space_at_path(&id, &path).await)
}

async fn api_qbit_rotate_api_key(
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
    let dry_run = match payload.get("dry_run") {
        None => true,
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => {
                return json_err(StatusCode::BAD_REQUEST, "'dry_run' must be a boolean");
            }
        },
    };
    if dry_run {
        return Json(json!({
            "instance_id": id,
            "dry_run": true,
            "rotated": false,
            "vault_key": format!("clients.qbittorrent.{id}.api_key"),
            "message": "Dry run only: re-submit with dry_run=false to rotate the qBittorrent API key into the write-only AES-256-GCM Vault."
        }))
        .into_response();
    }
    match st.control.qbit_rotate_api_key(&id).await {
        Ok(mut v) => {
            strip_qbit_sensitive_fields(&mut v);
            cache.invalidate_transfers().await;
            cache.invalidate_status().await;
            Json(v).into_response()
        }
        Err(e) => {
            let safe = scrub_qbit_api_key_tokens(&redact_embedded_urls(&e.to_string()));
            json_err(crate::err_status(&e), safe)
        }
    }
}

async fn api_qbit_fleet_ip_audit(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.qbit_fleet_ip_audit().await {
        Ok(mut v) => {
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_db_health(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.qbit_db_health(&id).await {
        Ok(mut v) => {
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_db_backup(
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
    if let Some(obj) = payload.as_object() {
        for field in ["output_path", "dest_path", "backup_dir"] {
            if let Err(resp) = validate_optional_path_field(obj, field) {
                return resp;
            }
        }
    }
    match st.control.qbit_db_backup(&id, payload).await {
        Ok(mut v) => {
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_db_compact(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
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
    let dry_run = payload
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("dry_run".to_string(), json!(dry_run));
    } else {
        payload = json!({ "dry_run": dry_run });
    }
    match st.control.qbit_db_compact(&id, payload).await {
        Ok(mut v) => {
            if !dry_run {
                cache.invalidate_transfers().await;
                cache.invalidate_status().await;
            }
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_managed_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.qbit_managed_status(&id).await {
        Ok(mut v) => {
            strip_qbit_sensitive_fields(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_managed_action(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "managed action payload must be a JSON object",
        );
    };
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(
        action.as_str(),
        "init_config" | "install" | "start" | "stop" | "check_upgrade" | "upgrade" | "rollback"
    ) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid or missing 'action'; expected init_config, install, start, stop, check_upgrade, upgrade, or rollback",
        );
    }
    for field in ["profile_dir", "binary_path", "hook_secret_path"] {
        if let Err(resp) = validate_optional_path_field(obj, field) {
            return resp;
        }
    }
    for field in ["target_version", "lt_series"] {
        if let Some(s) = obj.get(field).and_then(Value::as_str) {
            if s.chars().any(|c| c.is_control()) || s.contains('\0') {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("'{field}' contains forbidden control characters"),
                );
            }
        }
    }
    let dry_run = match obj.get("dry_run") {
        None => true,
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => {
                return json_err(StatusCode::BAD_REQUEST, "'dry_run' must be a boolean");
            }
        },
    };
    let mut body = body;
    if let Some(m) = body.as_object_mut() {
        m.entry("dry_run".to_string()).or_insert(Value::Bool(true));
    }
    match st.control.qbit_managed_action(&id, body).await {
        Ok(mut v) => {
            if !dry_run && action != "check_upgrade" {
                cache.invalidate_transfers().await;
                cache.invalidate_status().await;
            }
            strip_qbit_sensitive_fields(&mut v);
            Json(v).into_response()
        }
        Err(e) => {
            let safe = scrub_qbit_api_key_tokens(&redact_embedded_urls(&e.to_string()));
            json_err(crate::err_status(&e), safe)
        }
    }
}

/// HMAC-authenticated completion webhook pushed by `monarr qbit-hook` (via qBittorrent `AutoRun`).
///
/// Exempt from Bearer/session middleware ONLY because it authenticates directly via
/// `X-Monarr-Timestamp` + `X-Monarr-Signature: sha256=<64 hex>` over exact raw body bytes
/// (`<= 64 KiB`), ignoring session cookies and LAN bypass headers. Fails closed with `401`.
async fn api_qbit_hook(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if body.len() > QBIT_HOOK_MAX_BODY_BYTES {
        return json_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("qbit hook body exceeds {QBIT_HOOK_MAX_BODY_BYTES} byte limit"),
        );
    }
    let Some(timestamp) = headers
        .get("x-monarr-timestamp")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.parse::<i64>().is_ok())
    else {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "missing or invalid X-Monarr-Timestamp header",
        );
    };
    let Some(signature) = headers
        .get("x-monarr-signature")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| {
            s.strip_prefix("sha256=")
                .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        })
    else {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "missing or invalid X-Monarr-Signature header",
        );
    };
    match st
        .control
        .qbit_hook_ingest(&id, timestamp, signature, body.as_ref())
        .await
    {
        Ok(mut v) => {
            cache.invalidate_transfers().await;
            cache.invalidate_status().await;
            strip_qbit_sensitive_fields(&mut v);
            Json(v).into_response()
        }
        Err(MonarrError::Policy(msg)) | Err(MonarrError::Config(msg)) => json_err(
            StatusCode::UNAUTHORIZED,
            scrub_qbit_api_key_tokens(&redact_embedded_urls(&msg)),
        ),
        Err(MonarrError::Io(_)) => json_err(
            StatusCode::UNAUTHORIZED,
            "qbit hook authentication unavailable",
        ),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_tuner_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.qbit_tuner_status(&id).await {
        Ok(mut v) => {
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_qbit_tuner_control(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "tuner control payload must be a JSON object",
        );
    };
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(
        action.as_str(),
        "enable" | "disable" | "set_dry_run" | "step" | "apply" | "rollback" | "abandon"
    ) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid or missing 'action'; expected enable, disable, set_dry_run, step, apply, rollback or abandon",
        );
    }
    if let Some(dr) = obj.get("dry_run") {
        if !dr.is_null() && !dr.is_boolean() {
            return json_err(StatusCode::BAD_REQUEST, "'dry_run' must be a boolean");
        }
    }
    let preview_only = matches!(action.as_str(), "apply" | "step" | "rollback" | "abandon")
        && obj.get("dry_run").and_then(Value::as_bool) == Some(true);
    match st.control.qbit_tuner_control(&id, body).await {
        Ok(mut v) => {
            if !preview_only {
                cache.invalidate_transfers().await;
                cache.invalidate_status().await;
            }
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_set_comment(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Query(q): Query<InstanceQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(comment) = body.get("comment").and_then(Value::as_str) else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'comment' string");
    };
    if comment.contains('\0') {
        return json_err(
            StatusCode::BAD_REQUEST,
            "'comment' contains forbidden NUL byte",
        );
    }
    if comment.len() > MAX_TRANSFER_COMMENT_BYTES {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'comment' exceeds {MAX_TRANSFER_COMMENT_BYTES} byte limit"),
        );
    }
    let instance_id = clean_opt_str(body.get("instance_id").and_then(Value::as_str))
        .or_else(|| clean_opt_str(q.instance_id.as_deref()));
    let hashes = [hash];
    match st
        .control
        .transfer_set_comment(&hashes, comment, instance_id)
        .await
    {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_piece_availability(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.transfer_piece_availability(&hash).await {
        Ok(Value::Array(arr)) => Json(json!({ "availability": arr })).into_response(),
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_webseeds_mutate(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "webseeds mutation payload must be a JSON object",
        );
    };
    let parse_url_list = |field: &str| -> std::result::Result<Vec<String>, Response> {
        let Some(val) = obj.get(field) else {
            return Ok(Vec::new());
        };
        if val.is_null() {
            return Ok(Vec::new());
        }
        let Some(arr) = val.as_array() else {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' must be an array of URLs"),
            ));
        };
        if arr.len() > MAX_WEBSEEDS_PER_MUTATION {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' exceeds maximum of {MAX_WEBSEEDS_PER_MUTATION} URLs"),
            ));
        }
        let mut out = Vec::with_capacity(arr.len());
        for entry in arr {
            let Some(raw) = entry.as_str() else {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("every element in '{field}' must be a URL string"),
                ));
            };
            out.push(validate_http_url_field(raw, field)?);
        }
        Ok(out)
    };
    let add = match parse_url_list("add") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let remove = match parse_url_list("remove") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let edit = match obj.get("edit") {
        None | Some(Value::Null) => None,
        Some(Value::Object(eobj)) => {
            let orig_raw = eobj.get("orig").and_then(Value::as_str).unwrap_or("");
            let new_raw = eobj.get("new").and_then(Value::as_str).unwrap_or("");
            let orig = match validate_http_url_field(orig_raw, "edit.orig") {
                Ok(u) => u,
                Err(resp) => return resp,
            };
            let new_url = match validate_http_url_field(new_raw, "edit.new") {
                Ok(u) => u,
                Err(resp) => return resp,
            };
            Some(json!({ "orig": orig, "new": new_url }))
        }
        Some(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "'edit' must be an object with 'orig' and 'new' URLs",
            );
        }
    };
    if add.is_empty() && remove.is_empty() && edit.is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "webseeds mutation requires at least one of 'add', 'remove', or 'edit'",
        );
    }
    let normalized = json!({
        "add": add,
        "remove": remove,
        "edit": edit,
    });
    match st.control.transfer_webseeds_mutate(&hash, normalized).await {
        Ok(mut v) => {
            cache.invalidate_transfers().await;
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_add_peers(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Query(q): Query<InstanceQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(arr) = body.get("peers").and_then(Value::as_array) else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'peers' array");
    };
    if arr.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "'peers' array cannot be empty");
    }
    if arr.len() > MAX_PEERS_PER_ADD {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'peers' exceeds maximum of {MAX_PEERS_PER_ADD} entries per request"),
        );
    }
    let mut peers = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(raw) = entry.as_str() else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "every entry in 'peers' must be a 'host:port' string",
            );
        };
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || !trimmed.contains(':')
            || trimmed.contains('\0')
            || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid peer endpoint '{trimmed}'; expected 'ip:port' or '[ipv6]:port'"),
            );
        }
        peers.push(trimmed.to_string());
    }
    let instance_id = clean_opt_str(body.get("instance_id").and_then(Value::as_str))
        .or_else(|| clean_opt_str(q.instance_id.as_deref()));
    let hashes = [hash];
    match st
        .control
        .transfer_add_peers(&hashes, &peers, instance_id)
        .await
    {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn api_transfer_create_torrent(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "create-torrent payload must be a JSON object",
        );
    };
    if let Some(mode_raw) = obj.get("mode").and_then(Value::as_str) {
        let mode = mode_raw.trim().to_ascii_lowercase();
        if !matches!(mode.as_str(), "local" | "remote") {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid 'mode' '{mode_raw}'; expected 'local' or 'remote'"),
            );
        }
    }
    if let Err(resp) = validate_safe_rel_or_abs_path(
        obj.get("source_path").and_then(Value::as_str).unwrap_or(""),
        "source_path",
    ) {
        return resp;
    }
    for field in ["output_path", "torrent_file_path"] {
        if let Err(resp) = validate_optional_path_field(obj, field) {
            return resp;
        }
    }
    if let Some(fmt_raw) = obj.get("format").and_then(Value::as_str) {
        let fmt = fmt_raw.trim().to_ascii_lowercase();
        if !matches!(fmt.as_str(), "v1" | "v2" | "hybrid") {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid 'format' '{fmt_raw}'; expected 'v1', 'v2', or 'hybrid'"),
            );
        }
    }
    match st.control.torrent_create(body).await {
        Ok(mut v) => {
            redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_router;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use monarr_core::config::WebConfig;
    use monarr_core::{
        AddTransferRequest, EventBus, ModuleDescriptor, ModuleId, ModuleState, Result,
        SecretString, TransferBackendKind, TransferContentLayout, TransferInfo, TransferState,
    };
    use monarr_kernel::ControlPlane;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;
    use tower::ServiceExt as _;

    type RecordedHookCall = (String, String, String, Vec<u8>);

    #[derive(Default)]
    struct DeepQbitWebControl {
        list_calls: AtomicUsize,
        pref_patch_calls: AtomicUsize,
        batch_calls: AtomicUsize,
        last_add: Mutex<Option<AddTransferRequest>>,
        last_add_opts: Mutex<Option<monarr_core::QbitAddOptions>>,
        last_batch: Mutex<Option<Value>>,
        last_limits_inst: Mutex<Option<String>>,
        last_category_opts: Mutex<Option<(Option<String>, String, QbitCategoryOptions)>>,
        last_tracker_edit: Mutex<Option<(String, Value)>>,
        last_hook_call: Mutex<Option<RecordedHookCall>>,
        rotate_calls: AtomicUsize,
        has_db_users: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl ControlPlane for DeepQbitWebControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "status": "ok" }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![TransferInfo {
                id: "t1".into(),
                info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
                name: "Test.Release".into(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "qbit-main".into(),
                state: TransferState::Seeding,
                save_path: PathBuf::from("/downloads"),
                ..Default::default()
            }])
        }
        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            *self.last_add.lock().await = Some(req.clone());
            Ok(TransferInfo {
                id: "added-1".into(),
                info_hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                name: req.rename.unwrap_or_else(|| "Added".into()),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: req.instance_id.unwrap_or_else(|| "qbit-main".into()),
                state: TransferState::Downloading,
                ..Default::default()
            })
        }
        async fn add_transfer_with_options(
            &self,
            req: AddTransferRequest,
            opts: monarr_core::QbitAddOptions,
        ) -> Result<TransferInfo> {
            *self.last_add_opts.lock().await = Some(opts);
            self.add_transfer(req).await
        }
        async fn edit_transfer_trackers(&self, info_hash: &str, req: Value) -> Result<Value> {
            *self.last_tracker_edit.lock().await = Some((info_hash.to_string(), req.clone()));
            Ok(json!({ "ok": true, "info_hash": info_hash, "req": req }))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            if self.has_db_users.load(Ordering::SeqCst) {
                Ok(json!({ "users_total": 1, "setup_required": false }))
            } else {
                Ok(json!({ "users_total": 0, "setup_required": true }))
            }
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            if token == "requester-session-tok" {
                Ok(json!({
                    "valid": true,
                    "user": {
                        "id": "7",
                        "username": "viewer",
                        "role": "requester",
                        "is_admin": false
                    }
                }))
            } else {
                Err(MonarrError::NotFound("invalid session".into()))
            }
        }
        async fn tune_transfer(&self, info_hash: &str, _patch: Value) -> Result<Value> {
            Ok(json!({ "ok": true, "info_hash": info_hash }))
        }
        async fn set_transfer_location(&self, info_hash: &str, path: &str) -> Result<Value> {
            Ok(json!({ "ok": true, "info_hash": info_hash, "location": path }))
        }
        async fn transfer_global_limits_for_instance(
            &self,
            instance_id: Option<&str>,
            update: Option<Value>,
        ) -> Result<Value> {
            *self.last_limits_inst.lock().await = instance_id.map(ToOwned::to_owned);
            Ok(json!({
                "instance_id": instance_id,
                "alt_speed_enabled": update.as_ref().and_then(|u| u.get("alt_speed_enabled")).and_then(Value::as_bool).unwrap_or(false),
                "download_limit_bps": 0,
                "upload_limit_bps": 0,
            }))
        }
        async fn bt_set_file_priority(
            &self,
            info_hash: &str,
            file_indices: Vec<usize>,
            prio: u8,
        ) -> Result<Value> {
            Ok(json!({ "info_hash": info_hash, "file_indices": file_indices, "priority": prio }))
        }
        async fn bt_set_share_limits(
            &self,
            info_hash: &str,
            ratio_limit: Option<f64>,
            seed_time_mins: Option<i64>,
        ) -> Result<Value> {
            Ok(json!({ "info_hash": info_hash, "ratio": ratio_limit, "mins": seed_time_mins }))
        }
        async fn bt_piece_states(&self, _info_hash: &str) -> Result<Value> {
            Ok(json!({ "pieces": [2, 1, 0] }))
        }
        async fn bt_set_queue_priority(&self, info_hash: &str, op: &str) -> Result<Value> {
            Ok(json!({ "ok": true, "info_hash": info_hash, "op": op }))
        }
        async fn transfer_rename(&self, info_hash: &str, new_name: &str) -> Result<Value> {
            Ok(json!({ "ok": true, "info_hash": info_hash, "name": new_name }))
        }
        async fn bt_rename_file(
            &self,
            info_hash: &str,
            old_path: &str,
            new_path: &str,
        ) -> Result<Value> {
            Ok(
                json!({ "ok": true, "info_hash": info_hash, "old_path": old_path, "new_path": new_path }),
            )
        }
        async fn bt_rename_folder(
            &self,
            info_hash: &str,
            old_path: &str,
            new_path: &str,
        ) -> Result<Value> {
            Ok(
                json!({ "ok": true, "info_hash": info_hash, "old_path": old_path, "new_path": new_path }),
            )
        }
        async fn transfer_webseeds(&self, _info_hash: &str) -> Result<Value> {
            Ok(json!([
                "https://seed.example/file?passkey=testpasskey000000000000000000000"
            ]))
        }
        async fn bt_export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
            Ok(format!("d4:hash{}:{info_hash}e", info_hash.len()).into_bytes())
        }
        async fn diagnose_transfer(&self, info_hash: &str) -> Result<Value> {
            Ok(json!({ "info_hash": info_hash, "cause": "healthy" }))
        }
        async fn transfer_batch_control(&self, req: Value) -> Result<Value> {
            self.batch_calls.fetch_add(1, Ordering::SeqCst);
            *self.last_batch.lock().await = Some(req.clone());
            Ok(json!({ "ok": true, "req": req }))
        }
        async fn bt_list_categories(&self, instance_id: Option<&str>) -> Result<Value> {
            Ok(
                json!({ "instance_id": instance_id, "categories": [{ "name": "tv", "save_path": "/dl/tv" }] }),
            )
        }
        async fn bt_upsert_category(
            &self,
            instance_id: Option<&str>,
            name: &str,
            save_path: &str,
            download_path: Option<&str>,
        ) -> Result<Value> {
            Ok(
                json!({ "ok": true, "instance_id": instance_id, "name": name, "save_path": save_path, "download_path": download_path }),
            )
        }
        async fn bt_upsert_category_with_options(
            &self,
            instance_id: Option<&str>,
            name: &str,
            opts: QbitCategoryOptions,
        ) -> Result<Value> {
            if let Some(original) = &opts.expected_current {
                if original.name != "tv" || original.save_path != "/dl/tv" {
                    return Err(MonarrError::Policy(
                        QbitCategoryOptions::EDIT_CONFLICT.into(),
                    ));
                }
            }
            *self.last_category_opts.lock().await = Some((
                instance_id.map(ToOwned::to_owned),
                name.to_string(),
                opts.clone(),
            ));
            Ok(json!({
                "ok": true,
                "instance_id": instance_id,
                "name": name,
                "options": opts
            }))
        }
        async fn bt_remove_categories(
            &self,
            instance_id: Option<&str>,
            names: Vec<String>,
        ) -> Result<Value> {
            Ok(json!({ "ok": true, "instance_id": instance_id, "removed": names }))
        }
        async fn bt_list_tags(&self, instance_id: Option<&str>) -> Result<Value> {
            Ok(json!({ "instance_id": instance_id, "tags": ["4k"] }))
        }
        async fn bt_create_tags(
            &self,
            instance_id: Option<&str>,
            tags: Vec<String>,
        ) -> Result<Value> {
            Ok(json!({ "ok": true, "instance_id": instance_id, "created": tags }))
        }
        async fn bt_delete_tags(
            &self,
            instance_id: Option<&str>,
            tags: Vec<String>,
        ) -> Result<Value> {
            Ok(json!({ "ok": true, "instance_id": instance_id, "deleted": tags }))
        }
        async fn qbit_instances_list(&self) -> Result<Value> {
            Ok(json!({ "instances": [{ "instance_id": "qbit-main", "reachable": true }] }))
        }
        async fn qbit_instance_test(&self, req: Value) -> Result<Value> {
            Ok(json!({ "reachable": true, "url": req.get("url").cloned().unwrap_or(Value::Null) }))
        }
        async fn qbit_instance_preferences_get(&self, instance_id: &str) -> Result<Value> {
            Ok(
                json!({ "instance_id": instance_id, "dht": false, "current_network_interface": "wg0" }),
            )
        }
        async fn qbit_instance_preferences_patch(
            &self,
            instance_id: &str,
            patch: Value,
        ) -> Result<Value> {
            self.pref_patch_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "ok": true, "instance_id": instance_id, "payload": patch }))
        }
        async fn qbit_instance_logs(
            &self,
            instance_id: &str,
            kind: &str,
            last_known_id: Option<i64>,
            limit: usize,
        ) -> Result<Value> {
            Ok(json!({
                "instance_id": instance_id,
                "kind": kind,
                "last_known_id": last_known_id,
                "limit": limit,
                "entries": [{
                    "id": 7,
                    "message": "tracker https://t.example/0123456789abcdef0123456789abcdef/announce failed",
                    "timestamp": 1700000000,
                    "kind": "warning"
                }]
            }))
        }
        async fn qbit_instance_verify_paths(&self, instance_id: &str) -> Result<Value> {
            Ok(json!({ "instance_id": instance_id, "all_ok": true, "items": [] }))
        }
        async fn qbit_instance_diagnose(&self, instance_id: &str) -> Result<Value> {
            Ok(json!({ "instance_id": instance_id, "status": "healthy", "issues": [] }))
        }
        async fn qbit_instance_network_interfaces(&self, _instance_id: &str) -> Result<Value> {
            Ok(json!([{ "id": "wg0", "name": "wg0", "addresses": ["10.0.0.2"] }]))
        }
        async fn qbit_session_control(&self, instance_id: &str, action: &str) -> Result<Value> {
            Ok(json!({
                "instance_id": instance_id,
                "session_paused": action == "pause"
            }))
        }
        async fn qbit_speed_limits_v2(
            &self,
            _instance_id: &str,
            update: Option<Value>,
        ) -> Result<Value> {
            Ok(update.unwrap_or_else(|| {
                json!({
                    "dl_limit": 50_000_000,
                    "up_limit": 20_000_000,
                    "alt_dl_limit": 5_000_000,
                    "alt_up_limit": 2_000_000
                })
            }))
        }
        async fn qbit_free_space_at_path(&self, _instance_id: &str, path: &str) -> Result<Value> {
            Ok(json!({ "path": path, "free_bytes": 1_099_511_627_776u64 }))
        }
        async fn qbit_rotate_api_key(&self, instance_id: &str) -> Result<Value> {
            self.rotate_calls.fetch_add(1, Ordering::SeqCst);
            // Deliberately include raw api_key fields and inline qbt_* token to prove handler strips them!
            Ok(json!({
                "instance_id": instance_id,
                "rotated": true,
                "vault_key": format!("clients.qbittorrent.{instance_id}.api_key"),
                "api_key": "qbt_aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "raw_key": "qbt_bbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "message": "rotated to qbt_cccccccccccccccccccccccccccc ok"
            }))
        }
        async fn qbit_fleet_ip_audit(&self) -> Result<Value> {
            Ok(json!({
                "distinct_ips": ["198.51.100.1", "203.0.113.2"],
                "max_allowed": 3,
                "exceeded": false,
                "per_instance": []
            }))
        }
        async fn qbit_db_health(&self, instance_id: &str) -> Result<Value> {
            Ok(json!({
                "instance_id": instance_id,
                "exists": true,
                "path": "/var/lib/qbit/torrents.db",
                "size_bytes": 4_194_304,
                "wal_bytes": 65_536,
                "shm_bytes": 32_768,
                "page_count": 1024,
                "page_size": 4096,
                "freelist_count": 12,
                "bloat_pct": 1.17,
                "meta_version": 10,
                "torrent_count": 320,
                "journal_mode": "wal"
            }))
        }
        async fn qbit_db_backup(&self, instance_id: &str, req: Value) -> Result<Value> {
            Ok(json!({
                "instance_id": instance_id,
                "backup_path": "/var/lib/qbit/backups/torrents.db.bak",
                "mode": "0600",
                "quick_check_ok": true,
                "req": req
            }))
        }
        async fn qbit_db_compact(&self, instance_id: &str, req: Value) -> Result<Value> {
            Ok(json!({
                "instance_id": instance_id,
                "dry_run": req.get("dry_run").and_then(Value::as_bool).unwrap_or(true),
                "compacted": req.get("dry_run").and_then(Value::as_bool) == Some(false)
            }))
        }
        async fn qbit_managed_status(&self, instance_id: &str) -> Result<Value> {
            Ok(json!({
                "instance_id": instance_id,
                "mode": "managed",
                "installed": true,
                "version": "5.3.1",
                "running": true,
                "pid": 4242,
                "pinned_version": "5.3.1",
                "lt_series": "2.1.3",
                "hook_status": { "enabled": true, "total_hooks": 5 }
            }))
        }
        async fn qbit_managed_action(&self, instance_id: &str, req: Value) -> Result<Value> {
            Ok(json!({
                "instance_id": instance_id,
                "ok": true,
                "action": req["action"],
                "api_key": "qbt_NeverEchoManagedInitKey12345",
                "hook_secret": "deadbeef_never_echo"
            }))
        }
        async fn qbit_hook_ingest(
            &self,
            instance_id: &str,
            timestamp: &str,
            signature: &str,
            raw_body: &[u8],
        ) -> Result<Value> {
            const VALID_SIG: &str =
                "sha256=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            if signature != VALID_SIG || timestamp == "1000000000" {
                return Err(MonarrError::Policy(
                    "unauthorized: qbit hook HMAC-SHA256 signature verification failed".into(),
                ));
            }
            *self.last_hook_call.lock().await = Some((
                instance_id.to_string(),
                timestamp.to_string(),
                signature.to_string(),
                raw_body.to_vec(),
            ));
            Ok(json!({
                "accepted": true,
                "event": "finished",
                "torrent_id": "deadbeef",
                "latency_ms": 12
            }))
        }
        async fn qbit_tuner_status(&self, instance_id: &str) -> Result<Value> {
            Ok(json!({
                "instance_id": instance_id,
                "enabled": false,
                "dry_run": true,
                "trials": 0
            }))
        }
        async fn qbit_tuner_control(&self, instance_id: &str, req: Value) -> Result<Value> {
            Ok(json!({
                "instance_id": instance_id,
                "ok": true,
                "req": req
            }))
        }
        async fn transfer_set_comment(
            &self,
            hashes: &[String],
            comment: &str,
            instance_id: Option<&str>,
        ) -> Result<Value> {
            Ok(json!({
                "ok": true,
                "hashes": hashes,
                "comment": comment,
                "instance_id": instance_id
            }))
        }
        async fn transfer_piece_availability(&self, _info_hash: &str) -> Result<Value> {
            Ok(json!([1, 2, 3, 2]))
        }
        async fn transfer_webseeds_mutate(&self, info_hash: &str, req: Value) -> Result<Value> {
            Ok(json!({
                "ok": true,
                "info_hash": info_hash,
                "req": req
            }))
        }
        async fn transfer_add_peers(
            &self,
            hashes: &[String],
            peers: &[String],
            instance_id: Option<&str>,
        ) -> Result<Value> {
            Ok(json!({
                "ok": true,
                "hashes": hashes,
                "peers": peers,
                "instance_id": instance_id
            }))
        }
        async fn torrent_create(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "ok": true,
                "mode": req.get("mode").cloned().unwrap_or(json!("remote")),
                "source_path": req["source_path"],
                "announce": "https://tracker.example/0123456789abcdef0123456789abcdef/announce"
            }))
        }
    }

    fn make_app() -> (Router, Arc<DeepQbitWebControl>) {
        let ctrl = Arc::new(DeepQbitWebControl::default());
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("qbit-admin-tok")),
                    auth_bypass_local_lan: false,
                    auth_max_failures: 100,
                    ..Default::default()
                },
                control: ctrl.clone(),
                mcp: None,
                events: EventBus::new(16),
            },
            None,
        );
        (app, ctrl)
    }

    #[tokio::test]
    async fn category_write_mode_reaches_the_selected_client_without_extra_options() {
        let (app, ctrl) = make_app();
        let post = |body: Value| {
            app.clone().oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/categories")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
        };
        for (mode, expected) in [
            ("create", QbitCategoryWriteMode::Create),
            ("edit", QbitCategoryWriteMode::Edit),
        ] {
            let reply = post(json!({"instance_id":"second", "name":"TV", "write_mode":mode}))
                .await
                .unwrap();
            assert_eq!(reply.status(), StatusCode::OK);
            let (id, name, options) = ctrl.last_category_opts.lock().await.take().unwrap();
            assert_eq!(id.as_deref(), Some("second"));
            assert_eq!(name, "TV");
            assert_eq!(options.write_mode, expected);
        }
        let mut guarded = json!({
            "instance_id":"second", "name":"tv", "write_mode":"edit", "save_path":"/dl/new",
            "expected_current":{"name":"tv", "save_path":"/dl/tv"}
        });
        assert_eq!(
            post(guarded.clone()).await.unwrap().status(),
            StatusCode::OK
        );
        let (_, _, options) = ctrl.last_category_opts.lock().await.take().unwrap();
        assert_eq!(options.expected_current.unwrap().save_path, "/dl/tv");
        guarded["expected_current"]["save_path"] = json!("/dl/old");
        assert_eq!(
            post(guarded.clone()).await.unwrap().status(),
            StatusCode::CONFLICT
        );
        guarded["write_mode"] = json!("create");
        assert_eq!(
            post(guarded).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        let invalid = post(json!({"name":"TV", "write_mode":"unknown"}))
            .await
            .unwrap();
        assert!(invalid.status().is_client_error());
        assert!(ctrl.last_category_opts.lock().await.is_none());
    }

    #[tokio::test]
    async fn file_priority_and_share_limits_reject_missing_or_invalid_values() {
        let (app, _) = make_app();
        let post = |path: &'static str, body: Value| {
            let app = app.clone();
            async move {
                let req = Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/v1/transfers/0123456789abcdef0123456789abcdef01234567/{path}"
                    ))
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let val = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
                (status, val)
            }
        };
        for body in [
            json!({}),
            json!({ "priority": 0 }),
            json!({ "file_indices": [], "priority": 0 }),
            json!({ "file_indices": [1, "2"], "priority": 0 }),
            json!({ "file_indices": [1, -2], "priority": 0 }),
            json!({ "file_indices": [1], "priority": 5 }),
            json!({ "file_indices": [1], "priority": 256 }),
            json!({ "file_indices": [1], "priority": "0" }),
        ] {
            let (status, val) = post("file-prio", body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {val}");
        }
        let (status, val) = post("file-prio", json!({ "file_ids": [0, 3], "priority": 0 })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(val["file_indices"], json!([0, 3]));
        assert_eq!(val["priority"], json!(0));
        let (status, val) = post("file-prio", json!({ "file_indices": [2] })).await;
        assert_eq!((status, &val["priority"]), (StatusCode::OK, &json!(1)));

        for body in [
            json!({}),
            json!({ "ratio_limit": null }),
            json!({ "ratio_limit": "2.0" }),
            json!({ "ratio_limit": -3.0 }),
            json!({ "ratio_limit": 2.0, "seeding_time_limit_mins": 10.5 }),
            json!({ "seed_time_mins": -9 }),
        ] {
            let (status, val) = post("share-limits", body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {val}");
        }
        let (status, val) = post(
            "share-limits",
            json!({ "ratio_limit": 2, "seed_time_mins": -1 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((&val["ratio"], &val["mins"]), (&json!(2.0), &json!(-1)));
    }

    #[tokio::test]
    async fn deep_qbit_routes_fail_closed_without_auth() {
        let (app, _) = make_app();
        for (method, uri) in [
            ("GET", "/api/v1/qbit/instances"),
            ("POST", "/api/v1/qbit/instances/test"),
            ("GET", "/api/v1/qbit/instances/qbit-main/preferences"),
            ("PATCH", "/api/v1/qbit/instances/qbit-main/preferences"),
            ("GET", "/api/v1/qbit/instances/qbit-main/logs"),
            ("POST", "/api/v1/qbit/instances/qbit-main/verify-paths"),
            ("GET", "/api/v1/qbit/instances/qbit-main/diagnose"),
            ("GET", "/api/v1/qbit/instances/qbit-main/network-interfaces"),
            ("POST", "/api/v1/transfers/batch"),
            ("GET", "/api/v1/transfers/categories"),
            ("GET", "/api/v1/transfers/tags"),
            (
                "GET",
                "/api/v1/transfers/0123456789abcdef0123456789abcdef01234567/pieces",
            ),
            (
                "GET",
                "/api/v1/transfers/0123456789abcdef0123456789abcdef01234567/webseeds",
            ),
            (
                "GET",
                "/api/v1/transfers/0123456789abcdef0123456789abcdef01234567/export",
            ),
            (
                "POST",
                "/api/v1/transfers/0123456789abcdef0123456789abcdef01234567/rename",
            ),
            (
                "POST",
                "/api/v1/transfers/0123456789abcdef0123456789abcdef01234567/rename-file",
            ),
            (
                "POST",
                "/api/v1/transfers/0123456789abcdef0123456789abcdef01234567/rename-folder",
            ),
            ("POST", "/api/v1/qbit/instances/qbit-main/session"),
            ("GET", "/api/v1/qbit/instances/qbit-main/speed-limits"),
            ("PUT", "/api/v1/qbit/instances/qbit-main/speed-limits"),
            (
                "GET",
                "/api/v1/qbit/instances/qbit-main/free-space?path=/downloads",
            ),
            ("POST", "/api/v1/qbit/instances/qbit-main/rotate-api-key"),
            ("GET", "/api/v1/qbit/fleet/ip-audit"),
            ("GET", "/api/v1/qbit/instances/qbit-main/db/health"),
            ("POST", "/api/v1/qbit/instances/qbit-main/db/backup"),
            ("POST", "/api/v1/qbit/instances/qbit-main/db/compact"),
            ("GET", "/api/v1/qbit/instances/qbit-main/managed"),
            ("POST", "/api/v1/qbit/instances/qbit-main/managed"),
            ("POST", "/api/v1/qbit/instances/qbit-main/hook"),
            ("GET", "/api/v1/qbit/instances/qbit-main/tuner"),
            ("POST", "/api/v1/qbit/instances/qbit-main/tuner"),
            (
                "POST",
                "/api/v1/transfers/0123456789abcdef0123456789abcdef01234567/comment",
            ),
            (
                "GET",
                "/api/v1/transfers/0123456789abcdef0123456789abcdef01234567/piece-availability",
            ),
            (
                "POST",
                "/api/v1/transfers/0123456789abcdef0123456789abcdef01234567/webseeds",
            ),
            (
                "POST",
                "/api/v1/transfers/0123456789abcdef0123456789abcdef01234567/peers",
            ),
            ("POST", "/api/v1/transfers/create-torrent"),
        ] {
            let body = if matches!(method, "POST" | "PATCH" | "PUT") {
                Body::from("{}")
            } else {
                Body::empty()
            };
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(body)
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri} must fail closed with 401"
            );
        }
    }

    #[tokio::test]
    async fn qbit_preferences_patch_enforces_safe_allowlist_and_invalidates_cache() {
        let (app, ctrl) = make_app();

        // Prime transfer cache
        let r0 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r0.status(), StatusCode::OK);
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), 1);

        // Forbidden keys MUST return 400 Bad Request and never invoke ControlPlane
        for bad_body in [
            json!({ "patch": { "autorun_program": "sh -c id" }, "dry_run": false }),
            json!({ "patch": { "autorun_enabled": true }, "dry_run": false }),
            json!({ "patch": { "web_ui_password": "pwned" }, "dry_run": false }),
            json!({ "patch": { "web_ui_username": "root" }, "dry_run": false }),
            json!({ "patch": { "bypass_local_auth": true }, "dry_run": false }),
            json!({ "patch": { "unknown_key": 1 }, "dry_run": false }),
            json!({ "patch": { "save_path": "/downloads/../etc" }, "dry_run": false }),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri("/api/v1/qbit/instances/qbit-main/preferences")
                        .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(bad_body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "forbidden preferences patch {bad_body} must return 400"
            );
        }
        assert_eq!(ctrl.pref_patch_calls.load(Ordering::SeqCst), 0);

        // Allowlisted patch with dry_run=true succeeds and does NOT invalidate cache
        let dry = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/qbit/instances/qbit-main/preferences")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "patch": { "dht": false, "current_network_interface": "wg0" },
                            "dry_run": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dry.status(), StatusCode::OK);
        assert_eq!(ctrl.pref_patch_calls.load(Ordering::SeqCst), 1);

        // Live allowlisted patch succeeds AND invalidates transfer read cache
        let live = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/v1/qbit/instances/qbit-main/preferences")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "patch": { "dht": false, "max_active_downloads": 5 },
                            "expected_current": { "dht": true, "max_active_downloads": 4 },
                            "dry_run": false
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(live.status(), StatusCode::OK);
        let result: Value = serde_json::from_slice(
            &axum::body::to_bytes(live.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            result["payload"]["expected_current"],
            json!({"dht":true,"max_active_downloads":4})
        );
        assert_eq!(ctrl.pref_patch_calls.load(Ordering::SeqCst), 2);

        let r1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        assert_eq!(
            ctrl.list_calls.load(Ordering::SeqCst),
            2,
            "preferences write must invalidate WebReadCache"
        );
    }

    #[tokio::test]
    async fn transfer_nzb_json_limit_and_single_source() {
        let (app, ctrl) = make_app();
        let post = |payload: Value| {
            app.clone().oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
        };
        let mixed = post(json!({"magnet":"magnet:?xt=...","nzb_base64":"YWJj"}))
            .await
            .unwrap();
        assert_eq!(mixed.status(), StatusCode::BAD_REQUEST);
        let encode = |len| {
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, vec![1u8; len])
        };
        let huge = post(json!({"nzb_base64":encode(monarr_core::JSON_NZB_LIMIT+1)}))
            .await
            .unwrap();
        assert_eq!(huge.status(), StatusCode::BAD_REQUEST);
        assert!(ctrl.last_add.lock().await.is_none());
        let ok = post(json!({"nzb_base64":encode(monarr_core::JSON_NZB_LIMIT),"instance_id":"queue-a","paused":true,"category":"tv"})).await.unwrap();
        assert_eq!(ok.status(), StatusCode::CREATED);
        let req = ctrl.last_add.lock().await.take().unwrap();
        assert!(
            matches!(req.source, monarr_core::TransferSource::NzbBytes(bytes) if bytes.len()==monarr_core::JSON_NZB_LIMIT)
        );
        assert!(req.paused);
        assert_eq!(req.category.as_deref(), Some("tv"));
        assert_eq!(req.instance_id.as_deref(), Some("queue-a"));
    }

    #[tokio::test]
    async fn deep_qbit_batch_add_transfer_rename_logs_and_export_contracts() {
        let (app, ctrl) = make_app();

        // 1. POST /api/v1/transfers forwards ALL AddTransferRequest fields
        let add_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "magnet": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                            "save_path": "/downloads/movies",
                            "download_path": "/incomplete/movies",
                            "use_download_path": true,
                            "category": "movies",
                            "tags": ["4k", "hdr"],
                            "auto_tmm": false,
                            "content_layout": "NoSubfolder",
                            "stop_condition": "MetadataReceived",
                            "skip_hash_check": true,
                            "paused": true,
                            "sequential_download": true,
                            "first_last_piece_prio": true,
                            "ratio_limit": 2.5,
                            "seeding_time_limit_mins": 1440,
                            "inactive_seeding_time_limit_mins": 720,
                            "share_limit_action": "Stop",
                            "dl_limit_bps": 10_000_000,
                            "up_limit_bps": 5_000_000,
                            "rename": "Custom.Title",
                            "add_to_top_of_queue": true,
                            "instance_id": "qbit-seedbox",
                            "preferred_backend_name": "qbit-seedbox"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(add_resp.status(), StatusCode::CREATED);
        let captured = ctrl
            .last_add
            .lock()
            .await
            .clone()
            .expect("add_transfer called");
        assert_eq!(captured.save_path, Some(PathBuf::from("/downloads/movies")));
        assert_eq!(
            captured.download_path,
            Some(PathBuf::from("/incomplete/movies"))
        );
        assert_eq!(captured.use_download_path, Some(true));
        assert_eq!(captured.category.as_deref(), Some("movies"));
        assert_eq!(captured.tags, vec!["4k", "hdr"]);
        assert_eq!(captured.auto_tmm, Some(false));
        assert_eq!(
            captured.content_layout,
            Some(TransferContentLayout::NoSubfolder)
        );
        assert_eq!(captured.stop_condition.as_deref(), Some("MetadataReceived"));
        assert!(captured.skip_hash_check);
        assert!(captured.paused);
        assert_eq!(captured.sequential_download, Some(true));
        assert_eq!(captured.first_last_piece_prio, Some(true));
        assert_eq!(captured.ratio_limit, Some(2.5));
        assert_eq!(captured.seeding_time_limit_mins, Some(1440));
        assert_eq!(captured.inactive_seeding_time_limit_mins, Some(720));
        assert_eq!(captured.share_limit_action.as_deref(), Some("Stop"));
        assert_eq!(captured.dl_limit_bps, Some(10_000_000));
        assert_eq!(captured.up_limit_bps, Some(5_000_000));
        assert_eq!(captured.rename.as_deref(), Some("Custom.Title"));
        assert_eq!(captured.add_to_top_of_queue, Some(true));
        assert_eq!(captured.instance_id.as_deref(), Some("qbit-seedbox"));
        assert_eq!(
            captured.preferred_backend_name.as_deref(),
            Some("qbit-seedbox")
        );

        // 2. Batch control accepts nested and flat actions & rejects empty hashes / traversal
        let batch_nested = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/batch")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "hashes": ["h1", "h2"],
                            "instance_id": "qbit-main",
                            "action": { "action": "set_category", "category": "tv" },
                            "dry_run": false
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(batch_nested.status(), StatusCode::OK);
        let batch_flat = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/batch")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "hashes": ["h1"],
                            "action": "pause",
                            "dry_run": false
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(batch_flat.status(), StatusCode::OK);
        assert_eq!(ctrl.batch_calls.load(Ordering::SeqCst), 2);

        let bad_batch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/batch")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "hashes": ["h1"],
                            "action": { "action": "set_location", "location": "/downloads/../etc" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_batch.status(), StatusCode::BAD_REQUEST);
        assert_eq!(ctrl.batch_calls.load(Ordering::SeqCst), 2);

        for bad_dry_run in [json!(null), json!(1), json!("true"), json!("false")] {
            let malformed_dry = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/transfers/batch")
                        .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "hashes": ["h1"],
                                "action": "pause",
                                "dry_run": bad_dry_run
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                malformed_dry.status(),
                StatusCode::BAD_REQUEST,
                "malformed dry_run={bad_dry_run} must return 400"
            );
        }
        assert_eq!(ctrl.batch_calls.load(Ordering::SeqCst), 2);

        let batch_dry_true = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/batch")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "hashes": ["h1"],
                            "action": "pause",
                            "dry_run": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(batch_dry_true.status(), StatusCode::OK);
        assert_eq!(ctrl.batch_calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            ctrl.last_batch.lock().await.as_ref().unwrap()["dry_run"],
            json!(true)
        );

        let remove_omitted_flat = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/batch")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "hashes": ["h1"],
                            "action": "remove"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(remove_omitted_flat.status(), StatusCode::OK);
        assert_eq!(ctrl.batch_calls.load(Ordering::SeqCst), 4);
        assert_eq!(
            ctrl.last_batch.lock().await.as_ref().unwrap()["dry_run"],
            json!(true)
        );

        let remove_omitted_nested = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/batch")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "hashes": ["h1"],
                            "action": { "action": "remove", "delete_policy": "safe_hardlink" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(remove_omitted_nested.status(), StatusCode::OK);
        assert_eq!(ctrl.batch_calls.load(Ordering::SeqCst), 5);
        assert_eq!(
            ctrl.last_batch.lock().await.as_ref().unwrap()["dry_run"],
            json!(true)
        );

        let remove_explicit_false = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/batch")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "hashes": ["h1"],
                            "action": { "action": "remove", "delete_policy": "torrent_only" },
                            "dry_run": false
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(remove_explicit_false.status(), StatusCode::OK);
        assert_eq!(ctrl.batch_calls.load(Ordering::SeqCst), 6);
        assert_eq!(
            ctrl.last_batch.lock().await.as_ref().unwrap()["dry_run"],
            json!(false)
        );

        let pause_omitted = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/batch")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "hashes": ["h1"],
                            "action": "pause"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pause_omitted.status(), StatusCode::OK);
        assert_eq!(ctrl.batch_calls.load(Ordering::SeqCst), 7);
        assert_eq!(
            ctrl.last_batch.lock().await.as_ref().unwrap()["dry_run"],
            json!(false)
        );

        // 3. Pieces normalizes {"states": [...]}, export returns application/x-bittorrent,
        //    webseeds & logs redact passkeys, test rejects file:// URLs with 400
        let pieces = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers/abc123/pieces")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pieces.status(), StatusCode::OK);
        let pjson: Value = serde_json::from_slice(
            &axum::body::to_bytes(pieces.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(pjson["states"], json!([2, 1, 0]));

        let exp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers/abc123/export")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(exp.status(), StatusCode::OK);
        assert_eq!(
            exp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/x-bittorrent")
        );

        let logs = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(
                        "/api/v1/qbit/instances/qbit-main/logs?kind=main&last_known_id=-1&limit=50",
                    )
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logs.status(), StatusCode::OK);
        let logs_txt = String::from_utf8(
            axum::body::to_bytes(logs.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!logs_txt.contains("0123456789abcdef0123456789abcdef"));

        let bad_url = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/test")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "url": "file:///etc/passwd" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_url.status(), StatusCode::BAD_REQUEST);

        // 4. PUT /api/v1/transfers/limits?instance_id=... forwards instance_id
        let lim = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/transfers/limits?instance_id=qbit-seedbox")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "alt_speed_enabled": true }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lim.status(), StatusCode::OK);
        assert_eq!(
            ctrl.last_limits_inst.lock().await.as_deref(),
            Some("qbit-seedbox")
        );

        // 5. Network interfaces wraps bare array into {"interfaces": [...]}
        let ifaces = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/qbit/instances/qbit-main/network-interfaces")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ifaces.status(), StatusCode::OK);
        let if_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(ifaces.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(if_json["interfaces"][0]["id"], "wg0");
    }

    async fn read_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 128 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn prime_transfers_cache(app: &Router) {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn qbit_531_hmac_hook_fail_closed_body_limit_and_cache_invalidation() {
        let (app, ctrl) = make_app();
        prime_transfers_cache(&app).await;
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), 1);

        // 1. Missing headers -> 401 (even if Bearer token is sent, HMAC is mandatory!)
        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/hook")
                    .header(header::AUTHORIZATION, "Bearer qbit-admin-tok")
                    .body(Body::from(
                        r#"{"event":"finished","torrent_id":"deadbeef"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

        // 2. Malformed timestamp / signature prefix / short hex -> 401
        for (ts, sig) in [
            (
                "not-a-number",
                "sha256=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
            (
                "1796770000",
                "md5=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
            ("1796770000", "sha256=deadbeef"),
            (
                "1796770000",
                "sha256=zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            ),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/qbit/instances/qbit-main/hook")
                        .header("X-Monarr-Timestamp", ts)
                        .header("X-Monarr-Signature", sig)
                        .body(Body::from(r#"{"event":"finished"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "ts={ts} sig={sig}");
        }

        // 3. Bad HMAC digest or replayed timestamp (MonarrError::Policy) -> 401 (NOT 403!)
        let bad_sig = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/hook")
                    .header("X-Monarr-Timestamp", "1796770000")
                    .header(
                        "X-Monarr-Signature",
                        "sha256=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    )
                    .body(Body::from(r#"{"event":"finished"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_sig.status(), StatusCode::UNAUTHORIZED);
        let bad_sig_json = read_json(bad_sig).await;
        let bad_sig_err = bad_sig_json["error"].as_str().unwrap_or("");
        assert!(
            bad_sig_err.contains("signature verification failed")
                && !bad_sig_err.contains("[REDACTED_URL]"),
            "hook 401 error should remain actionable without [REDACTED_URL] corruption: {bad_sig_json}"
        );

        let replayed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/hook")
                    .header("X-Monarr-Timestamp", "1000000000")
                    .header(
                        "X-Monarr-Signature",
                        "sha256=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    )
                    .body(Body::from(r#"{"event":"finished"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replayed.status(), StatusCode::UNAUTHORIZED);

        // 4. Oversized body (> 64 KiB) -> 413 Payload Too Large
        let too_big = vec![b'x'; QBIT_HOOK_MAX_BODY_BYTES + 1];
        let big_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/hook")
                    .header("X-Monarr-Timestamp", "1796770000")
                    .header(
                        "X-Monarr-Signature",
                        "sha256=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    )
                    .body(Body::from(too_big))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(big_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 5. Valid HMAC headers without Bearer token -> 200 OK, exact raw bytes forwarded, cache invalidated
        let raw_payload = b"{\"event\":\"finished\",  \"torrent_id\":\"deadbeef\"}\n".to_vec();
        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/hook")
                    .header("X-Monarr-Timestamp", "1796770000")
                    .header(
                        "X-Monarr-Signature",
                        "sha256=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    )
                    .body(Body::from(raw_payload.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let ok_json = read_json(ok).await;
        assert_eq!(ok_json["accepted"], true);
        let captured = ctrl.last_hook_call.lock().await.clone().unwrap();
        assert_eq!(captured.0, "qbit-main");
        assert_eq!(captured.1, "1796770000");
        assert_eq!(captured.3, raw_payload);

        prime_transfers_cache(&app).await;
        assert_eq!(
            ctrl.list_calls.load(Ordering::SeqCst),
            2,
            "valid hook must invalidate WebReadCache"
        );

        // 6. Session-only mode (no auth_token, DB users exist): /hook is exempt from session middleware
        //    but still rejects bad sig with 401 and accepts valid sig with 200.
        let sess_ctrl = Arc::new(DeepQbitWebControl::default());
        sess_ctrl.has_db_users.store(true, Ordering::SeqCst);
        let sess_app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: None,
                    auth_bypass_local_lan: false,
                    auth_max_failures: 100,
                    ..Default::default()
                },
                control: sess_ctrl,
                mcp: None,
                events: EventBus::new(16),
            },
            None,
        );
        let unauth_health = sess_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/qbit/fleet/ip-audit")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_health.status(), StatusCode::UNAUTHORIZED);

        let req_forbidden = sess_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/qbit/instances/qbit-main/db/health")
                    .header(header::AUTHORIZATION, "Bearer requester-session-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(req_forbidden.status(), StatusCode::FORBIDDEN);

        let hook_ok_sess = sess_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/hook")
                    .header("X-Monarr-Timestamp", "1796770000")
                    .header(
                        "X-Monarr-Signature",
                        "sha256=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    )
                    .body(Body::from(r#"{"event":"finished","torrent_id":"abc"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hook_ok_sess.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn qbit_531_rotate_api_key_never_leaks_and_all_routes_wire_and_invalidate() {
        let (app, ctrl) = make_app();
        let auth = "Bearer qbit-admin-tok";

        // 1. rotate-api-key dry_run=true does NOT call ControlPlane or invalidate cache
        prime_transfers_cache(&app).await;
        let mut expected_list_calls = 1usize;
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), expected_list_calls);

        let rot_dry = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/rotate-api-key")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"dry_run":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rot_dry.status(), StatusCode::OK);
        let rot_dry_j = read_json(rot_dry).await;
        assert_eq!(rot_dry_j["dry_run"], true);
        assert_eq!(rot_dry_j["rotated"], false);
        assert_eq!(ctrl.rotate_calls.load(Ordering::SeqCst), 0);

        // 2. rotate-api-key live NEVER leaks raw key fields or inline qbt_* tokens
        let rot_live = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/rotate-api-key")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"dry_run":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rot_live.status(), StatusCode::OK);
        let rot_txt = String::from_utf8(
            axum::body::to_bytes(rot_live.into_body(), 32 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!rot_txt.contains("qbt_"), "raw API key leaked: {rot_txt}");
        assert!(!rot_txt.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(!rot_txt.contains("bbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
        assert!(!rot_txt.contains("cccccccccccccccccccccccccccc"));
        let rot_j: Value = serde_json::from_str(&rot_txt).unwrap();
        assert_eq!(rot_j["rotated"], true);
        assert_eq!(rot_j["vault_key"], "clients.qbittorrent.qbit-main.api_key");
        assert!(rot_j.get("api_key").is_none());
        assert!(rot_j.get("raw_key").is_none());
        assert_eq!(ctrl.rotate_calls.load(Ordering::SeqCst), 1);
        expected_list_calls += 1;
        prime_transfers_cache(&app).await;
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), expected_list_calls);

        // 3. session pause/resume + invalid action
        let sess_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/session")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"action":"halt"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sess_bad.status(), StatusCode::BAD_REQUEST);

        let sess_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/session")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"action":"pause"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sess_ok.status(), StatusCode::OK);
        assert_eq!(read_json(sess_ok).await["session_paused"], true);
        expected_list_calls += 1;
        prime_transfers_cache(&app).await;
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), expected_list_calls);

        // 4. speed-limits GET / PUT + negative rejection
        let sl_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/qbit/instances/qbit-main/speed-limits")
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sl_get.status(), StatusCode::OK);
        assert_eq!(read_json(sl_get).await["dl_limit"], 50_000_000);

        let sl_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/qbit/instances/qbit-main/speed-limits")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"dl_limit":-1,"up_limit":0,"alt_dl_limit":0,"alt_up_limit":0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sl_bad.status(), StatusCode::BAD_REQUEST);

        let sl_put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/qbit/instances/qbit-main/speed-limits")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"dl_limit":1024,"up_limit":2048,"alt_dl_limit":512,"alt_up_limit":256,"expected_current":{"dl_limit":50000000,"up_limit":20000000,"alt_dl_limit":5000000,"alt_up_limit":2000000}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sl_put.status(), StatusCode::OK);
        let limits_sent_to_runtime = read_json(sl_put).await;
        assert_eq!(limits_sent_to_runtime["up_limit"], 2048);
        assert_eq!(
            limits_sent_to_runtime["expected_current"]["alt_dl_limit"],
            5_000_000
        );
        expected_list_calls += 1;
        prime_transfers_cache(&app).await;
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), expected_list_calls);

        // 5. free-space, ip-audit, db/health, db/backup, db/compact
        let fs_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/qbit/instances/qbit-main/free-space?path=/dl/../etc")
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fs_bad.status(), StatusCode::BAD_REQUEST);

        let fs_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/qbit/instances/qbit-main/free-space?path=/downloads")
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fs_ok.status(), StatusCode::OK);
        assert_eq!(read_json(fs_ok).await["free_bytes"], 1_099_511_627_776u64);

        let ip_audit = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/qbit/fleet/ip-audit")
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ip_audit.status(), StatusCode::OK);
        assert_eq!(read_json(ip_audit).await["max_allowed"], 3);

        let db_h = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/qbit/instances/qbit-main/db/health")
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(db_h.status(), StatusCode::OK);
        assert_eq!(read_json(db_h).await["meta_version"], 10);

        let db_b = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/db/backup")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"backup_dir":"/var/lib/qbit/backups"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(db_b.status(), StatusCode::OK);
        assert_eq!(read_json(db_b).await["quick_check_ok"], true);

        let db_c_dry = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/db/compact")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(db_c_dry.status(), StatusCode::OK);
        assert_eq!(read_json(db_c_dry).await["dry_run"], true);

        let db_c_live = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/db/compact")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"dry_run":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(db_c_live.status(), StatusCode::OK);
        assert_eq!(read_json(db_c_live).await["compacted"], true);
        expected_list_calls += 1;
        prime_transfers_cache(&app).await;
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), expected_list_calls);

        // 6. managed GET/POST (scrubs api_key & hook_secret) + tuner GET/POST
        let mg_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/qbit/instances/qbit-main/managed")
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mg_get.status(), StatusCode::OK);
        assert_eq!(read_json(mg_get).await["version"], "5.3.1");

        let mg_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/managed")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"action":"init_config","dry_run":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mg_post.status(), StatusCode::OK);
        let mg_txt = String::from_utf8(
            axum::body::to_bytes(mg_post.into_body(), 32 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!mg_txt.contains("qbt_"));
        assert!(!mg_txt.contains("deadbeef_never_echo"));
        expected_list_calls += 1;
        prime_transfers_cache(&app).await;
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), expected_list_calls);

        let tn_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/qbit/instances/qbit-main/tuner")
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tn_get.status(), StatusCode::OK);
        assert_eq!(read_json(tn_get).await["dry_run"], true);

        let tn_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/qbit/instances/qbit-main/tuner")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"action":"enable"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tn_post.status(), StatusCode::OK);
        expected_list_calls += 1;
        prime_transfers_cache(&app).await;
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), expected_list_calls);

        // 7. transfer comment, piece-availability, webseeds mutate, add peers, create-torrent
        let cmt = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/abc123/comment")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"comment":"cross-seed note"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cmt.status(), StatusCode::OK);
        assert_eq!(read_json(cmt).await["comment"], "cross-seed note");
        expected_list_calls += 1;
        prime_transfers_cache(&app).await;
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), expected_list_calls);

        let pa = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/transfers/abc123/piece-availability")
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pa.status(), StatusCode::OK);
        assert_eq!(read_json(pa).await["availability"], json!([1, 2, 3, 2]));

        let ws_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/abc123/webseeds")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"add":["file:///etc/passwd"]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ws_bad.status(), StatusCode::BAD_REQUEST);

        let ws_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/abc123/webseeds")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"add":["https://cdn.example/f"],"edit":{"orig":"https://a.example/x","new":"https://b.example/y"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ws_ok.status(), StatusCode::OK);
        expected_list_calls += 1;
        prime_transfers_cache(&app).await;
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), expected_list_calls);

        let peers_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/abc123/peers")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"peers":["missing-port"]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(peers_bad.status(), StatusCode::BAD_REQUEST);

        let peers_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/abc123/peers")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"peers":["198.51.100.9:51413","[::1]:6881"]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(peers_ok.status(), StatusCode::OK);
        expected_list_calls += 1;
        prime_transfers_cache(&app).await;
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), expected_list_calls);

        let ct_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/create-torrent")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"mode":"local","source_path":"/data/../etc"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ct_bad.status(), StatusCode::BAD_REQUEST);

        let ct_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/create-torrent")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"mode":"local","source_path":"/data/media/Show","private":true,"btn_preflight":true}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ct_ok.status(), StatusCode::OK);
        let ct_txt = String::from_utf8(
            axum::body::to_bytes(ct_ok.into_body(), 32 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!ct_txt.contains("0123456789abcdef0123456789abcdef"));

        // 8. Category share-limits forwarding (/api/v1/transfers/categories & /api/v1/bt/categories)
        for uri in ["/api/v1/transfers/categories", "/api/v1/bt/categories"] {
            let cat_ok = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::AUTHORIZATION, auth)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "instance_id": "qbit-main",
                                "name": "tv/4k",
                                "save_path": "/downloads/tv/4k",
                                "ratio_limit": 2.0,
                                "seeding_time_limit": 4320,
                                "inactive_seeding_time_limit": 1440,
                                "share_limits_mode": "MatchAll",
                                "share_limit_action": "Stop"
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(cat_ok.status(), StatusCode::OK, "uri={uri}");
            let (_, cname, copts) = ctrl.last_category_opts.lock().await.clone().unwrap();
            assert_eq!(cname, "tv/4k");
            assert_eq!(copts.write_mode, QbitCategoryWriteMode::Upsert);
            assert_eq!(copts.ratio_limit, Some(2.0));
            assert_eq!(copts.seeding_time_limit, Some(4320));
            assert_eq!(copts.inactive_seeding_time_limit, Some(1440));
            assert_eq!(copts.share_limits_mode.as_deref(), Some("MatchAll"));
            assert_eq!(copts.share_limit_action.as_deref(), Some("Stop"));
            expected_list_calls += 1;
            prime_transfers_cache(&app).await;
            assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), expected_list_calls);
        }

        // 9. Tracker edit tier validation & forwarding
        let trk_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/abc123/trackers")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"tier":-1}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(trk_bad.status(), StatusCode::BAD_REQUEST);

        let trk_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/abc123/trackers")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"replace":{"orig":"https://old.example/a","new":"https://new.example/a"},"tier":2}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(trk_ok.status(), StatusCode::OK);
        let (_, trk_req) = ctrl.last_tracker_edit.lock().await.clone().unwrap();
        assert_eq!(trk_req["tier"], 2);
        assert_eq!(trk_req["replace"]["tier"], 2);

        // 10. Batch SetShareLimits forwards share_limits_mode & rejects invalid mode
        let b_sl_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/batch")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "hashes": ["h1"],
                            "action": { "action": "set_share_limits", "share_limits_mode": "Bogus" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(b_sl_bad.status(), StatusCode::BAD_REQUEST);

        let b_sl_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers/batch")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "hashes": ["h1"],
                            "action": {
                                "action": "set_share_limits",
                                "ratio_limit": 3.0,
                                "share_limits_mode": "MatchAny",
                                "share_limit_action": "Stop"
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(b_sl_ok.status(), StatusCode::OK);
        let captured_batch = ctrl.last_batch.lock().await.clone().unwrap();
        assert_eq!(captured_batch["action"]["share_limits_mode"], "MatchAny");

        // 11. POST /api/v1/transfers forwards share_limits_mode & forced via add_transfer_with_options
        let add_opt_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/transfers")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "magnet": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                            "share_limits_mode": "MatchAll",
                            "forced": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(add_opt_resp.status(), StatusCode::CREATED);
        let captured_opts = ctrl.last_add_opts.lock().await.clone().unwrap();
        assert_eq!(captured_opts.share_limits_mode.as_deref(), Some("MatchAll"));
        assert_eq!(captured_opts.forced, Some(true));

        // MCP-P0-01 HTTP counterpart: reject Remove and RemoveWithContent on both batch and category upsert.
        for bad_action in ["Remove", "RemoveWithContent"] {
            let batch_resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/transfers/batch")
                        .header(header::AUTHORIZATION, auth)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "hashes": ["h1"],
                                "action": {
                                    "action": "set_share_limits",
                                    "ratio_limit": 0.0,
                                    "share_limit_action": bad_action
                                }
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                batch_resp.status(),
                StatusCode::FORBIDDEN,
                "batch {bad_action}"
            );

            let cat_resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/bt/categories")
                        .header(header::AUTHORIZATION, auth)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "name": "test-cat",
                                "save_path": "/downloads/test",
                                "ratio_limit": 0.0,
                                "share_limit_action": bad_action
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(cat_resp.status(), StatusCode::FORBIDDEN, "cat {bad_action}");
        }
    }
}
