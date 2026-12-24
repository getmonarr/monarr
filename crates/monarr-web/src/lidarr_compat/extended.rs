//! Extended Lidarr v1 compatibility handlers backed by `ControlPlane` state.
//!
//! Covers `/artist/editor`, `/album/{id}` PUT, `/trackfile/{id}` PUT/DELETE,
//! `/rename`, `/retag`, `/manualimport`, `/wanted/cutoff`, `/queue*`,
//! `/qualityprofile*`, `/metadataprofile*`, `/releaseprofile*`, `/rootfolder*`,
//! and `/tag*`.

use super::system_ops::{
    enforce_runtime_mutations_unlocked, load_validated_config, redact_integration_secrets,
    validate_authoritative_readback,
};
use super::{
    json_err, monarr_err_response, parse_bool_exact, parse_positive_i32_exact,
    parse_positive_i32_json, reject_detail_query, reject_duplicate_param, take_snapshot_array,
    WebAppState,
};
use crate::arr_compat::{labels_by_id, release_profile_dto, row_compat_id, take_by_compat_id};
use axum::body::Bytes;
use axum::extract::{OriginalUri, Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::MediaKind;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path};

const DEFAULT_PAGE: usize = 1;
const DEFAULT_PAGE_SIZE: usize = 20;
const MAX_PAGE_SIZE: usize = 500;
pub(super) const MAX_EDITOR_IDS: usize = 256;
pub(super) const MAX_BATCH_IDS: usize = 200;
const MAX_TAG_LABEL_LEN: usize = 64;

pub(super) fn parse_json_object(raw: &[u8]) -> Result<serde_json::Map<String, Value>, Response> {
    if raw.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        ));
    }
    let val: Value = serde_json::from_slice(raw)
        .map_err(|e| json_err(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        )),
    }
}

pub(super) fn validate_canonical_abs_path(raw: &str, label: &str) -> Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: path must not be empty"),
        ));
    }
    if trimmed.bytes().any(|b| b == 0 || b.is_ascii_control()) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: path contains control characters"),
        ));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: path must be canonical and absolute without traversal"),
        ));
    }
    Ok(trimmed.to_string())
}

pub(super) fn find_music_item_for_artist<'a>(
    items: &'a [monarr_core::CatalogItem],
    artist: &Value,
) -> Option<&'a monarr_core::CatalogItem> {
    let mb_id = artist
        .get("foreignArtistId")
        .and_then(Value::as_str)
        .or_else(|| artist.get("mbId").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let name = artist
        .get("artistName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(mb) = mb_id {
        let prefixed = format!("musicbrainz_artist:{mb}");
        if let Some(found) = items.iter().find(|i| {
            i.external_id.as_deref() == Some(prefixed.as_str())
                || i.external_id.as_deref() == Some(mb)
                || i.metadata_json
                    .get("foreign_artist_id")
                    .and_then(Value::as_str)
                    == Some(mb)
        }) {
            return Some(found);
        }
    }
    if let Some(cid) = artist.get("id").and_then(Value::as_u64) {
        if let Some(found) = items.iter().find(|i| {
            i.metadata_json
                .get("source_artist_id")
                .and_then(Value::as_u64)
                == Some(cid)
        }) {
            return Some(found);
        }
    }
    if let Some(n) = name {
        return items.iter().find(|i| i.title.eq_ignore_ascii_case(n));
    }
    None
}

pub(super) fn extract_paging(raw_query: &str) -> Result<(usize, usize, String, String), Response> {
    let mut page: Option<usize> = None;
    let mut page_size: Option<usize> = None;
    let mut sort_key: Option<String> = None;
    let mut sort_dir: Option<String> = None;

    for (k, v) in url::form_urlencoded::parse(raw_query.as_bytes()) {
        match k.as_ref() {
            "page" => {
                reject_duplicate_param(&page, "page")?;
                page = Some(parse_positive_i32_exact(&v, "page")? as usize);
            }
            "pageSize" => {
                reject_duplicate_param(&page_size, "pageSize")?;
                let parsed = parse_positive_i32_exact(&v, "pageSize")? as usize;
                page_size = Some(parsed.clamp(1, MAX_PAGE_SIZE));
            }
            "sortKey" => {
                reject_duplicate_param(&sort_key, "sortKey")?;
                let trimmed = v.trim();
                if trimmed.is_empty() || trimmed.len() > 64 {
                    return Err(json_err(StatusCode::BAD_REQUEST, "invalid sortKey"));
                }
                sort_key = Some(trimmed.to_string());
            }
            "sortDirection" => {
                reject_duplicate_param(&sort_dir, "sortDirection")?;
                if v.eq_ignore_ascii_case("ascending") {
                    sort_dir = Some("ascending".to_string());
                } else if v.eq_ignore_ascii_case("descending") {
                    sort_dir = Some("descending".to_string());
                } else {
                    return Err(json_err(
                        StatusCode::BAD_REQUEST,
                        "invalid sortDirection: expected ascending or descending",
                    ));
                }
            }
            "includeArtist" | "includeAlbum" | "includeUnknownArtistItems" | "monitored" => {
                let _ = parse_bool_exact(&v, k.as_ref())?;
            }
            other => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported query parameter '{other}'"),
                ));
            }
        }
    }

    Ok((
        page.unwrap_or(DEFAULT_PAGE),
        page_size.unwrap_or(DEFAULT_PAGE_SIZE),
        sort_key.unwrap_or_else(|| "id".to_string()),
        sort_dir.unwrap_or_else(|| "ascending".to_string()),
    ))
}

/// Sort by the field a client named, then cut out its page. Lidarr also sends keys with a table in
/// front, such as `albums.title`.
pub(super) fn paginate_records(
    mut records: Vec<Value>,
    page: usize,
    page_size: usize,
    sort_key: &str,
    sort_direction: &str,
) -> (usize, Vec<Value>) {
    let field = sort_key.rsplit('.').next().unwrap_or(sort_key);
    records.sort_by(|a, b| {
        let (a, b) = (&a[field], &b[field]);
        let order = match (a.as_f64(), b.as_f64()) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            _ => {
                let text = |v: &Value| v.as_str().unwrap_or_default().to_lowercase();
                text(a).cmp(&text(b))
            }
        };
        if sort_direction == "descending" {
            order.reverse()
        } else {
            order
        }
    });
    let total = records.len();
    let offset = page.saturating_sub(1).saturating_mul(page_size);
    let sliced = records
        .into_iter()
        .skip(offset)
        .take(page_size)
        .collect::<Vec<_>>();
    (total, sliced)
}

// ============================================================================
// Artist Editor (`PUT /api/v1/artist/editor`)
// ============================================================================

pub(super) async fn artist_editor(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };

    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "artistIds"
                | "monitored"
                | "monitorNewItems"
                | "qualityProfileId"
                | "metadataProfileId"
                | "rootFolderPath"
                | "tags"
                | "applyTags"
        ) {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("unsupported artist editor field '{key}'"),
            );
        }
    }

    let Some(raw_ids) = obj.get("artistIds").and_then(Value::as_array) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required 'artistIds' array",
        );
    };
    if raw_ids.is_empty() || raw_ids.len() > MAX_EDITOR_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'artistIds' must contain 1..={MAX_EDITOR_IDS} positive artist IDs"),
        );
    }

    let mut target_ids = Vec::with_capacity(raw_ids.len());
    let mut seen = HashSet::new();
    for raw in raw_ids {
        let id = match parse_positive_i32_json(raw, "artistIds[]") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if seen.insert(id) {
            target_ids.push(id);
        }
    }

    let monitored = match obj.get("monitored") {
        None => None,
        Some(v) => match v.as_bool() {
            Some(b) => Some(b),
            None => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "invalid 'monitored': expected boolean",
                );
            }
        },
    };
    let quality_profile_id = match obj.get("qualityProfileId") {
        None | Some(Value::Null) => None,
        Some(v) => match parse_positive_i32_json(v, "qualityProfileId") {
            Ok(id) => Some(id),
            Err(resp) => return resp,
        },
    };
    let root_folder_path = match obj.get("rootFolderPath") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match validate_canonical_abs_path(s, "rootFolderPath") {
            Ok(p) => Some(p),
            Err(resp) => return resp,
        },
        Some(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'rootFolderPath': expected absolute path string",
            );
        }
    };

    let mut snapshot = match st.control.music_catalog_snapshot(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let artists = match take_snapshot_array(&mut snapshot, "artists") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let library_items = match st.control.list_library(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };

    let mut updated = Vec::with_capacity(target_ids.len());
    for aid in target_ids {
        let Some(mut artist) = artists
            .iter()
            .find(|a| a.get("id").and_then(Value::as_u64) == Some(aid))
            .cloned()
        else {
            return json_err(StatusCode::NOT_FOUND, format!("artist {aid} not found"));
        };
        let Some(item) = find_music_item_for_artist(&library_items, &artist) else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("backing catalog item for artist {aid} not found"),
            );
        };

        let mut patch = serde_json::Map::new();
        if let Some(m) = monitored {
            patch.insert("monitored".into(), json!(m));
            if let Some(a_obj) = artist.as_object_mut() {
                a_obj.insert("monitored".into(), json!(m));
            }
        }
        if let Some(qp) = quality_profile_id {
            patch.insert("quality_profile".into(), json!(qp.to_string()));
            if let Some(a_obj) = artist.as_object_mut() {
                a_obj.insert("qualityProfileId".into(), json!(qp));
            }
        }
        if let Some(ref rf) = root_folder_path {
            patch.insert("root_path".into(), json!(rf));
            if let Some(a_obj) = artist.as_object_mut() {
                a_obj.insert("rootFolderPath".into(), json!(rf));
            }
        }

        if !patch.is_empty() {
            if let Err(e) = st
                .control
                .update_library_item(&item.id, Value::Object(patch))
                .await
            {
                return monarr_err_response(&e);
            }
        }
        updated.push(artist);
    }

    Json(updated).into_response()
}

