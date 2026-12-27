//! Extended Prowlarr v1 operational parity handlers (app profiles, bulk apps,
//! download clients, config updates, confined filesystem & logs, localization,
//! proxy/notification actions, system routes) and NZBHydra2 aggregator routes.

use super::compat_bulk::{
    extract_indexers_array, parse_optional_json_object, validate_download_client_payload,
};
use super::*;
use axum::body::Bytes;
use monarr_core::secret::redact_json_secrets;
use serde::Serialize;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

const APP_PROFILES_SCOPE: &str = "app_profiles";
const CONFIG_UI_SCOPE: &str = "config_ui";
const CONFIG_DEV_SCOPE: &str = "config_development";
const COMPAT_DOWNLOAD_CLIENTS_SCOPE: &str = "download_clients";
const MAX_BULK_ITEMS: usize = 100;
const MAX_LOG_BYTES: usize = 256 * 1024;
const MAX_FS_ENTRIES: usize = 500;

fn parse_positive_i64_ids(body: &Value) -> std::result::Result<Vec<i64>, (StatusCode, String)> {
    let Some(arr) = body.get("ids").and_then(Value::as_array) else {
        return Err((
            StatusCode::BAD_REQUEST,
            "ids must be a non-empty array".to_string(),
        ));
    };
    if arr.is_empty() || arr.len() > MAX_BULK_ITEMS {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("ids must contain 1 to {MAX_BULK_ITEMS} items"),
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(id) = item.as_i64().filter(|&n| n > 0) else {
            return Err((
                StatusCode::BAD_REQUEST,
                "ids must contain positive integers".to_string(),
            ));
        };
        if !out.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

fn validate_canonical_abs_path(raw: &str, label: &str) -> std::result::Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 || trimmed.chars().any(char::is_control) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}"),
        ));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("{label} must be an absolute path"),
        ));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            format!("{label} must not contain parent traversal"),
        ));
    }
    Ok(trimmed.to_string())
}

// ---------------------------------------------------------------------------
// 1. App Profiles CRUD & Schema (durable via ControlPlane)
// ---------------------------------------------------------------------------

fn validate_app_profile_body(body: &Value) -> std::result::Result<Value, &'static str> {
    if !body.is_object() {
        return Err("expected an app profile object");
    }
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
        .ok_or("app profile 'name' is required")?;
    let enable_rss = body
        .get("enableRss")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let enable_auto = body
        .get("enableAutomaticSearch")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let enable_interactive = body
        .get("enableInteractiveSearch")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let min_seeders = match body.get("minimumSeeders").filter(|v| !v.is_null()) {
        None => 1,
        Some(v) => v
            .as_i64()
            .filter(|&n| (0..=10_000).contains(&n))
            .ok_or("minimumSeeders must be an integer between 0 and 10000")?,
    };
    Ok(json!({
        "name": name,
        "enableRss": enable_rss,
        "enableAutomaticSearch": enable_auto,
        "enableInteractiveSearch": enable_interactive,
        "minimumSeeders": min_seeders
    }))
}

fn shift_custom_profile_id(mut row: Value) -> Value {
    if let Some(raw_id) = row.get("id").and_then(Value::as_i64) {
        row["id"] = json!(raw_id.saturating_add(1));
    }
    row
}

pub(super) async fn prowlarr_app_profiles_list_all(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let custom = match read_compat_scope_array_strict(&st, APP_PROFILES_SCOPE).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut rows = vec![standard_app_profile()];
    for item in custom {
        rows.push(shift_custom_profile_id(item));
    }
    Json(Value::Array(rows)).into_response()
}

pub(super) async fn prowlarr_app_profile_get_one(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id == 1 {
        return Json(standard_app_profile()).into_response();
    }
    if id < 1 {
        return json_err(StatusCode::BAD_REQUEST, "invalid app profile ID");
    }
    let stored_id = id - 1;
    let rows = match read_compat_scope_array_strict(&st, APP_PROFILES_SCOPE).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match rows
        .into_iter()
        .find(|r| r.get("id").and_then(Value::as_i64) == Some(stored_id))
    {
        Some(row) => Json(shift_custom_profile_id(row)).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("app profile {id} not found")),
    }
}

pub(super) async fn prowlarr_app_profile_schema(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    Json(json!({
        "id": 0,
        "name": "",
        "enableRss": true,
        "enableAutomaticSearch": true,
        "enableInteractiveSearch": true,
        "minimumSeeders": 1
    }))
    .into_response()
}

