//! Lidarr v1 integration (importlist/indexer/downloadclient/notification/metadata),
//! confined filesystem/log/mediacover, config, system, and utility handlers backed
//! strictly by `ControlPlane` (zero volatile stores, full secret redaction).

use super::extended::{
    extract_paging, extract_profile_vec, paginate_records, parse_json_object, profile_numeric_id,
    validate_canonical_abs_path, MAX_BATCH_IDS,
};
use super::{
    json_err, monarr_err_response, parse_bool_exact, parse_positive_i32_exact,
    parse_positive_i32_json, reject_detail_query, reject_duplicate_param, WebAppState,
};
use crate::arr_compat::{row_compat_id, take_by_compat_id};
use axum::body::Bytes;
use axum::extract::{Extension, OriginalUri, Path as AxumPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use monarr_core::secret::redact_json_secrets;
use monarr_core::{redact_audit_detail, redact_url_secrets, MediaKind, MonarrError, SecretString};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const METADATA_CONSUMER_DOMAIN: &str = "lidarr_metadata_consumer";
const DOWNLOAD_CLIENT_DOMAIN: &str = "lidarr_download_client";
const MAX_LOG_BYTES: usize = 256 * 1024;
const REDACTED: &str = "[REDACTED]";

fn normalize_secret_key(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_secret_field_name(name: &str) -> bool {
    let norm = normalize_secret_key(name);
    norm.contains("password")
        || norm.contains("passkey")
        || norm.contains("apikey")
        || norm.contains("secret")
        || norm.contains("token")
        || norm.contains("cookie")
        || norm.contains("auth")
        || norm.contains("credential")
        || norm == "pin"
        || norm.ends_with("pin")
        || norm.contains("privatekey")
        || norm.contains("accesskey")
}

fn is_secret_field_descriptor(map: &serde_json::Map<String, Value>) -> bool {
    let name_sensitive = map
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(is_secret_field_name);
    let type_sensitive = map
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("password"));
    let privacy_sensitive = map.get("privacy").and_then(Value::as_str).is_some_and(|p| {
        let norm = normalize_secret_key(p);
        norm == "password" || norm == "apikey" || norm == "secret" || norm == "token"
    });
    name_sensitive || type_sensitive || privacy_sensitive
}

fn scrub_string_value(raw: &str) -> String {
    let low = raw.to_ascii_lowercase();
    if raw.contains("://")
        || low.contains("apikey=")
        || low.contains("api_key=")
        || low.contains("token=")
        || low.contains("passkey=")
        || low.contains("password=")
        || low.contains("secret=")
    {
        redact_url_secrets(raw)
    } else {
        raw.to_string()
    }
}

fn redact_field_slot(slot: &mut Value) {
    match slot {
        Value::String(s) => {
            if !s.trim().is_empty() && s != REDACTED {
                *slot = json!(REDACTED);
            }
        }
        Value::Number(_) => {
            *slot = json!(REDACTED);
        }
        Value::Object(_) | Value::Array(_) => {
            redact_integration_secrets_inner(slot);
        }
        Value::Null | Value::Bool(_) => {}
    }
}

fn redact_integration_secrets_inner(val: &mut Value) {
    match val {
        Value::Object(map) => {
            if is_secret_field_descriptor(map) {
                for key in ["value", "defaultValue"] {
                    if let Some(slot) = map.get_mut(key) {
                        redact_field_slot(slot);
                    }
                }
            }
            for (k, v) in map.iter_mut() {
                if is_secret_field_name(k) {
                    redact_field_slot(v);
                } else if let Some(s) = v.as_str() {
                    let scrubbed = scrub_string_value(s);
                    if scrubbed != s {
                        *v = json!(scrubbed);
                    }
                } else {
                    redact_integration_secrets_inner(v);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                redact_integration_secrets_inner(item);
            }
        }
        Value::String(s) => {
            let scrubbed = scrub_string_value(s);
            if scrubbed != *s {
                *s = scrubbed;
            }
        }
        _ => {}
    }
}

/// Recursively scrub secrets from top-level keys, nested URLs, and `*arr`
/// `fields: [{"name": ..., "value": ..., "defaultValue": ..., "type": ..., "privacy": ...}]`
/// descriptors BOTH before persisting to `ControlPlane` AND before returning HTTP responses.
pub(super) fn redact_integration_secrets(val: &mut Value) {
    redact_json_secrets(val);
    redact_integration_secrets_inner(val);
}

/// Fail closed with `403 Forbidden` when `status_json().runtime_mutations_locked == true`,
/// or propagate/fail closed on unreadable or malformed status payloads before any mutation.
pub(super) async fn enforce_runtime_mutations_unlocked(st: &WebAppState) -> Result<(), Response> {
    let status = st
        .control
        .status_json()
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let Some(obj) = status.as_object() else {
        return Err(json_err(
            StatusCode::BAD_GATEWAY,
            "invalid status payload from control plane",
        ));
    };
    if obj.get("runtime_mutations_locked").and_then(Value::as_bool) == Some(true) {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "runtime mutations are currently locked",
        ));
    }
    Ok(())
}

/// Read `get_redacted_config()` fail-closed and validate its top-level/nested container shapes
/// so callers never silently default over missing/malformed config before mutating.
pub(super) async fn load_validated_config(st: &WebAppState) -> Result<Value, Response> {
    let cfg = st
        .control
        .get_redacted_config()
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let Some(obj) = cfg.as_object() else {
        return Err(json_err(
            StatusCode::BAD_GATEWAY,
            "malformed configuration payload from control plane: expected JSON object",
        ));
    };
    for section in ["general", "media", "web", "storage"] {
        if let Some(val) = obj.get(section) {
            if !val.is_null() && !val.is_object() {
                return Err(json_err(
                    StatusCode::BAD_GATEWAY,
                    format!("malformed configuration section '{section}': expected JSON object"),
                ));
            }
        }
    }
    if let Some(storage) = obj.get("storage").and_then(Value::as_object) {
        for list_key in ["media_roots", "download_roots"] {
            if let Some(val) = storage.get(list_key) {
                if !val.is_null() {
                    let Some(arr) = val.as_array() else {
                        return Err(json_err(
                            StatusCode::BAD_GATEWAY,
                            format!(
                                "malformed configuration 'storage.{list_key}': expected JSON array"
                            ),
                        ));
                    };
                    if arr.iter().any(|entry| !entry.is_string()) {
                        return Err(json_err(
                            StatusCode::BAD_GATEWAY,
                            format!(
                                "malformed configuration 'storage.{list_key}': expected array of path strings"
                            ),
                        ));
                    }
                }
            }
        }
    }
    Ok(cfg)
}

/// Ensure an authoritative write readback is a JSON object (fail closed with `502 Bad Gateway`
/// instead of falling back to raw request payloads or invented IDs).
pub(super) fn validate_authoritative_readback(
    mut val: Value,
    resource: &str,
    require_id: bool,
) -> Result<Value, Response> {
    let Some(obj) = val.as_object() else {
        return Err(json_err(
            StatusCode::BAD_GATEWAY,
            format!(
                "uncertain write outcome for {resource}: missing authoritative object readback"
            ),
        ));
    };
    if require_id {
        let has_id = obj.get("id").is_some_and(|id| {
            id.as_u64().is_some_and(|n| n > 0) || id.as_str().is_some_and(|s| !s.trim().is_empty())
        });
        if !has_id {
            return Err(json_err(
                StatusCode::BAD_GATEWAY,
                format!(
                    "uncertain write outcome for {resource}: authoritative readback missing id"
                ),
            ));
        }
    }
    redact_integration_secrets(&mut val);
    Ok(val)
}

fn require_non_null_array_or_collection(
    val: Value,
    resource: &str,
) -> Result<Vec<Value>, Response> {
    if let Some(arr) = val.as_array() {
        return Ok(arr.clone());
    }
    if let Some(obj) = val.as_object() {
        for key in [
            "items", "profiles", "records", "channels", "indexers", "clients", "configs",
        ] {
            if let Some(v) = obj.get(key) {
                if let Some(arr) = v.as_array() {
                    return Ok(arr.clone());
                }
                return Err(json_err(
                    StatusCode::BAD_GATEWAY,
                    format!("malformed {resource} response: '{key}' is not an array"),
                ));
            }
        }
    }
    Err(json_err(
        StatusCode::BAD_GATEWAY,
        format!("malformed {resource} response from control plane: expected array"),
    ))
}

fn verify_lidarr_endpoint_auth(
    cfg: &monarr_core::config::WebConfig,
    headers: &HeaderMap,
    raw_query: &str,
    allow_query_apikey: bool,
) -> Result<(), Response> {
    let expected = cfg
        .lidarr_compat_api_key
        .as_ref()
        .filter(|s| !s.expose_secret().trim().is_empty());
    let Some(expected_key) = expected else {
        return Ok(());
    };

    if let Some(raw) = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if SecretString::new(raw.to_string()) == *expected_key {
            return Ok(());
        }
    }
    if allow_query_apikey {
        for (k, v) in url::form_urlencoded::parse(raw_query.as_bytes()) {
            if k.eq_ignore_ascii_case("apikey") {
                let trimmed = v.trim();
                if !trimmed.is_empty() && SecretString::new(trimmed.to_string()) == *expected_key {
                    return Ok(());
                }
            }
        }
    }
    Err(json_err(StatusCode::UNAUTHORIZED, "Unauthorized"))
}

fn redacted_list(raw: Value) -> Vec<Value> {
    extract_profile_vec(raw)
        .into_iter()
        .enumerate()
        .map(|(idx, mut row)| {
            let nid = profile_numeric_id(&row, idx);
            redact_integration_secrets(&mut row);
            if let Some(obj) = row.as_object_mut() {
                obj.insert("id".into(), json!(nid));
            }
            row
        })
        .collect()
}

fn validate_action_name(raw: &str) -> Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid action name: expected 1..=64 ASCII identifier characters",
        ));
    }
    Ok(trimmed.to_string())
}

// ============================================================================
// Import Lists (`/api/v1/importlist*`)
// ============================================================================

pub(super) async fn import_list_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let raw = match st.control.list_import_lists(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    Json(redacted_list(raw)).into_response()
}

pub(super) async fn import_list_get(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let raw = match st.control.list_import_lists(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    match redacted_list(raw)
        .into_iter()
        .find(|r| r.get("id").and_then(Value::as_u64) == Some(target_id))
    {
        Some(row) => Json(row).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("importlist {target_id} not found"),
        ),
    }
}