// ============================================================================
// Album Update (`PUT /api/v1/album/{id}`)
// ============================================================================

pub(super) async fn album_update(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let album_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if let Some(body_id) = obj.get("id") {
        let parsed = match parse_positive_i32_json(body_id, "id") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if parsed != album_id {
            return json_err(
                StatusCode::BAD_REQUEST,
                "body 'id' does not match path album id",
            );
        }
    }
    let Some(monitored) = obj.get("monitored").and_then(Value::as_bool) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required boolean 'monitored'",
        );
    };

    let mut snapshot = match st.control.music_catalog_snapshot(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let albums = match take_snapshot_array(&mut snapshot, "albums") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let artists = match take_snapshot_array(&mut snapshot, "artists") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(mut album) = albums
        .into_iter()
        .find(|a| a.get("id").and_then(Value::as_u64) == Some(album_id))
    else {
        return json_err(StatusCode::NOT_FOUND, format!("album {album_id} not found"));
    };

    let artist_id = album.get("artistId").and_then(Value::as_u64);
    let artist = artist_id.and_then(|aid| {
        artists
            .iter()
            .find(|a| a.get("id").and_then(Value::as_u64) == Some(aid))
    });
    let library_items = match st.control.list_library(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let Some(item) = artist.and_then(|a| find_music_item_for_artist(&library_items, a)) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("backing artist catalog item for album {album_id} not found"),
        );
    };

    let nodes_val = match st.control.library_item_nodes(&item.id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let foreign_album_id = album
        .get("foreignAlbumId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let album_title = album
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let node_list = nodes_val
        .as_array()
        .or_else(|| nodes_val.get("nodes").and_then(Value::as_array));
    let matched_node_id = node_list.and_then(|arr| {
        arr.iter()
            .find(|n| {
                (!foreign_album_id.is_empty()
                    && n.get("domain_meta")
                        .and_then(|m| m.get("foreign_album_id"))
                        .and_then(Value::as_str)
                        == Some(foreign_album_id))
                    || (!album_title.is_empty()
                        && n.get("title")
                            .and_then(Value::as_str)
                            .is_some_and(|t| t.eq_ignore_ascii_case(album_title)))
            })
            .and_then(|n| n.get("id").and_then(Value::as_str))
            .map(str::to_owned)
    });

    if let Some(node_id) = matched_node_id {
        if let Err(e) = st
            .control
            .library_node_monitor(&item.id, &node_id, monitored)
            .await
        {
            return monarr_err_response(&e);
        }
    } else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("backing album node for album {album_id} not found"),
        );
    }

    if let Some(a_obj) = album.as_object_mut() {
        a_obj.insert("monitored".into(), json!(monitored));
    }
    Json(album).into_response()
}

// ============================================================================
// TrackFile PUT / Editor / Bulk / DELETE (`/api/v1/trackfile/*`)
// ============================================================================

fn validate_trackfile_mutable_fields(obj: &serde_json::Map<String, Value>) -> Result<(), Response> {
    for forbidden in [
        "path",
        "relativePath",
        "originalFilePath",
        "size",
        "artistId",
        "albumId",
        "mediaFileId",
        "dateAdded",
    ] {
        if obj.contains_key(forbidden) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("field '{forbidden}' is immutable on trackfile update"),
            ));
        }
    }
    if let Some(quality) = obj.get("quality") {
        if !quality.is_object() {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'quality': expected object",
            ));
        }
    }
    Ok(())
}

pub(super) async fn trackfile_update(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let tf_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if let Some(body_id) = obj.get("id") {
        let parsed = match parse_positive_i32_json(body_id, "id") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if parsed != tf_id {
            return json_err(
                StatusCode::BAD_REQUEST,
                "body 'id' does not match path trackfile id",
            );
        }
    }
    if let Err(resp) = validate_trackfile_mutable_fields(&obj) {
        return resp;
    }
    obj.insert("id".into(), json!(tf_id));

    match st
        .control
        .lidarr_compat_track_file_update_batch(vec![(tf_id, Value::Object(obj))])
        .await
    {
        Ok(Value::Array(mut arr)) => match arr.drain(..).next() {
            Some(first) => Json(first).into_response(),
            None => json_err(
                StatusCode::NOT_FOUND,
                format!("trackfile {tf_id} not found"),
            ),
        },
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn trackfile_editor(State(st): State<WebAppState>, body: Bytes) -> Response {
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_trackfile_mutable_fields(&obj) {
        return resp;
    }
    let Some(raw_ids) = obj.remove("trackFileIds").and_then(|v| match v {
        Value::Array(arr) => Some(arr),
        _ => None,
    }) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required 'trackFileIds' array",
        );
    };
    if raw_ids.is_empty() || raw_ids.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'trackFileIds' must contain 1..={MAX_BATCH_IDS} positive trackfile IDs"),
        );
    }

    let mut seen = HashSet::with_capacity(raw_ids.len());
    let mut updates = Vec::with_capacity(raw_ids.len());
    for raw in &raw_ids {
        let id = match parse_positive_i32_json(raw, "trackFileIds[]") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if !seen.insert(id) {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("duplicate trackfile id {id} in editor batch"),
            );
        }
        let mut entry = obj.clone();
        entry.insert("id".into(), json!(id));
        updates.push((id, Value::Object(entry)));
    }

    match st
        .control
        .lidarr_compat_track_file_update_batch(updates)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn trackfile_bulk_update(State(st): State<WebAppState>, body: Bytes) -> Response {
    if body.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a non-empty JSON array",
        );
    }
    let val: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")),
    };
    let Some(items) = val.as_array() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "trackfile bulk PUT body must be a JSON array",
        );
    };
    if items.is_empty() || items.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("trackfile bulk update requires 1..={MAX_BATCH_IDS} entries"),
        );
    }

    let mut seen = HashSet::with_capacity(items.len());
    let mut updates = Vec::with_capacity(items.len());
    for item in items {
        let Some(map) = item.as_object() else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "each trackfile bulk entry must be a JSON object",
            );
        };
        let Some(raw_id) = map.get("id") else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "trackfile bulk entry missing required 'id'",
            );
        };
        let id = match parse_positive_i32_json(raw_id, "id") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if !seen.insert(id) {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("duplicate trackfile id {id} in bulk update"),
            );
        }
        if let Err(resp) = validate_trackfile_mutable_fields(map) {
            return resp;
        }
        updates.push((id, Value::Object(map.clone())));
    }

    match st
        .control
        .lidarr_compat_track_file_update_batch(updates)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn trackfile_bulk_delete(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_ids) = obj.get("trackFileIds").and_then(Value::as_array) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required 'trackFileIds' array",
        );
    };
    if raw_ids.is_empty() || raw_ids.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'trackFileIds' must contain 1..={MAX_BATCH_IDS} positive trackfile IDs"),
        );
    }

    let mut seen = HashSet::with_capacity(raw_ids.len());
    let mut ids = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        let id = match parse_positive_i32_json(raw, "trackFileIds[]") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if !seen.insert(id) {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("duplicate trackfile id {id} in bulk delete"),
            );
        }
        ids.push(id);
    }

    let mut snapshot = match st.control.music_catalog_snapshot(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let track_files = match take_snapshot_array(&mut snapshot, "trackFiles") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let artists = match take_snapshot_array(&mut snapshot, "artists") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let library_items = match st.control.list_library(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };

    // Fail-closed preflight: resolve every target before mutating any file.
    let mut plan: Vec<(String, String)> = Vec::with_capacity(ids.len());
    for tf_id in ids {
        let Some(tf) = track_files
            .iter()
            .find(|f| f.get("id").and_then(Value::as_u64) == Some(tf_id))
        else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("trackfile {tf_id} not found"),
            );
        };
        let artist_id = tf.get("artistId").and_then(Value::as_u64);
        let artist = artist_id.and_then(|aid| {
            artists
                .iter()
                .find(|a| a.get("id").and_then(Value::as_u64) == Some(aid))
        });
        let Some(item) = artist.and_then(|a| find_music_item_for_artist(&library_items, a)) else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("backing catalog item for trackfile {tf_id} not found"),
            );
        };
        let file_id = tf
            .get("mediaFileId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| tf_id.to_string());
        plan.push((item.id.clone(), file_id));
    }

    for (item_id, file_id) in plan {
        if let Err(e) = st
            .control
            .delete_media_file(
                &item_id,
                &file_id,
                json!({ "source": "lidarr_compat_bulk" }),
            )
            .await
        {
            return monarr_err_response(&e);
        }
    }

    Json(json!({})).into_response()
}