pub(super) async fn prowlarr_app_profile_create(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let mut payload = match validate_app_profile_body(&body) {
        Ok(v) => v,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    scrub_arr_secrets_recursive(&mut payload);
    match st
        .control
        .prowlarr_custom_filter_upsert(APP_PROFILES_SCOPE, None, payload)
        .await
    {
        Ok(row) => match require_persisted_row_with_id(row, "app profile") {
            Ok(mut valid) => {
                scrub_arr_secrets_recursive(&mut valid);
                (StatusCode::CREATED, Json(shift_custom_profile_id(valid))).into_response()
            }
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn prowlarr_app_profile_update(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id < 1 {
        return json_err(StatusCode::BAD_REQUEST, "invalid app profile ID");
    }
    if id == 1 {
        return json_err(
            StatusCode::CONFLICT,
            "built-in Standard app profile is read-only",
        );
    }
    let mut payload = match validate_app_profile_body(&body) {
        Ok(v) => v,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    scrub_arr_secrets_recursive(&mut payload);
    match st
        .control
        .prowlarr_custom_filter_upsert(APP_PROFILES_SCOPE, Some(id - 1), payload)
        .await
    {
        Ok(row) => match require_persisted_row_with_id(row, "app profile") {
            Ok(mut valid) => {
                scrub_arr_secrets_recursive(&mut valid);
                Json(shift_custom_profile_id(valid)).into_response()
            }
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn prowlarr_app_profile_delete(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id < 1 {
        return json_err(StatusCode::BAD_REQUEST, "invalid app profile ID");
    }
    if id == 1 {
        return json_err(
            StatusCode::CONFLICT,
            "cannot delete built-in Standard app profile",
        );
    }
    match st
        .control
        .prowlarr_custom_filter_delete(APP_PROFILES_SCOPE, id - 1)
        .await
    {
        Ok(true) => Json(json!({ "deleted": true, "id": id })).into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, format!("app profile {id} not found")),
        Err(e) => monarr_err_response(&e),
    }
}

// ---------------------------------------------------------------------------
// 2. Applications Bulk PUT & DELETE
// ---------------------------------------------------------------------------

pub(super) async fn prowlarr_applications_bulk_update(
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
        return json_err(StatusCode::BAD_REQUEST, "expected a JSON object body");
    }
    let ids = match parse_positive_i64_ids(&body) {
        Ok(ids) => ids,
        Err((status, msg)) => return json_err(status, msg),
    };
    let sync_level = match body.get("syncLevel").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => {
            let Some(s) = v.as_str().map(str::trim) else {
                return json_err(StatusCode::BAD_REQUEST, "syncLevel must be a string");
            };
            if !matches!(
                s.to_ascii_lowercase().as_str(),
                "disabled" | "addonly" | "fullsync"
            ) {
                return json_err(StatusCode::BAD_REQUEST, "unsupported syncLevel");
            }
            Some(s.to_string())
        }
    };
    let tags_patch = match body.get("tags").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => {
            let Some(arr) = v.as_array() else {
                return json_err(StatusCode::BAD_REQUEST, "tags must be an array");
            };
            let mut parsed = Vec::with_capacity(arr.len());
            for t in arr {
                let Some(tid) = t.as_i64().filter(|&n| n > 0) else {
                    return json_err(
                        StatusCode::BAD_REQUEST,
                        "tags must contain positive integers",
                    );
                };
                if !parsed.contains(&tid) {
                    parsed.push(tid);
                }
            }
            Some(parsed)
        }
    };
    let apply_tags = body
        .get("applyTags")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "replace".to_string());
    if !matches!(apply_tags.as_str(), "add" | "remove" | "replace") {
        return json_err(StatusCode::BAD_REQUEST, "unsupported applyTags mode");
    }
    if sync_level.is_none() && tags_patch.is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "bulk update requires syncLevel or tags",
        );
    }

    // Preflight: read all applications before mutating any.
    let mut existing = Vec::with_capacity(ids.len());
    for id in &ids {
        match st
            .control
            .indexer_resource(
                IndexerResource::Application,
                IndexerResourceAction::Read(*id),
            )
            .await
        {
            Ok(row) if row.is_object() => existing.push((*id, row)),
            Ok(_) => {
                return json_err(
                    StatusCode::BAD_GATEWAY,
                    "malformed application resource from store",
                )
            }
            Err(e) => return monarr_err_response(&e),
        }
    }

    let mut updated = Vec::with_capacity(existing.len());
    for (id, mut row) in existing {
        if let Some(ref level) = sync_level {
            row["syncLevel"] = json!(level);
        }
        if let Some(ref incoming_tags) = tags_patch {
            let mut merged: Vec<i64> = row
                .get("tags")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default();
            match apply_tags.as_str() {
                "add" => {
                    for &t in incoming_tags {
                        if !merged.contains(&t) {
                            merged.push(t);
                        }
                    }
                }
                "remove" => merged.retain(|t| !incoming_tags.contains(t)),
                _ => merged = incoming_tags.clone(),
            }
            row["tags"] = json!(merged);
        }
        match st
            .control
            .indexer_resource(
                IndexerResource::Application,
                IndexerResourceAction::Replace(id, row),
            )
            .await
        {
            Ok(mut saved) if saved.is_object() => {
                scrub_arr_secrets_recursive(&mut saved);
                updated.push(saved);
            }
            Ok(_) => {
                return json_err(
                    StatusCode::BAD_GATEWAY,
                    "uncertain application bulk update outcome: malformed readback",
                )
            }
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(Value::Array(updated)).into_response()
}

pub(super) async fn prowlarr_applications_bulk_delete(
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
        return json_err(StatusCode::BAD_REQUEST, "expected a JSON object body");
    }
    let ids = match parse_positive_i64_ids(&body) {
        Ok(ids) => ids,
        Err((status, msg)) => return json_err(status, msg),
    };

    // Preflight: read all applications (with revisions) before deleting any.
    let mut targets = Vec::with_capacity(ids.len());
    for id in &ids {
        match st
            .control
            .indexer_resource(
                IndexerResource::Application,
                IndexerResourceAction::Read(*id),
            )
            .await
        {
            Ok(row) => {
                let rev = row.get("revision").and_then(Value::as_u64).unwrap_or(0);
                targets.push((*id, rev));
            }
            Err(e) => return monarr_err_response(&e),
        }
    }

    for (id, rev) in &targets {
        if let Err(e) = st
            .control
            .indexer_resource(
                IndexerResource::Application,
                IndexerResourceAction::Delete(*id, *rev),
            )
            .await
        {
            return monarr_err_response(&e);
        }
    }
    Json(json!({ "deleted": targets.len(), "ids": ids })).into_response()
}

// ---------------------------------------------------------------------------
// 3. DownloadClient CRUD, Bulk & Actions (redacted + durable via ControlPlane)
// ---------------------------------------------------------------------------

const COMPAT_DC_ID_OFFSET: i64 = 10_000;

fn is_secret_field_name(name: &str) -> bool {
    let norm: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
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
}

fn has_non_empty_secret_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// Recursively scrub `*arr` nested `fields: [{"name", "value", "defaultValue", "type", "privacy"}]`
/// entries, direct secret keys, and embedded URL credentials before persisting or returning JSON.
pub(super) fn scrub_arr_secrets_recursive(val: &mut Value) {
    redact_json_secrets(val);
    scrub_arr_secrets_inner(val);
}

fn scrub_arr_secrets_inner(val: &mut Value) {
    match val {
        Value::Array(items) => {
            for item in items {
                scrub_arr_secrets_inner(item);
            }
        }
        Value::Object(map) => {
            let field_is_secret = map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("password"))
                || map.get("privacy").and_then(Value::as_str).is_some_and(|p| {
                    let pl = p.trim().to_ascii_lowercase();
                    matches!(
                        pl.as_str(),
                        "password" | "apikey" | "api_key" | "secret" | "token"
                    )
                })
                || map
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(is_secret_field_name);
            if field_is_secret {
                for key in ["value", "defaultValue"] {
                    if map.get(key).is_some_and(has_non_empty_secret_value) {
                        map.insert(key.to_string(), json!("[REDACTED]"));
                    }
                }
            }
            let keys: Vec<String> = map.keys().cloned().collect();
            for k in keys {
                if is_secret_field_name(&k) {
                    if let Some(v) = map.get(&k) {
                        if matches!(v, Value::String(s) if !s.is_empty()) {
                            map.insert(k, json!("[REDACTED]"));
                            continue;
                        }
                    }
                }
                if let Some(child) = map.get_mut(&k) {
                    scrub_arr_secrets_inner(child);
                }
            }
        }
        Value::String(s) => {
            let low = s.to_ascii_lowercase();
            if s.contains("://")
                || low.contains("passkey=")
                || low.contains("apikey=")
                || low.contains("api_key=")
                || low.contains("token=")
                || low.contains("password=")
            {
                *s = redact_url_secrets(s);
            }
        }
        _ => {}
    }
}

fn redact_download_client(mut row: Value) -> Value {
    scrub_arr_secrets_recursive(&mut row);
    row
}

fn require_persisted_row_with_id(
    saved: Value,
    label: &str,
) -> std::result::Result<Value, Response> {
    if !saved.is_object()
        || saved
            .get("id")
            .and_then(Value::as_i64)
            .is_none_or(|id| id <= 0)
    {
        return Err(json_err(
            StatusCode::BAD_GATEWAY,
            format!("uncertain {label} write outcome: authoritative readback missing ID"),
        ));
    }
    Ok(saved)
}

async fn read_native_download_clients_strict(
    st: &WebAppState,
) -> std::result::Result<Vec<Value>, Response> {
    match st.control.prowlarr_download_clients().await {
        Ok(Value::Array(arr)) => Ok(arr),
        Ok(_) => Err(json_err(
            StatusCode::BAD_GATEWAY,
            "malformed download client inventory",
        )),
        Err(e) => Err(monarr_err_response(&e)),
    }
}

async fn read_compat_scope_array_strict(
    st: &WebAppState,
    scope: &str,
) -> std::result::Result<Vec<Value>, Response> {
    match st.control.prowlarr_custom_filters_list(scope).await {
        Ok(Value::Array(arr)) => Ok(arr),
        Ok(_) => Err(json_err(
            StatusCode::BAD_GATEWAY,
            "malformed persisted compatibility store",
        )),
        Err(e) => Err(monarr_err_response(&e)),
    }
}

async fn read_redacted_config_strict(st: &WebAppState) -> std::result::Result<Value, Response> {
    match st.control.get_redacted_config().await {
        Ok(v) if v.is_object() => Ok(v),
        Ok(_) => Err(json_err(
            StatusCode::BAD_GATEWAY,
            "malformed configuration snapshot",
        )),
        Err(e) => Err(monarr_err_response(&e)),
    }
}

pub(super) async fn prowlarr_ping() -> Response {
    Json(json!({ "status": "OK" })).into_response()
}

fn shift_compat_dc_id(mut row: Value) -> Value {
    if let Some(raw_id) = row.get("id").and_then(Value::as_i64) {
        row["id"] = json!(COMPAT_DC_ID_OFFSET.saturating_add(raw_id));
    }
    redact_download_client(row)
}

pub(super) async fn prowlarr_download_clients_list_or_get(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    AxumPath(params): AxumPath<HashMap<String, String>>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let mut clients: Vec<Value> = match read_native_download_clients_strict(&st).await {
        Ok(arr) => arr.into_iter().map(redact_download_client).collect(),
        Err(resp) => return resp,
    };
    let compat = match read_compat_scope_array_strict(&st, COMPAT_DOWNLOAD_CLIENTS_SCOPE).await {
        Ok(arr) => arr,
        Err(resp) => return resp,
    };
    for row in compat {
        clients.push(shift_compat_dc_id(row));
    }
    let Some(key) = params.get("id") else {
        return Json(Value::Array(clients)).into_response();
    };
    let Some(id) = key.parse::<i64>().ok().filter(|&id| id > 0) else {
        return json_err(StatusCode::BAD_REQUEST, "invalid download client ID");
    };
    match clients
        .into_iter()
        .find(|c| c.get("id").and_then(Value::as_i64) == Some(id))
    {
        Some(row) => Json(row).into_response(),
        None => json_err(StatusCode::NOT_FOUND, "unknown download client"),
    }
}

pub(super) async fn prowlarr_download_client_create(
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
        return json_err(StatusCode::BAD_REQUEST, "expected a download client object");
    }
    let failures = validate_download_client_payload(&body);
    if !failures.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(Value::Array(failures))).into_response();
    }
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    // Fail closed if inventory reads fail or return malformed shapes -> 0 mutations.
    let native = match read_native_download_clients_strict(&st).await {
        Ok(arr) => arr,
        Err(resp) => return resp,
    };
    let compat = match read_compat_scope_array_strict(&st, COMPAT_DOWNLOAD_CLIENTS_SCOPE).await {
        Ok(arr) => arr,
        Err(resp) => return resp,
    };
    if native.iter().chain(compat.iter()).any(|c| {
        c.get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    }) {
        return json_err(
            StatusCode::CONFLICT,
            format!("download client '{name}' already exists"),
        );
    }
    let sanitized = redact_download_client(body);
    match st
        .control
        .prowlarr_custom_filter_upsert(COMPAT_DOWNLOAD_CLIENTS_SCOPE, None, sanitized)
        .await
    {
        Ok(row) => match require_persisted_row_with_id(row, "download client") {
            Ok(valid) => (StatusCode::CREATED, Json(shift_compat_dc_id(valid))).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn prowlarr_download_client_update(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid download client ID");
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "expected a download client object");
    }
    let failures = validate_download_client_payload(&body);
    if !failures.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(Value::Array(failures))).into_response();
    }
    if id < COMPAT_DC_ID_OFFSET {
        let native = match read_native_download_clients_strict(&st).await {
            Ok(arr) => arr,
            Err(resp) => return resp,
        };
        if native
            .iter()
            .any(|c| c.get("id").and_then(Value::as_i64) == Some(id))
        {
            return json_err(
                StatusCode::CONFLICT,
                "native download clients are managed via Monarr configuration",
            );
        }
        return json_err(StatusCode::NOT_FOUND, "unknown download client");
    }
    let sanitized = redact_download_client(body);
    match st
        .control
        .prowlarr_custom_filter_upsert(
            COMPAT_DOWNLOAD_CLIENTS_SCOPE,
            Some(id - COMPAT_DC_ID_OFFSET),
            sanitized,
        )
        .await
    {
        Ok(row) => match require_persisted_row_with_id(row, "download client") {
            Ok(valid) => Json(shift_compat_dc_id(valid)).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn prowlarr_download_client_delete(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id <= 0 {
        return json_err(StatusCode::BAD_REQUEST, "invalid download client ID");
    }
    if id < COMPAT_DC_ID_OFFSET {
        let native = match read_native_download_clients_strict(&st).await {
            Ok(arr) => arr,
            Err(resp) => return resp,
        };
        if native
            .iter()
            .any(|c| c.get("id").and_then(Value::as_i64) == Some(id))
        {
            return json_err(
                StatusCode::CONFLICT,
                "native download clients cannot be deleted via Prowlarr compatibility API",
            );
        }
        return json_err(StatusCode::NOT_FOUND, "unknown download client");
    }
    match st
        .control
        .prowlarr_custom_filter_delete(COMPAT_DOWNLOAD_CLIENTS_SCOPE, id - COMPAT_DC_ID_OFFSET)
        .await
    {
        Ok(true) => Json(json!({ "deleted": true, "id": id })).into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, "unknown download client"),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn prowlarr_download_client_bulk_update(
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
        return json_err(StatusCode::BAD_REQUEST, "expected a JSON object body");
    }
    let ids = match parse_positive_i64_ids(&body) {
        Ok(ids) => ids,
        Err((status, msg)) => return json_err(status, msg),
    };
    let enable = body.get("enable").and_then(Value::as_bool);
    let priority = match body.get("priority").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => {
            let Some(p) = v.as_i64().filter(|p| (1..=50).contains(p)) else {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "priority must be an integer between 1 and 50",
                );
            };
            Some(p)
        }
    };
    if enable.is_none() && priority.is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "bulk update requires enable or priority",
        );
    }

    let stored = match read_compat_scope_array_strict(&st, COMPAT_DOWNLOAD_CLIENTS_SCOPE).await {
        Ok(arr) => arr,
        Err(resp) => return resp,
    };
    let native = match read_native_download_clients_strict(&st).await {
        Ok(arr) => arr,
        Err(resp) => return resp,
    };

    // Preflight: verify every target ID before mutating.
    let mut targets = Vec::with_capacity(ids.len());
    for id in &ids {
        if *id < COMPAT_DC_ID_OFFSET {
            if native
                .iter()
                .any(|c| c.get("id").and_then(Value::as_i64) == Some(*id))
            {
                return json_err(
                    StatusCode::CONFLICT,
                    "native download clients are managed via Monarr configuration",
                );
            }
            return json_err(
                StatusCode::NOT_FOUND,
                format!("download client {id} not found"),
            );
        }
        let internal_id = *id - COMPAT_DC_ID_OFFSET;
        let Some(row) = stored
            .iter()
            .find(|r| r.get("id").and_then(Value::as_i64) == Some(internal_id))
            .cloned()
        else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("download client {id} not found"),
            );
        };
        targets.push((internal_id, row));
    }

    let mut updated = Vec::with_capacity(targets.len());
    for (internal_id, mut row) in targets {
        if let Some(en) = enable {
            row["enable"] = json!(en);
        }
        if let Some(p) = priority {
            row["priority"] = json!(p);
        }
        let sanitized = redact_download_client(row);
        match st
            .control
            .prowlarr_custom_filter_upsert(
                COMPAT_DOWNLOAD_CLIENTS_SCOPE,
                Some(internal_id),
                sanitized,
            )
            .await
        {
            Ok(saved) => match require_persisted_row_with_id(saved, "download client") {
                Ok(valid) => updated.push(shift_compat_dc_id(valid)),
                Err(resp) => return resp,
            },
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(Value::Array(updated)).into_response()
}

pub(super) async fn prowlarr_download_client_bulk_delete(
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
        return json_err(StatusCode::BAD_REQUEST, "expected a JSON object body");
    }
    let ids = match parse_positive_i64_ids(&body) {
        Ok(ids) => ids,
        Err((status, msg)) => return json_err(status, msg),
    };
    let stored = match read_compat_scope_array_strict(&st, COMPAT_DOWNLOAD_CLIENTS_SCOPE).await {
        Ok(arr) => arr,
        Err(resp) => return resp,
    };
    let native = match read_native_download_clients_strict(&st).await {
        Ok(arr) => arr,
        Err(resp) => return resp,
    };

    let mut internal_ids = Vec::with_capacity(ids.len());
    for id in &ids {
        if *id < COMPAT_DC_ID_OFFSET {
            if native
                .iter()
                .any(|c| c.get("id").and_then(Value::as_i64) == Some(*id))
            {
                return json_err(
                    StatusCode::CONFLICT,
                    "native download clients cannot be deleted via Prowlarr compatibility API",
                );
            }
            return json_err(
                StatusCode::NOT_FOUND,
                format!("download client {id} not found"),
            );
        }
        let internal_id = *id - COMPAT_DC_ID_OFFSET;
        if !stored
            .iter()
            .any(|r| r.get("id").and_then(Value::as_i64) == Some(internal_id))
        {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("download client {id} not found"),
            );
        }
        internal_ids.push(internal_id);
    }

    for internal_id in internal_ids {
        if let Err(e) = st
            .control
            .prowlarr_custom_filter_delete(COMPAT_DOWNLOAD_CLIENTS_SCOPE, internal_id)
            .await
        {
            return monarr_err_response(&e);
        }
    }
    Json(json!({ "deleted": ids.len(), "ids": ids })).into_response()
}