pub(super) async fn import_list_create(State(st): State<WebAppState>, body: Bytes) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "importlist requires non-empty 'name'",
        );
    }
    obj.insert("media_kind".into(), json!("music"));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_import_list(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "importlist", false) {
            Ok(clean) => (StatusCode::CREATED, Json(clean)).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn import_list_update(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    obj.insert("id".into(), json!(target_id));
    obj.insert("media_kind".into(), json!("music"));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_import_list(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "importlist", false) {
            Ok(clean) => Json(clean).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn import_list_delete(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st.control.delete_import_list(&target_id.to_string()).await {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn import_list_bulk_update(
    State(st): State<WebAppState>,
    body: Bytes,
) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_ids) = obj.get("ids").and_then(Value::as_array) else {
        return json_err(StatusCode::BAD_REQUEST, "missing required 'ids' array");
    };
    if raw_ids.is_empty() || raw_ids.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'ids' must contain 1..={MAX_BATCH_IDS} positive IDs"),
        );
    }
    let mut ids = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        match parse_positive_i32_json(raw, "ids[]") {
            Ok(v) => ids.push(v),
            Err(resp) => return resp,
        }
    }
    let existing = match st.control.list_import_lists(Some(MediaKind::Music)).await {
        Ok(v) => match require_non_null_array_or_collection(v, "importlist") {
            Ok(arr) => arr,
            Err(resp) => return resp,
        },
        Err(e) => return monarr_err_response(&e),
    };
    let mut planned = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(mut row) = existing
            .iter()
            .enumerate()
            .find(|(i, r)| profile_numeric_id(r, *i) == id)
            .map(|(_, r)| r.clone())
        else {
            return json_err(StatusCode::NOT_FOUND, format!("importlist {id} not found"));
        };
        if let Some(map) = row.as_object_mut() {
            for field in [
                "enableAutomaticAdd",
                "qualityProfileId",
                "metadataProfileId",
                "rootFolderPath",
            ] {
                if let Some(val) = obj.get(field) {
                    if field == "rootFolderPath" {
                        if let Some(s) = val.as_str() {
                            if let Err(resp) = validate_canonical_abs_path(s, "rootFolderPath") {
                                return resp;
                            }
                        }
                    }
                    map.insert(field.into(), val.clone());
                }
            }
            map.insert("id".into(), json!(id));
            map.insert("media_kind".into(), json!("music"));
        }
        redact_integration_secrets(&mut row);
        planned.push(row);
    }
    let mut out = Vec::with_capacity(planned.len());
    for row in planned {
        match st.control.upsert_import_list(row).await {
            Ok(v) => match validate_authoritative_readback(v, "importlist", false) {
                Ok(clean) => out.push(clean),
                Err(resp) => return resp,
            },
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(out).into_response()
}

pub(super) async fn import_list_bulk_delete(
    State(st): State<WebAppState>,
    body: Bytes,
) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_ids) = obj.get("ids").and_then(Value::as_array) else {
        return json_err(StatusCode::BAD_REQUEST, "missing required 'ids' array");
    };
    if raw_ids.is_empty() || raw_ids.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'ids' must contain 1..={MAX_BATCH_IDS} positive IDs"),
        );
    }
    let mut ids = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        match parse_positive_i32_json(raw, "ids[]") {
            Ok(v) => ids.push(v),
            Err(resp) => return resp,
        }
    }
    for id in ids {
        if let Err(e) = st.control.delete_import_list(&id.to_string()).await {
            return monarr_err_response(&e);
        }
    }
    Json(json!({})).into_response()
}

pub(super) async fn import_list_schema(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!([
        {
            "name": "ListenBrainz",
            "implementation": "ListenBrainzImport",
            "implementationName": "ListenBrainz",
            "configContract": "ListenBrainzSettings",
            "fields": [{ "name": "userName", "label": "Username", "type": "textbox" }]
        },
        {
            "name": "Last.fm",
            "implementation": "LastFmImport",
            "implementationName": "Last.fm",
            "configContract": "LastFmSettings",
            "fields": [{ "name": "userId", "label": "User ID", "type": "textbox" }]
        }
    ]))
    .into_response()
}

pub(super) async fn import_list_test(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if let Some(id) = obj.get("id").and_then(Value::as_u64) {
        match st.control.sync_import_list(&id.to_string()).await {
            Ok(_) => {
                Json(json!({ "id": id, "isValid": true, "validationFailures": [] })).into_response()
            }
            Err(e) => Json(json!({
                "id": id,
                "isValid": false,
                "validationFailures": [{ "errorMessage": redact_audit_detail(&e.to_string()) }]
            }))
            .into_response(),
        }
    } else {
        Json(json!({ "isValid": true, "validationFailures": [] })).into_response()
    }
}

pub(super) async fn import_list_testall(State(st): State<WebAppState>) -> Response {
    let raw = match st.control.list_import_lists(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let mut results = Vec::new();
    for row in redacted_list(raw) {
        let id = row.get("id").and_then(Value::as_u64).unwrap_or(0);
        match st.control.sync_import_list(&id.to_string()).await {
            Ok(_) => results.push(json!({ "id": id, "isValid": true, "validationFailures": [] })),
            Err(e) => results.push(json!({
                "id": id,
                "isValid": false,
                "validationFailures": [{ "errorMessage": redact_audit_detail(&e.to_string()) }]
            })),
        }
    }
    Json(results).into_response()
}

pub(super) async fn import_list_action(
    State(st): State<WebAppState>,
    AxumPath(raw_name): AxumPath<String>,
    body: Bytes,
) -> Response {
    let action = match validate_action_name(&raw_name) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let obj = if body.is_empty() {
        serde_json::Map::new()
    } else {
        match parse_json_object(&body) {
            Ok(m) => m,
            Err(resp) => return resp,
        }
    };
    if action.eq_ignore_ascii_case("sync") {
        if let Some(id) = obj.get("id").and_then(Value::as_u64) {
            return match st.control.sync_import_list(&id.to_string()).await {
                Ok(v) => Json(v).into_response(),
                Err(e) => monarr_err_response(&e),
            };
        }
    }
    Json(json!({ "action": action, "options": [] })).into_response()
}

// ============================================================================
// Indexers (`/api/v1/indexer*`, `/api/v1/indexerflag`)
// ============================================================================

/// Indexers are shared by every app, and Lidarr shows them in the same shape as Sonarr.
async fn indexers(st: &WebAppState) -> Result<Vec<Value>, Response> {
    let rows = crate::sonarr_compat::collect_sonarr_indexers(st).await?;
    Ok(rows.into_iter().map(|(_, _, dto)| dto).collect())
}

pub(super) async fn indexer_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    match indexers(&st).await {
        Ok(rows) => Json(rows).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn indexer_get(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match indexers(&st)
        .await
        .and_then(|rows| take_by_compat_id(rows, target_id, "indexer", row_compat_id))
    {
        Ok(row) => Json(row).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn indexer_create(State(st): State<WebAppState>, body: Bytes) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        return json_err(StatusCode::BAD_REQUEST, "indexer requires non-empty 'name'");
    }
    obj.insert("media_kind".into(), json!("music"));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_native_indexer(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "indexer", false) {
            Ok(clean) => (StatusCode::CREATED, Json(clean)).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn indexer_update(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    obj.insert("id".into(), json!(target_id));
    obj.insert("media_kind".into(), json!("music"));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_native_indexer(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "indexer", false) {
            Ok(clean) => Json(clean).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn indexer_delete(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st
        .control
        .delete_native_indexer(&target_id.to_string())
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn indexer_bulk_update(State(st): State<WebAppState>, body: Bytes) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_ids) = obj.get("ids").and_then(Value::as_array) else {
        return json_err(StatusCode::BAD_REQUEST, "missing required 'ids' array");
    };
    if raw_ids.is_empty() || raw_ids.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'ids' must contain 1..={MAX_BATCH_IDS} positive IDs"),
        );
    }
    let mut ids = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        match parse_positive_i32_json(raw, "ids[]") {
            Ok(v) => ids.push(v),
            Err(resp) => return resp,
        }
    }
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let mut patch = serde_json::Map::new();
        for field in [
            "enableRss",
            "enableAutomaticSearch",
            "enableInteractiveSearch",
            "priority",
        ] {
            if let Some(v) = obj.get(field) {
                patch.insert(field.into(), v.clone());
            }
        }
        let mut payload = Value::Object(patch);
        redact_integration_secrets(&mut payload);
        match st
            .control
            .patch_runtime_indexer(&id.to_string(), payload)
            .await
        {
            Ok(v) => match validate_authoritative_readback(v, "indexer", false) {
                Ok(clean) => out.push(clean),
                Err(resp) => return resp,
            },
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(out).into_response()
}

pub(super) async fn indexer_bulk_delete(State(st): State<WebAppState>, body: Bytes) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_ids) = obj.get("ids").and_then(Value::as_array) else {
        return json_err(StatusCode::BAD_REQUEST, "missing required 'ids' array");
    };
    if raw_ids.is_empty() || raw_ids.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'ids' must contain 1..={MAX_BATCH_IDS} positive IDs"),
        );
    }
    let mut ids = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        match parse_positive_i32_json(raw, "ids[]") {
            Ok(v) => ids.push(v),
            Err(resp) => return resp,
        }
    }
    for id in ids {
        if let Err(e) = st.control.delete_native_indexer(&id.to_string()).await {
            return monarr_err_response(&e);
        }
    }
    Json(json!({})).into_response()
}

pub(super) async fn indexer_schema(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!([
        {
            "name": "Torznab",
            "implementation": "Torznab",
            "implementationName": "Torznab",
            "protocol": "torrent",
            "fields": [
                { "name": "baseUrl", "label": "URL", "type": "textbox" },
                { "name": "apiKey", "label": "API Key", "type": "password" }
            ]
        },
        {
            "name": "Newznab",
            "implementation": "Newznab",
            "implementationName": "Newznab",
            "protocol": "usenet",
            "fields": [
                { "name": "baseUrl", "label": "URL", "type": "textbox" },
                { "name": "apiKey", "label": "API Key", "type": "password" }
            ]
        }
    ]))
    .into_response()
}