pub(super) async fn trackfile_delete(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let tf_id = match parse_positive_i32_exact(&raw_id, "id") {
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
    let artists = match take_snapshot_array(&mut snapshot, "artists") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(tf) = track_files
        .into_iter()
        .find(|f| f.get("id").and_then(Value::as_u64) == Some(tf_id))
    else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("trackfile {tf_id} not found"),
        );
    };

    let artist_id = tf.get("artistId").and_then(Value::as_u64);
    let artist = artist_id.and_then(|aid| {
        artists
            .iter()
            .find(|a| a.get("id").and_then(Value::as_u64) == Some(aid))
    });
    let library_items = match st.control.list_library(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let Some(item) = artist.and_then(|a| find_music_item_for_artist(&library_items, a)) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("backing catalog item for trackfile {tf_id} not found"),
        );
    };
    let file_id = tf
        .get("mediaFileId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| tf_id.to_string());

    match st
        .control
        .delete_media_file(&item.id, &file_id, json!({ "source": "lidarr_compat" }))
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

// ============================================================================
// Rename & Retag Previews (`GET /api/v1/rename`, `GET /api/v1/retag`)
// ============================================================================

fn parse_artist_album_query(raw_query: &str) -> Result<(u64, Option<u64>), Response> {
    let mut artist_id: Option<u64> = None;
    let mut album_id: Option<u64> = None;
    for (k, v) in url::form_urlencoded::parse(raw_query.as_bytes()) {
        match k.as_ref() {
            "artistId" => {
                reject_duplicate_param(&artist_id, "artistId")?;
                artist_id = Some(parse_positive_i32_exact(&v, "artistId")?);
            }
            "albumId" => {
                reject_duplicate_param(&album_id, "albumId")?;
                album_id = Some(parse_positive_i32_exact(&v, "albumId")?);
            }
            other => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported query parameter '{other}'"),
                ));
            }
        }
    }
    let Some(aid) = artist_id else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'artistId'",
        ));
    };
    Ok((aid, album_id))
}