pub(super) async fn prowlarr_download_client_action(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    body: Bytes,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if let Err(msg) = parse_optional_json_object(&body) {
        return json_err(StatusCode::BAD_REQUEST, msg);
    }
    match name.trim().to_ascii_lowercase().as_str() {
        "checkhealth" | "getstatus" => {
            let clients = match st.control.prowlarr_download_clients().await {
                Ok(v) => v.as_array().cloned().unwrap_or_default(),
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => Vec::new(),
                Err(e) => return monarr_err_response(&e),
            };
            let redacted: Vec<Value> = clients.into_iter().map(redact_download_client).collect();
            Json(json!({
                "action": name,
                "ok": true,
                "clientCount": redacted.len(),
                "clients": redacted
            }))
            .into_response()
        }
        "getcategories" => Json(json!({
            "options": [
                { "value": "tv", "name": "TV" },
                { "value": "movies", "name": "Movies" },
                { "value": "music", "name": "Music" },
                { "value": "books", "name": "Books" }
            ]
        }))
        .into_response(),
        _ => json_err(
            StatusCode::BAD_REQUEST,
            "unsupported download client action",
        ),
    }
}

// ---------------------------------------------------------------------------
// 4. Config Endpoints: host, downloadclient, development, ui (GET + GET/PUT /{id})
// ---------------------------------------------------------------------------

pub(super) async fn prowlarr_config_host_get_id(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id != 1 {
        return json_err(StatusCode::NOT_FOUND, format!("host config {id} not found"));
    }
    prowlarr_config_host(State(st), live, headers, Query(q)).await
}

pub(super) async fn prowlarr_config_host_update(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id != 1 {
        return json_err(StatusCode::NOT_FOUND, format!("host config {id} not found"));
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "expected a host config object");
    }
    // Fail closed on security-sensitive host auth / bind / TLS mutations over compat API.
    if body
        .get("authenticationMethod")
        .and_then(Value::as_str)
        .is_some_and(|m| m.eq_ignore_ascii_case("none"))
    {
        return json_err(
            StatusCode::FORBIDDEN,
            "disabling authentication via Prowlarr compatibility API is not permitted",
        );
    }
    let mut general_patch = serde_json::Map::new();
    if let Some(level) = body
        .get("logLevel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let lowered = level.to_ascii_lowercase();
        if !matches!(
            lowered.as_str(),
            "trace" | "debug" | "info" | "warn" | "error"
        ) {
            return json_err(StatusCode::BAD_REQUEST, "invalid logLevel");
        }
        general_patch.insert("log_level".to_string(), json!(lowered));
    }
    if let Some(name) = body
        .get("instanceName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if name.len() > 128 || name.chars().any(char::is_control) {
            return json_err(StatusCode::BAD_REQUEST, "invalid instanceName");
        }
        let cleaned = name
            .strip_suffix(" (Prowlarr Compat)")
            .unwrap_or(name)
            .trim();
        if !cleaned.is_empty() {
            general_patch.insert("instance_name".to_string(), json!(cleaned));
        }
    }
    if !general_patch.is_empty() {
        // Fail closed before mutating if current config snapshot is unreadable or malformed.
        if let Err(resp) = read_redacted_config_strict(&st).await {
            return resp;
        }
        if let Err(e) = st
            .control
            .patch_config(json!({ "general": Value::Object(general_patch) }))
            .await
        {
            return monarr_err_response(&e);
        }
        if let Err(resp) = read_redacted_config_strict(&st).await {
            return resp;
        }
    }
    prowlarr_config_host(State(st), live, headers, Query(q)).await
}

pub(super) async fn prowlarr_config_downloadclient_get(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let cfg_val = match read_redacted_config_strict(&st).await {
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
        "autoRedownloadFailedFromInteractiveSearch": false
    }))
    .into_response()
}

pub(super) async fn prowlarr_config_downloadclient_get_id(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("downloadclient config {id} not found"),
        );
    }
    prowlarr_config_downloadclient_get(State(st), live, headers, Query(q)).await
}

pub(super) async fn prowlarr_config_downloadclient_update(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("downloadclient config {id} not found"),
        );
    }
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "expected a downloadclient config object",
        );
    }
    if let Some(cdh) = body
        .get("enableCompletedDownloadHandling")
        .filter(|v| !v.is_null())
    {
        let Some(b) = cdh.as_bool() else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "enableCompletedDownloadHandling must be a boolean",
            );
        };
        if let Err(resp) = read_redacted_config_strict(&st).await {
            return resp;
        }
        if let Err(e) = st
            .control
            .patch_config(json!({ "media": { "auto_import_on_complete": b } }))
            .await
        {
            return monarr_err_response(&e);
        }
        if let Err(resp) = read_redacted_config_strict(&st).await {
            return resp;
        }
    }
    prowlarr_config_downloadclient_get(State(st), live, headers, Query(q)).await
}

async fn load_singleton_pref(
    st: &WebAppState,
    scope: &str,
    default_val: Value,
) -> std::result::Result<Value, Response> {
    let arr = read_compat_scope_array_strict(st, scope).await?;
    Ok(arr
        .into_iter()
        .next()
        .map(|mut row| {
            scrub_arr_secrets_recursive(&mut row);
            row["id"] = json!(1);
            row
        })
        .unwrap_or(default_val))
}

async fn save_singleton_pref(
    st: &WebAppState,
    scope: &str,
    mut val: Value,
) -> std::result::Result<Value, Response> {
    let arr = read_compat_scope_array_strict(st, scope).await?;
    let existing_id = arr
        .first()
        .and_then(|r| r.get("id"))
        .and_then(Value::as_i64);
    scrub_arr_secrets_recursive(&mut val);
    let saved = st
        .control
        .prowlarr_custom_filter_upsert(scope, existing_id, val)
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let mut valid = require_persisted_row_with_id(saved, scope)?;
    scrub_arr_secrets_recursive(&mut valid);
    valid["id"] = json!(1);
    Ok(valid)
}

fn default_dev_config() -> Value {
    json!({
        "id": 1,
        "consoleLogLevel": "",
        "logSql": false,
        "logIndexerResponse": false,
        "logRotate": 50,
        "filterSentryEvents": true
    })
}

pub(super) async fn prowlarr_config_development_get(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    match load_singleton_pref(&st, CONFIG_DEV_SCOPE, default_dev_config()).await {
        Ok(val) => Json(val).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn prowlarr_config_development_get_id(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("development config {id} not found"),
        );
    }
    match load_singleton_pref(&st, CONFIG_DEV_SCOPE, default_dev_config()).await {
        Ok(val) => Json(val).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn prowlarr_config_development_update(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("development config {id} not found"),
        );
    }
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "expected a development config object",
        );
    }
    let console_level = body
        .get("consoleLogLevel")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !console_level.is_empty()
        && !matches!(
            console_level.as_str(),
            "trace" | "debug" | "info" | "warn" | "error"
        )
    {
        return json_err(StatusCode::BAD_REQUEST, "invalid consoleLogLevel");
    }
    let log_rotate = match body.get("logRotate").filter(|v| !v.is_null()) {
        None => 50,
        Some(v) => match v.as_i64().filter(|n| (1..=1000).contains(n)) {
            Some(n) => n,
            None => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "logRotate must be an integer between 1 and 1000",
                )
            }
        },
    };
    let next = json!({
        "id": 1,
        "consoleLogLevel": console_level,
        "logSql": body.get("logSql").and_then(Value::as_bool).unwrap_or(false),
        "logIndexerResponse": body.get("logIndexerResponse").and_then(Value::as_bool).unwrap_or(false),
        "logRotate": log_rotate,
        "filterSentryEvents": body.get("filterSentryEvents").and_then(Value::as_bool).unwrap_or(true)
    });
    match save_singleton_pref(&st, CONFIG_DEV_SCOPE, next).await {
        Ok(saved) => Json(saved).into_response(),
        Err(resp) => resp,
    }
}

fn default_ui_config() -> Value {
    json!({
        "id": 1,
        "firstDayOfWeek": 0,
        "calendarWeekColumnHeader": "ddd M/D",
        "shortDateFormat": "MMM D YYYY",
        "longDateFormat": "dddd, MMMM D YYYY",
        "timeFormat": "h(:mm)a",
        "showRelativeDates": true,
        "enableColorImpairedMode": false,
        "theme": "auto",
        "uiLanguage": 1
    })
}

pub(super) async fn prowlarr_config_ui_get(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    match load_singleton_pref(&st, CONFIG_UI_SCOPE, default_ui_config()).await {
        Ok(val) => Json(val).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn prowlarr_config_ui_get_id(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id != 1 {
        return json_err(StatusCode::NOT_FOUND, format!("ui config {id} not found"));
    }
    match load_singleton_pref(&st, CONFIG_UI_SCOPE, default_ui_config()).await {
        Ok(val) => Json(val).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn prowlarr_config_ui_update(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if id != 1 {
        return json_err(StatusCode::NOT_FOUND, format!("ui config {id} not found"));
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "expected a ui config object");
    }
    let first_day = match body.get("firstDayOfWeek").filter(|v| !v.is_null()) {
        None => 0,
        Some(v) => match v.as_i64().filter(|n| (0..=6).contains(n)) {
            Some(n) => n,
            None => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "firstDayOfWeek must be an integer between 0 and 6",
                )
            }
        },
    };
    let theme = body
        .get("theme")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "auto".to_string());
    if !matches!(theme.as_str(), "auto" | "light" | "dark") {
        return json_err(
            StatusCode::BAD_REQUEST,
            "theme must be auto, light, or dark",
        );
    }
    let ui_lang = match body.get("uiLanguage").filter(|v| !v.is_null()) {
        None => 1,
        Some(v) => match v.as_i64().filter(|n| (1..=100).contains(n)) {
            Some(n) => n,
            None => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "uiLanguage must be a positive integer",
                )
            }
        },
    };
    let safe_str = |key: &str, default: &str| -> String {
        body.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 64 && !s.chars().any(char::is_control))
            .unwrap_or(default)
            .to_string()
    };
    let next = json!({
        "id": 1,
        "firstDayOfWeek": first_day,
        "calendarWeekColumnHeader": safe_str("calendarWeekColumnHeader", "ddd M/D"),
        "shortDateFormat": safe_str("shortDateFormat", "MMM D YYYY"),
        "longDateFormat": safe_str("longDateFormat", "dddd, MMMM D YYYY"),
        "timeFormat": safe_str("timeFormat", "h(:mm)a"),
        "showRelativeDates": body.get("showRelativeDates").and_then(Value::as_bool).unwrap_or(true),
        "enableColorImpairedMode": body.get("enableColorImpairedMode").and_then(Value::as_bool).unwrap_or(false),
        "theme": theme,
        "uiLanguage": ui_lang
    });
    match save_singleton_pref(&st, CONFIG_UI_SCOPE, next).await {
        Ok(saved) => Json(saved).into_response(),
        Err(resp) => resp,
    }
}

// ---------------------------------------------------------------------------
// 5. Confined Filesystem & Confined Secret-Redacted Logs
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub(super) struct ProwlarrFsQuery {
    apikey: Option<String>,
    path: Option<String>,
    #[serde(default, rename = "includeFiles")]
    include_files: bool,
}

async fn allowed_prowlarr_fs_roots(st: &WebAppState) -> Vec<PathBuf> {
    let mut raw_roots = Vec::new();
    if let Ok(cfg_val) = st.control.get_redacted_config().await {
        for ptr in ["/storage/media_roots", "/storage/download_roots"] {
            if let Some(arr) = cfg_val.pointer(ptr).and_then(Value::as_array) {
                for p in arr.iter().filter_map(Value::as_str) {
                    if !p.trim().is_empty() {
                        raw_roots.push(PathBuf::from(p.trim()));
                    }
                }
            }
        }
    }
    tokio::task::spawn_blocking(move || {
        let mut canonical = Vec::new();
        for r in raw_roots {
            if let Ok(c) = std::fs::canonicalize(&r) {
                if !canonical.contains(&c) {
                    canonical.push(c);
                }
            }
        }
        canonical
    })
    .await
    .unwrap_or_default()
}

fn resolve_confined_prowlarr_path(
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
                "requested path is outside configured roots",
            ));
        }
    };
    if !allowed_roots.iter().any(|r| canonical.starts_with(r)) {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "requested path is outside configured roots",
        ));
    }
    Ok(canonical)
}