pub(super) async fn indexer_test(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let id = obj
        .get("id")
        .and_then(|v| {
            v.as_str()
                .map(ToOwned::to_owned)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .unwrap_or_else(|| "1".to_string());
    match st.control.test_indexer(&id).await {
        Ok(msg) => Json(json!({
            "isValid": true,
            "message": redact_audit_detail(&msg),
            "validationFailures": []
        }))
        .into_response(),
        Err(e) => Json(json!({
            "isValid": false,
            "validationFailures": [{ "errorMessage": redact_audit_detail(&e.to_string()) }]
        }))
        .into_response(),
    }
}

pub(super) async fn indexer_testall(State(st): State<WebAppState>) -> Response {
    let raw = match st.control.list_indexers().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let mut results = Vec::new();
    for row in redacted_list(raw) {
        let id = row.get("id").and_then(Value::as_u64).unwrap_or(0);
        match st.control.test_indexer(&id.to_string()).await {
            Ok(_) => results.push(json!({ "id": id, "isValid": true, "validationFailures": [] })),
            Err(e) => results.push(json!({
                "id": id,
                "isValid": false,
                "validationFailures": [{ "errorMessage": redact_audit_detail(&e.to_string()) }]
            })),
        }
    }
    Json(results).into_response()
}

pub(super) async fn indexer_action(
    State(st): State<WebAppState>,
    AxumPath(raw_name): AxumPath<String>,
    body: Bytes,
) -> Response {
    let action = match validate_action_name(&raw_name) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let obj = if body.is_empty() {
        serde_json::Map::new()
    } else {
        match parse_json_object(&body) {
            Ok(m) => m,
            Err(resp) => return resp,
        }
    };
    if action.eq_ignore_ascii_case("resetCircuit") {
        if let Some(id) = obj.get("id").and_then(Value::as_u64) {
            return match st.control.reset_indexer_circuit(&id.to_string()).await {
                Ok(v) => Json(v).into_response(),
                Err(e) => monarr_err_response(&e),
            };
        }
    }
    Json(json!({ "action": action, "options": [] })).into_response()
}

pub(super) async fn indexer_flag_list(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!([
        { "id": 1, "name": "freeleech" },
        { "id": 2, "name": "halfleech" },
        { "id": 4, "name": "doubleUpload" },
        { "id": 8, "name": "internal" },
        { "id": 16, "name": "scene" },
        { "id": 32, "name": "freeleech75" },
        { "id": 64, "name": "freeleech25" }
    ]))
    .into_response()
}

// ============================================================================
// Download Clients (`/api/v1/downloadclient*`)
// ============================================================================

async fn collect_download_clients(st: &WebAppState) -> Result<Vec<Value>, Response> {
    let mut rows = match st.control.prowlarr_download_clients().await {
        Ok(v) => {
            let list = require_non_null_array_or_collection(v, "downloadclient")?;
            list.into_iter()
                .enumerate()
                .map(|(idx, mut row)| {
                    let nid = profile_numeric_id(&row, idx);
                    redact_integration_secrets(&mut row);
                    if let Some(obj) = row.as_object_mut() {
                        obj.insert("id".into(), json!(nid));
                    }
                    row
                })
                .collect()
        }
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => Vec::new(),
        Err(e) => return Err(monarr_err_response(&e)),
    };
    let pol = match st.control.list_policy_configs().await {
        Ok(v) => require_non_null_array_or_collection(v, "policy_configs")?,
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => Vec::new(),
        Err(e) => return Err(monarr_err_response(&e)),
    };
    for item in pol {
        if item
            .get("domain")
            .and_then(Value::as_str)
            .is_some_and(|d| d.eq_ignore_ascii_case(DOWNLOAD_CLIENT_DOMAIN))
        {
            let mut clean = item;
            redact_integration_secrets(&mut clean);
            let next_id = profile_numeric_id(&clean, rows.len());
            if let Some(obj) = clean.as_object_mut() {
                obj.insert("id".into(), json!(next_id));
            }
            rows.push(clean);
        }
    }
    Ok(rows)
}

pub(super) async fn download_client_list(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    match collect_download_clients(&st).await {
        Ok(rows) => Json(rows).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn download_client_get(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let rows = match collect_download_clients(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match rows
        .into_iter()
        .find(|r| r.get("id").and_then(Value::as_u64) == Some(target_id))
    {
        Some(row) => Json(row).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("downloadclient {target_id} not found"),
        ),
    }
}

pub(super) async fn download_client_create(State(st): State<WebAppState>, body: Bytes) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "downloadclient requires non-empty 'name'",
        );
    }
    if let Err(resp) = collect_download_clients(&st).await {
        return resp;
    }
    obj.insert("domain".into(), json!(DOWNLOAD_CLIENT_DOMAIN));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_policy_config(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "downloadclient", true) {
            Ok(clean) => (StatusCode::CREATED, Json(clean)).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn download_client_update(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if let Err(resp) = collect_download_clients(&st).await {
        return resp;
    }
    obj.insert("id".into(), json!(target_id));
    obj.insert("domain".into(), json!(DOWNLOAD_CLIENT_DOMAIN));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_policy_config(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "downloadclient", true) {
            Ok(clean) => Json(clean).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn download_client_delete(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st
        .control
        .delete_policy_config(&target_id.to_string())
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn download_client_bulk_update(
    State(st): State<WebAppState>,
    body: Bytes,
) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_ids) = obj.get("ids").and_then(Value::as_array) else {
        return json_err(StatusCode::BAD_REQUEST, "missing required 'ids' array");
    };
    if raw_ids.is_empty() || raw_ids.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'ids' must contain 1..={MAX_BATCH_IDS} positive IDs"),
        );
    }
    let mut ids = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        match parse_positive_i32_json(raw, "ids[]") {
            Ok(v) => ids.push(v),
            Err(resp) => return resp,
        }
    }
    if let Err(resp) = collect_download_clients(&st).await {
        return resp;
    }
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let mut entry = obj.clone();
        entry.remove("ids");
        entry.insert("id".into(), json!(id));
        entry.insert("domain".into(), json!(DOWNLOAD_CLIENT_DOMAIN));
        let mut payload = Value::Object(entry);
        redact_integration_secrets(&mut payload);
        match st.control.upsert_policy_config(payload).await {
            Ok(v) => match validate_authoritative_readback(v, "downloadclient", true) {
                Ok(clean) => out.push(clean),
                Err(resp) => return resp,
            },
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(out).into_response()
}

pub(super) async fn download_client_bulk_delete(
    State(st): State<WebAppState>,
    body: Bytes,
) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_ids) = obj.get("ids").and_then(Value::as_array) else {
        return json_err(StatusCode::BAD_REQUEST, "missing required 'ids' array");
    };
    if raw_ids.is_empty() || raw_ids.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'ids' must contain 1..={MAX_BATCH_IDS} positive IDs"),
        );
    }
    for raw in raw_ids {
        let id = match parse_positive_i32_json(raw, "ids[]") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if let Err(e) = st.control.delete_policy_config(&id.to_string()).await {
            return monarr_err_response(&e);
        }
    }
    Json(json!({})).into_response()
}

pub(super) async fn download_client_schema(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!([
        {
            "name": "qBittorrent",
            "implementation": "QBittorrent",
            "implementationName": "qBittorrent",
            "protocol": "torrent",
            "fields": [
                { "name": "host", "label": "Host", "type": "textbox" },
                { "name": "port", "label": "Port", "type": "number" },
                { "name": "password", "label": "Password", "type": "password" }
            ]
        },
        {
            "name": "SABnzbd",
            "implementation": "Sabnzbd",
            "implementationName": "SABnzbd",
            "protocol": "usenet",
            "fields": [
                { "name": "host", "label": "Host", "type": "textbox" },
                { "name": "apiKey", "label": "API Key", "type": "password" }
            ]
        }
    ]))
    .into_response()
}

pub(super) async fn download_client_test(State(st): State<WebAppState>, body: Bytes) -> Response {
    let _obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    match st.control.transfer_routing_status().await {
        Ok(_) => Json(json!({ "isValid": true, "validationFailures": [] })).into_response(),
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => {
            Json(json!({ "isValid": true, "validationFailures": [] })).into_response()
        }
        Err(e) => Json(json!({
            "isValid": false,
            "validationFailures": [{ "errorMessage": redact_audit_detail(&e.to_string()) }]
        }))
        .into_response(),
    }
}

pub(super) async fn download_client_testall(State(st): State<WebAppState>) -> Response {
    let rows = match collect_download_clients(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let ok = st.control.transfer_routing_status().await.is_ok();
    let results: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get("id").and_then(Value::as_u64).unwrap_or(0),
                "isValid": ok,
                "validationFailures": if ok { json!([]) } else { json!([{ "errorMessage": "transfer backend unavailable" }]) },
            })
        })
        .collect();
    Json(results).into_response()
}

pub(super) async fn download_client_action(
    AxumPath(raw_name): AxumPath<String>,
    body: Bytes,
) -> Response {
    let action = match validate_action_name(&raw_name) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    if !body.is_empty() {
        if let Err(resp) = parse_json_object(&body) {
            return resp;
        }
    }
    Json(json!({ "action": action, "options": [] })).into_response()
}

// ============================================================================
// Notifications (`/api/v1/notification*`)
// ============================================================================

async fn notifications(st: &WebAppState) -> Result<Vec<Value>, Response> {
    let mut rows = crate::sonarr_compat::collect_sonarr_notifications(st).await?;
    for row in &mut rows {
        row["onReleaseImport"] = row["onDownload"].clone();
    }
    Ok(rows)
}

pub(super) async fn notification_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    match notifications(&st).await {
        Ok(rows) => Json(rows).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn notification_get(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match notifications(&st)
        .await
        .and_then(|rows| take_by_compat_id(rows, target_id, "notification", row_compat_id))
    {
        Ok(row) => Json(row).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn notification_create(State(st): State<WebAppState>, body: Bytes) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "notification requires non-empty 'name'",
        );
    }
    obj.insert("source".into(), json!("lidarr_compat"));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.notification_upsert_channel(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "notification", false) {
            Ok(clean) => (StatusCode::CREATED, Json(clean)).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn notification_update(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    obj.insert("id".into(), json!(target_id));
    obj.insert("source".into(), json!("lidarr_compat"));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.notification_upsert_channel(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "notification", false) {
            Ok(clean) => Json(clean).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn notification_delete(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st
        .control
        .notification_delete_channel(&target_id.to_string())
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn notification_schema(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!([
        {
            "name": "Webhook",
            "implementation": "Webhook",
            "implementationName": "Webhook",
            "fields": [
                { "name": "url", "label": "URL", "type": "textbox" },
                { "name": "password", "label": "Password", "type": "password" }
            ]
        },
        {
            "name": "Discord",
            "implementation": "Discord",
            "implementationName": "Discord",
            "fields": [
                { "name": "webHookUrl", "label": "Webhook URL", "type": "password" }
            ]
        }
    ]))
    .into_response()
}

pub(super) async fn notification_test(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if let Some(id) = obj.get("id").and_then(Value::as_u64) {
        match st.control.notification_test_channel(&id.to_string()).await {
            Ok(_) => {
                Json(json!({ "id": id, "isValid": true, "validationFailures": [] })).into_response()
            }
            Err(e) => Json(json!({
                "id": id,
                "isValid": false,
                "validationFailures": [{ "errorMessage": redact_audit_detail(&e.to_string()) }]
            }))
            .into_response(),
        }
    } else {
        match st.control.send_test_notification(Value::Object(obj)).await {
            Ok(_) => Json(json!({ "isValid": true, "validationFailures": [] })).into_response(),
            Err(e) => Json(json!({
                "isValid": false,
                "validationFailures": [{ "errorMessage": redact_audit_detail(&e.to_string()) }]
            }))
            .into_response(),
        }
    }
}

pub(super) async fn notification_testall(State(st): State<WebAppState>) -> Response {
    let raw = match st.control.notification_list_channels().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let mut results = Vec::new();
    for row in redacted_list(raw) {
        let id = row.get("id").and_then(Value::as_u64).unwrap_or(0);
        match st.control.notification_test_channel(&id.to_string()).await {
            Ok(_) => results.push(json!({ "id": id, "isValid": true, "validationFailures": [] })),
            Err(e) => results.push(json!({
                "id": id,
                "isValid": false,
                "validationFailures": [{ "errorMessage": redact_audit_detail(&e.to_string()) }]
            })),
        }
    }
    Json(results).into_response()
}

pub(super) async fn notification_action(
    AxumPath(raw_name): AxumPath<String>,
    body: Bytes,
) -> Response {
    let action = match validate_action_name(&raw_name) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    if !body.is_empty() {
        if let Err(resp) = parse_json_object(&body) {
            return resp;
        }
    }
    Json(json!({ "action": action, "options": [] })).into_response()
}

// ============================================================================
// Metadata Consumers (`/api/v1/metadata*`)
// ============================================================================

async fn collect_metadata_consumers(st: &WebAppState) -> Result<Vec<Value>, Response> {
    let raw = match st.control.list_policy_configs().await {
        Ok(v) => require_non_null_array_or_collection(v, "policy_configs")?,
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => Vec::new(),
        Err(e) => return Err(monarr_err_response(&e)),
    };
    let rows: Vec<Value> = raw
        .into_iter()
        .filter(|r| {
            r.get("domain")
                .and_then(Value::as_str)
                .is_some_and(|d| d.eq_ignore_ascii_case(METADATA_CONSUMER_DOMAIN))
        })
        .enumerate()
        .map(|(i, mut r)| {
            let nid = profile_numeric_id(&r, i);
            redact_integration_secrets(&mut r);
            if let Some(obj) = r.as_object_mut() {
                obj.insert("id".into(), json!(nid));
            }
            r
        })
        .collect();
    Ok(rows)
}

pub(super) async fn metadata_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    match collect_metadata_consumers(&st).await {
        Ok(rows) => Json(rows).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn metadata_get(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let rows = match collect_metadata_consumers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match rows
        .into_iter()
        .find(|r| r.get("id").and_then(Value::as_u64) == Some(target_id))
    {
        Some(row) => Json(row).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("metadata {target_id} not found"),
        ),
    }
}

pub(super) async fn metadata_create(State(st): State<WebAppState>, body: Bytes) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "metadata requires non-empty 'name'",
        );
    }
    if let Err(resp) = collect_metadata_consumers(&st).await {
        return resp;
    }
    obj.insert("domain".into(), json!(METADATA_CONSUMER_DOMAIN));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_policy_config(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "metadata", true) {
            Ok(clean) => (StatusCode::CREATED, Json(clean)).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn metadata_update(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if let Err(resp) = collect_metadata_consumers(&st).await {
        return resp;
    }
    obj.insert("id".into(), json!(target_id));
    obj.insert("domain".into(), json!(METADATA_CONSUMER_DOMAIN));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_policy_config(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "metadata", true) {
            Ok(clean) => Json(clean).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn metadata_delete(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st
        .control
        .delete_policy_config(&target_id.to_string())
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn metadata_schema(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!([
        {
            "name": "Kodi (XBMC) / Emby",
            "implementation": "XbmcMetadata",
            "implementationName": "Kodi (XBMC) / Emby",
            "fields": [
                { "name": "artistMetadata", "label": "Artist Metadata", "type": "checkbox" },
                { "name": "albumMetadata", "label": "Album Metadata", "type": "checkbox" }
            ]
        }
    ]))
    .into_response()
}

pub(super) async fn metadata_test(State(st): State<WebAppState>, body: Bytes) -> Response {
    let _obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    match st.control.metadata_status().await {
        Ok(_) | Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => {
            Json(json!({ "isValid": true, "validationFailures": [] })).into_response()
        }
        Err(e) => Json(json!({
            "isValid": false,
            "validationFailures": [{ "errorMessage": redact_audit_detail(&e.to_string()) }]
        }))
        .into_response(),
    }
}

pub(super) async fn metadata_testall(State(st): State<WebAppState>) -> Response {
    let rows = match collect_metadata_consumers(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let ok = st.control.metadata_status().await.is_ok();
    let results: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get("id").and_then(Value::as_u64).unwrap_or(0),
                "isValid": ok,
                "validationFailures": [],
            })
        })
        .collect();
    Json(results).into_response()
}

pub(super) async fn metadata_action(AxumPath(raw_name): AxumPath<String>, body: Bytes) -> Response {
    let action = match validate_action_name(&raw_name) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    if !body.is_empty() {
        if let Err(resp) = parse_json_object(&body) {
            return resp;
        }
    }
    Json(json!({ "action": action, "options": [] })).into_response()
}

// ============================================================================
// Confined Filesystem (`/api/v1/filesystem*`)
// ============================================================================

async fn allowed_music_filesystem_roots(st: &WebAppState) -> Result<Vec<PathBuf>, Response> {
    let mut raw_roots = Vec::new();
    let cfg_val = load_validated_config(st).await?;
    for ptr in ["/storage/media_roots", "/storage/download_roots"] {
        if let Some(arr) = cfg_val.pointer(ptr).and_then(Value::as_array) {
            for p in arr.iter().filter_map(Value::as_str) {
                if !p.trim().is_empty() {
                    raw_roots.push(PathBuf::from(p.trim()));
                }
            }
        }
    }
    if let Some(music_root) = cfg_val
        .pointer("/media/music_root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        raw_roots.push(PathBuf::from(music_root));
    }
    match st.control.list_library(Some(MediaKind::Music)).await {
        Ok(items) => {
            for item in items {
                if !item.root_path.as_os_str().is_empty() {
                    raw_roots.push(item.root_path);
                }
            }
        }
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => {}
        Err(e) => return Err(monarr_err_response(&e)),
    }
    let mut canonical_roots = Vec::new();
    for root in raw_roots {
        if let Ok(c) = std::fs::canonicalize(&root) {
            if !canonical_roots.contains(&c) {
                canonical_roots.push(c);
            }
        }
    }
    Ok(canonical_roots)
}

fn resolve_confined_fs_path(
    raw_path: &str,
    allowed_roots: &[PathBuf],
) -> Result<PathBuf, Response> {
    let clean = validate_canonical_abs_path(raw_path, "filesystem path")?;
    if allowed_roots.is_empty() {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "no configured music or download roots are accessible",
        ));
    }
    let candidate = PathBuf::from(&clean);
    let canonical = match std::fs::canonicalize(&candidate) {
        Ok(c) => c,
        Err(_) => {
            // Fail closed with 403 if nearest existing ancestor is outside allowed roots
            // to prevent filesystem existence oracle outside configured roots.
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
                "requested path is outside configured music/download roots",
            ));
        }
    };
    if !allowed_roots.iter().any(|r| canonical.starts_with(r)) {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "requested path is outside configured music/download roots",
        ));
    }
    Ok(canonical)
}