pub(super) async fn rename_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let (artist_id, album_id) = match parse_artist_album_query(uri.0.query().unwrap_or_default()) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let mut snapshot = match st.control.music_catalog_snapshot(Some(artist_id)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let artists = match take_snapshot_array(&mut snapshot, "artists") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let track_files = match take_snapshot_array(&mut snapshot, "trackFiles") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(artist) = artists
        .iter()
        .find(|a| a.get("id").and_then(Value::as_u64) == Some(artist_id))
    else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("artist {artist_id} not found"),
        );
    };
    let library_items = match st.control.list_library(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let Some(item) = find_music_item_for_artist(&library_items, artist) else {
        return Json(Vec::<Value>::new()).into_response();
    };

    let preview = match st.control.rename_preview(&item.id).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };

    let entries = preview
        .get("files")
        .or_else(|| preview.get("items"))
        .and_then(Value::as_array)
        .or_else(|| preview.as_array())
        .cloned()
        .unwrap_or_default();

    let mut tf_by_path: HashMap<&str, &Value> = HashMap::new();
    for tf in &track_files {
        if let Some(p) = tf.get("path").and_then(Value::as_str) {
            tf_by_path.insert(p, tf);
        }
    }

    let mut out = Vec::new();
    for entry in entries {
        let existing_path = entry
            .get("existingPath")
            .or_else(|| entry.get("current_path"))
            .or_else(|| entry.get("from"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let new_path = entry
            .get("newPath")
            .or_else(|| entry.get("proposed_path"))
            .or_else(|| entry.get("to"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if existing_path.is_empty() || new_path.is_empty() || existing_path == new_path {
            continue;
        }
        let tf = tf_by_path.get(existing_path).copied();
        let tf_album_id = tf
            .and_then(|v| v.get("albumId").and_then(Value::as_u64))
            .or_else(|| entry.get("albumId").and_then(Value::as_u64))
            .unwrap_or(0);
        if let Some(filter_alb) = album_id {
            if tf_album_id != filter_alb {
                continue;
            }
        }
        let track_file_id = tf
            .and_then(|v| v.get("id").and_then(Value::as_u64))
            .or_else(|| entry.get("trackFileId").and_then(Value::as_u64))
            .unwrap_or(0);
        out.push(json!({
            "artistId": artist_id,
            "albumId": tf_album_id,
            "trackNumbers": entry.get("trackNumbers").cloned().unwrap_or_else(|| json!([])),
            "trackFileId": track_file_id,
            "existingPath": existing_path,
            "newPath": new_path,
        }));
    }

    Json(out).into_response()
}

pub(super) async fn retag_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let (artist_id, album_id) = match parse_artist_album_query(uri.0.query().unwrap_or_default()) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let mut snapshot = match st.control.music_catalog_snapshot(Some(artist_id)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let artists = match take_snapshot_array(&mut snapshot, "artists") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if !artists
        .iter()
        .any(|a| a.get("id").and_then(Value::as_u64) == Some(artist_id))
    {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("artist {artist_id} not found"),
        );
    }
    let tracks = match take_snapshot_array(&mut snapshot, "tracks") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let track_files = match take_snapshot_array(&mut snapshot, "trackFiles") {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let mut track_nums_by_file: HashMap<u64, Vec<u64>> = HashMap::new();
    for trk in &tracks {
        if let Some(tf_id) = trk.get("trackFileId").and_then(Value::as_u64) {
            if let Some(num) = trk
                .get("absoluteTrackNumber")
                .and_then(Value::as_u64)
                .or_else(|| {
                    trk.get("trackNumber")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<u64>().ok())
                })
            {
                track_nums_by_file.entry(tf_id).or_default().push(num);
            }
        }
    }

    // Read-only retag preview: reports candidate track files with zero in-place seed mutation.
    let mut out = Vec::new();
    for tf in track_files {
        if tf.get("artistId").and_then(Value::as_u64) != Some(artist_id) {
            continue;
        }
        let tf_album_id = tf.get("albumId").and_then(Value::as_u64).unwrap_or(0);
        if let Some(filter_alb) = album_id {
            if tf_album_id != filter_alb {
                continue;
            }
        }
        let tf_id = tf.get("id").and_then(Value::as_u64).unwrap_or(0);
        let path = tf
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut nums = track_nums_by_file.remove(&tf_id).unwrap_or_default();
        nums.sort_unstable();
        out.push(json!({
            "artistId": artist_id,
            "albumId": tf_album_id,
            "trackNumbers": nums,
            "trackFileId": tf_id,
            "path": path,
            "changes": [],
            "readOnlyPreview": true,
        }));
    }

    Json(out).into_response()
}

// ============================================================================
// Manual Import (`GET /api/v1/manualimport`, `POST /api/v1/manualimport`)
// ============================================================================

pub(super) async fn manual_import_list(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    let mut folder: Option<String> = None;
    let mut artist_id: Option<u64> = None;
    let mut download_id: Option<String> = None;
    let mut filter_existing: Option<bool> = None;

    for (k, v) in url::form_urlencoded::parse(uri.0.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "folder" => {
                if let Err(resp) = reject_duplicate_param(&folder, "folder") {
                    return resp;
                }
                match validate_canonical_abs_path(&v, "folder") {
                    Ok(p) => folder = Some(p),
                    Err(resp) => return resp,
                }
            }
            "artistId" => {
                if let Err(resp) = reject_duplicate_param(&artist_id, "artistId") {
                    return resp;
                }
                match parse_positive_i32_exact(&v, "artistId") {
                    Ok(id) => artist_id = Some(id),
                    Err(resp) => return resp,
                }
            }
            "downloadId" => {
                if let Err(resp) = reject_duplicate_param(&download_id, "downloadId") {
                    return resp;
                }
                if v.trim().is_empty() {
                    return json_err(StatusCode::BAD_REQUEST, "invalid downloadId");
                }
                download_id = Some(v.into_owned());
            }
            "filterExistingFiles" => {
                if let Err(resp) = reject_duplicate_param(&filter_existing, "filterExistingFiles") {
                    return resp;
                }
                match parse_bool_exact(&v, "filterExistingFiles") {
                    Ok(b) => filter_existing = Some(b),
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

    let Some(folder_path) = folder else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'folder'",
        );
    };

    let preview = match st
        .control
        .manual_import_preview(&folder_path, Some(MediaKind::Music))
        .await
    {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };

    let items = preview
        .as_array()
        .or_else(|| preview.get("items").and_then(Value::as_array))
        .or_else(|| preview.get("files").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();

    let projected: Vec<Value> = items
        .into_iter()
        .enumerate()
        .map(|(idx, entry)| {
            let path = entry
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .or_else(|| Path::new(path).file_name().and_then(|n| n.to_str()))
                .unwrap_or_default();
            json!({
                "id": entry.get("id").and_then(Value::as_u64).unwrap_or((idx + 1) as u64),
                "path": path,
                "name": name,
                "size": entry.get("size").or_else(|| entry.get("size_bytes")).and_then(Value::as_u64).unwrap_or(0),
                "artistId": artist_id.or_else(|| entry.get("artistId").and_then(Value::as_u64)),
                "downloadId": download_id.as_deref().or_else(|| entry.get("downloadId").and_then(Value::as_str)),
                "rejections": entry.get("rejections").cloned().unwrap_or_else(|| json!([])),
            })
        })
        .collect();

    Json(projected).into_response()
}

pub(super) async fn manual_import_execute(State(st): State<WebAppState>, body: Bytes) -> Response {
    if body.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a non-empty JSON array",
        );
    }
    let val: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")),
    };
    let Some(arr) = val.as_array() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "manualimport POST body must be a JSON array",
        );
    };
    if arr.is_empty() || arr.len() > MAX_EDITOR_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("manualimport array must contain 1..={MAX_EDITOR_IDS} items"),
        );
    }
    for item in arr {
        let Some(path) = item.get("path").and_then(Value::as_str) else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "manualimport item missing required 'path'",
            );
        };
        if let Err(resp) = validate_canonical_abs_path(path, "path") {
            return resp;
        }
    }

    match st
        .control
        .manual_import_execute(json!({ "kind": "music", "files": arr }))
        .await
    {
        Ok(v) => (StatusCode::ACCEPTED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

// ============================================================================
// Wanted Cutoff (`GET /api/v1/wanted/cutoff`, `GET /api/v1/wanted/cutoff/{id}`)
// ============================================================================

pub(super) async fn wanted_cutoff_list(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    let (page, page_size, sort_key, sort_dir) =
        match extract_paging(uri.0.query().unwrap_or_default()) {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    let raw = match st.control.wanted_cutoff(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let records = raw
        .get("records")
        .or_else(|| raw.get("items"))
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();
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

pub(super) async fn wanted_cutoff_detail(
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
    let raw = match st.control.wanted_cutoff(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let records = raw
        .get("records")
        .or_else(|| raw.get("items"))
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();

    match records
        .into_iter()
        .find(|r| r.get("id").and_then(Value::as_u64) == Some(id))
    {
        Some(rec) => Json(rec).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("wanted cutoff album {id} not found"),
        ),
    }
}

// ============================================================================
// Queue (`GET /api/v1/queue`, `/queue/details`, `/queue/status`, `DELETE /queue/{id}`)
// ============================================================================

fn queue_rows(raw_queue: &Value) -> &[Value] {
    raw_queue
        .get("records")
        .or_else(|| raw_queue.get("items"))
        .or_else(|| raw_queue.get("queue"))
        .and_then(Value::as_array)
        .or_else(|| raw_queue.as_array())
        .map_or(&[], Vec::as_slice)
}

pub(super) fn project_music_queue_records(raw_queue: &Value) -> Vec<Value> {
    queue_rows(raw_queue)
        .iter()
        .enumerate()
        .filter_map(|(idx, row)| project_music_queue_record(idx, row))
        .collect()
}

fn project_music_queue_record(idx: usize, row: &Value) -> Option<Value> {
    let kind = row
        .get("kind")
        .or_else(|| row.get("media_kind"))
        .or_else(|| row.get("mediaKind"))
        .or_else(|| row.pointer("/catalog_item/kind"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !kind.eq_ignore_ascii_case("music") {
        return None;
    }
    let hash = row
        .get("downloadId")
        .or_else(|| row.get("info_hash"))
        .and_then(Value::as_str);
    let id = row
        .get("id")
        .and_then(Value::as_u64)
        .or_else(|| hash.map(monarr_scoring::compat_row_id))
        .unwrap_or((idx + 1) as u64);
    let title = row.get("title").or_else(|| row.get("name"));
    let size = row
        .get("size")
        .or_else(|| row.get("size_bytes"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let size_left = row
        .get("sizeleft")
        .or_else(|| row.get("size_left"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            let done = row.get("progress").and_then(Value::as_f64).unwrap_or(1.0);
            (size as f64 * (1.0 - done.clamp(0.0, 1.0))).round() as u64
        });
    let status_raw = row
        .get("status")
        .or_else(|| row.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("downloading");
    let hold_reason = row
        .get("hold_reason")
        .or_else(|| row.get("holdReason"))
        .or_else(|| row.get("errorMessage"))
        .or_else(|| row.get("error"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let is_held = hold_reason.is_some()
        || status_raw.eq_ignore_ascii_case("blocked")
        || status_raw.eq_ignore_ascii_case("held")
        || status_raw.eq_ignore_ascii_case("importblocked")
        || status_raw.eq_ignore_ascii_case("failed");
    let is_error =
        status_raw.eq_ignore_ascii_case("failed") || status_raw.eq_ignore_ascii_case("error");

    let tracked_status = if is_error {
        "error"
    } else if is_held {
        "warning"
    } else {
        "ok"
    };
    let tracked_state = if is_held {
        "importBlocked"
    } else if status_raw.eq_ignore_ascii_case("completed")
        || status_raw.eq_ignore_ascii_case("seeding")
    {
        "importPending"
    } else {
        "downloading"
    };

    let mut status_messages = row
        .get("statusMessages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(reason) = hold_reason {
        if status_messages.is_empty() {
            status_messages.push(json!({
                "title": title.and_then(Value::as_str).unwrap_or("Music transfer held"),
                "messages": [reason],
            }));
        }
    }

    // Lidarr clients have no word for the other states of a transfer.
    let status = match status_raw {
        "seeding" => "completed",
        "error" => "failed",
        "checking" | "fetching_metadata" => "downloading",
        other => other,
    };

    Some(json!({
        "id": id,
        "artistId": row.get("artistId").and_then(Value::as_u64),
        "albumId": row.get("albumId").and_then(Value::as_u64),
        "title": title.and_then(Value::as_str).unwrap_or_default(),
        "size": size,
        "sizeleft": size_left,
        "status": status,
        "trackedDownloadStatus": tracked_status,
        "trackedDownloadState": tracked_state,
        "statusMessages": status_messages,
        "errorMessage": hold_reason,
        "downloadId": hash,
        "protocol": row.get("protocol").and_then(Value::as_str).unwrap_or("torrent"),
        "downloadClient": row.get("downloadClient").or_else(|| row.get("client")).or_else(|| row.get("backend")).and_then(Value::as_str).unwrap_or("monarr"),
    }))
}

/// Artist and album numbers of the music library, by stored item and node id.
#[derive(Default)]
pub(super) struct MusicNumbers {
    artists: HashMap<String, u64>,
    albums: HashMap<String, u64>,
}

impl MusicNumbers {
    /// Loads the numbers for the owners of `rows`. A catalog that cannot be read leaves the rows
    /// without numbers instead of hiding them.
    pub(super) async fn for_rows(st: &WebAppState, rows: &[Value]) -> Self {
        let mut numbers = Self::default();
        let wanted: HashSet<&str> = rows.iter().filter_map(row_item_id).collect();
        if wanted.is_empty() {
            return numbers;
        }
        let (Ok(mut snapshot), Ok(items)) = (
            st.control.music_catalog_snapshot(None).await,
            st.control.list_library(Some(MediaKind::Music)).await,
        ) else {
            return numbers;
        };
        let artists = take_snapshot_array(&mut snapshot, "artists").unwrap_or_default();
        let albums = take_snapshot_array(&mut snapshot, "albums").unwrap_or_default();
        for artist in &artists {
            let Some(artist_id) = artist.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let Some(item) = find_music_item_for_artist(&items, artist)
                .filter(|item| wanted.contains(item.id.as_str()))
            else {
                continue;
            };
            numbers.artists.insert(item.id.clone(), artist_id);
            let Ok(nodes) = st.control.library_item_nodes(&item.id).await else {
                continue;
            };
            let nodes = node_rows(&nodes);
            for album in &albums {
                if album.get("artistId").and_then(Value::as_u64) != Some(artist_id) {
                    continue;
                }
                if let (Some(node), Some(id)) = (
                    album_node_id(nodes, album),
                    album.get("id").and_then(Value::as_u64),
                ) {
                    numbers.albums.insert(node.to_string(), id);
                }
            }
            // A release can be held for a single track or edition of an album.
            for node in nodes {
                let Some(id) = node.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let mut parent = node.get("parent_node_id").and_then(Value::as_str);
                for _ in 0..4 {
                    let Some(up) = parent else { break };
                    if let Some(&album) = numbers.albums.get(up) {
                        numbers.albums.entry(id.to_string()).or_insert(album);
                        break;
                    }
                    parent = nodes
                        .iter()
                        .find(|n| n.get("id").and_then(Value::as_str) == Some(up))
                        .and_then(|n| n.get("parent_node_id"))
                        .and_then(Value::as_str);
                }
            }
        }
        numbers
    }

    pub(super) fn artist(&self, row: &Value) -> Option<u64> {
        self.artists.get(row_item_id(row)?).copied()
    }

    pub(super) fn albums(&self, row: &Value) -> Vec<u64> {
        let nodes = row
            .get("node_ids")
            .or_else(|| row.pointer("/binding/node_ids"))
            .and_then(Value::as_array);
        let ids: BTreeSet<u64> = nodes
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(|id| self.albums.get(id).copied())
            .collect();
        ids.into_iter().collect()
    }
}

/// Catalog item a queue or blocklist row belongs to.
fn row_item_id(row: &Value) -> Option<&str> {
    row.get("catalog_item_id")
        .or_else(|| row.pointer("/catalog_item/id"))
        .and_then(Value::as_str)
}

pub(super) fn node_rows(nodes: &Value) -> &[Value] {
    nodes
        .as_array()
        .or_else(|| nodes.get("nodes").and_then(Value::as_array))
        .map_or(&[], Vec::as_slice)
}

/// Stored node of an album: by its release group, or by title when either side has none.
pub(super) fn album_node_id<'a>(nodes: &'a [Value], album: &Value) -> Option<&'a str> {
    let foreign = |v: Option<&'a Value>| {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let wanted = album
        .get("foreignAlbumId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let title = album.get("title").and_then(Value::as_str)?;
    let albums = || {
        nodes.iter().filter(|n| {
            n.get("node_kind")
                .and_then(Value::as_str)
                .is_none_or(|k| k.eq_ignore_ascii_case("album"))
        })
    };
    let node_foreign = |n: &'a Value| foreign(n.pointer("/domain_meta/foreign_album_id"));
    albums()
        .find(|n| wanted.is_some() && node_foreign(n) == wanted)
        .or_else(|| {
            albums().find(|n| {
                (wanted.is_none() || node_foreign(n).is_none())
                    && n.get("title")
                        .and_then(Value::as_str)
                        .is_some_and(|t| t.eq_ignore_ascii_case(title))
            })
        })
        .and_then(|n| n.get("id").and_then(Value::as_str))
}

/// The music part of the transfer queue, with the numbers of its artists and albums.
async fn load_music_queue(st: &WebAppState) -> Result<Vec<Value>, Response> {
    let raw = st
        .control
        .activity_queue()
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let rows = queue_rows(&raw);
    let numbers = MusicNumbers::for_rows(st, rows).await;
    let mut out = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        let Some(mut record) = project_music_queue_record(idx, row) else {
            continue;
        };
        if record["artistId"].is_null() {
            record["artistId"] = json!(numbers.artist(row));
        }
        if record["albumId"].is_null() {
            record["albumId"] = json!(numbers.albums(row).first());
        }
        out.push(record);
    }
    Ok(out)
}

pub(super) async fn queue_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let (page, page_size, sort_key, sort_dir) =
        match extract_paging(uri.0.query().unwrap_or_default()) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let records = match load_music_queue(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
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

pub(super) async fn queue_details(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let mut artist_id: Option<u64> = None;
    let mut album_id: Option<u64> = None;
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
            "albumIds" | "albumId" => {
                if let Err(resp) = reject_duplicate_param(&album_id, "albumId") {
                    return resp;
                }
                match parse_positive_i32_exact(&v, "albumId") {
                    Ok(id) => album_id = Some(id),
                    Err(resp) => return resp,
                }
            }
            "includeArtist" | "includeAlbum" => {
                if let Err(resp) = parse_bool_exact(&v, k.as_ref()) {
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

    let mut records = match load_music_queue(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Some(aid) = artist_id {
        records.retain(|r| r.get("artistId").and_then(Value::as_u64) == Some(aid));
    }
    if let Some(albid) = album_id {
        records.retain(|r| r.get("albumId").and_then(Value::as_u64) == Some(albid));
    }
    Json(records).into_response()
}

pub(super) async fn queue_status(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let records = match load_music_queue(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let total = records.len();
    let unknown_count = records
        .iter()
        .filter(|r| r.get("artistId").is_none_or(Value::is_null))
        .count();
    let has_errors = records
        .iter()
        .any(|r| r.get("trackedDownloadStatus").and_then(Value::as_str) == Some("error"));
    let has_warnings = records
        .iter()
        .any(|r| r.get("trackedDownloadStatus").and_then(Value::as_str) == Some("warning"));
    let unknown_errors = records.iter().any(|r| {
        r.get("artistId").is_none_or(Value::is_null)
            && r.get("trackedDownloadStatus").and_then(Value::as_str) == Some("error")
    });
    let unknown_warnings = records.iter().any(|r| {
        r.get("artistId").is_none_or(Value::is_null)
            && r.get("trackedDownloadStatus").and_then(Value::as_str) == Some("warning")
    });

    Json(json!({
        "totalCount": total,
        "count": total,
        "unknownCount": unknown_count,
        "errors": has_errors,
        "warnings": has_warnings,
        "unknownErrors": unknown_errors,
        "unknownWarnings": unknown_warnings,
    }))
    .into_response()
}

pub(super) async fn queue_delete(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    let queue_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut remove_from_client = true;
    let mut blocklist = false;
    let mut skip_redownload = false;
    for (k, v) in url::form_urlencoded::parse(uri.0.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "removeFromClient" => match parse_bool_exact(&v, "removeFromClient") {
                Ok(b) => remove_from_client = b,
                Err(resp) => return resp,
            },
            "blocklist" => match parse_bool_exact(&v, "blocklist") {
                Ok(b) => blocklist = b,
                Err(resp) => return resp,
            },
            "skipRedownload" => match parse_bool_exact(&v, "skipRedownload") {
                Ok(b) => skip_redownload = b,
                Err(resp) => return resp,
            },
            other => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported query parameter '{other}'"),
                );
            }
        }
    }

    match st
        .control
        .arr_compat_queue_delete(
            MediaKind::Music,
            queue_id,
            remove_from_client,
            blocklist,
            skip_redownload,
        )
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

// ============================================================================
// Quality, Metadata, and Release Profiles
// ============================================================================

pub(super) fn extract_profile_vec(raw: Value) -> Vec<Value> {
    if let Value::Array(rows) = raw {
        return rows;
    }
    ["profiles", "items", "indexers", "channels"]
        .iter()
        .find_map(|key| raw.get(*key).and_then(Value::as_array).cloned())
        .unwrap_or_default()
}

/// The number clients know a stored row by. It must not depend on the row's place in the list.
pub(super) fn profile_numeric_id(entry: &Value, fallback_idx: usize) -> u64 {
    entry
        .get("compat_id")
        .and_then(Value::as_u64)
        .or_else(|| row_compat_id(entry))
        .unwrap_or((fallback_idx + 1) as u64)
}

pub(super) async fn quality_profile_list(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let raw = match st
        .control
        .quality_profiles_list(Some(MediaKind::Music))
        .await
    {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let profiles: Vec<Value> = extract_profile_vec(raw)
        .into_iter()
        .enumerate()
        .map(|(i, mut p)| {
            let nid = profile_numeric_id(&p, i);
            if let Some(obj) = p.as_object_mut() {
                obj.insert("id".into(), json!(nid));
            }
            p
        })
        .collect();
    Json(profiles).into_response()
}

pub(super) async fn quality_profile_get(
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
    let raw = match st
        .control
        .quality_profiles_list(Some(MediaKind::Music))
        .await
    {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    for (i, mut p) in extract_profile_vec(raw).into_iter().enumerate() {
        let nid = profile_numeric_id(&p, i);
        if nid == target_id {
            if let Some(obj) = p.as_object_mut() {
                obj.insert("id".into(), json!(nid));
            }
            return Json(p).into_response();
        }
    }
    json_err(
        StatusCode::NOT_FOUND,
        format!("quality profile {target_id} not found"),
    )
}

pub(super) async fn quality_profile_create(State(st): State<WebAppState>, body: Bytes) -> Response {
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
            "quality profile requires non-empty 'name'",
        );
    }
    obj.insert("kind".into(), json!("music"));
    obj.insert("media_kind".into(), json!("music"));
    let mut req = Value::Object(obj);
    if let Err(resp) =
        crate::sonarr_compat::bind_format_items(&st, MediaKind::Music, &mut req).await
    {
        return resp;
    }
    match st.control.quality_profile_upsert(req).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

/// Stored id of the music quality profile listed under `target_id`.
async fn stored_quality_profile_id(
    st: &WebAppState,
    target_id: u64,
) -> std::result::Result<String, Response> {
    let rows = st
        .control
        .quality_profiles_list(Some(MediaKind::Music))
        .await
        .map(extract_profile_vec)
        .map_err(|e| monarr_err_response(&e))?;
    rows.iter()
        .enumerate()
        .find(|(i, p)| profile_numeric_id(p, *i) == target_id)
        .map(|(_, p)| {
            p.get("id")
                .and_then(Value::as_str)
                .map_or_else(|| target_id.to_string(), ToOwned::to_owned)
        })
        .ok_or_else(|| {
            json_err(
                StatusCode::NOT_FOUND,
                format!("quality profile {target_id} not found"),
            )
        })
}

pub(super) async fn quality_profile_update(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let stored_id = match stored_quality_profile_id(&st, target_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    obj.insert("id".into(), json!(stored_id));
    obj.insert("kind".into(), json!("music"));
    obj.insert("media_kind".into(), json!("music"));
    let mut req = Value::Object(obj);
    if let Err(resp) =
        crate::sonarr_compat::bind_format_items(&st, MediaKind::Music, &mut req).await
    {
        return resp;
    }
    match st.control.quality_profile_upsert(req).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn quality_profile_delete(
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
    let stored_id = match stored_quality_profile_id(&st, target_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match st.control.delete_quality_profile(&stored_id, None).await {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

fn project_metadata_profiles(raw: Value) -> Vec<Value> {
    let configs = extract_profile_vec(raw);
    let mut profiles: Vec<Value> = configs
        .into_iter()
        .filter(|c| {
            c.get("domain")
                .or_else(|| c.get("kind"))
                .and_then(Value::as_str)
                .is_none_or(|k| k.eq_ignore_ascii_case("music") || k.eq_ignore_ascii_case("lidarr"))
        })
        .enumerate()
        .map(|(i, c)| {
            let id = profile_numeric_id(&c, i);
            let name = c
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Standard")
                .to_string();
            json!({
                "id": id,
                "name": name,
                "primaryAlbumTypes": c.get("primaryAlbumTypes").cloned().unwrap_or_else(|| json!([
                    { "albumType": { "id": 0, "name": "Album" }, "allowed": true },
                    { "albumType": { "id": 1, "name": "EP" }, "allowed": true }
                ])),
                "secondaryAlbumTypes": c.get("secondaryAlbumTypes").cloned().unwrap_or_else(|| json!([
                    { "albumType": { "id": 0, "name": "Studio" }, "allowed": true }
                ])),
                "releaseStatuses": c.get("releaseStatuses").cloned().unwrap_or_else(|| json!([
                    { "releaseStatus": { "id": 0, "name": "Official" }, "allowed": true }
                ])),
            })
        })
        .collect();
    if profiles.is_empty() {
        profiles.push(json!({
            "id": 1,
            "name": "Standard",
            "primaryAlbumTypes": [
                { "albumType": { "id": 0, "name": "Album" }, "allowed": true },
                { "albumType": { "id": 1, "name": "EP" }, "allowed": true }
            ],
            "secondaryAlbumTypes": [
                { "albumType": { "id": 0, "name": "Studio" }, "allowed": true }
            ],
            "releaseStatuses": [
                { "releaseStatus": { "id": 0, "name": "Official" }, "allowed": true }
            ],
        }));
    }
    profiles
}

pub(super) async fn metadata_profile_list(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let raw = match st.control.list_policy_configs().await {
        Ok(v) => v,
        Err(monarr_core::MonarrError::ModuleNotCompiled(_))
        | Err(monarr_core::MonarrError::ModuleDisabled(_)) => json!([]),
        Err(e) => return monarr_err_response(&e),
    };
    Json(project_metadata_profiles(raw)).into_response()
}

pub(super) async fn metadata_profile_get(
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
    let raw = match st.control.list_policy_configs().await {
        Ok(v) => v,
        Err(monarr_core::MonarrError::ModuleNotCompiled(_))
        | Err(monarr_core::MonarrError::ModuleDisabled(_)) => json!([]),
        Err(e) => return monarr_err_response(&e),
    };
    match project_metadata_profiles(raw)
        .into_iter()
        .find(|p| p.get("id").and_then(Value::as_u64) == Some(target_id))
    {
        Some(profile) => Json(profile).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("metadata profile {target_id} not found"),
        ),
    }
}

/// Tag labels by the numeric id Lidarr clients see.
pub(super) async fn music_tag_labels(st: &WebAppState) -> Result<HashMap<u64, String>, Response> {
    match st.control.arr_compat_tags("lidarr").await {
        Ok(tags) => Ok(labels_by_id(tags.as_array().map_or(&[], Vec::as_slice))),
        Err(e) if e.is_module_unavailable() => Ok(HashMap::new()),
        Err(e) => Err(monarr_err_response(&e)),
    }
}

async fn release_profiles(st: &WebAppState) -> Result<Vec<Value>, Response> {
    let rows = st
        .control
        .release_profiles_list(Some(MediaKind::Music))
        .await
        .map(extract_profile_vec)
        .map_err(|e| monarr_err_response(&e))?;
    let labels = music_tag_labels(st).await?;
    Ok(rows
        .iter()
        .map(|row| release_profile_dto(row, MediaKind::Music, &labels))
        .collect())
}

pub(super) async fn release_profile_list(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    match release_profiles(&st).await {
        Ok(profiles) => Json(profiles).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn release_profile_get(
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
    match release_profiles(&st)
        .await
        .and_then(|rows| take_by_compat_id(rows, target_id, "release profile", row_compat_id))
    {
        Ok(profile) => Json(profile).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn release_profile_create(State(st): State<WebAppState>, body: Bytes) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    obj.insert("media_kind".into(), json!("music"));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_release_profile(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "releaseprofile", false) {
            Ok(clean) => (StatusCode::CREATED, Json(clean)).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn release_profile_update(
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
    match st.control.upsert_release_profile(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "releaseprofile", false) {
            Ok(clean) => Json(clean).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn release_profile_delete(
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
        .delete_release_profile(&target_id.to_string())
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

// ============================================================================
// Root Folders (`GET /api/v1/rootfolder`, `GET /api/v1/rootfolder/{id}`)
// ============================================================================

pub(super) async fn build_music_root_folders(st: &WebAppState) -> Result<Vec<Value>, Response> {
    let mut roots: BTreeSet<String> = BTreeSet::new();

    let cfg = load_validated_config(st).await?;
    if let Some(music_root) = cfg
        .get("media")
        .and_then(|m| m.get("music_root"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if validate_canonical_abs_path(music_root, "music_root").is_ok() {
            roots.insert(music_root.to_string());
        }
    }

    match st.control.list_library(Some(MediaKind::Music)).await {
        Ok(items) => {
            for item in items {
                let raw = item.root_path.to_string_lossy();
                if validate_canonical_abs_path(&raw, "root_path").is_ok() {
                    roots.insert(raw.into_owned());
                }
            }
        }
        Err(monarr_core::MonarrError::ModuleNotCompiled(_))
        | Err(monarr_core::MonarrError::ModuleDisabled(_)) => {}
        Err(e) => return Err(monarr_err_response(&e)),
    }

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

    let out = roots
        .into_iter()
        .enumerate()
        .map(|(idx, path)| {
            let accessible = Path::new(&path).is_dir();
            let name = Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Music")
                .to_string();
            json!({
                "id": (idx + 1) as u64,
                "name": name,
                "path": path,
                "defaultMetadataProfileId": 1,
                "defaultQualityProfileId": 1,
                "defaultMonitorOption": "all",
                "defaultNewItemMonitorOption": "all",
                "defaultTags": [],
                "accessible": accessible,
                "freeSpace": free_space,
                "totalSpace": total_space,
            })
        })
        .collect();

    Ok(out)
}

pub(super) async fn root_folder_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    match build_music_root_folders(&st).await {
        Ok(folders) => Json(folders).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn root_folder_get(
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
    let folders = match build_music_root_folders(&st).await {
        Ok(f) => f,
        Err(resp) => return resp,
    };
    match folders
        .into_iter()
        .find(|f| f.get("id").and_then(Value::as_u64) == Some(target_id))
    {
        Some(folder) => Json(folder).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("rootfolder {target_id} not found"),
        ),
    }
}

// ============================================================================
// Tags (`GET/POST /api/v1/tag`, `/tag/{id}`, `/tag/detail`, `/tag/detail/{id}`)
// ============================================================================

fn validate_tag_label(raw: &str) -> Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_TAG_LABEL_LEN
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid tag label: expected 1-64 ASCII alphanumeric, '-', or '_' characters",
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

pub(super) async fn tag_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    match st.control.arr_compat_tags("lidarr").await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn tag_get(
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
    let raw = match st.control.arr_compat_tags("lidarr").await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    match raw
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|t| t.get("id").and_then(Value::as_u64) == Some(target_id))
        })
        .cloned()
    {
        Some(tag) => Json(tag).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("tag {target_id} not found")),
    }
}

pub(super) async fn tag_create(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_label) = obj.get("label").and_then(Value::as_str) else {
        return json_err(StatusCode::BAD_REQUEST, "missing required string 'label'");
    };
    let label = match validate_tag_label(raw_label) {
        Ok(l) => l,
        Err(resp) => return resp,
    };
    match st.control.arr_compat_tag_create("lidarr", &label).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn tag_update(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_label) = obj.get("label").and_then(Value::as_str) else {
        return json_err(StatusCode::BAD_REQUEST, "missing required string 'label'");
    };
    let label = match validate_tag_label(raw_label) {
        Ok(l) => l,
        Err(resp) => return resp,
    };
    match st
        .control
        .arr_compat_tag_update("lidarr", target_id, &label)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn tag_delete(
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
    match st.control.arr_compat_tag_delete("lidarr", target_id).await {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn build_tag_details(st: &WebAppState) -> Result<Vec<Value>, Response> {
    let raw_tags = st
        .control
        .arr_compat_tags("lidarr")
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let tags = raw_tags.as_array().cloned().unwrap_or_default();

    let mut artist_ids_by_tag: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    if let Ok(mut snap) = st.control.music_catalog_snapshot(None).await {
        if let Ok(artists) = take_snapshot_array(&mut snap, "artists") {
            for artist in artists {
                let Some(aid) = artist.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                if let Some(arr) = artist.get("tags").and_then(Value::as_array) {
                    for tid in arr.iter().filter_map(Value::as_u64) {
                        artist_ids_by_tag.entry(tid).or_default().push(aid);
                    }
                }
            }
        }
    }

    let details = tags
        .into_iter()
        .filter_map(|t| {
            let id = t.get("id").and_then(Value::as_u64)?;
            let label = t.get("label").and_then(Value::as_str)?.to_string();
            let mut artist_ids = artist_ids_by_tag.remove(&id).unwrap_or_default();
            artist_ids.sort_unstable();
            artist_ids.dedup();
            Some(json!({
                "id": id,
                "label": label,
                "artistIds": artist_ids,
                "delayProfileIds": [],
                "importListIds": [],
                "notificationIds": [],
                "restrictionIds": [],
            }))
        })
        .collect();
    Ok(details)
}

pub(super) async fn tag_detail_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    match build_tag_details(&st).await {
        Ok(v) => Json(v).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn tag_detail_get(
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
    let details = match build_tag_details(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match details
        .into_iter()
        .find(|t| t.get("id").and_then(Value::as_u64) == Some(target_id))
    {
        Some(detail) => Json(detail).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("tag detail {target_id} not found"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use crate::lidarr_compat;
    use crate::WebAppState;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{header, Method, Request, StatusCode};
    use chrono::Utc;
    use monarr_core::config::WebConfig;
    use monarr_core::{
        CatalogItem, EventBus, MediaKind, ModuleDescriptor, ModuleId, MonarrError, Result,
    };
    use monarr_kernel::ControlPlane;
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    struct ExtendedMockControl {
        updated_items: Mutex<Vec<(String, Value)>>,
        monitored_nodes: Mutex<Vec<(String, String, bool)>>,
        deleted_files: Mutex<Vec<(String, String)>>,
        trackfile_batches: Mutex<Vec<Vec<(u64, Value)>>>,
        manual_executes: Mutex<Vec<Value>>,
        tags: Mutex<Vec<(u64, String)>>,
        quality_profiles: Mutex<Vec<Value>>,
        release_profiles: Mutex<Vec<Value>>,
    }

    impl ExtendedMockControl {
        fn new() -> Self {
            Self {
                updated_items: Mutex::new(Vec::new()),
                monitored_nodes: Mutex::new(Vec::new()),
                deleted_files: Mutex::new(Vec::new()),
                trackfile_batches: Mutex::new(Vec::new()),
                manual_executes: Mutex::new(Vec::new()),
                tags: Mutex::new(vec![(1, "flac-only".to_string())]),
                quality_profiles: Mutex::new(vec![json!({
                    "id": 1,
                    "name": "Lossless",
                    "cutoff": 6,
                })]),
                release_profiles: Mutex::new(vec![json!({
                    "id": 1,
                    "name": "Prefer Bandcamp",
                    "required": ["FLAC"],
                    "ignored": ["MP3"],
                })]),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for ExtendedMockControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "instance_name": "monarr-test" }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::ModuleNotCompiled(id))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({ "media": { "music_root": "/music" } }))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn storage_stats(&self) -> Result<Value> {
            Ok(
                json!({ "free_space_bytes": 500_000_000_000u64, "total_space_bytes": 1_000_000_000_000u64 }),
            )
        }
        async fn list_library(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
            if kind != Some(MediaKind::Music) {
                return Ok(Vec::new());
            }
            let now = Utc::now();
            Ok(vec![CatalogItem {
                id: "cat-artist-10".into(),
                kind: MediaKind::Music,
                title: "Boards of Canada".into(),
                year: Some(2002),
                external_id: Some("musicbrainz_artist:69158f97-4c07-4c4e-baf8-4e4ab1ed666e".into()),
                monitored: true,
                quality_profile: "1".into(),
                root_path: PathBuf::from("/music"),
                status: "wanted".into(),
                metadata_json: json!({
                    "foreign_artist_id": "69158f97-4c07-4c4e-baf8-4e4ab1ed666e",
                    "source_artist_id": 10,
                }),
                created_at: now,
                updated_at: now,
            }])
        }
        async fn update_library_item(&self, id: &str, req: Value) -> Result<Value> {
            self.updated_items
                .lock()
                .unwrap()
                .push((id.to_string(), req.clone()));
            Ok(req)
        }
        async fn library_item_nodes(&self, _item_id: &str) -> Result<Value> {
            Ok(json!([
                {
                    "id": "node-alb-100",
                    "title": "Geogaddi",
                    "domain_meta": { "foreign_album_id": "a1111111-1111-1111-1111-111111111111" }
                }
            ]))
        }
        async fn library_node_monitor(
            &self,
            item_id: &str,
            node_id: &str,
            monitored: bool,
        ) -> Result<Value> {
            self.monitored_nodes.lock().unwrap().push((
                item_id.to_string(),
                node_id.to_string(),
                monitored,
            ));
            Ok(json!({ "ok": true }))
        }
        async fn delete_media_file(
            &self,
            item_id: &str,
            file_id: &str,
            _opts: Value,
        ) -> Result<Value> {
            self.deleted_files
                .lock()
                .unwrap()
                .push((item_id.to_string(), file_id.to_string()));
            Ok(json!({ "deleted": true }))
        }
        async fn lidarr_compat_track_file_update_batch(
            &self,
            updates: Vec<(u64, Value)>,
        ) -> Result<Value> {
            if updates.iter().any(|(id, _)| *id != 5001) {
                return Err(MonarrError::NotFound("trackfile not found".into()));
            }
            self.trackfile_batches.lock().unwrap().push(updates.clone());
            let out: Vec<Value> = updates
                .into_iter()
                .map(|(id, mut body)| {
                    if let Some(obj) = body.as_object_mut() {
                        obj.insert("id".into(), json!(id));
                        obj.insert("persisted".into(), json!(true));
                    }
                    body
                })
                .collect();
            Ok(Value::Array(out))
        }
        async fn music_catalog_snapshot(&self, _artist_id: Option<u64>) -> Result<Value> {
            Ok(json!({
                "artists": [{
                    "id": 10,
                    "artistName": "Boards of Canada",
                    "foreignArtistId": "69158f97-4c07-4c4e-baf8-4e4ab1ed666e",
                    "mbId": "69158f97-4c07-4c4e-baf8-4e4ab1ed666e",
                    "path": "/music/Boards of Canada",
                    "monitored": true,
                    "tags": [1],
                }],
                "albums": [{
                    "id": 100,
                    "artistId": 10,
                    "title": "Geogaddi",
                    "foreignAlbumId": "a1111111-1111-1111-1111-111111111111",
                    "monitored": true,
                }],
                "tracks": [{
                    "id": 1001,
                    "artistId": 10,
                    "albumId": 100,
                    "trackNumber": "1",
                    "absoluteTrackNumber": 1,
                    "trackFileId": 5001,
                }],
                "trackFiles": [{
                    "id": 5001,
                    "artistId": 10,
                    "albumId": 100,
                    "mediaFileId": "mf-5001",
                    "path": "/music/Boards of Canada/Geogaddi/01.flac",
                    "quality": { "quality": { "id": 6, "name": "FLAC" } }
                }]
            }))
        }
        async fn rename_preview(&self, _item_id: &str) -> Result<Value> {
            Ok(json!({
                "files": [{
                    "existingPath": "/music/Boards of Canada/Geogaddi/01.flac",
                    "newPath": "/music/Boards of Canada/Geogaddi/01 - Ready Lets Go.flac",
                    "trackNumbers": [1]
                }]
            }))
        }
        async fn manual_import_preview(
            &self,
            folder: &str,
            _kind: Option<MediaKind>,
        ) -> Result<Value> {
            Ok(json!([{
                "path": format!("{folder}/01.flac"),
                "name": "01.flac",
                "size": 123456,
                "rejections": []
            }]))
        }
        async fn manual_import_execute(&self, body: Value) -> Result<Value> {
            self.manual_executes.lock().unwrap().push(body);
            Ok(json!({ "accepted": true }))
        }
        async fn wanted_cutoff(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!({
                "records": [{
                    "id": 100,
                    "artistId": 10,
                    "title": "Geogaddi",
                    "monitored": true,
                    "cutoffUnmet": true
                }]
            }))
        }
        async fn activity_queue(&self) -> Result<Value> {
            Ok(json!({
                "records": [
                    {
                        "id": 77,
                        "kind": "music",
                        "artistId": 10,
                        "albumId": 100,
                        "title": "Boards of Canada - Geogaddi [FLAC]",
                        "size": 400_000_000u64,
                        "sizeleft": 0,
                        "status": "blocked",
                        "hold_reason": "cue_sheet_requires_manual_review",
                        "info_hash": "deadbeef"
                    },
                    {
                        "id": 88,
                        "kind": "tv",
                        "title": "Unrelated TV Show",
                        "status": "downloading"
                    }
                ]
            }))
        }
        async fn quality_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(Value::Array(self.quality_profiles.lock().unwrap().clone()))
        }
        async fn quality_profile_upsert(&self, req: Value) -> Result<Value> {
            self.quality_profiles.lock().unwrap().push(req.clone());
            Ok(req)
        }
        async fn delete_quality_profile(
            &self,
            _id: &str,
            _reassign_to: Option<&str>,
        ) -> Result<Value> {
            Ok(json!({ "deleted": true }))
        }
        async fn release_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(Value::Array(self.release_profiles.lock().unwrap().clone()))
        }
        async fn upsert_release_profile(&self, req: Value) -> Result<Value> {
            self.release_profiles.lock().unwrap().push(req.clone());
            Ok(req)
        }
        async fn delete_release_profile(&self, _id: &str) -> Result<Value> {
            Ok(json!({ "deleted": true }))
        }
        async fn list_policy_configs(&self) -> Result<Value> {
            Ok(json!([{ "id": 1, "domain": "music", "name": "Standard Music" }]))
        }
        async fn arr_compat_tags(&self, _domain: &str) -> Result<Value> {
            let list: Vec<Value> = self
                .tags
                .lock()
                .unwrap()
                .iter()
                .map(|(id, label)| json!({ "id": id, "label": label }))
                .collect();
            Ok(Value::Array(list))
        }
        async fn arr_compat_tag_create(&self, _domain: &str, label: &str) -> Result<Value> {
            let mut tags = self.tags.lock().unwrap();
            let next_id = tags.iter().map(|(id, _)| *id).max().unwrap_or(0) + 1;
            tags.push((next_id, label.to_string()));
            Ok(json!({ "id": next_id, "label": label }))
        }
        async fn arr_compat_tag_update(
            &self,
            _domain: &str,
            id: u64,
            label: &str,
        ) -> Result<Value> {
            let mut tags = self.tags.lock().unwrap();
            if let Some(slot) = tags.iter_mut().find(|(tid, _)| *tid == id) {
                slot.1 = label.to_string();
                Ok(json!({ "id": id, "label": label }))
            } else {
                Err(MonarrError::NotFound(format!("tag {id}")))
            }
        }
        async fn arr_compat_tag_delete(&self, _domain: &str, id: u64) -> Result<Value> {
            self.tags.lock().unwrap().retain(|(tid, _)| *tid != id);
            Ok(json!({ "deleted": true }))
        }
    }

    fn lidarr_router(ctrl: Arc<ExtendedMockControl>) -> axum::Router {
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

    #[tokio::test]
    async fn lidarr_artist_editor_and_album_put_mutate_real_control_state_and_reject_invalid() {
        let ctrl = Arc::new(ExtendedMockControl::new());
        let app = lidarr_router(Arc::clone(&ctrl));

        // Valid artist editor PUT updates catalog item via ControlPlane.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1/artist/editor")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"artistIds":[10],"monitored":false,"qualityProfileId":1,"rootFolderPath":"/music"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let edited = read_json(resp).await;
        assert_eq!(edited[0]["monitored"], json!(false));
        assert_eq!(ctrl.updated_items.lock().unwrap().len(), 1);

        // Traversal rootFolderPath fails closed with 400.
        let bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1/artist/editor")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"artistIds":[10],"rootFolderPath":"/music/../etc"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // Valid album PUT toggles backing node monitoring.
        let alb_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1/album/100")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"id":100,"monitored":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(alb_resp.status(), StatusCode::OK);
        assert_eq!(
            ctrl.monitored_nodes.lock().unwrap().as_slice(),
            &[(
                "cat-artist-10".to_string(),
                "node-alb-100".to_string(),
                false
            )]
        );
    }

    #[test]
    fn lidarr_queue_reads_the_rows_of_the_transfer_queue() {
        let row = |kind: &str, hash: &str| {
            json!({
                "info_hash": hash, "name": "Artist - Album [FLAC]", "backend": "seedbox",
                "state": "seeding", "progress": 0.25, "size_bytes": 1000,
                "binding": { "catalog_item_id": "a-1", "node_ids": [] },
                "catalog_item": { "id": "a-1", "kind": kind, "title": "Artist" },
            })
        };
        let queue = json!({ "count": 2, "items": [row("tv", "aa"), row("music", "bb")] });
        let records = super::project_music_queue_records(&queue);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["title"], "Artist - Album [FLAC]");
        assert_eq!(records[0]["sizeleft"], 750);
        assert_eq!(records[0]["downloadId"], "bb");
        assert_eq!(records[0]["status"], "completed");

        let alone = super::project_music_queue_records(&json!({ "items": [row("music", "bb")] }));
        assert_eq!(alone[0]["id"], records[0]["id"]);
    }

    #[tokio::test]
    async fn lidarr_trackfile_put_and_delete_resolve_snapshot_and_delegate_to_control() {
        let ctrl = Arc::new(ExtendedMockControl::new());
        let app = lidarr_router(Arc::clone(&ctrl));

        // Single PUT delegates to ControlPlane::lidarr_compat_track_file_update_batch.
        let put_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1/trackfile/5001")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"id":5001,"quality":{"quality":{"id":7,"name":"FLAC 24bit"}}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_resp.status(), StatusCode::OK);
        let body = read_json(put_resp).await;
        assert_eq!(body["quality"]["quality"]["name"], json!("FLAC 24bit"));
        assert_eq!(body["persisted"], json!(true));
        assert_eq!(ctrl.trackfile_batches.lock().unwrap().len(), 1);

        // Path/size tampering fails closed with 400 and never calls ControlPlane.
        for bad_payload in [
            r#"{"id":5001,"path":"/etc/passwd"}"#,
            r#"{"id":5001,"size":999999}"#,
        ] {
            let bad = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::PUT)
                        .uri("/api/v1/trackfile/5001")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(bad_payload))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(ctrl.trackfile_batches.lock().unwrap().len(), 1);

        // Trackfile editor PUT delegates atomically to ControlPlane batch.
        let editor_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1/trackfile/editor")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"trackFileIds":[5001],"quality":{"quality":{"id":7,"name":"FLAC 24bit"}}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(editor_resp.status(), StatusCode::OK);
        assert_eq!(ctrl.trackfile_batches.lock().unwrap().len(), 2);

        // Bulk DELETE fails closed on unknown ID before deleting anything.
        let bad_bulk_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1/trackfile/bulk")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"trackFileIds":[5001,9999]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_bulk_del.status(), StatusCode::NOT_FOUND);
        assert!(ctrl.deleted_files.lock().unwrap().is_empty());

        let del_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1/trackfile/5001")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_resp.status(), StatusCode::OK);
        assert_eq!(
            ctrl.deleted_files.lock().unwrap().as_slice(),
            &[("cat-artist-10".to_string(), "mf-5001".to_string())]
        );

        let missing = app
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1/trackfile/9999")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn lidarr_rename_retag_and_manualimport_validate_paths_and_project_resources() {
        let ctrl = Arc::new(ExtendedMockControl::new());
        let app = lidarr_router(Arc::clone(&ctrl));

        let rename_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/rename?artistId=10&albumId=100")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rename_resp.status(), StatusCode::OK);
        let renamed = read_json(rename_resp).await;
        assert_eq!(renamed.as_array().unwrap().len(), 1);
        assert_eq!(renamed[0]["trackFileId"], json!(5001));

        let retag_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/retag?artistId=10")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(retag_resp.status(), StatusCode::OK);
        let retags = read_json(retag_resp).await;
        assert_eq!(retags[0]["readOnlyPreview"], json!(true));
        assert_eq!(retags[0]["trackNumbers"], json!([1]));

        // Traversal path on manualimport GET fails closed with 400.
        let bad_mi = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/manualimport?folder=/downloads/../etc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_mi.status(), StatusCode::BAD_REQUEST);

        let mi_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/manualimport?folder=/downloads/music&artistId=10")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mi_get.status(), StatusCode::OK);
        let mi_items = read_json(mi_get).await;
        assert_eq!(mi_items[0]["name"], json!("01.flac"));

        let mi_post = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/manualimport")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"[{"path":"/downloads/music/01.flac","artistId":10,"albumId":100}]"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mi_post.status(), StatusCode::ACCEPTED);
        assert_eq!(ctrl.manual_executes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn lidarr_wanted_cutoff_and_queue_surface_import_blocked_holds_and_status_counts() {
        let ctrl = Arc::new(ExtendedMockControl::new());
        let app = lidarr_router(Arc::clone(&ctrl));

        let cutoff_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/wanted/cutoff?page=1&pageSize=10")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cutoff_resp.status(), StatusCode::OK);
        let cutoff = read_json(cutoff_resp).await;
        assert_eq!(cutoff["totalRecords"], json!(1));
        assert_eq!(cutoff["records"][0]["title"], json!("Geogaddi"));

        let q_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/queue?page=1&pageSize=10")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(q_resp.status(), StatusCode::OK);
        let queue = read_json(q_resp).await;
        // TV item filtered out; only music item returned with explicit importBlocked hold.
        assert_eq!(queue["totalRecords"], json!(1));
        assert_eq!(
            queue["records"][0]["trackedDownloadState"],
            json!("importBlocked")
        );
        assert_eq!(
            queue["records"][0]["trackedDownloadStatus"],
            json!("warning")
        );
        assert_eq!(
            queue["records"][0]["errorMessage"],
            json!("cue_sheet_requires_manual_review")
        );

        let status_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/queue/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status = read_json(status_resp).await;
        assert_eq!(status["totalCount"], json!(1));
        assert_eq!(status["warnings"], json!(true));
        assert_eq!(status["errors"], json!(false));
    }

    #[tokio::test]
    async fn lidarr_profiles_rootfolder_and_tags_crud_and_detail_back_onto_control_plane() {
        let ctrl = Arc::new(ExtendedMockControl::new());
        let app = lidarr_router(Arc::clone(&ctrl));

        let qp = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/qualityprofile")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(qp[0]["name"], json!("Lossless"));

        let mp = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/metadataprofile/1")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(mp["name"], json!("Standard Music"));

        let rp = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/releaseprofile")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(rp[0]["name"], json!("Prefer Bandcamp"));

        let rf = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/rootfolder")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(rf[0]["path"], json!("/music"));
        assert_eq!(rf[0]["freeSpace"], json!(500_000_000_000u64));

        // Tag detail includes artistIds from live music catalog snapshot.
        let td = read_json(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/tag/detail/1")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(td["label"], json!("flac-only"));
        assert_eq!(td["artistIds"], json!([10]));

        // Tag POST validates label and creates via ControlPlane.
        let created_tag = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/tag")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"label":"Vinyl-Rip"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created_tag.status(), StatusCode::CREATED);
        assert_eq!(read_json(created_tag).await["label"], json!("vinyl-rip"));

        let bad_tag = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/tag")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"label":"bad label with spaces"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_tag.status(), StatusCode::BAD_REQUEST);
    }
}