pub(super) async fn prowlarr_filesystem_browse(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrFsQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let roots = allowed_prowlarr_fs_roots(&st).await;
    let raw_path = q.path.as_deref().map(str::trim).unwrap_or_default();
    if raw_path.is_empty() {
        let directories: Vec<Value> = roots
            .iter()
            .map(|r| {
                let name = r
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| r.to_string_lossy().to_string());
                json!({
                    "type": "folder",
                    "name": name,
                    "path": r.to_string_lossy()
                })
            })
            .collect();
        return Json(json!({
            "parent": Value::Null,
            "directories": directories,
            "files": []
        }))
        .into_response();
    }
    let canonical = match resolve_confined_prowlarr_path(raw_path, &roots) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let canonical_for_walk = canonical.clone();
    let roots_for_walk = roots.clone();
    let include_files = q.include_files;
    let (is_dir, directories, files) = match tokio::task::spawn_blocking(move || {
        if !canonical_for_walk.is_dir() {
            return (false, Vec::new(), Vec::new());
        }
        let mut directories = Vec::new();
        let mut files = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&canonical_for_walk) {
            for entry in rd.flatten().take(MAX_FS_ENTRIES) {
                let entry_path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&entry_path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                // Reject symlinks escaping allowed roots.
                let Ok(canon_entry) = std::fs::canonicalize(&entry_path) else {
                    continue;
                };
                if !roots_for_walk.iter().any(|r| canon_entry.starts_with(r)) {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                let modified = meta
                    .modified()
                    .ok()
                    .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339());
                if meta.is_dir() {
                    directories.push(json!({
                        "type": "folder",
                        "name": name,
                        "path": canon_entry.to_string_lossy(),
                        "lastModified": modified
                    }));
                } else if include_files && meta.is_file() {
                    files.push(json!({
                        "type": "file",
                        "name": name,
                        "path": canon_entry.to_string_lossy(),
                        "size": meta.len(),
                        "lastModified": modified
                    }));
                }
            }
        }
        (true, directories, files)
    })
    .await
    {
        Ok(res) => res,
        Err(_) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "filesystem browse failed",
            )
        }
    };
    if !is_dir {
        return json_err(StatusCode::BAD_REQUEST, "path is not a directory");
    }
    let parent = canonical
        .parent()
        .filter(|p| roots.iter().any(|r| p.starts_with(r)))
        .map(|p| json!(p.to_string_lossy()))
        .unwrap_or(Value::Null);
    Json(json!({
        "parent": parent,
        "directories": directories,
        "files": files
    }))
    .into_response()
}

pub(super) async fn prowlarr_filesystem_type(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrFsQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let raw_path = q.path.as_deref().map(str::trim).unwrap_or_default();
    if raw_path.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "path parameter is required");
    }
    let roots = allowed_prowlarr_fs_roots(&st).await;
    let canonical = match resolve_confined_prowlarr_path(raw_path, &roots) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let kind = if canonical.is_dir() { "folder" } else { "file" };
    Json(json!({ "type": kind })).into_response()
}

async fn resolve_prowlarr_log_dir(st: &WebAppState) -> Option<PathBuf> {
    let cfg_val = st.control.get_redacted_config().await.ok()?;
    let data_dir = cfg_val
        .pointer("/general/data_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    std::fs::canonicalize(PathBuf::from(data_dir).join("logs")).ok()
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ProwlarrLogQuery {
    apikey: Option<String>,
    page: Option<usize>,
    #[serde(rename = "pageSize")]
    page_size: Option<usize>,
}

pub(super) async fn prowlarr_log_list(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrLogQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let page = q.page.unwrap_or(1).max(1);
    let page_size = q.page_size.unwrap_or(20).clamp(1, 100);
    let commands = st
        .control
        .prowlarr_commands_list()
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let total = commands.len();
    let offset = (page - 1).saturating_mul(page_size);
    let records: Vec<Value> = commands
        .into_iter()
        .skip(offset)
        .take(page_size)
        .enumerate()
        .map(|(i, cmd)| {
            let msg = cmd
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("command executed");
            json!({
                "id": cmd.get("id").and_then(Value::as_u64).unwrap_or((offset + i + 1) as u64),
                "time": cmd.get("ended").and_then(Value::as_str).unwrap_or_default(),
                "level": "info",
                "logger": cmd.get("name").and_then(Value::as_str).unwrap_or("ProwlarrCompat"),
                "message": crate::arr_compat::redact_multiline_log_text(msg)
            })
        })
        .collect();
    Json(json!({
        "page": page,
        "pageSize": page_size,
        "sortKey": "time",
        "sortDirection": "descending",
        "totalRecords": total,
        "records": records
    }))
    .into_response()
}

async fn list_confined_log_files(st: &WebAppState, update_only: bool) -> Response {
    let Some(log_dir) = resolve_prowlarr_log_dir(st).await else {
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
                    if update_only && !name.to_ascii_lowercase().contains("update") {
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
    let prefix = if update_only {
        "/prowlarr/api/v1/log/file/update"
    } else {
        "/prowlarr/api/v1/log/file"
    };
    let out: Vec<Value> = entries
        .into_iter()
        .enumerate()
        .map(|(idx, (mtime, name))| {
            let ts = chrono::DateTime::<chrono::Utc>::from(mtime).to_rfc3339();
            json!({
                "id": (idx as u64) + 1,
                "filename": name,
                "lastWriteTime": ts,
                "contentsUrl": format!("{prefix}/{name}"),
                "downloadUrl": format!("{prefix}/{name}")
            })
        })
        .collect();
    Json(Value::Array(out)).into_response()
}

async fn read_confined_log_file(st: &WebAppState, filename: &str, update_only: bool) -> Response {
    if filename.is_empty()
        || filename.len() > 128
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || filename.contains('\0')
        || filename.chars().any(char::is_control)
        || !filename.ends_with(".log")
        || (update_only && !filename.to_ascii_lowercase().contains("update"))
    {
        return json_err(StatusCode::BAD_REQUEST, "invalid log filename");
    }
    let Some(log_dir) = resolve_prowlarr_log_dir(st).await else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("log file '{filename}' not found"),
        );
    };
    let candidate = log_dir.join(filename);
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
    let Ok(raw_bytes) = crate::arr_compat::read_log_tail_bounded(canonical, MAX_LOG_BYTES).await
    else {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, "failed to read log file");
    };
    let text = crate::arr_compat::redact_multiline_log_text(&String::from_utf8_lossy(&raw_bytes));
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        text,
    )
        .into_response()
}

pub(super) async fn prowlarr_log_files_list(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    list_confined_log_files(&st, false).await
}

pub(super) async fn prowlarr_log_file_read(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(filename): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    read_confined_log_file(&st, &filename, false).await
}

pub(super) async fn prowlarr_log_update_files_list(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    list_confined_log_files(&st, true).await
}

pub(super) async fn prowlarr_log_update_file_read(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(filename): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    read_confined_log_file(&st, &filename, true).await
}

// ---------------------------------------------------------------------------
// 6. Localization, Proxy/Notification Actions, System Routes & Update
// ---------------------------------------------------------------------------

pub(super) async fn prowlarr_localization(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    Json(json!({
        "strings": {
            "AppName": "Monarr",
            "Indexers": "Indexers",
            "Search": "Search",
            "History": "History",
            "Settings": "Settings",
            "System": "System"
        }
    }))
    .into_response()
}

pub(super) async fn prowlarr_localization_options(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    Json(json!([
        { "name": "English", "value": "en" }
    ]))
    .into_response()
}

pub(super) async fn prowlarr_proxy_action(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    body: Bytes,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if let Err(msg) = parse_optional_json_object(&body) {
        return json_err(StatusCode::BAD_REQUEST, msg);
    }
    match name.trim().to_ascii_lowercase().as_str() {
        "checkhealth" | "gethosts" => {
            let rows = match st
                .control
                .indexer_resource(IndexerResource::Proxy, IndexerResourceAction::List)
                .await
            {
                Ok(v) => v.as_array().cloned().unwrap_or_default(),
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => Vec::new(),
                Err(e) => return monarr_err_response(&e),
            };
            let options: Vec<Value> = rows
                .into_iter()
                .map(|mut r| {
                    scrub_arr_secrets_recursive(&mut r);
                    json!({
                        "id": r.get("id").cloned().unwrap_or(Value::Null),
                        "name": r.get("name").cloned().unwrap_or(Value::Null),
                        "implementation": r.get("implementation").cloned().unwrap_or(Value::Null)
                    })
                })
                .collect();
            Json(json!({
                "action": name,
                "ok": true,
                "proxyCount": options.len(),
                "options": options
            }))
            .into_response()
        }
        _ => json_err(StatusCode::BAD_REQUEST, "unsupported indexer proxy action"),
    }
}

pub(super) async fn prowlarr_notification_action(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    body: Bytes,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if let Err(msg) = parse_optional_json_object(&body) {
        return json_err(StatusCode::BAD_REQUEST, msg);
    }
    match name.trim().to_ascii_lowercase().as_str() {
        "checkhealth" | "getchannels" => {
            let channels = match st.control.notification_list_channels().await {
                Ok(v) => v
                    .get("channels")
                    .and_then(Value::as_array)
                    .or_else(|| v.as_array())
                    .cloned()
                    .unwrap_or_default(),
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => Vec::new(),
                Err(e) => return monarr_err_response(&e),
            };
            let redacted: Vec<Value> = channels
                .into_iter()
                .map(|mut c| {
                    scrub_arr_secrets_recursive(&mut c);
                    c
                })
                .collect();
            Json(json!({
                "action": name,
                "ok": true,
                "channelCount": redacted.len(),
                "channels": redacted
            }))
            .into_response()
        }
        _ => json_err(StatusCode::BAD_REQUEST, "unsupported notification action"),
    }
}

pub(super) async fn prowlarr_system_routes(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let templates = [
        "/api/v1/system/status",
        "/api/v1/system/task",
        "/api/v1/system/backup",
        "/api/v1/system/routes",
        "/api/v1/health",
        "/api/v1/indexer",
        "/api/v1/indexer/{id}",
        "/api/v1/indexer/{id}/download",
        "/api/v1/indexer/{id}/newznab",
        "/api/v1/indexer/bulk",
        "/api/v1/indexer/test",
        "/api/v1/indexer/testall",
        "/api/v1/indexer/schema",
        "/api/v1/indexerstatus",
        "/api/v1/indexerstats",
        "/api/v1/search",
        "/api/v1/search/bulk",
        "/api/v1/history",
        "/api/v1/history/since",
        "/api/v1/applications",
        "/api/v1/applications/bulk",
        "/api/v1/indexerproxy",
        "/api/v1/downloadclient",
        "/api/v1/notification",
        "/api/v1/appprofile",
        "/api/v1/customfilter",
        "/api/v1/tag",
        "/api/v1/tag/detail",
        "/api/v1/command",
        "/api/v1/config/host",
        "/api/v1/config/downloadclient",
        "/api/v1/config/development",
        "/api/v1/config/ui",
        "/api/v1/filesystem",
        "/api/v1/log",
        "/api/v1/log/file",
        "/api/v1/localization",
        "/api/v1/update",
    ];
    let out: Vec<Value> = templates
        .into_iter()
        .map(|t| json!({ "name": t, "template": t }))
        .collect();
    Json(Value::Array(out)).into_response()
}

pub(super) async fn prowlarr_system_routes_duplicate(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    Json(json!([])).into_response()
}

pub(super) async fn prowlarr_update_list(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    Json(json!([
        {
            "version": env!("CARGO_PKG_VERSION"),
            "branch": "main",
            "installed": true,
            "installable": false,
            "latest": true,
            "changes": { "new": [], "fixed": [] }
        }
    ]))
    .into_response()
}

// ---------------------------------------------------------------------------
// 7. NZBHydra2 Aggregator Compatibility on `torznab_router()`
// ---------------------------------------------------------------------------

fn nzbhydra_xml_error(status: StatusCode, code: u16, description: &str) -> Response {
    let safe = description
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"{code}\" description=\"{safe}\"/>"
    );
    (
        status,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        body,
    )
        .into_response()
}

pub(super) async fn nzbhydra_api_handler(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    gate_verified: Option<Extension<crate::TorznabGateVerified>>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(mut params): Query<BTreeMap<String, String>>,
    body: Bytes,
) -> Response {
    // Support NZBHydra2 form-encoded POST payloads merged with query params.
    if !body.is_empty() && body.len() <= 16 * 1024 {
        for (k, v) in url::form_urlencoded::parse(&body) {
            params
                .entry(k.into_owned())
                .or_insert_with(|| v.into_owned());
        }
    } else if body.len() > 16 * 1024 {
        return nzbhydra_xml_error(StatusCode::PAYLOAD_TOO_LARGE, 201, "Request body too large");
    }

    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);

    let selector = match params.remove("indexers") {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > 512 || trimmed.chars().any(char::is_control) {
                return nzbhydra_xml_error(
                    StatusCode::BAD_REQUEST,
                    201,
                    "Invalid indexers selector",
                );
            }
            trimmed.to_string()
        }
        None => "all".to_string(),
    };

    // Strip NZBHydra-specific optional routing metadata that Torznab query parser ignores.
    params.remove("internalapi");

    torznab_dispatch(
        &st,
        cfg,
        Some(&selector),
        &headers,
        connect_info.map(|Extension(ConnectInfo(sa))| sa),
        gate_verified,
        params,
    )
    .await
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct NzbHydraDownloadQuery {
    apikey: Option<String>,
    indexer: Option<String>,
}