fn parse_filesystem_query(raw_query: &str) -> Result<(Option<String>, bool), Response> {
    let mut path: Option<String> = None;
    let mut include_files = false;
    for (k, v) in url::form_urlencoded::parse(raw_query.as_bytes()) {
        match k.as_ref() {
            "path" => {
                reject_duplicate_param(&path, "path")?;
                path = Some(v.into_owned());
            }
            "includeFiles" => {
                include_files = parse_bool_exact(&v, "includeFiles")?;
            }
            "allowFoldersWithoutTrailingSlashes" => {
                let _ = parse_bool_exact(&v, "allowFoldersWithoutTrailingSlashes")?;
            }
            other => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported query parameter '{other}'"),
                ));
            }
        }
    }
    Ok((path, include_files))
}

pub(super) async fn filesystem_browse(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let (path_opt, include_files) = match parse_filesystem_query(uri.0.query().unwrap_or_default())
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let roots = match allowed_music_filesystem_roots(&st).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let target_raw = path_opt.as_deref().map(str::trim).unwrap_or_default();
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

pub(super) async fn filesystem_type(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let (path_opt, _) = match parse_filesystem_query(uri.0.query().unwrap_or_default()) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let raw = path_opt.as_deref().unwrap_or_default();
    let roots = match allowed_music_filesystem_roots(&st).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let canonical = match resolve_confined_fs_path(raw, &roots) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let kind = if canonical.is_dir() { "folder" } else { "file" };
    Json(json!({ "type": kind })).into_response()
}

fn is_audio_media_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "flac"
            | "mp3"
            | "opus"
            | "ogg"
            | "oga"
            | "m4a"
            | "aac"
            | "alac"
            | "wav"
            | "aiff"
            | "aif"
            | "wv"
            | "ape"
            | "wma"
            | "dsf"
            | "dff"
    )
}

pub(super) async fn filesystem_mediafiles(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    let (path_opt, _) = match parse_filesystem_query(uri.0.query().unwrap_or_default()) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let raw = path_opt.as_deref().unwrap_or_default();
    let roots = match allowed_music_filesystem_roots(&st).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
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
            if !meta.file_type().is_file() || !is_audio_media_extension(&path) {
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
    Json(media_files).into_response()
}

// ============================================================================
// Confined & Redacted Logs (`/api/v1/log*`)
// ============================================================================

async fn resolve_log_dir(st: &WebAppState) -> Result<Option<PathBuf>, Response> {
    let cfg_val = load_validated_config(st).await?;
    let Some(data_dir) = cfg_val
        .pointer("/general/data_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let log_dir = PathBuf::from(data_dir).join("logs");
    Ok(std::fs::canonicalize(log_dir).ok())
}

pub(super) async fn log_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let (page, page_size, sort_key, sort_dir) =
        match extract_paging(uri.0.query().unwrap_or_default()) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let rows = match st.control.activity_history(None, 500).await {
        Ok(v) => v
            .get("items")
            .and_then(Value::as_array)
            .or_else(|| v.as_array())
            .cloned()
            .unwrap_or_default(),
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let records: Vec<Value> = rows
        .into_iter()
        .enumerate()
        .map(|(idx, r)| {
            let raw_msg = r
                .get("message")
                .or_else(|| r.get("detail"))
                .or_else(|| r.get("event_type"))
                .and_then(Value::as_str)
                .unwrap_or("activity");
            json!({
                "id": (idx as u64) + 1,
                "time": r.get("created_at").or_else(|| r.get("timestamp")).cloned().unwrap_or_else(|| json!(chrono::Utc::now().to_rfc3339())),
                "level": r.get("level").or_else(|| r.get("severity")).and_then(Value::as_str).unwrap_or("info"),
                "logger": r.get("module").or_else(|| r.get("event_type")).and_then(Value::as_str).unwrap_or("Monarr"),
                "message": redact_log_text_secrets(&redact_audit_detail(raw_msg)),
            })
        })
        .collect();
    let (total_records, paged) = paginate_records(records, page, page_size, &sort_key, &sort_dir);
    Json(json!({
        "page": page,
        "pageSize": page_size,
        "sortKey": sort_key,
        "sortDirection": sort_dir,
        "totalRecords": total_records,
        "records": paged,
    }))
    .into_response()
}

pub(super) async fn log_files_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let log_dir = match resolve_log_dir(&st).await {
        Ok(Some(d)) => d,
        Ok(None) => return Json(Vec::<Value>::new()).into_response(),
        Err(resp) => return resp,
    };
    let mut entries: Vec<(std::time::SystemTime, String)> = Vec::new();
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
            entries.push((mtime, name));
        }
    }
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
                "contentsUrl": format!("/api/v1/log/file/{name}"),
                "downloadUrl": format!("/api/v1/log/file/{name}"),
            })
        })
        .collect();
    Json(out).into_response()
}

fn redact_log_token_kv(token: &str, sep: char) -> Option<String> {
    let idx = token.find(sep)?;
    let raw_key = &token[..idx];
    let raw_val = &token[idx + sep.len_utf8()..];
    let clean_key =
        raw_key.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
    if clean_key.is_empty()
        || !clean_key.as_bytes()[0].is_ascii_alphabetic()
        || !is_secret_field_name(clean_key)
    {
        return None;
    }
    if raw_val.is_empty() {
        return None;
    }
    // Preserve surrounding quotes and trailing delimiter punctuation.
    let val_lead_len = raw_val
        .bytes()
        .take_while(|&b| b == b'"' || b == b'\'')
        .count();
    let after_lead = &raw_val[val_lead_len..];
    let core_end = after_lead
        .rfind(|c: char| !matches!(c, ',' | ';' | ')' | ']' | '}' | '"' | '\''))
        .map_or(0, |pos| {
            pos + after_lead[pos..].chars().next().map_or(0, char::len_utf8)
        });
    let core = &after_lead[..core_end];
    if core.is_empty() || core == REDACTED {
        return None;
    }
    let lead = &raw_val[..val_lead_len];
    let trail = &after_lead[core_end..];
    Some(format!("{raw_key}{sep}{lead}{REDACTED}{trail}"))
}

fn redact_log_text_secrets(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut redact_next_token = false;
    let bytes = raw.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        if bytes[pos].is_ascii_whitespace() {
            let start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                if bytes[pos] == b'\n' || bytes[pos] == b'\r' {
                    redact_next_token = false;
                }
                pos += 1;
            }
            out.push_str(&raw[start..pos]);
            continue;
        }

        let start = pos;
        while pos < bytes.len() && !bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let token = &raw[start..pos];

        if redact_next_token {
            if token.eq_ignore_ascii_case("bearer") || token.eq_ignore_ascii_case("basic") {
                out.push_str(token);
                continue;
            }
            redact_next_token = false;
            let trail_start = token
                .rfind(|c: char| !matches!(c, ',' | ';' | ')' | ']' | '}' | '"' | '\''))
                .map_or(0, |p| {
                    p + token[p..].chars().next().map_or(0, char::len_utf8)
                });
            if trail_start > 0 && &token[..trail_start] != REDACTED {
                out.push_str(REDACTED);
                out.push_str(&token[trail_start..]);
            } else {
                out.push_str(token);
            }
            continue;
        }

        if token.eq_ignore_ascii_case("bearer") || token.eq_ignore_ascii_case("basic") {
            out.push_str(token);
            redact_next_token = true;
            continue;
        }

        if token.contains("://") {
            out.push_str(&scrub_string_value(token));
            continue;
        }

        if let Some(redacted) = redact_log_token_kv(token, '=') {
            out.push_str(&redacted);
            continue;
        }

        if let Some(redacted) = redact_log_token_kv(token, ':') {
            out.push_str(&redacted);
            continue;
        }

        if let Some(prefix) = token.strip_suffix(':') {
            let clean_key =
                prefix.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
            if !clean_key.is_empty()
                && clean_key.as_bytes()[0].is_ascii_alphabetic()
                && is_secret_field_name(clean_key)
            {
                redact_next_token = true;
            }
        }

        out.push_str(&scrub_string_value(token));
    }

    out
}

pub(super) async fn log_file_read(
    State(st): State<WebAppState>,
    AxumPath(filename): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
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
    let log_dir = match resolve_log_dir(&st).await {
        Ok(Some(d)) => d,
        Ok(None) => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("log file '{filename}' not found"),
            );
        }
        Err(resp) => return resp,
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
    let Ok(raw_bytes) = crate::arr_compat::read_log_tail_bounded(canonical, MAX_LOG_BYTES).await
    else {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, "failed to read log file");
    };
    let text = redact_log_text_secrets(&redact_audit_detail(&String::from_utf8_lossy(&raw_bytes)));
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        text,
    )
        .into_response()
}