pub(super) async fn nzbhydra_download_handler(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    gate_verified: Option<Extension<crate::TorznabGateVerified>>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(raw_id): AxumPath<String>,
    Query(q): Query<NzbHydraDownloadQuery>,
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

    let trimmed = raw_id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 192
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.chars().any(char::is_control)
    {
        return nzbhydra_xml_error(
            StatusCode::BAD_REQUEST,
            201,
            "Invalid NZBHydra download identifier",
        );
    }

    let (indexer_id, token) = if let Some((ix, tok)) = trimmed.split_once(':') {
        let ix = ix.trim();
        let tok = tok.trim();
        if ix.is_empty() || tok.is_empty() {
            return nzbhydra_xml_error(
                StatusCode::BAD_REQUEST,
                201,
                "Invalid NZBHydra download identifier",
            );
        }
        (ix.to_string(), tok.to_string())
    } else {
        let ix = q
            .indexer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("all")
            .to_string();
        (ix, trimmed.to_string())
    };

    if indexer_id != "all" {
        if let Ok(raw_ix) = st.control.list_indexers().await {
            let list = extract_indexers_array(&raw_ix);
            if !list.is_empty() && unique_prowlarr_id(&raw_ix, &indexer_id).is_none() {
                return nzbhydra_xml_error(StatusCode::NOT_FOUND, 203, "No matching indexer");
            }
        }
    }

    torznab_download_execute(&st, &indexer_id, &token).await
}

// ---------------------------------------------------------------------------
// 8. Monarr Mycelium Local Swarm Torznab Endpoints (`/torznab/swarm/*`)
// ---------------------------------------------------------------------------

const SWARM_TORZNAB_TOKEN_CAP: usize = 4_096;
const SWARM_TORZNAB_TOKEN_TTL_MINS: i64 = 15;
const SWARM_TORZNAB_MAX_ITEMS: usize = 250;
const SWARM_TORZNAB_MAX_TORRENT_BYTES: usize = 16 * 1024 * 1024;

/// Normalized search query passed to an attached [`SwarmTorznabProvider`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SwarmTorznabQuery {
    pub mode: String,
    pub q: Option<String>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub categories: Vec<u32>,
    pub limit: usize,
    pub offset: usize,
}

/// Sanitized catalog release row exposed over `/torznab/swarm/api`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmTorznabItem {
    pub info_hash_v1: String,
    pub raw_info_sha256: String,
    pub title: String,
    pub size_bytes: u64,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub is_freeleech: bool,
    pub upload_volume_factor: f64,
    pub published_at: Option<String>,
    pub quarantined_state: String,
}

/// Trait implemented by the swarm runtime to back `/torznab/swarm/api` and `/torznab/swarm/download/{token}`.
///
/// Attached via `axum::Extension<Arc<dyn SwarmTorznabProvider>>`. When absent or disabled,
/// handlers fail closed with `503 Service Unavailable` XML.
#[async_trait::async_trait]
pub trait SwarmTorznabProvider: Send + Sync {
    fn is_enabled(&self) -> bool {
        true
    }
    async fn search(&self, query: &SwarmTorznabQuery)
        -> monarr_core::Result<Vec<SwarmTorznabItem>>;
    async fn fetch_torrent(&self, raw_info_sha256: &str) -> monarr_core::Result<Vec<u8>>;
}

type SwarmTokenEntry = (String, chrono::DateTime<chrono::Utc>);
type SwarmTokenCacheInner = Arc<std::sync::Mutex<monarr_kernel::LruCache<String, SwarmTokenEntry>>>;

/// Bounded 4,096-entry, 15-minute TTL token store keeping passkeys/hashes opaque on `/torznab/swarm/*`.
#[derive(Clone)]
pub struct SwarmTorznabTokenStore {
    inner: SwarmTokenCacheInner,
}

impl Default for SwarmTorznabTokenStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SwarmTorznabTokenStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(std::sync::Mutex::new(monarr_kernel::LruCache::new(
                SWARM_TORZNAB_TOKEN_CAP,
            ))),
        }
    }

    pub fn issue(&self, raw_info_sha256: &str) -> Option<String> {
        let sha = raw_info_sha256.trim().to_ascii_lowercase();
        if sha.len() < 16 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let tok = uuid::Uuid::new_v4().simple().to_string();
        let exp = chrono::Utc::now() + chrono::Duration::minutes(SWARM_TORZNAB_TOKEN_TTL_MINS);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.insert(tok.clone(), (sha, exp));
        Some(tok)
    }

    pub fn resolve(&self, token: &str) -> Option<String> {
        let key = token.trim().to_string();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (sha, exp) = g.get(&key)?.clone();
        if chrono::Utc::now() >= exp {
            g.remove(&key);
            return None;
        }
        Some(sha)
    }
}

fn swarm_xml_escape(raw: &str) -> String {
    monarr_core::strip_invalid_xml_chars(raw)
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn swarm_torznab_caps_xml() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<caps>\
<server title=\"Monarr Mycelium\"/>\
<limits max=\"250\" default=\"100\"/>\
<searching>\
<search available=\"yes\" supportedParams=\"q\"/>\
<tv-search available=\"yes\" supportedParams=\"q,tvdbid,imdbid,tmdbid,season,ep\"/>\
<movie-search available=\"yes\" supportedParams=\"q,imdbid,tmdbid\"/>\
<music-search available=\"yes\" supportedParams=\"q\"/>\
<book-search available=\"yes\" supportedParams=\"q\"/>\
</searching>\
</caps>"
        .to_string()
}