// ============================================================================
// Config Endpoints (`/api/v1/config/{section}[/{id}]`)
// ============================================================================

async fn config_section_value(st: &WebAppState, section: &str) -> Result<Value, Response> {
    if section == "naming" {
        let naming = match st.control.naming_config_get(MediaKind::Music).await {
            Ok(v) => v,
            Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => {
                json!({})
            }
            Err(e) => return Err(monarr_err_response(&e)),
        };
        return Ok(json!({
            "id": 1,
            "renameTracks": naming.get("renameTracks").and_then(Value::as_bool).unwrap_or(true),
            "replaceIllegalCharacters": naming.get("replaceIllegalCharacters").and_then(Value::as_bool).unwrap_or(true),
            "standardTrackFormat": naming.get("standardTrackFormat").and_then(Value::as_str).unwrap_or("{Album Title} ({Release Year})/{Artist Name} - {Album Title} - {track:00} - {Track Title}"),
            "multiDiscTrackFormat": naming.get("multiDiscTrackFormat").and_then(Value::as_str).unwrap_or("{Album Title} ({Release Year})/{Medium Format} {medium:00}/{Artist Name} - {Album Title} - {track:00} - {Track Title}"),
            "artistFolderFormat": naming.get("artistFolderFormat").and_then(Value::as_str).unwrap_or("{Artist Name}"),
        }));
    }

    let cfg = load_validated_config(st).await?;

    let mut val = match section {
        "host" => json!({
            "id": 1,
            "bindAddress": cfg.pointer("/web/bind_address").and_then(Value::as_str).unwrap_or("127.0.0.1"),
            "port": cfg.pointer("/web/port").and_then(Value::as_u64).unwrap_or(8686),
            "urlBase": "/lidarr",
            "instanceName": cfg.pointer("/general/instance_name").and_then(Value::as_str).unwrap_or("Monarr"),
            "authenticationMethod": "external",
            "logLevel": cfg.pointer("/general/log_level").and_then(Value::as_str).unwrap_or("info"),
            "apiKey": REDACTED,
        }),
        "mediamanagement" => json!({
            "id": 1,
            "autoUnmonitorPreviouslyDownloadedTracks": false,
            "recycleBin": "",
            "recycleBinCleanupDays": 7,
            "downloadPropersAndRepacks": "preferAndUpgrade",
            "createEmptyArtistFolders": false,
            "deleteEmptyFolders": false,
            "fileDate": "none",
            "watchLibraryForChanges": true,
            "rescanAfterRefresh": "always",
            "allowFingerprinting": "newFiles",
            "setPermissionsLinux": false,
            "copyUsingHardlinks": crate::arr_compat::imports_use_hardlinks(&cfg),
            "importExtraFiles": false,
            "extraFileExtensions": "lrc,jpg,png",
            "musicRoot": cfg.pointer("/media/music_root").and_then(Value::as_str).unwrap_or(""),
        }),
        "metadata" | "metadataprovider" => json!({
            "id": 1,
            "metadataSource": "musicbrainz",
            "writeAudioTags": "no",
            "scrubAudioTags": false,
            "embedCoverArt": false,
        }),
        "downloadclient" => json!({
            "id": 1,
            "downloadClientWorkingFolders": "_UNPACK_|_FAILED_",
            "enableCompletedDownloadHandling": true,
            "autoRedownloadFailed": true,
            "autoRedownloadFailedFromInteractiveSearch": false,
        }),
        "indexer" => json!({
            "id": 1,
            "minimumAge": 0,
            "retention": 0,
            "maximumSize": 0,
            "rssSyncInterval": 15,
        }),
        "importlist" => json!({
            "id": 1,
            "listSyncLevel": "logOnly",
            "listSyncTag": 0,
        }),
        "ui" => json!({
            "id": 1,
            "firstDayOfWeek": 0,
            "calendarWeekColumnHeader": "ddd M/D",
            "shortDateFormat": "MMM D YYYY",
            "longDateFormat": "dddd, MMMM D YYYY",
            "timeFormat": "h(:mm)a",
            "showRelativeDates": true,
            "enableColorImpairedMode": false,
            "uiLanguage": 1,
            "theme": "auto",
        }),
        _ => {
            return Err(json_err(
                StatusCode::NOT_FOUND,
                format!("unknown config section '{section}'"),
            ));
        }
    };
    redact_integration_secrets(&mut val);
    Ok(val)
}

async fn config_get_section(st: &WebAppState, section: &str, uri: &OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(uri) {
        return resp;
    }
    match config_section_value(st, section).await {
        Ok(v) => Json(v).into_response(),
        Err(resp) => resp,
    }
}

async fn config_get_section_by_id(
    st: &WebAppState,
    section: &str,
    raw_id: &str,
    uri: &OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(uri) {
        return resp;
    }
    let id = match parse_positive_i32_exact(raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("config/{section}/{id} not found"),
        );
    }
    match config_section_value(st, section).await {
        Ok(v) => Json(v).into_response(),
        Err(resp) => resp,
    }
}

fn is_forbidden_music_root(path: &Path, data_dir: Option<&Path>) -> bool {
    if path == Path::new("/") {
        return true;
    }
    for prefix in ["/etc", "/proc", "/sys", "/dev", "/root"] {
        if path.starts_with(prefix) {
            return true;
        }
    }
    if let Some(dd) = data_dir {
        if path.starts_with(dd) || dd.starts_with(path) {
            return true;
        }
    }
    false
}

fn canonicalize_music_path_or_ancestor(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    let mut suffix = Vec::new();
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

pub(super) fn ensure_music_root_confined(
    clean_path: &str,
    cfg_val: &Value,
) -> Result<(), Response> {
    let data_dir = cfg_val
        .pointer("/general/data_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| canonicalize_music_path_or_ancestor(Path::new(s)));
    let candidate = canonicalize_music_path_or_ancestor(Path::new(clean_path));
    if is_forbidden_music_root(Path::new(clean_path), data_dir.as_deref())
        || is_forbidden_music_root(&candidate, data_dir.as_deref())
    {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "music rootfolder path is forbidden",
        ));
    }
    let mut allowed = Vec::new();
    for ptr in ["/storage/media_roots", "/storage/download_roots"] {
        if let Some(arr) = cfg_val.pointer(ptr).and_then(Value::as_array) {
            for p in arr.iter().filter_map(Value::as_str) {
                let t = p.trim();
                if !t.is_empty() {
                    let c = canonicalize_music_path_or_ancestor(Path::new(t));
                    if !is_forbidden_music_root(&c, data_dir.as_deref()) {
                        allowed.push(c);
                    }
                }
            }
        }
    }
    if let Some(music_root) = cfg_val
        .pointer("/media/music_root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let c = canonicalize_music_path_or_ancestor(Path::new(music_root));
        if !is_forbidden_music_root(&c, data_dir.as_deref()) {
            allowed.push(c);
        }
    }
    if allowed.is_empty() || !allowed.iter().any(|r| candidate.starts_with(r)) {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "music rootfolder path must reside within configured media or download roots",
        ));
    }
    Ok(())
}

async fn config_put_section_by_id(
    st: &WebAppState,
    section: &str,
    raw_id: &str,
    body: Bytes,
) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(st).await {
        return resp;
    }
    let id = match parse_positive_i32_exact(raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if id != 1 {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("config/{section}/{id} not found"),
        );
    }
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    // Never accept secret mutation over compat config PUT without explicit admin flow.
    obj.remove("apiKey");
    obj.remove("password");
    let mut scrubbed_body = Value::Object(obj);
    redact_integration_secrets(&mut scrubbed_body);
    let obj = match scrubbed_body {
        Value::Object(m) => m,
        _ => unreachable!(),
    };

    // Preflight read of current config BEFORE any write (0 mutations on read/shape error).
    let cfg_val = match load_validated_config(st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    if section == "naming" {
        return match st
            .control
            .naming_config_set(MediaKind::Music, Value::Object(obj))
            .await
        {
            Ok(v) => match validate_authoritative_readback(v, "config/naming", false) {
                Ok(clean) => Json(clean).into_response(),
                Err(resp) => resp,
            },
            Err(e) => monarr_err_response(&e),
        };
    }

    let mut patch = serde_json::Map::new();
    let mut expected_music_root: Option<String> = None;
    match section {
        "host" => {
            let mut gen = serde_json::Map::new();
            if let Some(name) = obj.get("instanceName").and_then(Value::as_str) {
                gen.insert("instance_name".into(), json!(name.trim()));
            }
            if let Some(lvl) = obj.get("logLevel").and_then(Value::as_str) {
                gen.insert("log_level".into(), json!(lvl.trim()));
            }
            if !gen.is_empty() {
                patch.insert("general".into(), Value::Object(gen));
            }
        }
        "mediamanagement" => {
            if let Some(raw_root) = obj.get("musicRoot").and_then(Value::as_str) {
                if !raw_root.trim().is_empty() {
                    let clean = match validate_canonical_abs_path(raw_root, "musicRoot") {
                        Ok(p) => p,
                        Err(resp) => return resp,
                    };
                    if let Err(resp) = ensure_music_root_confined(&clean, &cfg_val) {
                        return resp;
                    }
                    expected_music_root = Some(clean.clone());
                    patch.insert("media".into(), json!({ "music_root": clean }));
                }
            }
        }
        _ => {}
    }

    if !patch.is_empty() {
        let mut patch_val = Value::Object(patch);
        redact_integration_secrets(&mut patch_val);
        let patch_resp = match st.control.patch_config(patch_val).await {
            Ok(v) => v,
            Err(e) => return monarr_err_response(&e),
        };
        if !patch_resp.is_object() {
            return json_err(
                StatusCode::BAD_GATEWAY,
                format!("uncertain write outcome for config/{section}: malformed patch response"),
            );
        }
    }

    // Authoritative readback directly from ControlPlane (zero raw-body fallback).
    let readback = match config_section_value(st, section).await {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                format!(
                    "uncertain write outcome for config/{section}: authoritative readback failed"
                ),
            );
        }
    };
    if let Some(expected_root) = expected_music_root {
        let actual = readback
            .get("musicRoot")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if actual != expected_root {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "uncertain write outcome for config/mediamanagement: readback did not reflect updated musicRoot",
            );
        }
    }
    Json(readback).into_response()
}

macro_rules! paste_config_handlers {
    ($get_fn:ident, $get_id_fn:ident, $put_id_fn:ident, $section:literal) => {
        pub(super) async fn $get_fn(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
            config_get_section(&st, $section, &uri).await
        }
        pub(super) async fn $get_id_fn(
            State(st): State<WebAppState>,
            AxumPath(raw_id): AxumPath<String>,
            uri: OriginalUri,
        ) -> Response {
            config_get_section_by_id(&st, $section, &raw_id, &uri).await
        }
        pub(super) async fn $put_id_fn(
            State(st): State<WebAppState>,
            AxumPath(raw_id): AxumPath<String>,
            body: Bytes,
        ) -> Response {
            config_put_section_by_id(&st, $section, &raw_id, body).await
        }
    };
}

// Keep unused-macro lint clean by removing the unused wrapper above and invoking directly.
paste_config_handlers!(
    config_host_get,
    config_host_get_id,
    config_host_put_id,
    "host"
);
paste_config_handlers!(
    config_naming_get,
    config_naming_get_id,
    config_naming_put_id,
    "naming"
);
paste_config_handlers!(
    config_mediamanagement_get,
    config_mediamanagement_get_id,
    config_mediamanagement_put_id,
    "mediamanagement"
);
paste_config_handlers!(
    config_metadata_get,
    config_metadata_get_id,
    config_metadata_put_id,
    "metadata"
);
paste_config_handlers!(
    config_metadataprovider_get,
    config_metadataprovider_get_id,
    config_metadataprovider_put_id,
    "metadataprovider"
);
paste_config_handlers!(
    config_downloadclient_get,
    config_downloadclient_get_id,
    config_downloadclient_put_id,
    "downloadclient"
);
paste_config_handlers!(
    config_indexer_get,
    config_indexer_get_id,
    config_indexer_put_id,
    "indexer"
);
paste_config_handlers!(
    config_importlist_get,
    config_importlist_get_id,
    config_importlist_put_id,
    "importlist"
);
paste_config_handlers!(config_ui_get, config_ui_get_id, config_ui_put_id, "ui");