fn swarm_torznab_rss_xml(items: &[SwarmTorznabItem], tokens: &SwarmTorznabTokenStore) -> String {
    let mut xml = String::with_capacity(2048);
    xml.push_str(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\"><channel>\
<title>Monarr Mycelium</title>\
<description>Monarr Mycelium Local Swarm Catalog</description>",
    );
    for item in items.iter().take(SWARM_TORZNAB_MAX_ITEMS) {
        if item.quarantined_state != "active" {
            continue;
        }
        let sha = item.raw_info_sha256.trim().to_ascii_lowercase();
        if sha.len() != 64
            || !sha
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            continue;
        }
        let Some(tok) = tokens.issue(&sha) else {
            continue;
        };
        let dl_path = format!("/torznab/swarm/download/{tok}");
        xml.push_str("<item><title>");
        xml.push_str(&swarm_xml_escape(&item.title));
        xml.push_str("</title><guid isPermaLink=\"false\">");
        xml.push_str(&swarm_xml_escape(&sha));
        xml.push_str("</guid><link>");
        xml.push_str(&dl_path);
        xml.push_str("</link><size>");
        xml.push_str(&item.size_bytes.to_string());
        xml.push_str("</size>");
        if let Some(ref pub_at) = item.published_at {
            xml.push_str("<pubDate>");
            xml.push_str(&swarm_xml_escape(pub_at));
            xml.push_str("</pubDate>");
        }
        xml.push_str("<enclosure url=\"");
        xml.push_str(&dl_path);
        xml.push_str("\" length=\"");
        xml.push_str(&item.size_bytes.to_string());
        xml.push_str("\" type=\"application/x-bittorrent\"/>");
        xml.push_str("<torznab:attr name=\"size\" value=\"");
        xml.push_str(&item.size_bytes.to_string());
        xml.push_str("\"/>");
        xml.push_str("<torznab:attr name=\"infohash\" value=\"");
        xml.push_str(&swarm_xml_escape(&item.info_hash_v1.to_ascii_lowercase()));
        xml.push_str("\"/>");
        if let Some(s) = item.seeders {
            xml.push_str("<torznab:attr name=\"seeders\" value=\"");
            xml.push_str(&s.to_string());
            xml.push_str("\"/>");
        }
        if let Some(l) = item.leechers {
            xml.push_str("<torznab:attr name=\"peers\" value=\"");
            xml.push_str(&l.to_string());
            xml.push_str("\"/>");
        }
        xml.push_str("<torznab:attr name=\"downloadvolumefactor\" value=\"");
        xml.push_str(if item.is_freeleech { "0" } else { "1" });
        xml.push_str("\"/>");
        let ul_factor = if item.upload_volume_factor.is_finite() && item.upload_volume_factor > 0.0
        {
            item.upload_volume_factor
        } else {
            1.0
        };
        xml.push_str("<torznab:attr name=\"uploadvolumefactor\" value=\"");
        xml.push_str(&ul_factor.to_string());
        xml.push_str("\"/></item>");
    }
    xml.push_str("</channel></rss>");
    xml
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn swarm_torznab_api_handler(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    gate_verified: Option<Extension<crate::TorznabGateVerified>>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    provider: Option<Extension<Arc<dyn SwarmTorznabProvider>>>,
    token_store: Option<Extension<SwarmTorznabTokenStore>>,
    headers: HeaderMap,
    Query(params): Query<BTreeMap<String, String>>,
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
            params.get("apikey").map(String::as_str),
            connect_info.map(|Extension(ConnectInfo(sa))| sa),
        )
        .await
        .is_none()
    {
        return torznab_unauth_xml();
    }
    let Some(Extension(prov)) = provider else {
        return nzbhydra_xml_error(
            StatusCode::SERVICE_UNAVAILABLE,
            500,
            "Monarr Mycelium swarm catalog disabled or unavailable",
        );
    };
    if !prov.is_enabled() {
        return nzbhydra_xml_error(
            StatusCode::SERVICE_UNAVAILABLE,
            500,
            "Monarr Mycelium swarm catalog is disabled",
        );
    }

    let mode = params
        .get("t")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if mode == "caps" {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
            swarm_torznab_caps_xml(),
        )
            .into_response();
    }
    let canonical_mode = match mode.as_str() {
        "search" | "tvsearch" | "movie" | "music" | "book" => mode,
        _ => {
            return nzbhydra_xml_error(
                StatusCode::BAD_REQUEST,
                202,
                "Unsupported Torznab function",
            );
        }
    };

    let categories = match params
        .get("cat")
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        Some(raw) => match raw
            .split(',')
            .map(|c| c.trim().parse::<u32>().ok().filter(|n| *n > 0))
            .collect::<Option<Vec<_>>>()
        {
            Some(v) => v,
            None => return nzbhydra_xml_error(StatusCode::BAD_REQUEST, 201, "Invalid categories"),
        },
        None => Vec::new(),
    };
    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, SWARM_TORZNAB_MAX_ITEMS);
    let offset = params
        .get("offset")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0)
        .min(100_000);
    let query = SwarmTorznabQuery {
        mode: canonical_mode,
        q: params
            .get("q")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        imdb_id: params
            .get("imdbid")
            .map(|s| {
                let t = s.trim();
                if t.starts_with("tt") {
                    t.to_string()
                } else {
                    format!("tt{t}")
                }
            })
            .filter(|s| s.len() > 2),
        tmdb_id: params.get("tmdbid").and_then(|s| s.trim().parse().ok()),
        tvdb_id: params.get("tvdbid").and_then(|s| s.trim().parse().ok()),
        season: params.get("season").and_then(|s| s.trim().parse().ok()),
        episode: params.get("ep").and_then(|s| s.trim().parse().ok()),
        categories,
        limit,
        offset,
    };

    let tokens = token_store
        .map(|Extension(ts)| ts)
        .unwrap_or_else(default_swarm_torznab_tokens);
    match prov.search(&query).await {
        Ok(items) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/rss+xml; charset=utf-8")],
            swarm_torznab_rss_xml(&items, &tokens),
        )
            .into_response(),
        Err(e) => {
            if e.is_module_unavailable() {
                nzbhydra_xml_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    500,
                    "Monarr Mycelium swarm catalog unavailable",
                )
            } else {
                nzbhydra_xml_error(StatusCode::BAD_GATEWAY, 500, "Swarm catalog query failed")
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn swarm_torznab_download_handler(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    gate_verified: Option<Extension<crate::TorznabGateVerified>>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    provider: Option<Extension<Arc<dyn SwarmTorznabProvider>>>,
    token_store: Option<Extension<SwarmTorznabTokenStore>>,
    headers: HeaderMap,
    AxumPath(token): AxumPath<String>,
    Query(q): Query<NzbHydraDownloadQuery>,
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
    let Some(Extension(prov)) = provider else {
        return nzbhydra_xml_error(
            StatusCode::SERVICE_UNAVAILABLE,
            500,
            "Monarr Mycelium swarm catalog disabled or unavailable",
        );
    };
    if !prov.is_enabled() {
        return nzbhydra_xml_error(
            StatusCode::SERVICE_UNAVAILABLE,
            500,
            "Monarr Mycelium swarm catalog is disabled",
        );
    }
    let tok = token.trim();
    if tok.is_empty() || tok.len() > 64 || !tok.bytes().all(|b| b.is_ascii_hexdigit()) {
        return nzbhydra_xml_error(StatusCode::BAD_REQUEST, 201, "Invalid swarm download token");
    }
    let tokens = token_store
        .map(|Extension(ts)| ts)
        .unwrap_or_else(default_swarm_torznab_tokens);
    let Some(raw_sha) = tokens.resolve(tok) else {
        return nzbhydra_xml_error(
            StatusCode::NOT_FOUND,
            203,
            "Swarm download token expired or unknown",
        );
    };
    match prov.fetch_torrent(&raw_sha).await {
        Ok(bytes) => {
            if bytes.is_empty() || bytes.len() > SWARM_TORZNAB_MAX_TORRENT_BYTES {
                return nzbhydra_xml_error(
                    StatusCode::BAD_GATEWAY,
                    500,
                    "Swarm torrent payload size invalid",
                );
            }
            if bytes.first() != Some(&b'd') || bytes.last() != Some(&b'e') {
                return nzbhydra_xml_error(
                    StatusCode::BAD_GATEWAY,
                    500,
                    "Swarm torrent payload is not valid bencode",
                );
            }
            let Some(prefix) = raw_sha.get(..16) else {
                return nzbhydra_xml_error(
                    StatusCode::BAD_GATEWAY,
                    500,
                    "Swarm torrent hash invalid",
                );
            };
            attachment_response(
                bytes,
                "application/x-bittorrent".to_string(),
                format!("{prefix}.torrent"),
            )
        }
        Err(_) => nzbhydra_xml_error(StatusCode::NOT_FOUND, 203, "Swarm torrent unavailable"),
    }
}

fn default_swarm_torznab_tokens() -> SwarmTorznabTokenStore {
    static STORE: std::sync::OnceLock<SwarmTorznabTokenStore> = std::sync::OnceLock::new();
    STORE.get_or_init(SwarmTorznabTokenStore::new).clone()
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, MonarrError, Result};
    use monarr_kernel::ControlPlane;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    type ExtTorznabCall = (Option<String>, BTreeMap<String, String>);

    #[derive(Default)]
    struct ExtMockControl {
        config: Mutex<Value>,
        fail_config_read: Mutex<bool>,
        fail_download_clients_read: Mutex<bool>,
        apps: Mutex<Vec<Value>>,
        proxies: Mutex<Vec<Value>>,
        download_clients: Mutex<Vec<Value>>,
        notifications: Mutex<Vec<Value>>,
        indexers: Mutex<Vec<Value>>,
        patched_configs: Mutex<Vec<Value>>,
        commands: Mutex<(u64, Vec<Value>)>,
        kv_scopes: Mutex<(i64, HashMap<String, Vec<Value>>)>,
        kv_upsert_calls: Mutex<usize>,
        torznab_calls: Mutex<Vec<ExtTorznabCall>>,
        torznab_downloads: Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl ControlPlane for ExtMockControl {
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
            if *self.fail_config_read.lock().unwrap() {
                return Err(MonarrError::Internal("config store offline".into()));
            }
            Ok(self.config.lock().unwrap().clone())
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            self.patched_configs.lock().unwrap().push(patch.clone());
            let mut cfg = self.config.lock().unwrap();
            if let Some(gen_p) = patch.get("general").and_then(Value::as_object) {
                if !cfg.is_object() {
                    *cfg = json!({});
                }
                if cfg.get("general").is_none() {
                    cfg["general"] = json!({});
                }
                for (k, v) in gen_p {
                    cfg["general"][k] = v.clone();
                }
            }
            if let Some(med_p) = patch.get("media").and_then(Value::as_object) {
                if !cfg.is_object() {
                    *cfg = json!({});
                }
                if cfg.get("media").is_none() {
                    cfg["media"] = json!({});
                }
                for (k, v) in med_p {
                    cfg["media"][k] = v.clone();
                }
            }
            Ok(cfg.clone())
        }
        async fn list_indexers(&self) -> Result<Value> {
            Ok(Value::Array(self.indexers.lock().unwrap().clone()))
        }
        async fn prowlarr_download_clients(&self) -> Result<Value> {
            if *self.fail_download_clients_read.lock().unwrap() {
                return Err(MonarrError::Internal(
                    "download client store offline".into(),
                ));
            }
            Ok(Value::Array(self.download_clients.lock().unwrap().clone()))
        }
        async fn indexer_resource(
            &self,
            kind: IndexerResource,
            action: IndexerResourceAction,
        ) -> Result<Value> {
            let slot = match kind {
                IndexerResource::Application => &self.apps,
                IndexerResource::Proxy => &self.proxies,
                _ => return Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers)),
            };
            let mut guard = slot.lock().unwrap();
            match action {
                IndexerResourceAction::List => Ok(Value::Array(guard.clone())),
                IndexerResourceAction::Read(id) => guard
                    .iter()
                    .find(|r| r.get("id").and_then(Value::as_i64) == Some(id))
                    .cloned()
                    .ok_or_else(|| MonarrError::NotFound("not found".into())),
                IndexerResourceAction::Replace(id, mut row) => {
                    let item = guard
                        .iter_mut()
                        .find(|r| r.get("id").and_then(Value::as_i64) == Some(id))
                        .ok_or_else(|| MonarrError::NotFound("not found".into()))?;
                    row["id"] = json!(id);
                    *item = row.clone();
                    Ok(row)
                }
                IndexerResourceAction::Delete(id, _rev) => {
                    let before = guard.len();
                    guard.retain(|r| r.get("id").and_then(Value::as_i64) != Some(id));
                    if guard.len() == before {
                        Err(MonarrError::NotFound("not found".into()))
                    } else {
                        Ok(json!({ "deleted": true }))
                    }
                }
                IndexerResourceAction::Create(row) => {
                    guard.push(row.clone());
                    Ok(row)
                }
            }
        }
        async fn notification_list_channels(&self) -> Result<Value> {
            Ok(json!({ "channels": self.notifications.lock().unwrap().clone() }))
        }
        async fn prowlarr_custom_filters_list(&self, scope: &str) -> Result<Value> {
            let g = self.kv_scopes.lock().unwrap();
            Ok(Value::Array(g.1.get(scope).cloned().unwrap_or_default()))
        }
        async fn prowlarr_custom_filter_upsert(
            &self,
            scope: &str,
            id: Option<i64>,
            mut item: Value,
        ) -> Result<Value> {
            *self.kv_upsert_calls.lock().unwrap() += 1;
            let mut g = self.kv_scopes.lock().unwrap();
            match id {
                None => {
                    g.0 += 1;
                    let nid = g.0;
                    item["id"] = json!(nid);
                    g.1.entry(scope.to_string()).or_default().push(item.clone());
                    Ok(item)
                }
                Some(tid) => {
                    let rows =
                        g.1.get_mut(scope)
                            .ok_or_else(|| MonarrError::NotFound("not found".into()))?;
                    let slot = rows
                        .iter_mut()
                        .find(|r| r.get("id").and_then(Value::as_i64) == Some(tid))
                        .ok_or_else(|| MonarrError::NotFound("not found".into()))?;
                    item["id"] = json!(tid);
                    *slot = item.clone();
                    Ok(item)
                }
            }
        }
        async fn prowlarr_custom_filter_delete(&self, scope: &str, id: i64) -> Result<bool> {
            let mut g = self.kv_scopes.lock().unwrap();
            let Some(rows) = g.1.get_mut(scope) else {
                return Ok(false);
            };
            let before = rows.len();
            rows.retain(|r| r.get("id").and_then(Value::as_i64) != Some(id));
            Ok(rows.len() != before)
        }
        async fn prowlarr_commands_list(&self) -> Result<Value> {
            Ok(Value::Array(self.commands.lock().unwrap().1.clone()))
        }
        async fn torznab_proxy_request_scoped(
            &self,
            indexer_id: Option<&str>,
            query_params: BTreeMap<String, String>,
            _principal: Option<&str>,
        ) -> Result<Value> {
            self.torznab_calls
                .lock()
                .unwrap()
                .push((indexer_id.map(ToOwned::to_owned), query_params));
            Ok(json!({
                "status_code": 200,
                "content_type": "application/xml; charset=utf-8",
                "body": "<?xml version=\"1.0\"?><caps/>"
            }))
        }
        async fn torznab_download_request(
            &self,
            indexer_id: &str,
            token: &str,
        ) -> Result<(Vec<u8>, String, String)> {
            self.torznab_downloads
                .lock()
                .unwrap()
                .push((indexer_id.to_string(), token.to_string()));
            Ok((
                b"<nzb><file/></nzb>".to_vec(),
                "application/x-nzb".to_string(),
                "hydra.nzb".to_string(),
            ))
        }
    }

    fn prowlarr_app(ctrl: Arc<ExtMockControl>) -> Router {
        let cfg = WebConfig {
            auth_token: Some(SecretString::new("ext-key")),
            enable_torznab_proxy: true,
            ..Default::default()
        };
        let state = WebAppState {
            cfg: cfg.clone(),
            control: ctrl,
            mcp: None,
            events: EventBus::new(16),
        };
        prowlarr_router()
            .merge(torznab_router())
            .with_state(state)
            .layer(Extension(crate::EffectiveWebConfig(cfg.into())))
    }

    fn hydra_app(ctrl: Arc<ExtMockControl>) -> Router {
        let cfg = WebConfig {
            torznab_api_key: Some(SecretString::new("hydra-key")),
            ..Default::default()
        };
        let state = WebAppState {
            cfg,
            control: ctrl,
            mcp: None,
            events: EventBus::new(16),
        };
        torznab_router().with_state(state)
    }

    async fn call_json(
        ctrl: Arc<ExtMockControl>,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-api-key", "ext-key");
        let b = if let Some(v) = body {
            req = req.header("content-type", "application/json");
            Body::from(v.to_string())
        } else {
            Body::empty()
        };
        let resp = prowlarr_app(ctrl)
            .oneshot(req.body(b).unwrap())
            .await
            .unwrap();
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (st, val)
    }

    #[tokio::test]
    async fn prowlarr_appprofile_applications_bulk_downloadclient_and_config_parity() {
        let ctrl = Arc::new(ExtMockControl::default());
        *ctrl.config.lock().unwrap() = json!({
            "general": { "instance_name": "Monarr", "log_level": "info" },
            "media": { "auto_import_on_complete": true }
        });
        *ctrl.apps.lock().unwrap() = vec![
            json!({ "id": 1, "name": "Sonarr", "syncLevel": "fullSync", "tags": [1], "revision": 1 }),
            json!({ "id": 2, "name": "Radarr", "syncLevel": "fullSync", "tags": [], "revision": 1 }),
        ];
        *ctrl.download_clients.lock().unwrap() = vec![json!({
            "id": 1,
            "name": "NativeQbit",
            "protocol": "torrent",
            "password": "secret-native-password"
        })];
        *ctrl.proxies.lock().unwrap() = vec![
            json!({ "id": 7, "name": "Socks", "implementation": "Socks5", "password": "proxy-secret" }),
        ];
        *ctrl.notifications.lock().unwrap() =
            vec![json!({ "id": "n1", "name": "Discord", "token": "notif-secret" })];

        // 1. AppProfile CRUD + schema + read-only guard on Standard (id=1).
        let (st, schema) = call_json(
            Arc::clone(&ctrl),
            "GET",
            "/prowlarr/api/v1/appprofile/schema",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(schema["minimumSeeders"], 1);

        let (st_c, created) = call_json(
            Arc::clone(&ctrl),
            "POST",
            "/prowlarr/api/v1/appprofile",
            Some(json!({ "name": "Strict Private", "minimumSeeders": 5 })),
        )
        .await;
        assert_eq!(st_c, StatusCode::CREATED);
        let pid = created["id"].as_i64().unwrap();
        assert!(pid >= 2);

        let (st_std_del, _) = call_json(
            Arc::clone(&ctrl),
            "DELETE",
            "/prowlarr/api/v1/appprofile/1",
            None,
        )
        .await;
        assert_eq!(st_std_del, StatusCode::CONFLICT);

        let (st_u, updated) = call_json(
            Arc::clone(&ctrl),
            "PUT",
            &format!("/prowlarr/api/v1/appprofile/{pid}"),
            Some(json!({ "name": "Updated Private", "minimumSeeders": 10 })),
        )
        .await;
        assert_eq!(st_u, StatusCode::OK);
        assert_eq!(updated["minimumSeeders"], 10);

        let (st_d, _) = call_json(
            Arc::clone(&ctrl),
            "DELETE",
            &format!("/prowlarr/api/v1/appprofile/{pid}"),
            None,
        )
        .await;
        assert_eq!(st_d, StatusCode::OK);

        // 2. Applications bulk PUT & DELETE with preflight.
        let (st_ab_miss, _) = call_json(
            Arc::clone(&ctrl),
            "PUT",
            "/prowlarr/api/v1/applications/bulk",
            Some(json!({ "ids": [1, 999], "syncLevel": "disabled" })),
        )
        .await;
        assert_eq!(st_ab_miss, StatusCode::NOT_FOUND);
        assert_eq!(ctrl.apps.lock().unwrap()[0]["syncLevel"], "fullSync");

        let (st_ab_put, ab_res) = call_json(
            Arc::clone(&ctrl),
            "PUT",
            "/prowlarr/api/v1/applications/bulk",
            Some(
                json!({ "ids": [1, 2], "syncLevel": "disabled", "tags": [3], "applyTags": "add" }),
            ),
        )
        .await;
        assert_eq!(st_ab_put, StatusCode::OK);
        assert_eq!(ab_res.as_array().unwrap().len(), 2);

        let (st_ab_del, ab_del) = call_json(
            Arc::clone(&ctrl),
            "DELETE",
            "/prowlarr/api/v1/applications/bulk",
            Some(json!({ "ids": [2] })),
        )
        .await;
        assert_eq!(st_ab_del, StatusCode::OK);
        assert_eq!(ab_del["deleted"], 1);

        // 3. DownloadClient CRUD/bulk/action redacts secrets & protects native client id=1.
        let (st_dc_c, dc_c) = call_json(
            Arc::clone(&ctrl),
            "POST",
            "/prowlarr/api/v1/downloadclient",
            Some(json!({
                "name": "CompatQB",
                "protocol": "torrent",
                "implementation": "QBittorrent",
                "fields": [
                    { "name": "host", "value": "192.168.10.2" },
                    { "name": "password", "value": "super-secret-pass" }
                ]
            })),
        )
        .await;
        assert_eq!(st_dc_c, StatusCode::CREATED);
        assert!(!dc_c.to_string().contains("super-secret-pass"));
        let dc_id = dc_c["id"].as_i64().unwrap();

        let (st_dc_nat, _) = call_json(
            Arc::clone(&ctrl),
            "DELETE",
            "/prowlarr/api/v1/downloadclient/1",
            None,
        )
        .await;
        assert_eq!(st_dc_nat, StatusCode::CONFLICT);

        let (st_dc_bulk_u, _) = call_json(
            Arc::clone(&ctrl),
            "PUT",
            "/prowlarr/api/v1/downloadclient/bulk",
            Some(json!({ "ids": [dc_id], "enable": false, "priority": 5 })),
        )
        .await;
        assert_eq!(st_dc_bulk_u, StatusCode::OK);

        let (st_dc_act, dc_act) = call_json(
            Arc::clone(&ctrl),
            "POST",
            "/prowlarr/api/v1/downloadclient/action/checkHealth",
            None,
        )
        .await;
        assert_eq!(st_dc_act, StatusCode::OK);
        assert!(!dc_act.to_string().contains("secret-native-password"));

        let (st_dc_bulk_d, _) = call_json(
            Arc::clone(&ctrl),
            "DELETE",
            "/prowlarr/api/v1/downloadclient/bulk",
            Some(json!({ "ids": [dc_id] })),
        )
        .await;
        assert_eq!(st_dc_bulk_d, StatusCode::OK);

        // 4. Config endpoints GET/PUT & fail-closed auth disabling guard.
        let (st_host_forbid, _) = call_json(
            Arc::clone(&ctrl),
            "PUT",
            "/prowlarr/api/v1/config/host/1",
            Some(json!({ "authenticationMethod": "none" })),
        )
        .await;
        assert_eq!(st_host_forbid, StatusCode::FORBIDDEN);

        let (st_host_ok, host_v) = call_json(
            Arc::clone(&ctrl),
            "PUT",
            "/prowlarr/api/v1/config/host/1",
            Some(json!({ "logLevel": "debug" })),
        )
        .await;
        assert_eq!(st_host_ok, StatusCode::OK);
        assert_eq!(host_v["logLevel"], "debug");

        let (st_cd, cd_v) = call_json(
            Arc::clone(&ctrl),
            "PUT",
            "/prowlarr/api/v1/config/downloadclient/1",
            Some(json!({ "enableCompletedDownloadHandling": false })),
        )
        .await;
        assert_eq!(st_cd, StatusCode::OK);
        assert_eq!(cd_v["enableCompletedDownloadHandling"], false);

        let (st_ui, ui_v) = call_json(
            Arc::clone(&ctrl),
            "PUT",
            "/prowlarr/api/v1/config/ui/1",
            Some(json!({ "theme": "dark", "firstDayOfWeek": 1 })),
        )
        .await;
        assert_eq!(st_ui, StatusCode::OK);
        assert_eq!(ui_v["theme"], "dark");

        let (st_dev, dev_v) = call_json(
            Arc::clone(&ctrl),
            "PUT",
            "/prowlarr/api/v1/config/development/1",
            Some(json!({ "logRotate": 25, "logSql": true })),
        )
        .await;
        assert_eq!(st_dev, StatusCode::OK);
        assert_eq!(dev_v["logRotate"], 25);

        // 5. Localization, actions, routes & update.
        let (st_loc, _) = call_json(
            Arc::clone(&ctrl),
            "GET",
            "/prowlarr/api/v1/localization",
            None,
        )
        .await;
        assert_eq!(st_loc, StatusCode::OK);
        let (st_loc_o, _) = call_json(
            Arc::clone(&ctrl),
            "GET",
            "/prowlarr/api/v1/localization/options",
            None,
        )
        .await;
        assert_eq!(st_loc_o, StatusCode::OK);
        let (st_pa, pa_v) = call_json(
            Arc::clone(&ctrl),
            "POST",
            "/prowlarr/api/v1/indexerproxy/action/checkHealth",
            None,
        )
        .await;
        assert_eq!(st_pa, StatusCode::OK);
        assert!(!pa_v.to_string().contains("proxy-secret"));

        let (st_na, na_v) = call_json(
            Arc::clone(&ctrl),
            "POST",
            "/prowlarr/api/v1/notification/action/checkHealth",
            None,
        )
        .await;
        assert_eq!(st_na, StatusCode::OK);
        assert!(!na_v.to_string().contains("notif-secret"));

        let (st_rt, rt_v) = call_json(
            Arc::clone(&ctrl),
            "GET",
            "/prowlarr/api/v1/system/routes",
            None,
        )
        .await;
        assert_eq!(st_rt, StatusCode::OK);
        assert!(!rt_v.as_array().unwrap().is_empty());

        let (st_dup, dup_v) = call_json(
            Arc::clone(&ctrl),
            "GET",
            "/prowlarr/api/v1/system/routes/duplicate",
            None,
        )
        .await;
        assert_eq!(st_dup, StatusCode::OK);
        assert_eq!(dup_v, json!([]));
    }

    #[tokio::test]
    async fn prowlarr_filesystem_and_logs_enforce_confinement_and_redact_secrets() {
        let base = std::env::temp_dir().join(format!(
            "monarr-prowlarr-fs-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let media = base.join("media");
        let logs = base.join("logs");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join("monarr.log"),
            "INFO started\nAuthorization: Bearer tok123\nurl=\"https://user:pass@tracker.example/dl?passkey=topsecret123&apikey=abc999\"\n",
        )
        .unwrap();

        let ctrl = Arc::new(ExtMockControl::default());
        *ctrl.config.lock().unwrap() = json!({
            "general": { "data_dir": base.to_string_lossy() },
            "storage": { "media_roots": [media.to_string_lossy()] }
        });

        // Root escape -> 403 Forbidden.
        let (st_etc, _) = call_json(
            Arc::clone(&ctrl),
            "GET",
            "/prowlarr/api/v1/filesystem?path=/etc",
            None,
        )
        .await;
        assert_eq!(st_etc, StatusCode::FORBIDDEN);

        let (st_etc_t, _) = call_json(
            Arc::clone(&ctrl),
            "GET",
            "/prowlarr/api/v1/filesystem/type?path=/etc",
            None,
        )
        .await;
        assert_eq!(st_etc_t, StatusCode::FORBIDDEN);

        // COMPAT-P1-12: general.data_dir must never be exposed via filesystem browse.
        let encoded_data_dir =
            url::form_urlencoded::byte_serialize(base.to_string_lossy().as_bytes())
                .collect::<String>();
        let (st_data, _) = call_json(
            Arc::clone(&ctrl),
            "GET",
            &format!("/prowlarr/api/v1/filesystem?path={encoded_data_dir}&includeFiles=true"),
            None,
        )
        .await;
        assert_eq!(st_data, StatusCode::FORBIDDEN);

        // Allowed root succeeds.
        let encoded_media =
            url::form_urlencoded::byte_serialize(media.to_string_lossy().as_bytes())
                .collect::<String>();
        let (st_ok, _) = call_json(
            Arc::clone(&ctrl),
            "GET",
            &format!("/prowlarr/api/v1/filesystem?path={encoded_media}"),
            None,
        )
        .await;
        assert_eq!(st_ok, StatusCode::OK);

        // Log file read redacts passkey & apikey, and rejects traversal/non-.log.
        let resp = prowlarr_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/api/v1/log/file/monarr.log")
                    .header("x-api-key", "ext-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let text = String::from_utf8(
            axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(text.contains("INFO started"));
        assert!(!text.contains("[REDACTED_URL]"));
        assert!(!text.contains("tok123"));
        assert!(!text.contains("topsecret123"));
        assert!(!text.contains("abc999"));
        assert!(!text.contains("user:pass@"));

        let (st_bad_log, _) = call_json(
            Arc::clone(&ctrl),
            "GET",
            "/prowlarr/api/v1/log/file/secret.txt",
            None,
        )
        .await;
        assert_eq!(st_bad_log, StatusCode::BAD_REQUEST);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn nzbhydra_routes_enforce_auth_and_delegate_api_and_downloads() {
        let ctrl = Arc::new(ExtMockControl::default());
        *ctrl.indexers.lock().unwrap() =
            vec![json!({ "id": "idx1", "name": "MockNZB", "enabled": true })];

        // Unauthenticated fails closed with 401 XML.
        let unauth = hydra_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/nzbhydra/api?t=caps")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Authenticated GET /nzbhydra/api & POST /nzbhydra/torznab/api forward indexers selector.
        let get_ok = hydra_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/nzbhydra/api?t=caps&indexers=idx1&apikey=hydra-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_ok.status(), StatusCode::OK);

        let post_ok = hydra_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/nzbhydra/torznab/api")
                    .header("x-api-key", "hydra-key")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("t=search&q=dune&indexers=all"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_ok.status(), StatusCode::OK);
        assert_eq!(ctrl.torznab_calls.lock().unwrap().len(), 2);
        assert_eq!(
            ctrl.torznab_calls.lock().unwrap()[0].0.as_deref(),
            Some("idx1")
        );
        assert_eq!(
            ctrl.torznab_calls.lock().unwrap()[1].0.as_deref(),
            Some("all")
        );

        // Authenticated GET /nzbhydra/getnzb/api/{id} serves NZB attachment cleanly.
        let dl_ok = hydra_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/nzbhydra/getnzb/api/idx1:opaque-tok-1?apikey=hydra-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dl_ok.status(), StatusCode::OK);
        assert_eq!(
            ctrl.torznab_downloads.lock().unwrap().as_slice(),
            &[("idx1".to_string(), "opaque-tok-1".to_string())]
        );

        // Unknown indexer or traversal token rejected fail-closed.
        let dl_missing = hydra_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/nzbhydra/getnzb/api/unknown:tok?apikey=hydra-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dl_missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn prowlarr_setters_fail_closed_on_read_errors_and_scrub_nested_secret_canaries() {
        let ctrl = Arc::new(ExtMockControl::default());
        *ctrl.config.lock().unwrap() = json!({
            "general": { "instance_name": "Monarr", "log_level": "info" },
            "media": { "auto_import_on_complete": true }
        });

        // 1. Failed prowlarr_download_clients read -> 0 mutations on POST /downloadclient.
        *ctrl.fail_download_clients_read.lock().unwrap() = true;
        let (st_dc_err, _) = call_json(
            Arc::clone(&ctrl),
            "POST",
            "/prowlarr/api/v1/downloadclient",
            Some(json!({
                "name": "ShouldNotWrite",
                "protocol": "torrent",
                "implementation": "QBittorrent",
                "fields": [{ "name": "host", "value": "192.168.10.2" }]
            })),
        )
        .await;
        assert_eq!(st_dc_err, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(*ctrl.kv_upsert_calls.lock().unwrap(), 0);
        *ctrl.fail_download_clients_read.lock().unwrap() = false;

        // 2. Failed get_redacted_config read -> 0 mutations on PUT /config/host/1 & /config/downloadclient/1.
        *ctrl.fail_config_read.lock().unwrap() = true;
        let (st_host_err, _) = call_json(
            Arc::clone(&ctrl),
            "PUT",
            "/prowlarr/api/v1/config/host/1",
            Some(json!({ "logLevel": "debug" })),
        )
        .await;
        assert_eq!(st_host_err, StatusCode::INTERNAL_SERVER_ERROR);
        let (st_cdc_err, _) = call_json(
            Arc::clone(&ctrl),
            "PUT",
            "/prowlarr/api/v1/config/downloadclient/1",
            Some(json!({ "enableCompletedDownloadHandling": false })),
        )
        .await;
        assert_eq!(st_cdc_err, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(ctrl.patched_configs.lock().unwrap().is_empty());
        *ctrl.fail_config_read.lock().unwrap() = false;

        // 3. Nested secret canary in *arr fields[{name, value, defaultValue, type, privacy}]
        //    is scrubbed BOTH in persisted JSON AND in HTTP responses.
        let canary = "PROWLARR-CANARY-SECRET-664";
        let (st_dc_ok, dc_resp) = call_json(
            Arc::clone(&ctrl),
            "POST",
            "/prowlarr/api/v1/downloadclient",
            Some(json!({
                "name": "CanaryClient",
                "protocol": "torrent",
                "implementation": "QBittorrent",
                "fields": [
                    { "name": "host", "value": "192.168.10.2" },
                    { "name": "password", "value": canary, "defaultValue": canary },
                    { "name": "customField", "type": "password", "value": canary },
                    { "name": "apiSecret", "privacy": "apiKey", "value": canary }
                ]
            })),
        )
        .await;
        assert_eq!(st_dc_ok, StatusCode::CREATED);
        assert!(!dc_resp.to_string().contains(canary));
        let stored_all = serde_json::to_string(&ctrl.kv_scopes.lock().unwrap().1).unwrap();
        assert!(
            !stored_all.contains(canary),
            "secret canary leaked into persisted store: {stored_all}"
        );
    }

    #[tokio::test]
    async fn prowlarr_ping_api_and_synced_app_proxy_routes_enforce_auth_and_disabled_guards() {
        let ctrl = Arc::new(ExtMockControl::default());
        *ctrl.indexers.lock().unwrap() = vec![
            json!({ "id": "idx-enabled", "name": "EnabledIx", "enabled": true }),
            json!({ "id": "idx-disabled", "name": "DisabledIx", "enabled": false }),
        ];

        // 1. GET & HEAD /prowlarr/ping -> 200 OK {"status":"OK"}.
        let ping_get = prowlarr_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/prowlarr/ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ping_get.status(), StatusCode::OK);
        let ping_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(ping_get.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ping_body, json!({ "status": "OK" }));

        let ping_head = prowlarr_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri("/prowlarr/ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ping_head.status(), StatusCode::OK);

        let ping_post = prowlarr_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/prowlarr/ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ping_post.status(), StatusCode::METHOD_NOT_ALLOWED);

        // 2. /prowlarr/api requires auth and returns {"current":"v1",...}.
        let api_unauth = prowlarr_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/api")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(api_unauth.status(), StatusCode::UNAUTHORIZED);

        let (st_api, api_body) = call_json(Arc::clone(&ctrl), "GET", "/prowlarr/api", None).await;
        assert_eq!(st_api, StatusCode::OK);
        assert_eq!(api_body["current"], "v1");

        // 3. /prowlarr/{id}/api supports GET & POST, resolves numeric stable ID, rejects disabled/unauth.
        let unauth_proxy = prowlarr_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/idx-enabled/api?t=caps")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_proxy.status(), StatusCode::UNAUTHORIZED);

        let stable_enabled = prowlarr_stable_id("idx-enabled");
        let stable_disabled = prowlarr_stable_id("idx-disabled");
        let get_proxy = prowlarr_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/prowlarr/{stable_enabled}/api?t=caps&apikey=ext-key"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_proxy.status(), StatusCode::OK);

        let post_proxy = prowlarr_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/prowlarr/{stable_enabled}/api?apikey=ext-key"))
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("t=caps"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_proxy.status(), StatusCode::OK);
        assert_eq!(
            ctrl.torznab_calls
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .0
                .as_deref(),
            Some("idx-enabled")
        );

        for disabled_uri in [
            format!("/prowlarr/{stable_disabled}/api?t=caps&apikey=ext-key"),
            "/prowlarr/idx-disabled/api?t=caps&apikey=ext-key".to_string(),
            format!("/prowlarr/{stable_disabled}/download?token=tok&apikey=ext-key"),
            "/prowlarr/idx-disabled/download?token=tok&apikey=ext-key".to_string(),
        ] {
            let r = prowlarr_app(Arc::clone(&ctrl))
                .oneshot(
                    Request::builder()
                        .uri(&disabled_uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "uri={disabled_uri}");
        }

        // 4. Unauth /prowlarr/{id}/download fails closed; valid download succeeds for enabled numeric stable ID.
        let dl_unauth = prowlarr_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/prowlarr/{stable_enabled}/download?token=tok-valid"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dl_unauth.status(), StatusCode::UNAUTHORIZED);

        let dl_ok = prowlarr_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/prowlarr/{stable_enabled}/download?token=tok-valid&apikey=ext-key"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dl_ok.status(), StatusCode::OK);
        assert_eq!(
            ctrl.torznab_downloads.lock().unwrap().as_slice(),
            &[("idx-enabled".to_string(), "tok-valid".to_string())]
        );
    }

    struct MockSwarmTorznab {
        enabled: bool,
        items: Vec<SwarmTorznabItem>,
        torrent: Vec<u8>,
    }

    #[async_trait]
    impl SwarmTorznabProvider for MockSwarmTorznab {
        fn is_enabled(&self) -> bool {
            self.enabled
        }

        async fn search(
            &self,
            _query: &SwarmTorznabQuery,
        ) -> monarr_core::Result<Vec<SwarmTorznabItem>> {
            Ok(self.items.clone())
        }

        async fn fetch_torrent(&self, _raw_info_sha256: &str) -> monarr_core::Result<Vec<u8>> {
            Ok(self.torrent.clone())
        }
    }

    #[tokio::test]
    async fn swarm_torznab_fails_closed_when_absent_or_disabled_and_emits_zero_passkeys() {
        let ctrl = Arc::new(ExtMockControl::default());

        // 1. Absent provider -> fail-closed 503.
        let r_absent = hydra_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/torznab/swarm/api?t=caps&apikey=hydra-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_absent.status(), StatusCode::SERVICE_UNAVAILABLE);

        // 2. Disabled provider -> fail-closed 503.
        let disabled_prov: Arc<dyn SwarmTorznabProvider> = Arc::new(MockSwarmTorznab {
            enabled: false,
            items: vec![],
            torrent: vec![],
        });
        let r_disabled = hydra_app(Arc::clone(&ctrl))
            .layer(Extension(disabled_prov))
            .oneshot(
                Request::builder()
                    .uri("/torznab/swarm/api?t=search&q=dune&apikey=hydra-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_disabled.status(), StatusCode::SERVICE_UNAVAILABLE);

        // 3. Wrong API key -> 401.
        let active_sha = "d".repeat(64);
        let tokens = SwarmTorznabTokenStore::new();
        let active_prov: Arc<dyn SwarmTorznabProvider> = Arc::new(MockSwarmTorznab {
            enabled: true,
            items: vec![
                SwarmTorznabItem {
                    info_hash_v1: "a".repeat(40),
                    raw_info_sha256: active_sha.clone(),
                    title: "Dune.2024.2160p.DV-MYC".into(),
                    size_bytes: 1_234_567,
                    seeders: Some(9),
                    leechers: Some(2),
                    is_freeleech: true,
                    upload_volume_factor: 2.0,
                    published_at: Some("Sat, 26 Dec 2026 00:00:00 +0000".into()),
                    quarantined_state: "active".into(),
                },
                SwarmTorznabItem {
                    info_hash_v1: "b".repeat(40),
                    raw_info_sha256: "e".repeat(64),
                    title: "Hidden.Quarantined".into(),
                    size_bytes: 100,
                    seeders: Some(1),
                    leechers: Some(0),
                    is_freeleech: false,
                    upload_volume_factor: 1.0,
                    published_at: None,
                    quarantined_state: "soft_quarantined".into(),
                },
            ],
            torrent: b"d4:infod1:ai1eee".to_vec(),
        });
        let app = hydra_app(Arc::clone(&ctrl))
            .layer(Extension(active_prov))
            .layer(Extension(tokens));

        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/torznab/swarm/api?t=caps&apikey=wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        // 4. All modes (caps, search, tvsearch, movie, music, book) succeed.
        for mode in ["caps", "search", "tvsearch", "movie", "music", "book"] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/torznab/swarm/api?t={mode}&apikey=hydra-key"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "mode={mode}");
        }

        // 5. XML emits opaque download token, hides quarantined, leaks zero passkeys/apikeys.
        let r_search = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/torznab/swarm/api?t=search&q=dune&apikey=hydra-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = String::from_utf8(
            axum::body::to_bytes(r_search.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("Dune.2024.2160p.DV-MYC"));
        assert!(
            body.contains("<torznab:attr name=\"size\" value=\""),
            "Torznab RSS must include torznab:attr size: {body}"
        );
        assert!(!body.contains("Hidden.Quarantined"));
        assert!(!body.contains("passkey"));
        assert!(!body.contains("hydra-key"));
        let tok = body
            .split_once("/torznab/swarm/download/")
            .unwrap()
            .1
            .split(['<', '"'])
            .next()
            .unwrap();

        // 6. Opaque token downloads verified bencoded .torrent; bad token returns 400/404.
        let r_dl = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/torznab/swarm/download/{tok}?apikey=hydra-key"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_dl.status(), StatusCode::OK);
        assert_eq!(
            r_dl.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/x-bittorrent")
        );

        let r_bad_tok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/torznab/swarm/download/not-hex!token?apikey=hydra-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bad_tok.status(), StatusCode::BAD_REQUEST);

        let r_unknown_tok = app
            .oneshot(
                Request::builder()
                    .uri(
                        "/torznab/swarm/download/0123456789abcdef0123456789abcdef?apikey=hydra-key",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unknown_tok.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn swarm_torznab_token_store_rejects_short_or_non_hex_sha() {
        let store = SwarmTorznabTokenStore::new();
        assert!(store.issue("").is_none());
        assert!(store.issue("abc").is_none());
        assert!(store.issue(&"a".repeat(15)).is_none());
        assert!(store.issue("zzzzzzzzzzzzzzzz").is_none());
        let valid = "A1b2C3d4E5f60718";
        let tok = store.issue(valid).expect("16-char hex sha accepted");
        assert_eq!(store.resolve(&tok).as_deref(), Some("a1b2c3d4e5f60718"));
    }
}