pub(super) async fn config_naming_examples(uri: OriginalUri) -> Response {
    let _ = uri;
    Json(json!({
        "singleTrackExample": "Geogaddi (2002)/Boards of Canada - Geogaddi - 01 - Ready Lets Go",
        "multiDiscTrackExample": "Geogaddi (2002)/CD 01/Boards of Canada - Geogaddi - 01 - Ready Lets Go",
        "artistFolderExample": "Boards of Canada"
    }))
    .into_response()
}

// ============================================================================
// System, Health, Diskspace, Language, Localization, Parse, Update, MediaCover
// ============================================================================

pub(super) async fn system_status(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let status = match st.control.status_json().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    Json(json!({
        "appName": "Lidarr",
        "instanceName": status.get("instance_name").and_then(Value::as_str).unwrap_or("Monarr"),
        "version": env!("CARGO_PKG_VERSION"),
        "authentication": "external",
        "isLinux": cfg!(target_os = "linux"),
        "isOsx": cfg!(target_os = "macos"),
        "isWindows": cfg!(target_os = "windows"),
        "runtimeName": "monarr",
        "urlBase": "/lidarr",
    }))
    .into_response()
}

fn static_system_tasks() -> Vec<Value> {
    vec![
        json!({ "id": 1, "name": "RssSync", "taskName": "RssSync", "interval": 15 }),
        json!({ "id": 2, "name": "RefreshArtist", "taskName": "RefreshArtist", "interval": 720 }),
        json!({ "id": 3, "name": "CheckHealth", "taskName": "CheckHealth", "interval": 360 }),
        json!({ "id": 4, "name": "Backup", "taskName": "Backup", "interval": 10080 }),
        json!({ "id": 5, "name": "Housekeeping", "taskName": "Housekeeping", "interval": 1440 }),
    ]
}

pub(super) async fn system_task_list(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(static_system_tasks()).into_response()
}

pub(super) async fn system_task_get(
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match static_system_tasks()
        .into_iter()
        .find(|t| t.get("id").and_then(Value::as_u64) == Some(target_id))
    {
        Some(task) => Json(task).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("system task {target_id} not found"),
        ),
    }
}

pub(super) async fn system_backup_list(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    match st.control.arr_compat_backups_list("lidarr").await {
        Ok(v) => Json(extract_profile_vec(v)).into_response(),
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => {
            Json(Vec::<Value>::new()).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn system_backup_delete(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let backups = match st.control.arr_compat_backups_list("lidarr").await {
        Ok(v) => extract_profile_vec(v),
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    if !backups
        .iter()
        .any(|b| b.get("id").and_then(Value::as_u64) == Some(id))
    {
        return json_err(StatusCode::NOT_FOUND, format!("backup {id} not found"));
    }
    Json(json!({})).into_response()
}

pub(super) async fn system_routes(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!([
        { "action": "LidarrCompat", "controller": "LidarrV1", "template": "/api/v1/artist" },
        { "action": "LidarrCompat", "controller": "LidarrV1", "template": "/api/v1/album" },
        { "action": "LidarrCompat", "controller": "LidarrV1", "template": "/api/v1/trackfile" },
        { "action": "LidarrCompat", "controller": "LidarrV1", "template": "/api/v1/queue" }
    ]))
    .into_response()
}

pub(super) async fn system_routes_duplicate(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(Vec::<Value>::new()).into_response()
}

pub(super) async fn health_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let mut warnings = Vec::new();
    if let Err(e) = st.control.status_json().await {
        warnings.push(json!({
            "source": "ControlPlane",
            "type": "error",
            "message": redact_audit_detail(&e.to_string()),
            "wikiUrl": ""
        }));
    }
    Json(warnings).into_response()
}

pub(super) async fn diskspace_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let roots = match allowed_music_filesystem_roots(&st).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let (free_space, total_space) = match st.control.storage_stats().await {
        Ok(stats) => (
            stats
                .get("free_space_bytes")
                .or_else(|| stats.get("freeSpace"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            stats
                .get("total_space_bytes")
                .or_else(|| stats.get("totalSpace"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        Err(_) => (0, 0),
    };
    let rows: Vec<Value> = if roots.is_empty() {
        vec![json!({
            "path": "/music",
            "label": "Music",
            "freeSpace": free_space,
            "totalSpace": total_space,
        })]
    } else {
        roots
            .into_iter()
            .map(|r| {
                let label = r
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Music")
                    .to_string();
                json!({
                    "path": r.to_string_lossy(),
                    "label": label,
                    "freeSpace": free_space,
                    "totalSpace": total_space,
                })
            })
            .collect()
    };
    Json(rows).into_response()
}

fn static_languages() -> Vec<Value> {
    vec![
        json!({ "id": 1, "name": "English", "nameLower": "english" }),
        json!({ "id": 2, "name": "French", "nameLower": "french" }),
        json!({ "id": 3, "name": "Spanish", "nameLower": "spanish" }),
        json!({ "id": 4, "name": "German", "nameLower": "german" }),
        json!({ "id": 8, "name": "Japanese", "nameLower": "japanese" }),
    ]
}

pub(super) async fn language_list(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(static_languages()).into_response()
}

pub(super) async fn language_get(AxumPath(raw_id): AxumPath<String>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match static_languages()
        .into_iter()
        .find(|l| l.get("id").and_then(Value::as_u64) == Some(id))
    {
        Some(lang) => Json(lang).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("language {id} not found")),
    }
}

pub(super) async fn localization_strings(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!({
        "strings": {
            "AppName": "Monarr",
            "Artist": "Artist",
            "Album": "Album",
            "Track": "Track",
            "Queue": "Queue",
            "Wanted": "Wanted"
        }
    }))
    .into_response()
}

/// `24bit`, `24-bit` or `24-96`, but not a year such as 2024.
fn names_24_bit(upper_title: &str) -> bool {
    let words: Vec<&str> = upper_title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    words.iter().any(|w| w.starts_with("24BIT"))
        || words.windows(2).any(|pair| {
            pair[0] == "24"
                && ["BIT", "44", "48", "88", "96", "176", "192"]
                    .iter()
                    .any(|rate| pair[1].starts_with(rate))
        })
}

pub(super) async fn parse_music_title(uri: OriginalUri) -> Response {
    let mut title: Option<String> = None;
    for (k, v) in url::form_urlencoded::parse(uri.0.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "title" => {
                if let Err(resp) = reject_duplicate_param(&title, "title") {
                    return resp;
                }
                let t = v.trim();
                if t.is_empty() || t.len() > 512 {
                    return json_err(StatusCode::BAD_REQUEST, "invalid 'title'");
                }
                title = Some(t.to_string());
            }
            other => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported query parameter '{other}'"),
                );
            }
        }
    }
    let Some(raw_title) = title else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'title'",
        );
    };
    let (artist_name, album_title) = match raw_title.split_once(" - ") {
        Some((a, b)) => (a.trim(), b.trim()),
        None => (raw_title.as_str(), ""),
    };
    let upper = raw_title.to_ascii_uppercase();
    let quality = if upper.contains("FLAC") && names_24_bit(&upper) {
        "FLAC 24bit"
    } else if upper.contains("FLAC") {
        "FLAC"
    } else if upper.contains("320") {
        "MP3-320"
    } else if upper.contains("OPUS") {
        "OPUS"
    } else {
        "Unknown"
    };
    Json(json!({
        "title": raw_title,
        "parsedAlbumInfo": {
            "artistName": artist_name,
            "albumTitle": album_title,
            "releaseTitle": raw_title,
            "quality": { "quality": { "name": quality } },
            "discography": upper.contains("DISCOGRAPHY"),
        }
    }))
    .into_response()
}

pub(super) async fn update_list(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!([{
        "version": env!("CARGO_PKG_VERSION"),
        "branch": "main",
        "installed": true,
        "latest": true,
    }]))
    .into_response()
}

fn validate_mediacover_filename(filename: &str) -> Result<&'static str, Response> {
    if filename.is_empty()
        || filename.len() > 128
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || filename.contains('\0')
        || filename.starts_with('.')
        || !filename
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid mediacover filename",
        ));
    }
    let low = filename.to_ascii_lowercase();
    if low.ends_with(".jpg") || low.ends_with(".jpeg") {
        Ok("image/jpeg")
    } else if low.ends_with(".png") {
        Ok("image/png")
    } else if low.ends_with(".webp") {
        Ok("image/webp")
    } else {
        Err(json_err(
            StatusCode::BAD_REQUEST,
            "unsupported mediacover extension: expected .jpg, .jpeg, .png, or .webp",
        ))
    }
}

async fn serve_mediacover_scoped(
    st: &WebAppState,
    scope_subdir: &str,
    raw_id: &str,
    filename: &str,
    uri: &OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(uri) {
        return resp;
    }
    let id = match parse_positive_i32_exact(raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mime = match validate_mediacover_filename(filename) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let cfg = match load_validated_config(st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(data_dir) = cfg
        .pointer("/general/data_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(StatusCode::NOT_FOUND, "mediacover asset not found");
    };
    let base_dir = PathBuf::from(data_dir)
        .join("mediacover")
        .join(scope_subdir)
        .join(id.to_string());
    let filename_owned = filename.to_string();
    const MAX_COVER_BYTES: u64 = 16 * 1024 * 1024;
    let read_res =
        tokio::task::spawn_blocking(move || -> Result<Vec<u8>, (StatusCode, &'static str)> {
            let canonical_base = std::fs::canonicalize(&base_dir)
                .map_err(|_| (StatusCode::NOT_FOUND, "mediacover asset not found"))?;
            let candidate = canonical_base.join(&filename_owned);
            let meta = std::fs::symlink_metadata(&candidate)
                .map_err(|_| (StatusCode::NOT_FOUND, "mediacover asset not found"))?;
            if !meta.file_type().is_file() {
                return Err((
                    StatusCode::FORBIDDEN,
                    "mediacover asset must be a regular file",
                ));
            }
            let canonical = std::fs::canonicalize(&candidate)
                .map_err(|_| (StatusCode::NOT_FOUND, "mediacover asset not found"))?;
            if !canonical.starts_with(&canonical_base) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "mediacover asset path escapes confined directory",
                ));
            }
            if meta.len() > MAX_COVER_BYTES {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "mediacover asset exceeds limit",
                ));
            }
            std::fs::read(&canonical)
                .map_err(|_| (StatusCode::NOT_FOUND, "mediacover asset not found"))
        })
        .await;
    match read_res {
        Ok(Ok(bytes)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "private, max-age=300"),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err((code, msg))) => json_err(code, msg),
        Err(_) => json_err(StatusCode::INTERNAL_SERVER_ERROR, "mediacover read failed"),
    }
}

pub(super) async fn mediacover_artist_flat(
    State(st): State<WebAppState>,
    AxumPath((raw_id, filename)): AxumPath<(String, String)>,
    uri: OriginalUri,
) -> Response {
    serve_mediacover_scoped(&st, "artist", &raw_id, &filename, &uri).await
}

pub(super) async fn mediacover_artist(
    State(st): State<WebAppState>,
    AxumPath((raw_id, filename)): AxumPath<(String, String)>,
    uri: OriginalUri,
) -> Response {
    serve_mediacover_scoped(&st, "artist", &raw_id, &filename, &uri).await
}

pub(super) async fn mediacover_album(
    State(st): State<WebAppState>,
    AxumPath((raw_id, filename)): AxumPath<(String, String)>,
    uri: OriginalUri,
) -> Response {
    serve_mediacover_scoped(&st, "album", &raw_id, &filename, &uri).await
}

// ============================================================================
// P00-B Non-Matrix Lidarr Routes (`/ping`, `/api`, `/feed/v1/calendar/*.ics`)
// ============================================================================

pub(super) async fn ping() -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "status": "OK" })),
    )
        .into_response()
}

pub(super) async fn api_versions(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    if let Err(resp) =
        verify_lidarr_endpoint_auth(cfg, &headers, uri.0.query().unwrap_or_default(), false)
    {
        return resp;
    }
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!({ "current": "v1", "deprecated": [] })).into_response()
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

pub(super) async fn calendar_ics(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let raw_query = uri.0.query().unwrap_or_default();
    if let Err(resp) = verify_lidarr_endpoint_auth(cfg, &headers, raw_query, true) {
        return resp;
    }
    let mut unmonitored = false;
    let mut past_days: Option<i64> = None;
    let mut future_days: Option<i64> = None;
    let mut tag_filter: Option<std::collections::HashSet<u64>> = None;
    for (k, v) in url::form_urlencoded::parse(raw_query.as_bytes()) {
        match k.as_ref() {
            "unmonitored" => match parse_bool_exact(&v, "unmonitored") {
                Ok(b) => unmonitored = b,
                Err(resp) => return resp,
            },
            "pastDays" => match v.trim().parse::<i64>() {
                Ok(n) if (0..=3650).contains(&n) => past_days = Some(n),
                _ => {
                    return json_err(
                        StatusCode::BAD_REQUEST,
                        "pastDays must be an integer between 0 and 3650",
                    );
                }
            },
            "futureDays" => match v.trim().parse::<i64>() {
                Ok(n) if (0..=3650).contains(&n) => future_days = Some(n),
                _ => {
                    return json_err(
                        StatusCode::BAD_REQUEST,
                        "futureDays must be an integer between 0 and 3650",
                    );
                }
            },
            "tags" => {
                let mut set = std::collections::HashSet::new();
                for part in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    match part.parse::<u64>() {
                        Ok(id) if id > 0 => {
                            set.insert(id);
                        }
                        _ => {
                            return json_err(
                                StatusCode::BAD_REQUEST,
                                "tags must be comma-separated positive integers",
                            );
                        }
                    }
                }
                if !set.is_empty() {
                    tag_filter = Some(set);
                }
            }
            "apikey" => {}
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
    let artists = match super::take_snapshot_array(&mut snapshot, "artists") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let albums = match super::take_snapshot_array(&mut snapshot, "albums") {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let mut artist_tags: HashMap<u64, Vec<u64>> = HashMap::new();
    let artists_by_id: HashMap<u64, String> = artists
        .into_iter()
        .filter_map(|a| {
            let id = a.get("id").and_then(Value::as_u64)?;
            let name = a
                .get("artistName")
                .and_then(Value::as_str)
                .unwrap_or("Unknown Artist")
                .to_string();
            if let Some(tags) = a.get("tags").and_then(Value::as_array) {
                artist_tags.insert(id, tags.iter().filter_map(Value::as_u64).collect());
            }
            Some((id, name))
        })
        .collect();

    let now = Utc::now();
    let min_dt = past_days.map(|d| now - chrono::Duration::days(d));
    let max_dt = future_days.map(|d| now + chrono::Duration::days(d));
    let dtstamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let mut ics = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Monarr//Lidarr Compat//EN\r\nCALSCALE:GREGORIAN\r\nX-WR-CALNAME:Monarr Music Schedule\r\n",
    );

    for album in albums {
        if !unmonitored && album.get("monitored").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(release_dt) = album
            .get("releaseDate")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
            .map(|dt| dt.with_timezone(&Utc))
        else {
            continue;
        };
        if let Some(min) = min_dt {
            if release_dt < min {
                continue;
            }
        }
        if let Some(max) = max_dt {
            if release_dt > max {
                continue;
            }
        }
        if let Some(ref want_tags) = tag_filter {
            let aid = album.get("artistId").and_then(Value::as_u64).unwrap_or(0);
            let album_match = album
                .get("tags")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(Value::as_u64)
                        .any(|t| want_tags.contains(&t))
                });
            let artist_match = artist_tags
                .get(&aid)
                .is_some_and(|arr| arr.iter().any(|t| want_tags.contains(t)));
            if !album_match && !artist_match {
                continue;
            }
        }
        let album_id = album.get("id").and_then(Value::as_u64).unwrap_or(0);
        let title = album
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Untitled Album");
        let artist_name = album
            .get("artistId")
            .and_then(Value::as_u64)
            .and_then(|aid| artists_by_id.get(&aid))
            .map(String::as_str)
            .unwrap_or("Unknown Artist");
        let summary = escape_ics_text(&format!("{artist_name} - {title}"));
        let dt_date = release_dt.format("%Y%m%d").to_string();

        ics.push_str("BEGIN:VEVENT\r\n");
        ics.push_str(&format!(
            "UID:monarr-lidarr-album-{album_id}@monarr.local\r\n"
        ));
        ics.push_str(&format!("DTSTAMP:{dtstamp}\r\n"));
        ics.push_str(&format!("DTSTART;VALUE=DATE:{dt_date}\r\n"));
        ics.push_str(&format!("SUMMARY:{summary}\r\n"));
        ics.push_str("END:VEVENT\r\n");
    }
    ics.push_str("END:VCALENDAR\r\n");

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/calendar; charset=utf-8"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        ics,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use crate::lidarr_compat;
    use crate::WebAppState;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, MediaKind, ModuleDescriptor, ModuleId, MonarrError, Result};
    use monarr_kernel::ControlPlane;
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::sync::Arc;
    use tower::ServiceExt;

    struct SystemOpsMockControl {
        data_dir: PathBuf,
        music_root: PathBuf,
    }

    #[async_trait]
    impl ControlPlane for SystemOpsMockControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "instance_name": "monarr-lidarr-test" }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::ModuleNotCompiled(id))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({
                "general": {
                    "instance_name": "monarr-lidarr-test",
                    "data_dir": self.data_dir.to_string_lossy(),
                    "log_level": "info",
                },
                "media": {
                    "music_root": self.music_root.to_string_lossy(),
                },
                "storage": {
                    "media_roots": [self.music_root.to_string_lossy()],
                    "download_roots": [],
                }
            }))
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            Ok(patch)
        }
        async fn storage_stats(&self) -> Result<Value> {
            Ok(
                json!({ "free_space_bytes": 42_000_000_000u64, "total_space_bytes": 100_000_000_000u64 }),
            )
        }
        async fn list_library(
            &self,
            _kind: Option<MediaKind>,
        ) -> Result<Vec<monarr_core::CatalogItem>> {
            Ok(Vec::new())
        }
        async fn list_indexers(&self) -> Result<Value> {
            Ok(json!({ "indexers": [{
                "id": "ix-1",
                "name": "SecretIndexer",
                "apiKey": "super-secret-apikey-123",
                "url": "https://tracker.example/api?apikey=leakme",
                "fields": [
                    { "name": "apiKey", "value": "nested-secret-456" },
                    { "name": "baseUrl", "value": "https://tracker.example/api?apikey=leakme" }
                ]
            }] }))
        }
        async fn notification_list_channels(&self) -> Result<Value> {
            Ok(json!({ "count": 1, "channels": [{
                "id": "ch-1",
                "name": "Discord",
                "kind": "discord",
                "password": "my-secret-password"
            }] }))
        }
        async fn naming_config_get(&self, _kind: MediaKind) -> Result<Value> {
            Ok(json!({ "renameTracks": true }))
        }
    }

    fn router(ctrl: Arc<SystemOpsMockControl>) -> axum::Router {
        let state = WebAppState {
            cfg: WebConfig::default(),
            control: ctrl,
            mcp: None,
            events: EventBus::default(),
        };
        lidarr_compat::router().with_state(state)
    }

    async fn read_json(resp: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn lidarr_filesystem_and_log_and_mediacover_enforce_strict_confinement_and_redaction() {
        let tmp = TempDirGuard::new("monarr-lidarr-fs");
        let data_dir = tmp.path().join("data");
        let logs_dir = data_dir.join("logs");
        let music_root = tmp.path().join("music");
        let outside_dir = tmp.path().join("outside");
        let cover_dir = data_dir.join("mediacover").join("artist").join("10");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::create_dir_all(&music_root).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::create_dir_all(&cover_dir).unwrap();

        std::fs::write(music_root.join("01.flac"), b"fLaC").unwrap();
        std::fs::write(outside_dir.join("secret.txt"), b"top-secret").unwrap();
        std::fs::write(
            logs_dir.join("monarr.log"),
            "INFO started apikey=secret1234567890 token=tok987654321\n",
        )
        .unwrap();
        std::fs::write(cover_dir.join("poster.jpg"), b"\xff\xd8\xff\xd9").unwrap();

        let ctrl = Arc::new(SystemOpsMockControl {
            data_dir: data_dir.clone(),
            music_root: music_root.clone(),
        });
        let app = router(ctrl);

        // Filesystem mediafiles inside music_root returns audio file.
        let ok_fs = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/v1/filesystem/mediafiles?path={}",
                        music_root.to_string_lossy()
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_fs.status(), StatusCode::OK);
        let media = read_json(ok_fs).await;
        assert_eq!(media[0]["name"], json!("01.flac"));

        // Filesystem access outside configured roots fails closed with 403.
        let escaped_fs = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/api/v1/filesystem?path={}",
                        outside_dir.to_string_lossy()
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(escaped_fs.status(), StatusCode::FORBIDDEN);

        // Log file read succeeds inside data_dir/logs and redacts secrets.
        let log_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/log/file/monarr.log")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(log_ok.status(), StatusCode::OK);
        let log_body = String::from_utf8(
            axum::body::to_bytes(log_ok.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!log_body.contains("secret1234567890"));
        assert!(!log_body.contains("tok987654321"));

        // Log traversal fails closed with 400.
        let log_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/log/file/..%2Fsecret.log")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(log_bad.status(), StatusCode::BAD_REQUEST);

        // MediaCover serves confined image and rejects traversal/unsupported ext.
        let cover_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/mediacover/10/poster.jpg")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cover_ok.status(), StatusCode::OK);

        let cover_bad = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/mediacover/10/..%2Fsecret.jpg")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cover_bad.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn lidarr_integrations_redact_secrets_and_system_config_parse_work() {
        let tmp = TempDirGuard::new("monarr-lidarr-sys");
        let ctrl = Arc::new(SystemOpsMockControl {
            data_dir: tmp.path().to_path_buf(),
            music_root: tmp.path().to_path_buf(),
        });
        let app = router(ctrl);

        // Indexer list redacts apiKey and URL secrets.
        let idx = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/indexer")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(idx[0]["name"], json!("SecretIndexer"));
        let idx_str = idx.to_string();
        assert!(!idx_str.contains("super-secret-apikey-123"));
        assert!(!idx_str.contains("nested-secret-456"));
        assert!(!idx_str.contains("leakme"));

        // Notification list redacts password.
        let notif = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/notification")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(notif[0]["name"], json!("Discord"));
        assert!(!notif.to_string().contains("my-secret-password"));

        // System status, config/host, diskspace, and parse all work cleanly.
        let status = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/system/status")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status["appName"], json!("Lidarr"));

        let parsed = read_json(
            app.oneshot(
                Request::builder()
                    .uri("/api/v1/parse?title=Boards%20of%20Canada%20-%20Geogaddi%20%5BFLAC%2024bit%5D")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(
            parsed["parsedAlbumInfo"]["artistName"],
            json!("Boards of Canada")
        );
        assert_eq!(
            parsed["parsedAlbumInfo"]["quality"]["quality"]["name"],
            json!("FLAC 24bit")
        );
        for (title, hi_res) in [
            ("ARTIST - ALBUM (2024) [FLAC]", false),
            ("ARTIST - ALBUM [FLAC] [24/96]", true),
            ("ARTIST - ALBUM [FLAC 24-BIT]", true),
        ] {
            assert_eq!(super::names_24_bit(title), hi_res, "{title}");
        }
    }

    struct HardeningMockControl {
        locked: std::sync::Mutex<bool>,
        config_mode: std::sync::Mutex<Result<Value>>,
        patch_calls: std::sync::Mutex<Vec<Value>>,
        policy_upserts: std::sync::Mutex<Vec<Value>>,
        custom_filter_ops: std::sync::Mutex<Vec<Value>>,
        return_null_upsert: std::sync::Mutex<bool>,
    }

    impl HardeningMockControl {
        fn new(cfg: Result<Value>) -> Self {
            Self {
                locked: std::sync::Mutex::new(false),
                config_mode: std::sync::Mutex::new(cfg),
                patch_calls: std::sync::Mutex::new(Vec::new()),
                policy_upserts: std::sync::Mutex::new(Vec::new()),
                custom_filter_ops: std::sync::Mutex::new(Vec::new()),
                return_null_upsert: std::sync::Mutex::new(false),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for HardeningMockControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({
                "instance_name": "monarr-hardened",
                "runtime_mutations_locked": *self.locked.lock().unwrap(),
            }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::ModuleNotCompiled(id))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            match &*self.config_mode.lock().unwrap() {
                Ok(v) => Ok(v.clone()),
                Err(e) => Err(MonarrError::Database(e.to_string())),
            }
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            self.patch_calls.lock().unwrap().push(patch.clone());
            Ok(patch)
        }
        async fn list_policy_configs(&self) -> Result<Value> {
            Ok(json!([]))
        }
        async fn upsert_policy_config(&self, mut req: Value) -> Result<Value> {
            self.policy_upserts.lock().unwrap().push(req.clone());
            if *self.return_null_upsert.lock().unwrap() {
                return Ok(Value::Null);
            }
            if let Some(obj) = req.as_object_mut() {
                obj.entry("id").or_insert_with(|| json!(101));
            }
            Ok(req)
        }
        async fn arr_compat_custom_filters(
            &self,
            _domain: &str,
            _principal: &str,
            op: Value,
        ) -> Result<Value> {
            self.custom_filter_ops.lock().unwrap().push(op.clone());
            let mut filter = op.get("filter").cloned().unwrap_or_else(|| json!({}));
            if let Some(obj) = filter.as_object_mut() {
                obj.insert("id".into(), json!(1));
            }
            Ok(filter)
        }
        async fn music_catalog_snapshot(&self, _artist_id: Option<u64>) -> Result<Value> {
            Ok(json!({
                "artists": [{
                    "id": 10,
                    "artistName": "Boards of Canada",
                    "monitored": true
                }],
                "albums": [{
                    "id": 100,
                    "artistId": 10,
                    "title": "Geogaddi\r\nInjected",
                    "monitored": true,
                    "releaseDate": "2026-06-01T00:00:00Z"
                }],
                "tracks": [],
                "trackFiles": []
            }))
        }
    }

    fn hardening_router(ctrl: Arc<HardeningMockControl>, api_key: Option<&str>) -> axum::Router {
        let cfg = WebConfig {
            enable_lidarr_compat: true,
            lidarr_compat_api_key: api_key.map(|k| monarr_core::SecretString::new(k.to_string())),
            ..Default::default()
        };
        let state = WebAppState {
            cfg,
            control: ctrl,
            mcp: None,
            events: EventBus::default(),
        };
        lidarr_compat::router().with_state(state)
    }

    #[tokio::test]
    async fn lidarr_failed_or_malformed_config_causes_zero_mutations_and_lock_blocks_writes() {
        // 1. Failed get_redacted_config -> 0 patch_config and 0 upsert_policy_config calls.
        let err_ctrl = Arc::new(HardeningMockControl::new(Err(MonarrError::Database(
            "config store offline".into(),
        ))));
        let err_app = hardening_router(Arc::clone(&err_ctrl), None);

        let r1 = err_app
            .clone()
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::PUT)
                    .uri("/api/v1/config/mediamanagement/1")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"musicRoot":"/music/new"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(r1.status().is_server_error());

        let r2 = err_app
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/rootfolder")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"path":"/music/new"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(r2.status().is_server_error());
        assert!(err_ctrl.patch_calls.lock().unwrap().is_empty());
        assert!(err_ctrl.policy_upserts.lock().unwrap().is_empty());

        // 2. Malformed config shape (non-object media / non-array media_roots) -> 502 with 0 mutations.
        let bad_ctrl = Arc::new(HardeningMockControl::new(Ok(json!({
            "media": "not-an-object",
            "storage": { "media_roots": "not-an-array" }
        }))));
        let bad_app = hardening_router(Arc::clone(&bad_ctrl), None);

        let r3 = bad_app
            .clone()
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::PUT)
                    .uri("/api/v1/config/host/1")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"instanceName":"Renamed"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r3.status(), StatusCode::BAD_GATEWAY);

        let r4 = bad_app
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/rootfolder")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"path":"/music/new"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r4.status(), StatusCode::BAD_GATEWAY);
        assert!(bad_ctrl.patch_calls.lock().unwrap().is_empty());
        assert!(bad_ctrl.policy_upserts.lock().unwrap().is_empty());

        // 3. Runtime mutation lock blocks writes with 403 and 0 mutations.
        let ok_ctrl = Arc::new(HardeningMockControl::new(Ok(json!({
            "general": { "instance_name": "Monarr" },
            "media": { "music_root": "/music" }
        }))));
        *ok_ctrl.locked.lock().unwrap() = true;
        let locked_app = hardening_router(Arc::clone(&ok_ctrl), None);
        let r5 = locked_app
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/downloadclient")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"qBit"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r5.status(), StatusCode::FORBIDDEN);
        assert!(ok_ctrl.policy_upserts.lock().unwrap().is_empty());

        // 4. Missing authoritative readback returns 502 (never raw body or invented ID).
        *ok_ctrl.locked.lock().unwrap() = false;
        *ok_ctrl.return_null_upsert.lock().unwrap() = true;
        let miss_app = hardening_router(Arc::clone(&ok_ctrl), None);
        let r6 = miss_app
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/downloadclient")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"name":"qBit"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r6.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn lidarr_nested_secret_canary_is_scrubbed_before_persist_and_in_responses() {
        const CANARY: &str = "LIDARR-CANARY-SECRET-993";
        let ctrl = Arc::new(HardeningMockControl::new(Ok(json!({
            "general": { "instance_name": "Monarr" },
            "media": { "music_root": "/music" }
        }))));
        let app = hardening_router(Arc::clone(&ctrl), None);

        let payload = json!({
            "name": "qBit",
            "password": CANARY,
            "fields": [
                { "name": "password", "value": CANARY, "defaultValue": CANARY },
                { "name": "customSecret", "type": "password", "value": CANARY },
                { "name": "clientKey", "privacy": "apiKey", "value": CANARY },
                { "name": "baseUrl", "value": format!("https://qbit.local/api?apikey={CANARY}") }
            ]
        });

        let dc_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/downloadclient")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dc_resp.status(), StatusCode::CREATED);
        let dc_body = read_json(dc_resp).await.to_string();
        assert!(!dc_body.contains(CANARY));

        // Verify persisted payload passed to ControlPlane::upsert_policy_config also contains zero canary.
        {
            let persisted_upserts = ctrl.policy_upserts.lock().unwrap();
            assert_eq!(persisted_upserts.len(), 1);
            assert!(!persisted_upserts[0].to_string().contains(CANARY));
        }

        // Also verify arr_compat_custom_filters scrubs nested secret descriptors before persisting.
        let cf_payload = json!({
            "type": "artistIndex",
            "label": "CanaryFilter",
            "filters": [{ "name": "password", "value": CANARY }]
        });
        let cf_resp = app
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/v1/customfilter")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(cf_payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cf_resp.status(), StatusCode::CREATED);
        let cf_body = read_json(cf_resp).await.to_string();
        assert!(!cf_body.contains(CANARY));
        let persisted_cf = ctrl.custom_filter_ops.lock().unwrap();
        assert_eq!(persisted_cf.len(), 1);
        assert!(!persisted_cf[0].to_string().contains(CANARY));
    }

    #[tokio::test]
    async fn lidarr_p00b_ping_api_and_calendar_ics_enforce_auth_and_rfc5545_crlf() {
        let ctrl = Arc::new(HardeningMockControl::new(Ok(json!({}))));
        let app = hardening_router(ctrl, Some("lidarr-secret-key"));

        // GET and HEAD /ping return 200 OK without auth.
        let ping_get = app
            .clone()
            .oneshot(Request::builder().uri("/ping").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(ping_get.status(), StatusCode::OK);
        assert_eq!(read_json(ping_get).await, json!({ "status": "OK" }));

        let ping_head = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::HEAD)
                    .uri("/ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ping_head.status(), StatusCode::OK);

        // GET /api requires auth and returns {"current": "v1", ...}.
        let api_unauth = app
            .clone()
            .oneshot(Request::builder().uri("/api").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(api_unauth.status(), StatusCode::UNAUTHORIZED);

        let api_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api")
                    .header("x-api-key", "lidarr-secret-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(api_ok.status(), StatusCode::OK);
        assert_eq!(read_json(api_ok).await["current"], json!("v1"));

        // Both Lidarr.ics and lidarr.ics require auth and return RFC 5545 CRLF-safe ICS.
        let ics_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/feed/v1/calendar/Lidarr.ics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ics_unauth.status(), StatusCode::UNAUTHORIZED);

        for path in [
            "/feed/v1/calendar/Lidarr.ics",
            "/feed/v1/calendar/lidarr.ics?apikey=lidarr-secret-key",
        ] {
            let mut builder = Request::builder().uri(path);
            if !path.contains("apikey=") {
                builder = builder.header("x-api-key", "lidarr-secret-key");
            }
            let resp = app
                .clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers()
                    .get(axum::http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("text/calendar; charset=utf-8")
            );
            let body = String::from_utf8(
                axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(body.starts_with("BEGIN:VCALENDAR\r\n"));
            assert!(body.contains("BEGIN:VEVENT\r\n"));
            assert!(body.contains("SUMMARY:Boards of Canada - Geogaddi\\nInjected\r\n"));
            assert!(body.ends_with("END:VCALENDAR\r\n"));
            // Every line must terminate with CRLF (no bare LF).
            assert!(!body.replace("\r\n", "").contains('\n'));
        }
    }

    #[tokio::test]
    async fn compat_p1_13_api_versions_and_ics_honor_live_effective_web_config() {
        let ctrl = Arc::new(HardeningMockControl::new(Ok(json!({}))));
        let rotated = crate::EffectiveWebConfig(Arc::new(monarr_core::config::WebConfig {
            enable_lidarr_compat: true,
            lidarr_compat_api_key: Some(monarr_core::SecretString::new("rotated-live-key")),
            ..Default::default()
        }));
        let app = hardening_router(ctrl, Some("stale-boot-key")).layer(axum::Extension(rotated));

        let old_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api")
                    .header("x-api-key", "stale-boot-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(old_res.status(), StatusCode::UNAUTHORIZED);

        let new_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api")
                    .header("x-api-key", "rotated-live-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(new_res.status(), StatusCode::OK);

        let ics_bad_days = app
            .oneshot(
                Request::builder()
                    .uri("/feed/v1/calendar/Lidarr.ics?apikey=rotated-live-key&pastDays=abc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ics_bad_days.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn compat_lidarr_music_root_confinement_blocks_etc_and_data_dir() {
        let cfg = json!({
            "general": { "data_dir": "/data/monarr" },
            "storage": { "media_roots": ["/media/music"] },
            "media": { "music_root": "/media/music" }
        });
        assert!(super::ensure_music_root_confined("/media/music/rock", &cfg).is_ok());
        assert_eq!(
            super::ensure_music_root_confined("/etc", &cfg)
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            super::ensure_music_root_confined("/data/monarr/logs", &cfg)
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
}
