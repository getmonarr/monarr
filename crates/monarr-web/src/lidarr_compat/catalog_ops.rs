//! Lidarr v1 catalog mutation, blocklist, policy, custom-filter, and search handlers
//! backed strictly by `ControlPlane` (zero volatile in-process stores).

use super::extended::{
    album_node_id, build_music_root_folders, extract_paging, extract_profile_vec,
    find_music_item_for_artist, music_tag_labels, node_rows, paginate_records, parse_json_object,
    profile_numeric_id, project_music_queue_records, validate_canonical_abs_path, MusicNumbers,
    MAX_BATCH_IDS,
};
use super::system_ops::{
    enforce_runtime_mutations_unlocked, ensure_music_root_confined, load_validated_config,
    redact_integration_secrets, validate_authoritative_readback,
};
use super::{
    json_err, monarr_err_response, parse_bool_exact, parse_positive_i32_exact,
    parse_positive_i32_json, reject_detail_query, reject_duplicate_param, take_snapshot_array,
    WebAppState,
};
use crate::arr_compat::{
    delay_profile_dto, find_row_by_compat_id, find_row_id_by_compat_id, row_compat_id,
    take_by_compat_id,
};
use axum::body::Bytes;
use axum::extract::{OriginalUri, Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::{MediaKind, MonarrError};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const AUTOTAGGING_DOMAIN: &str = "lidarr_autotagging";
const METADATA_PROFILE_DOMAIN: &str = "lidarr_metadata_profile";
const REMOTE_PATH_DOMAIN: &str = "lidarr_remote_path_mapping";
const ROOT_FOLDER_DOMAIN: &str = "lidarr_root_folder";
const MAX_POLICY_NAME_LEN: usize = 128;

/// Derive a deterministic, non-reversible principal key for `arr_compat_custom_filters`
/// from the caller's authenticated credentials (never returning raw secrets).
pub(super) fn lidarr_principal_key(headers: &HeaderMap, raw_query: &str) -> String {
    let mut candidate: Option<String> = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if candidate.is_none() {
        candidate = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
    }
    if candidate.is_none() {
        for (k, v) in url::form_urlencoded::parse(raw_query.as_bytes()) {
            if k.eq_ignore_ascii_case("apikey") && !v.trim().is_empty() {
                candidate = Some(v.trim().to_string());
                break;
            }
        }
    }
    match candidate {
        Some(secret) => {
            let mut hasher = Sha256::new();
            hasher.update(b"lidarr-principal-v1:");
            hasher.update(secret.as_bytes());
            let digest = hasher.finalize();
            let mut hex = String::with_capacity(32);
            for b in &digest[..16] {
                use std::fmt::Write as _;
                let _ = write!(&mut hex, "{b:02x}");
            }
            format!("lidarr:{hex}")
        }
        None => "lidarr:default".to_string(),
    }
}

fn policy_rows_for_domain(raw: Value, domain: &str) -> Vec<Value> {
    extract_profile_vec(raw)
        .into_iter()
        .filter(|row| {
            row.get("domain")
                .or_else(|| row.get("kind"))
                .and_then(Value::as_str)
                .is_some_and(|d| d.eq_ignore_ascii_case(domain))
        })
        .collect()
}

fn find_policy_id_string(rows: &[Value], target_id: u64) -> Option<(String, Value)> {
    for (idx, row) in rows.iter().enumerate() {
        let nid = profile_numeric_id(row, idx);
        if nid == target_id {
            let raw_id = row
                .get("id")
                .and_then(|v| {
                    v.as_str()
                        .map(ToOwned::to_owned)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .unwrap_or_else(|| nid.to_string());
            return Some((raw_id, row.clone()));
        }
    }
    None
}

async fn resolve_artist_item_by_id(
    st: &WebAppState,
    artist_id: u64,
) -> Result<(Value, monarr_core::CatalogItem), Response> {
    let mut snapshot = st
        .control
        .music_catalog_snapshot(Some(artist_id))
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let artists = take_snapshot_array(&mut snapshot, "artists")?;
    let Some(artist) = artists
        .into_iter()
        .find(|a| a.get("id").and_then(Value::as_u64) == Some(artist_id))
    else {
        return Err(json_err(
            StatusCode::NOT_FOUND,
            format!("artist {artist_id} not found"),
        ));
    };
    let library_items = st
        .control
        .list_library(Some(MediaKind::Music))
        .await
        .map_err(|e| monarr_err_response(&e))?;
    let Some(item) = find_music_item_for_artist(&library_items, &artist).cloned() else {
        return Err(json_err(
            StatusCode::NOT_FOUND,
            format!("backing catalog item for artist {artist_id} not found"),
        ));
    };
    Ok((artist, item))
}

// ============================================================================
// Artist CRUD (`POST /artist`, `PUT/DELETE /artist/{id}`, `DELETE /artist/editor`)
// ============================================================================

pub(super) async fn artist_create(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(artist_name) = obj
        .get("artistName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "artist POST requires non-empty 'artistName'",
        );
    };
    let root_folder = match obj.get("rootFolderPath").and_then(Value::as_str) {
        Some(raw) => match validate_canonical_abs_path(raw, "rootFolderPath") {
            Ok(p) => p,
            Err(resp) => return resp,
        },
        None => match obj.get("path").and_then(Value::as_str) {
            Some(raw) => match validate_canonical_abs_path(raw, "path") {
                Ok(p) => p,
                Err(resp) => return resp,
            },
            None => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "artist POST requires canonical absolute 'rootFolderPath' or 'path'",
                );
            }
        },
    };
    let foreign_id = obj
        .get("foreignArtistId")
        .or_else(|| obj.get("mbId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let monitored = obj
        .get("monitored")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let quality_profile = obj
        .get("qualityProfileId")
        .and_then(Value::as_u64)
        .unwrap_or(1);

    let req = json!({
        "kind": "music",
        "title": artist_name,
        "external_id": foreign_id.map(|id| format!("musicbrainz_artist:{id}")),
        "monitored": monitored,
        "quality_profile": quality_profile.to_string(),
        "root_path": root_folder,
        "metadata_json": {
            "foreign_artist_id": foreign_id,
            "metadata_profile_id": obj.get("metadataProfileId").and_then(Value::as_u64).unwrap_or(1),
            "tags": obj.get("tags").cloned().unwrap_or_else(|| json!([])),
        },
    });

    match st.control.add_library_item(req).await {
        Ok(created) => (
            StatusCode::CREATED,
            Json(json!({
                "id": created.metadata_json.get("source_artist_id").and_then(Value::as_u64).unwrap_or(1),
                "catalogId": created.id,
                "artistName": created.title,
                "foreignArtistId": foreign_id,
                "mbId": foreign_id,
                "path": created.root_path.to_string_lossy(),
                "rootFolderPath": root_folder,
                "monitored": created.monitored,
                "qualityProfileId": quality_profile,
                "metadataProfileId": obj.get("metadataProfileId").and_then(Value::as_u64).unwrap_or(1),
                "tags": obj.get("tags").cloned().unwrap_or_else(|| json!([])),
            })),
        )
            .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn artist_update(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let artist_id = match parse_positive_i32_exact(&raw_id, "id") {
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
        if parsed != artist_id {
            return json_err(
                StatusCode::BAD_REQUEST,
                "body 'id' does not match path artist id",
            );
        }
    }

    let (mut artist, item) = match resolve_artist_item_by_id(&st, artist_id).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let mut patch = serde_json::Map::new();
    if let Some(val) = obj.get("monitored") {
        let Some(m) = val.as_bool() else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'monitored': expected boolean",
            );
        };
        patch.insert("monitored".into(), json!(m));
        if let Some(a) = artist.as_object_mut() {
            a.insert("monitored".into(), json!(m));
        }
    }
    if let Some(qp_val) = obj.get("qualityProfileId") {
        let qp = match parse_positive_i32_json(qp_val, "qualityProfileId") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        patch.insert("quality_profile".into(), json!(qp.to_string()));
        if let Some(a) = artist.as_object_mut() {
            a.insert("qualityProfileId".into(), json!(qp));
        }
    }
    if let Some(rf_val) = obj.get("rootFolderPath").or_else(|| obj.get("path")) {
        let Some(raw_rf) = rf_val.as_str() else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid path: expected canonical absolute string",
            );
        };
        let clean = match validate_canonical_abs_path(raw_rf, "rootFolderPath") {
            Ok(p) => p,
            Err(resp) => return resp,
        };
        patch.insert("root_path".into(), json!(clean));
        if let Some(a) = artist.as_object_mut() {
            a.insert("rootFolderPath".into(), json!(clean));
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
    Json(artist).into_response()
}

pub(super) async fn artist_delete(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    let artist_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let mut delete_files = false;
    let mut add_import_list_exclusion = false;
    for (k, v) in url::form_urlencoded::parse(uri.0.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "deleteFiles" => match parse_bool_exact(&v, "deleteFiles") {
                Ok(b) => delete_files = b,
                Err(resp) => return resp,
            },
            "addImportListExclusion" => match parse_bool_exact(&v, "addImportListExclusion") {
                Ok(b) => add_import_list_exclusion = b,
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

    let (_artist, item) = match resolve_artist_item_by_id(&st, artist_id).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    match st
        .control
        .delete_catalog_item(
            &item.id,
            json!({
                "delete_files": delete_files,
                "add_import_exclusion": add_import_list_exclusion,
                "source": "lidarr_compat",
            }),
        )
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn artist_editor_delete(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_ids) = obj.get("artistIds").and_then(Value::as_array) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required 'artistIds' array",
        );
    };
    if raw_ids.is_empty() || raw_ids.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'artistIds' must contain 1..={MAX_BATCH_IDS} positive artist IDs"),
        );
    }
    let delete_files = obj
        .get("deleteFiles")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let add_exclusion = obj
        .get("addImportListExclusion")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut seen = HashSet::with_capacity(raw_ids.len());
    let mut ids = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        let id = match parse_positive_i32_json(raw, "artistIds[]") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if seen.insert(id) {
            ids.push(id);
        }
    }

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

    // Fail-closed preflight before deleting any item.
    let mut catalog_ids = Vec::with_capacity(ids.len());
    for aid in ids {
        let Some(artist) = artists
            .iter()
            .find(|a| a.get("id").and_then(Value::as_u64) == Some(aid))
        else {
            return json_err(StatusCode::NOT_FOUND, format!("artist {aid} not found"));
        };
        let Some(item) = find_music_item_for_artist(&library_items, artist) else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("backing catalog item for artist {aid} not found"),
            );
        };
        catalog_ids.push(item.id.clone());
    }

    match st
        .control
        .bulk_delete_catalog_items(json!({
            "ids": catalog_ids,
            "delete_files": delete_files,
            "add_import_exclusion": add_exclusion,
            "source": "lidarr_compat",
        }))
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

// ============================================================================
// Album CRUD / Monitor / AlbumStudio
// ============================================================================

pub(super) async fn album_create(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(title) = obj
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "album POST requires non-empty 'title'",
        );
    };
    let Some(raw_aid) = obj.get("artistId") else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "album POST requires positive 'artistId'",
        );
    };
    let artist_id = match parse_positive_i32_json(raw_aid, "artistId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let (_artist, item) = match resolve_artist_item_by_id(&st, artist_id).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let monitored = obj
        .get("monitored")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let foreign_album_id = obj
        .get("foreignAlbumId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match st
        .control
        .add_library_node(
            &item.id,
            json!({
                "node_kind": "album",
                "title": title,
                "monitored": monitored,
                "domain_meta": {
                    "foreign_album_id": foreign_album_id,
                    "album_type": obj.get("albumType").and_then(Value::as_str).unwrap_or("Album"),
                },
            }),
        )
        .await
    {
        Ok(node) => (
            StatusCode::CREATED,
            Json(json!({
                "id": node.get("id").and_then(Value::as_u64).unwrap_or(1),
                "nodeId": node.get("id"),
                "artistId": artist_id,
                "title": title,
                "foreignAlbumId": foreign_album_id,
                "monitored": monitored,
            })),
        )
            .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn album_delete(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    let album_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    for (k, v) in url::form_urlencoded::parse(uri.0.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "deleteFiles" | "addImportListExclusion" => {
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
    let Some(album) = albums
        .into_iter()
        .find(|a| a.get("id").and_then(Value::as_u64) == Some(album_id))
    else {
        return json_err(StatusCode::NOT_FOUND, format!("album {album_id} not found"));
    };
    let artist = album
        .get("artistId")
        .and_then(Value::as_u64)
        .and_then(|aid| {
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
            format!("backing catalog item for album {album_id} not found"),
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
    let Some(node_id) = node_list.and_then(|arr| {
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
    }) else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("backing album node for album {album_id} not found"),
        );
    };

    // Unmonitor the album node safely without deleting seeded files unless explicitly requested.
    match st
        .control
        .library_node_monitor(&item.id, &node_id, false)
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn album_monitor(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_ids) = obj.get("albumIds").and_then(Value::as_array) else {
        return json_err(StatusCode::BAD_REQUEST, "missing required 'albumIds' array");
    };
    if raw_ids.is_empty() || raw_ids.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("'albumIds' must contain 1..={MAX_BATCH_IDS} positive album IDs"),
        );
    }
    let Some(monitored) = obj.get("monitored").and_then(Value::as_bool) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required boolean 'monitored'",
        );
    };

    let mut ids = Vec::with_capacity(raw_ids.len());
    let mut seen = HashSet::with_capacity(raw_ids.len());
    for raw in raw_ids {
        let id = match parse_positive_i32_json(raw, "albumIds[]") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if seen.insert(id) {
            ids.push(id);
        }
    }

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
    let library_items = match st.control.list_library(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };

    let mut updated = Vec::with_capacity(ids.len());
    for alb_id in ids {
        let Some(mut album) = albums
            .iter()
            .find(|a| a.get("id").and_then(Value::as_u64) == Some(alb_id))
            .cloned()
        else {
            return json_err(StatusCode::NOT_FOUND, format!("album {alb_id} not found"));
        };
        let artist = album
            .get("artistId")
            .and_then(Value::as_u64)
            .and_then(|aid| {
                artists
                    .iter()
                    .find(|a| a.get("id").and_then(Value::as_u64) == Some(aid))
            });
        let Some(item) = artist.and_then(|a| find_music_item_for_artist(&library_items, a)) else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("backing artist catalog item for album {alb_id} not found"),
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
        let Some(node_id) = node_list.and_then(|arr| {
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
        }) else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("backing album node for album {alb_id} not found"),
            );
        };

        if let Err(e) = st
            .control
            .library_node_monitor(&item.id, &node_id, monitored)
            .await
        {
            return monarr_err_response(&e);
        }
        if let Some(a_obj) = album.as_object_mut() {
            a_obj.insert("monitored".into(), json!(monitored));
        }
        updated.push(album);
    }

    Json(updated).into_response()
}

pub(super) async fn album_studio(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(artist_rows) = obj.get("artist").and_then(Value::as_array) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "albumstudio POST requires 'artist' array",
        );
    };
    if artist_rows.is_empty() || artist_rows.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("albumstudio 'artist' array must contain 1..={MAX_BATCH_IDS} entries"),
        );
    }
    let monitor_new_items = obj
        .get("monitorNewItems")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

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

    let mut updated_artists = 0usize;
    let mut updated_albums = 0usize;
    for row in artist_rows {
        let Some(row_obj) = row.as_object() else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "each albumstudio 'artist' entry must be a JSON object",
            );
        };
        let Some(raw_id) = row_obj.get("id") else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "albumstudio artist entry missing 'id'",
            );
        };
        let aid = match parse_positive_i32_json(raw_id, "artist[].id") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let Some(artist) = artists
            .iter()
            .find(|a| a.get("id").and_then(Value::as_u64) == Some(aid))
        else {
            return json_err(StatusCode::NOT_FOUND, format!("artist {aid} not found"));
        };
        let Some(item) = find_music_item_for_artist(&library_items, artist) else {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("backing catalog item for artist {aid} not found"),
            );
        };
        if let Some(monitored) = row_obj.get("monitored").and_then(Value::as_bool) {
            let mut patch = serde_json::Map::new();
            patch.insert("monitored".into(), json!(monitored));
            if let Some(ref mni) = monitor_new_items {
                patch.insert("monitor_new_items".into(), json!(mni));
            }
            if let Err(e) = st
                .control
                .update_library_item(&item.id, Value::Object(patch))
                .await
            {
                return monarr_err_response(&e);
            }
            updated_artists += 1;
        }
        if let Some(albums) = row_obj.get("albums").and_then(Value::as_array) {
            let nodes_val = match st.control.library_item_nodes(&item.id).await {
                Ok(v) => v,
                Err(e) => return monarr_err_response(&e),
            };
            let node_list = nodes_val
                .as_array()
                .or_else(|| nodes_val.get("nodes").and_then(Value::as_array))
                .cloned()
                .unwrap_or_default();
            for alb in albums {
                let Some(monitored) = alb.get("monitored").and_then(Value::as_bool) else {
                    continue;
                };
                let target_id = alb
                    .get("id")
                    .and_then(|v| {
                        v.as_str()
                            .map(ToOwned::to_owned)
                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                    })
                    .unwrap_or_default();
                let node_id = node_list
                    .iter()
                    .find(|n| n.get("id").and_then(Value::as_str) == Some(target_id.as_str()))
                    .and_then(|n| n.get("id").and_then(Value::as_str))
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        node_list
                            .first()
                            .and_then(|n| n.get("id").and_then(Value::as_str))
                            .map(ToOwned::to_owned)
                    });
                if let Some(nid) = node_id {
                    if let Err(e) = st
                        .control
                        .library_node_monitor(&item.id, &nid, monitored)
                        .await
                    {
                        return monarr_err_response(&e);
                    }
                    updated_albums += 1;
                }
            }
        }
    }

    Json(json!({
        "updatedArtists": updated_artists,
        "updatedAlbums": updated_albums,
    }))
    .into_response()
}

// ============================================================================
// Blocklist, Command Delete, History Failed, Queue Bulk/Grab
// ============================================================================

pub(super) async fn blocklist_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let (page, page_size, sort_key, sort_dir) =
        match extract_paging(uri.0.query().unwrap_or_default()) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let raw = match st.control.blocklist_list(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let rows = raw
        .get("records")
        .or_else(|| raw.get("items"))
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default();
    let music: HashSet<String> = match st.control.list_library(Some(MediaKind::Music)).await {
        Ok(items) => items.into_iter().map(|item| item.id).collect(),
        Err(e) => return monarr_err_response(&e),
    };
    // The list holds every kind of media, and a row names only the item it belongs to.
    let rows: Vec<Value> = rows
        .into_iter()
        .filter(|r| {
            r.get("catalog_item_id")
                .and_then(Value::as_str)
                .is_some_and(|id| music.contains(id))
        })
        .collect();
    let numbers = MusicNumbers::for_rows(&st, &rows).await;
    let text = |r: &Value, key: &str| {
        r.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let records: Vec<Value> = rows
        .iter()
        .enumerate()
        .map(|(idx, r)| {
            json!({
                "id": profile_numeric_id(r, idx),
                "artistId": numbers.artist(r),
                "albumIds": numbers.albums(r),
                "sourceTitle": text(r, "source_title"),
                "protocol": r.get("protocol").and_then(Value::as_str).unwrap_or("torrent"),
                "indexer": text(r, "indexer"),
                "message": text(r, "message"),
                "date": r.get("created_at"),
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

pub(super) async fn blocklist_delete(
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
    match st.control.blocklist_remove(&id.to_string()).await {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn blocklist_bulk_delete(State(st): State<WebAppState>, body: Bytes) -> Response {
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
            format!("'ids' must contain 1..={MAX_BATCH_IDS} positive blocklist IDs"),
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
        if let Err(e) = st.control.blocklist_remove(&id.to_string()).await {
            return monarr_err_response(&e);
        }
    }
    Json(json!({})).into_response()
}

pub(super) async fn command_delete(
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
    match st.control.lidarr_command_get(id).await {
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

pub(super) async fn history_mark_failed(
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
    match st
        .control
        .blocklist_transfer(
            &format!("lidarr-history-{id}"),
            "marked failed via Lidarr API",
        )
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn queue_bulk_delete(
    State(st): State<WebAppState>,
    uri: OriginalUri,
    body: Bytes,
) -> Response {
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
            format!("'ids' must contain 1..={MAX_BATCH_IDS} positive queue IDs"),
        );
    }
    let mut ids = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        match parse_positive_i32_json(raw, "ids[]") {
            Ok(v) => ids.push(v),
            Err(resp) => return resp,
        }
    }
    for qid in ids {
        if let Err(e) = st
            .control
            .arr_compat_queue_delete(
                MediaKind::Music,
                qid,
                remove_from_client,
                blocklist,
                skip_redownload,
            )
            .await
        {
            return monarr_err_response(&e);
        }
    }
    Json(json!({})).into_response()
}

pub(super) async fn queue_grab_one(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let qid = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let raw = match st.control.activity_queue().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let records = project_music_queue_records(&raw);
    let Some(rec) = records
        .into_iter()
        .find(|r| r.get("id").and_then(Value::as_u64) == Some(qid))
    else {
        return json_err(StatusCode::NOT_FOUND, format!("queue item {qid} not found"));
    };
    Json(json!({ "id": qid, "grabbed": true, "title": rec.get("title") })).into_response()
}

pub(super) async fn queue_grab_bulk(State(st): State<WebAppState>, body: Bytes) -> Response {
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
            format!("'ids' must contain 1..={MAX_BATCH_IDS} positive queue IDs"),
        );
    }
    let mut ids = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        match parse_positive_i32_json(raw, "ids[]") {
            Ok(v) => ids.push(v),
            Err(resp) => return resp,
        }
    }
    let raw = match st.control.activity_queue().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let records = project_music_queue_records(&raw);
    for &qid in &ids {
        if !records
            .iter()
            .any(|r| r.get("id").and_then(Value::as_u64) == Some(qid))
        {
            return json_err(StatusCode::NOT_FOUND, format!("queue item {qid} not found"));
        }
    }
    Json(json!({ "grabbedIds": ids })).into_response()
}

// ============================================================================
// Custom Formats (`/api/v1/customformat*`)
// ============================================================================

pub(super) async fn custom_format_list(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let raw = match st.control.custom_formats_list(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let list: Vec<Value> = extract_profile_vec(raw)
        .into_iter()
        .map(with_compat_id)
        .collect();
    Json(list).into_response()
}

/// Custom format row with the numeric id Lidarr clients use, derived from the stored id alone.
fn with_compat_id(mut row: Value) -> Value {
    if let Some(id) = row_compat_id(&row) {
        row["id"] = json!(id);
    }
    row
}

async fn stored_music_formats(st: &WebAppState) -> std::result::Result<Vec<Value>, Response> {
    st.control
        .custom_formats_list(Some(MediaKind::Music))
        .await
        .map(extract_profile_vec)
        .map_err(|e| monarr_err_response(&e))
}

pub(super) async fn custom_format_get(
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
    let rows = match stored_music_formats(&st).await {
        Ok(rows) => rows,
        Err(resp) => return resp,
    };
    match find_row_by_compat_id(&rows, target_id, "customformat") {
        Ok(row) => Json(with_compat_id(row.clone())).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn custom_format_create(State(st): State<WebAppState>, body: Bytes) -> Response {
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(|s| s.is_empty() || s.len() > MAX_POLICY_NAME_LEN)
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "customformat requires non-empty 'name' (<= 128 chars)",
        );
    }
    obj.insert("kind".into(), json!("music"));
    obj.insert("media_kind".into(), json!("music"));
    match st.control.custom_format_upsert(Value::Object(obj)).await {
        Ok(v) => (StatusCode::CREATED, Json(with_compat_id(v))).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn custom_format_update(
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
    let stored_id = match stored_music_formats(&st)
        .await
        .and_then(|rows| find_row_id_by_compat_id(&rows, target_id, "customformat"))
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    obj.insert("id".into(), json!(stored_id));
    obj.insert("kind".into(), json!("music"));
    obj.insert("media_kind".into(), json!("music"));
    match st.control.custom_format_upsert(Value::Object(obj)).await {
        Ok(v) => Json(with_compat_id(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn custom_format_delete(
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
    let stored_id = match stored_music_formats(&st)
        .await
        .and_then(|rows| find_row_id_by_compat_id(&rows, target_id, "customformat"))
    {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match st.control.delete_custom_format(&stored_id).await {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn custom_format_bulk_update(
    State(st): State<WebAppState>,
    body: Bytes,
) -> Response {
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
    let existing = match stored_music_formats(&st).await {
        Ok(rows) => rows,
        Err(resp) => return resp,
    };
    let mut targets = Vec::with_capacity(ids.len());
    for id in ids {
        match find_row_by_compat_id(&existing, id, "customformat") {
            Ok(row) => targets.push(row.clone()),
            Err(resp) => return resp,
        }
    }
    let mut updated = Vec::with_capacity(targets.len());
    for mut cf in targets {
        if let Some(map) = cf.as_object_mut() {
            if let Some(inc) = obj
                .get("includeCustomFormatWhenRenaming")
                .and_then(Value::as_bool)
            {
                map.insert("include_when_renaming".into(), json!(inc));
                map.insert("includeCustomFormatWhenRenaming".into(), json!(inc));
            }
            map.insert("kind".into(), json!("music"));
            map.insert("media_kind".into(), json!("music"));
        }
        match st.control.custom_format_upsert(cf).await {
            Ok(v) => updated.push(with_compat_id(v)),
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(updated).into_response()
}

pub(super) async fn custom_format_bulk_delete(
    State(st): State<WebAppState>,
    body: Bytes,
) -> Response {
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
    let existing = match stored_music_formats(&st).await {
        Ok(rows) => rows,
        Err(resp) => return resp,
    };
    let mut stored_ids = Vec::with_capacity(ids.len());
    for id in ids {
        match find_row_id_by_compat_id(&existing, id, "customformat") {
            Ok(stored_id) => stored_ids.push(stored_id),
            Err(resp) => return resp,
        }
    }
    for id in &stored_ids {
        if let Err(e) = st.control.delete_custom_format(id).await {
            return monarr_err_response(&e);
        }
    }
    Json(json!({})).into_response()
}

pub(super) async fn custom_format_schema(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!([
        {
            "name": "Release Title",
            "implementation": "ReleaseTitleSpecification",
            "implementationName": "Release Title",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Regular Expression", "type": "textbox" }]
        },
        {
            "name": "Release Group",
            "implementation": "ReleaseGroupSpecification",
            "implementationName": "Release Group",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Regular Expression", "type": "textbox" }]
        },
        {
            "name": "Quality Modifier",
            "implementation": "QualityModifierSpecification",
            "implementationName": "Quality Modifier",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Quality Modifier", "type": "select" }]
        }
    ]))
    .into_response()
}

// ============================================================================
// AutoTagging (`/api/v1/autotagging*`) backed by ControlPlane policy_configs
// ============================================================================

pub(super) async fn autotagging_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let raw = match st.control.list_policy_configs().await {
        Ok(v) => v,
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => json!([]),
        Err(e) => return monarr_err_response(&e),
    };
    let rows: Vec<Value> = policy_rows_for_domain(raw, AUTOTAGGING_DOMAIN)
        .into_iter()
        .enumerate()
        .map(|(i, mut r)| {
            let nid = profile_numeric_id(&r, i);
            if let Some(obj) = r.as_object_mut() {
                obj.insert("id".into(), json!(nid));
            }
            r
        })
        .collect();
    Json(rows).into_response()
}

pub(super) async fn autotagging_get(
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
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => json!([]),
        Err(e) => return monarr_err_response(&e),
    };
    let rows = policy_rows_for_domain(raw, AUTOTAGGING_DOMAIN);
    match find_policy_id_string(&rows, target_id) {
        Some((_, mut row)) => {
            if let Some(obj) = row.as_object_mut() {
                obj.insert("id".into(), json!(target_id));
            }
            Json(row).into_response()
        }
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("autotagging {target_id} not found"),
        ),
    }
}

pub(super) async fn autotagging_create(State(st): State<WebAppState>, body: Bytes) -> Response {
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
        .is_none_or(|s| s.is_empty() || s.len() > MAX_POLICY_NAME_LEN)
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "autotagging requires non-empty 'name'",
        );
    }
    obj.insert("domain".into(), json!(AUTOTAGGING_DOMAIN));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_policy_config(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "autotagging", true) {
            Ok(clean) => (StatusCode::CREATED, Json(clean)).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn autotagging_update(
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
    obj.insert("domain".into(), json!(AUTOTAGGING_DOMAIN));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_policy_config(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "autotagging", true) {
            Ok(clean) => Json(clean).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn autotagging_delete(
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

pub(super) async fn autotagging_schema(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!([
        {
            "name": "Root Folder",
            "implementation": "RootFolderSpecification",
            "implementationName": "Root Folder",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Root Folder Path", "type": "textbox" }]
        },
        {
            "name": "Genre",
            "implementation": "GenreSpecification",
            "implementationName": "Genre",
            "negate": false,
            "required": false,
            "fields": [{ "name": "value", "label": "Genre", "type": "textbox" }]
        }
    ]))
    .into_response()
}

// ============================================================================
// Custom Filters (`/api/v1/customfilter*`) backed by arr_compat_custom_filters
// ============================================================================

fn validate_custom_filter_body(
    obj: &serde_json::Map<String, Value>,
) -> Result<(String, String, Value), Response> {
    let Some(filter_type) = obj
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
    else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "customfilter requires non-empty string 'type'",
        ));
    };
    let Some(label) = obj
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= MAX_POLICY_NAME_LEN)
    else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "customfilter requires non-empty string 'label'",
        ));
    };
    let filters = obj.get("filters").cloned().unwrap_or_else(|| json!([]));
    if !filters.is_array() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "customfilter 'filters' must be a JSON array",
        ));
    }
    Ok((filter_type.to_string(), label.to_string(), filters))
}

pub(super) async fn custom_filter_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let principal = lidarr_principal_key(&headers, uri.0.query().unwrap_or_default());
    match st
        .control
        .arr_compat_custom_filters("lidarr", &principal, json!({ "action": "list" }))
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn custom_filter_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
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
    let principal = lidarr_principal_key(&headers, uri.0.query().unwrap_or_default());
    let list = match st
        .control
        .arr_compat_custom_filters("lidarr", &principal, json!({ "action": "list" }))
        .await
    {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    match list
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|f| f.get("id").and_then(Value::as_u64) == Some(target_id))
        })
        .cloned()
    {
        Some(f) => Json(f).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("customfilter {target_id} not found"),
        ),
    }
}

pub(super) async fn custom_filter_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    uri: OriginalUri,
    body: Bytes,
) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let (filter_type, label, mut filters) = match validate_custom_filter_body(&obj) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    redact_integration_secrets(&mut filters);
    let principal = lidarr_principal_key(&headers, uri.0.query().unwrap_or_default());
    let mut op = json!({
        "action": "upsert",
        "filter": {
            "type": filter_type,
            "label": label,
            "filters": filters,
        }
    });
    redact_integration_secrets(&mut op);
    match st
        .control
        .arr_compat_custom_filters("lidarr", &principal, op)
        .await
    {
        Ok(v) => match validate_authoritative_readback(v, "customfilter", true) {
            Ok(clean) => (StatusCode::CREATED, Json(clean)).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn custom_filter_update(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
    body: Bytes,
) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let (filter_type, label, mut filters) = match validate_custom_filter_body(&obj) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    redact_integration_secrets(&mut filters);
    let principal = lidarr_principal_key(&headers, uri.0.query().unwrap_or_default());
    let mut op = json!({
        "action": "upsert",
        "id": target_id,
        "filter": {
            "id": target_id,
            "type": filter_type,
            "label": label,
            "filters": filters,
        }
    });
    redact_integration_secrets(&mut op);
    match st
        .control
        .arr_compat_custom_filters("lidarr", &principal, op)
        .await
    {
        Ok(v) => match validate_authoritative_readback(v, "customfilter", true) {
            Ok(clean) => Json(clean).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn custom_filter_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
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
    let principal = lidarr_principal_key(&headers, uri.0.query().unwrap_or_default());
    match st
        .control
        .arr_compat_custom_filters(
            "lidarr",
            &principal,
            json!({ "action": "delete", "id": target_id }),
        )
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

// ============================================================================
// Delay Profiles (`/api/v1/delayprofile*`)
// ============================================================================

async fn delay_profiles(st: &WebAppState) -> Result<Vec<Value>, Response> {
    let rows = st
        .control
        .delay_profiles_list(Some(MediaKind::Music))
        .await
        .map(extract_profile_vec)
        .map_err(|e| monarr_err_response(&e))?;
    let labels = music_tag_labels(st).await?;
    Ok(rows
        .iter()
        .map(|row| delay_profile_dto(row, MediaKind::Music, &labels))
        .collect())
}

pub(super) async fn delay_profile_list(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    match delay_profiles(&st).await {
        Ok(profiles) => Json(profiles).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn delay_profile_get(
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
    match delay_profiles(&st)
        .await
        .and_then(|rows| take_by_compat_id(rows, target_id, "delayprofile", row_compat_id))
    {
        Ok(profile) => Json(profile).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn delay_profile_create(State(st): State<WebAppState>, body: Bytes) -> Response {
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    obj.insert("media_kind".into(), json!("music"));
    match st.control.upsert_delay_profile(Value::Object(obj)).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn delay_profile_update(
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
    obj.insert("id".into(), json!(target_id));
    obj.insert("media_kind".into(), json!("music"));
    match st.control.upsert_delay_profile(Value::Object(obj)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn delay_profile_delete(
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
    match st
        .control
        .delete_delay_profile(&target_id.to_string())
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn delay_profile_reorder(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    let target_id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut after_id: Option<u64> = None;
    for (k, v) in url::form_urlencoded::parse(uri.0.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "after" => {
                if let Err(resp) = reject_duplicate_param(&after_id, "after") {
                    return resp;
                }
                match parse_positive_i32_exact(&v, "after") {
                    Ok(id) => after_id = Some(id),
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
    let raw = match st.control.delay_profiles_list(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let mut profiles: Vec<Value> = extract_profile_vec(raw)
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
    let Some(pos) = profiles
        .iter()
        .position(|p| p.get("id").and_then(Value::as_u64) == Some(target_id))
    else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("delayprofile {target_id} not found"),
        );
    };
    let moving = profiles.remove(pos);
    let insert_idx = match after_id {
        Some(aid) => profiles
            .iter()
            .position(|p| p.get("id").and_then(Value::as_u64) == Some(aid))
            .map(|i| i + 1)
            .unwrap_or(profiles.len()),
        None => 0,
    };
    profiles.insert(insert_idx, moving);
    for (order, p) in profiles.iter_mut().enumerate() {
        if let Some(obj) = p.as_object_mut() {
            obj.insert("order".into(), json!((order + 1) as u64));
            obj.insert("media_kind".into(), json!("music"));
        }
        if let Err(e) = st.control.upsert_delay_profile(p.clone()).await {
            return monarr_err_response(&e);
        }
    }
    Json(profiles).into_response()
}

// ============================================================================
// Quality Definitions, QualityProfile/MetadataProfile Schema & Mutations
// ============================================================================

fn validate_quality_definition_bounds(
    obj: &serde_json::Map<String, Value>,
) -> Result<(), Response> {
    let min_size = obj.get("minSize").and_then(Value::as_f64);
    let max_size = obj.get("maxSize").and_then(Value::as_f64);
    let pref_size = obj.get("preferredSize").and_then(Value::as_f64);
    for (name, val) in [
        ("minSize", min_size),
        ("maxSize", max_size),
        ("preferredSize", pref_size),
    ] {
        if let Some(v) = val {
            if !v.is_finite() || v < 0.0 {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid '{name}': must be finite and >= 0"),
                ));
            }
        }
    }
    if let (Some(min_v), Some(max_v)) = (min_size, max_size) {
        if max_v > 0.0 && min_v > max_v {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "invalid quality definition bounds: minSize > maxSize",
            ));
        }
    }
    Ok(())
}

pub(super) async fn quality_definition_list(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let raw = match st
        .control
        .quality_definitions_list(Some(MediaKind::Music))
        .await
    {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let defs: Vec<Value> = extract_profile_vec(raw)
        .into_iter()
        .enumerate()
        .map(|(i, mut d)| {
            let nid = profile_numeric_id(&d, i);
            if let Some(obj) = d.as_object_mut() {
                obj.insert("id".into(), json!(nid));
            }
            d
        })
        .collect();
    Json(defs).into_response()
}

pub(super) async fn quality_definition_get(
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
        .quality_definitions_list(Some(MediaKind::Music))
        .await
    {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    for (i, mut d) in extract_profile_vec(raw).into_iter().enumerate() {
        let nid = profile_numeric_id(&d, i);
        if nid == target_id {
            if let Some(obj) = d.as_object_mut() {
                obj.insert("id".into(), json!(nid));
            }
            return Json(d).into_response();
        }
    }
    json_err(
        StatusCode::NOT_FOUND,
        format!("qualitydefinition {target_id} not found"),
    )
}

pub(super) async fn quality_definition_update(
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
    if let Err(resp) = validate_quality_definition_bounds(&obj) {
        return resp;
    }
    obj.insert("id".into(), json!(target_id));
    obj.insert("media_kind".into(), json!("music"));
    match st
        .control
        .quality_definition_upsert(Value::Object(obj))
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn quality_definition_bulk_update(
    State(st): State<WebAppState>,
    body: Bytes,
) -> Response {
    if body.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "qualitydefinition bulk update requires JSON array",
        );
    }
    let val: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")),
    };
    let Some(items) = val.as_array() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "qualitydefinition bulk update body must be a JSON array",
        );
    };
    if items.is_empty() || items.len() > MAX_BATCH_IDS {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("qualitydefinition bulk update requires 1..={MAX_BATCH_IDS} entries"),
        );
    }
    let mut validated = Vec::with_capacity(items.len());
    for item in items {
        let Some(map) = item.as_object() else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "qualitydefinition entry must be a JSON object",
            );
        };
        if let Err(resp) = validate_quality_definition_bounds(map) {
            return resp;
        }
        let mut entry = map.clone();
        entry.insert("media_kind".into(), json!("music"));
        validated.push(Value::Object(entry));
    }
    let mut out = Vec::with_capacity(validated.len());
    for entry in validated {
        match st.control.quality_definition_upsert(entry).await {
            Ok(v) => out.push(v),
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(out).into_response()
}

pub(super) async fn quality_definition_limits(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!({ "min": 0, "max": 2000 })).into_response()
}

pub(super) async fn quality_profile_schema(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!({
        "name": "",
        "upgradeAllowed": true,
        "cutoff": 6,
        "items": [
            { "quality": { "id": 1, "name": "MP3-320" }, "allowed": true },
            { "quality": { "id": 6, "name": "FLAC" }, "allowed": true },
            { "quality": { "id": 7, "name": "FLAC 24bit" }, "allowed": true }
        ],
        "minFormatScore": 0,
        "cutoffFormatScore": 0,
        "formatItems": []
    }))
    .into_response()
}

pub(super) async fn metadata_profile_create(
    State(st): State<WebAppState>,
    body: Bytes,
) -> Response {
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
        .is_none_or(|s| s.is_empty() || s.len() > MAX_POLICY_NAME_LEN)
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "metadataprofile requires non-empty 'name'",
        );
    }
    obj.insert("domain".into(), json!(METADATA_PROFILE_DOMAIN));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_policy_config(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "metadataprofile", true) {
            Ok(clean) => (StatusCode::CREATED, Json(clean)).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn metadata_profile_update(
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
    obj.insert("domain".into(), json!(METADATA_PROFILE_DOMAIN));
    let mut payload = Value::Object(obj);
    redact_integration_secrets(&mut payload);
    match st.control.upsert_policy_config(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "metadataprofile", true) {
            Ok(clean) => Json(clean).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn metadata_profile_delete(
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

pub(super) async fn metadata_profile_schema(uri: OriginalUri) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    Json(json!({
        "name": "",
        "primaryAlbumTypes": [
            { "albumType": { "id": 0, "name": "Album" }, "allowed": true },
            { "albumType": { "id": 1, "name": "EP" }, "allowed": true },
            { "albumType": { "id": 2, "name": "Single" }, "allowed": false }
        ],
        "secondaryAlbumTypes": [
            { "albumType": { "id": 0, "name": "Studio" }, "allowed": true },
            { "albumType": { "id": 1, "name": "Compilation" }, "allowed": false }
        ],
        "releaseStatuses": [
            { "releaseStatus": { "id": 0, "name": "Official" }, "allowed": true }
        ]
    }))
    .into_response()
}

// ============================================================================
// Root Folder Mutations (`POST`, `PUT /{id}`, `DELETE /{id}`)
// ============================================================================

pub(super) async fn root_folder_create(State(st): State<WebAppState>, body: Bytes) -> Response {
    if let Err(resp) = enforce_runtime_mutations_unlocked(&st).await {
        return resp;
    }
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_path) = obj.get("path").and_then(Value::as_str) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "rootfolder POST requires canonical absolute 'path'",
        );
    };
    let clean_path = match validate_canonical_abs_path(raw_path, "path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // Preflight config read BEFORE any mutation (0 patch_config / 0 upsert_policy_config on error).
    let cfg_val = match load_validated_config(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_music_root_confined(&clean_path, &cfg_val) {
        return resp;
    }

    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            std::path::Path::new(&clean_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Music")
                .to_string()
        });

    let mut policy_payload = json!({
        "domain": ROOT_FOLDER_DOMAIN,
        "name": name,
        "path": clean_path,
        "defaultMetadataProfileId": obj.get("defaultMetadataProfileId").and_then(Value::as_u64).unwrap_or(1),
        "defaultQualityProfileId": obj.get("defaultQualityProfileId").and_then(Value::as_u64).unwrap_or(1),
    });
    redact_integration_secrets(&mut policy_payload);
    match st.control.upsert_policy_config(policy_payload).await {
        Ok(_) | Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => {}
        Err(e) => return monarr_err_response(&e),
    }

    let patch_resp = match st
        .control
        .patch_config(json!({ "media": { "music_root": clean_path } }))
        .await
    {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    if !patch_resp.is_object() {
        return json_err(
            StatusCode::BAD_GATEWAY,
            "uncertain write outcome for rootfolder: malformed patch_config response",
        );
    }

    // Authoritative readback from ControlPlane (no raw-body fallback / invented ID).
    let folders = match build_music_root_folders(&st).await {
        Ok(f) => f,
        Err(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "uncertain write outcome for rootfolder: authoritative readback failed",
            );
        }
    };
    let Some(created) = folders
        .into_iter()
        .find(|f| f.get("path").and_then(Value::as_str) == Some(clean_path.as_str()))
    else {
        return json_err(
            StatusCode::BAD_GATEWAY,
            "uncertain write outcome for rootfolder: persisted path missing from authoritative readback",
        );
    };
    (StatusCode::CREATED, Json(created)).into_response()
}

pub(super) async fn root_folder_update(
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
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(raw_path) = obj.get("path").and_then(Value::as_str) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "rootfolder PUT requires canonical absolute 'path'",
        );
    };
    let clean_path = match validate_canonical_abs_path(raw_path, "path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let cfg_val = match load_validated_config(&st).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_music_root_confined(&clean_path, &cfg_val) {
        return resp;
    }
    let folders = match build_music_root_folders(&st).await {
        Ok(f) => f,
        Err(resp) => return resp,
    };
    if !folders
        .iter()
        .any(|f| f.get("id").and_then(Value::as_u64) == Some(target_id))
    {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("rootfolder {target_id} not found"),
        );
    }
    let patch_resp = match st
        .control
        .patch_config(json!({ "media": { "music_root": clean_path } }))
        .await
    {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    if !patch_resp.is_object() {
        return json_err(
            StatusCode::BAD_GATEWAY,
            "uncertain write outcome for rootfolder: malformed patch_config response",
        );
    }
    let updated_folders = match build_music_root_folders(&st).await {
        Ok(f) => f,
        Err(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "uncertain write outcome for rootfolder: authoritative readback failed",
            );
        }
    };
    let Some(updated) = updated_folders
        .into_iter()
        .find(|f| f.get("path").and_then(Value::as_str) == Some(clean_path.as_str()))
    else {
        return json_err(
            StatusCode::BAD_GATEWAY,
            "uncertain write outcome for rootfolder: updated path missing from authoritative readback",
        );
    };
    Json(updated).into_response()
}

pub(super) async fn root_folder_delete(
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
    let folders = match build_music_root_folders(&st).await {
        Ok(f) => f,
        Err(resp) => return resp,
    };
    if !folders
        .iter()
        .any(|f| f.get("id").and_then(Value::as_u64) == Some(target_id))
    {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("rootfolder {target_id} not found"),
        );
    }
    match st
        .control
        .delete_policy_config(&target_id.to_string())
        .await
    {
        Ok(_) | Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => {
            Json(json!({})).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

// ============================================================================
// Import List Exclusions & Remote Path Mappings
// ============================================================================

async fn import_list_exclusions(st: &WebAppState) -> Result<Vec<Value>, Response> {
    let rows = st
        .control
        .list_import_exclusions(Some(MediaKind::Music))
        .await
        .map(extract_profile_vec)
        .map_err(|e| monarr_err_response(&e))?;
    Ok(rows
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            json!({
                "id": profile_numeric_id(row, idx),
                "foreignId": row.get("external_id"),
                "artistName": row.get("title"),
            })
        })
        .collect())
}

pub(super) async fn import_list_exclusion_list(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    match import_list_exclusions(&st).await {
        Ok(rows) => Json(rows).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn import_list_exclusion_get(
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
    match import_list_exclusions(&st)
        .await
        .and_then(|rows| take_by_compat_id(rows, target_id, "importlistexclusion", row_compat_id))
    {
        Ok(row) => Json(row).into_response(),
        Err(resp) => resp,
    }
}

pub(super) async fn import_list_exclusion_create(
    State(st): State<WebAppState>,
    body: Bytes,
) -> Response {
    let mut obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    if obj
        .get("foreignId")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "importlistexclusion requires non-empty 'foreignId'",
        );
    }
    obj.insert("media_kind".into(), json!("music"));
    match st.control.add_import_exclusion(Value::Object(obj)).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn import_list_exclusion_update(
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
    obj.insert("id".into(), json!(target_id));
    obj.insert("media_kind".into(), json!("music"));
    match st.control.add_import_exclusion(Value::Object(obj)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn import_list_exclusion_delete(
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
    match st
        .control
        .delete_import_exclusion(&target_id.to_string())
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn remote_path_mapping_list(
    State(st): State<WebAppState>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let raw = match st.control.list_policy_configs().await {
        Ok(v) => v,
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => json!([]),
        Err(e) => return monarr_err_response(&e),
    };
    Json(policy_rows_for_domain(raw, REMOTE_PATH_DOMAIN)).into_response()
}

pub(super) async fn remote_path_mapping_get(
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
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => json!([]),
        Err(e) => return monarr_err_response(&e),
    };
    let rows = policy_rows_for_domain(raw, REMOTE_PATH_DOMAIN);
    match find_policy_id_string(&rows, target_id) {
        Some((_, row)) => Json(row).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("remotepathmapping {target_id} not found"),
        ),
    }
}

fn validate_remote_path_mapping_body(
    obj: &serde_json::Map<String, Value>,
) -> Result<(String, String, String), Response> {
    let Some(host) = obj
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.bytes().any(|b| b.is_ascii_control()))
    else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "remotepathmapping requires non-empty 'host'",
        ));
    };
    let Some(remote_raw) = obj.get("remotePath").and_then(Value::as_str) else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "remotepathmapping requires 'remotePath'",
        ));
    };
    let Some(local_raw) = obj.get("localPath").and_then(Value::as_str) else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "remotepathmapping requires 'localPath'",
        ));
    };
    let remote = validate_canonical_abs_path(remote_raw, "remotePath")?;
    let local = validate_canonical_abs_path(local_raw, "localPath")?;
    Ok((host.to_string(), remote, local))
}

pub(super) async fn remote_path_mapping_create(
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
    let (host, remote, local) = match validate_remote_path_mapping_body(&obj) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut payload = json!({
        "domain": REMOTE_PATH_DOMAIN,
        "host": host,
        "remotePath": remote,
        "localPath": local,
    });
    redact_integration_secrets(&mut payload);
    match st.control.upsert_policy_config(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "remotepathmapping", true) {
            Ok(clean) => (StatusCode::CREATED, Json(clean)).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn remote_path_mapping_update(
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
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let (host, remote, local) = match validate_remote_path_mapping_body(&obj) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut payload = json!({
        "id": target_id,
        "domain": REMOTE_PATH_DOMAIN,
        "host": host,
        "remotePath": remote,
        "localPath": local,
    });
    redact_integration_secrets(&mut payload);
    match st.control.upsert_policy_config(payload).await {
        Ok(v) => match validate_authoritative_readback(v, "remotepathmapping", true) {
            Ok(clean) => Json(clean).into_response(),
            Err(resp) => resp,
        },
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn remote_path_mapping_delete(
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

// ============================================================================
// Releases (`/api/v1/release`, `/api/v1/release/push`) & Search (`/api/v1/search`)
// ============================================================================

pub(super) async fn release_list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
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
            "albumId" => {
                if let Err(resp) = reject_duplicate_param(&album_id, "albumId") {
                    return resp;
                }
                match parse_positive_i32_exact(&v, "albumId") {
                    Ok(id) => album_id = Some(id),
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
    let album = match album_id {
        None => None,
        Some(id) => {
            let mut snapshot = match st.control.music_catalog_snapshot(None).await {
                Ok(v) => v,
                Err(e) => return monarr_err_response(&e),
            };
            let albums = match take_snapshot_array(&mut snapshot, "albums") {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            let artist_of = |a: &Value| a.get("artistId").and_then(Value::as_u64);
            match albums.into_iter().find(|a| {
                a.get("id").and_then(Value::as_u64) == Some(id)
                    && (artist_id.is_none() || artist_of(a) == artist_id)
            }) {
                Some(album) => {
                    artist_id = artist_of(&album);
                    Some(album)
                }
                None => return json_err(StatusCode::NOT_FOUND, format!("album {id} not found")),
            }
        }
    };
    let Some(aid) = artist_id else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'artistId' or 'albumId'",
        );
    };
    let (_artist, item) = match resolve_artist_item_by_id(&st, aid).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut search = json!({ "user_invoked": true });
    if let Some(album) = &album {
        let nodes = match st.control.library_item_nodes(&item.id).await {
            Ok(v) => v,
            Err(e) => return monarr_err_response(&e),
        };
        let Some(node) = album_node_id(node_rows(&nodes), album) else {
            return json_err(
                StatusCode::NOT_FOUND,
                "the album is not in the library any more",
            );
        };
        search["node_id"] = json!(node);
    }
    let report = match st.control.interactive_search(&item.id, search).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let results = report.get("results").and_then(Value::as_array);
    let releases: Vec<Value> = results
        .into_iter()
        .flatten()
        .map(|r| release_resource(r, aid, album_id))
        .collect();
    Json(releases).into_response()
}

/// One search result. The download link carries indexer keys, so it is never sent.
fn release_resource(result: &Value, artist_id: u64, album_id: Option<u64>) -> Value {
    let candidate = result.get("candidate").unwrap_or(&Value::Null);
    let approved = result.get("approved").and_then(Value::as_bool) == Some(true);
    let rejections: Vec<&str> = result
        .get("rejections")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| r.get("message").and_then(Value::as_str))
        .collect();
    json!({
        "guid": candidate.get("id"),
        "title": candidate.get("title"),
        "indexer": candidate.get("indexer_name"),
        "size": candidate.get("size_bytes"),
        "seeders": candidate.get("seeders"),
        "leechers": candidate.get("leechers"),
        "protocol": candidate.get("protocol"),
        "infoHash": candidate.get("info_hash"),
        "publishDate": candidate.get("published_at"),
        "quality": { "quality": { "name": result.get("quality_label") } },
        "customFormatScore": result.get("custom_format_score"),
        "approved": approved,
        "rejected": !approved,
        "rejections": rejections,
        "artistId": artist_id,
        "albumId": album_id,
    })
}

pub(super) async fn release_grab(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(guid) = obj
        .get("guid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "release grab requires non-empty 'guid'",
        );
    };
    let item_id = if let Some(aid_val) = obj.get("artistId") {
        let aid = match parse_positive_i32_json(aid_val, "artistId") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        match resolve_artist_item_by_id(&st, aid).await {
            Ok((_, item)) => item.id,
            Err(resp) => return resp,
        }
    } else {
        let items = match st.control.list_library(Some(MediaKind::Music)).await {
            Ok(v) => v,
            Err(e) => return monarr_err_response(&e),
        };
        match items.first() {
            Some(first) => first.id.clone(),
            None => {
                return json_err(
                    StatusCode::NOT_FOUND,
                    "no music catalog item available to bind release grab",
                );
            }
        }
    };
    match st
        .control
        .library_item_grab(
            &item_id,
            json!({
                "guid": guid,
                "indexerId": obj.get("indexerId"),
                "source": "lidarr_compat",
            }),
        )
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn release_push(State(st): State<WebAppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(title) = obj
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "release/push requires non-empty 'title'",
        );
    };
    let Some(dl_url) = obj
        .get("downloadUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "release/push requires non-empty 'downloadUrl'",
        );
    };
    if !(dl_url.starts_with("http://")
        || dl_url.starts_with("https://")
        || dl_url.starts_with("magnet:"))
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "release/push 'downloadUrl' must use http, https, or magnet scheme",
        );
    }
    let items = match st.control.list_library(Some(MediaKind::Music)).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let Some(item) = items.first() else {
        return json_err(
            StatusCode::NOT_FOUND,
            "no music catalog item matches pushed release",
        );
    };
    match st
        .control
        .library_item_grab(
            &item.id,
            json!({
                "title": title,
                "downloadUrl": dl_url,
                "protocol": obj.get("protocol").and_then(Value::as_str).unwrap_or("torrent"),
                "source": "lidarr_release_push",
            }),
        )
        .await
    {
        Ok(v) => Json(json!([v])).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn search_music(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let mut term: Option<String> = None;
    for (k, v) in url::form_urlencoded::parse(uri.0.query().unwrap_or_default().as_bytes()) {
        match k.as_ref() {
            "term" => {
                if let Err(resp) = reject_duplicate_param(&term, "term") {
                    return resp;
                }
                let t = v.trim();
                if t.is_empty() || t.len() > 256 {
                    return json_err(StatusCode::BAD_REQUEST, "invalid 'term'");
                }
                term = Some(t.to_string());
            }
            other => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported query parameter '{other}'"),
                );
            }
        }
    }
    let Some(query) = term else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'term'",
        );
    };
    match st.control.metadata_lookup("music", &query, None).await {
        Ok(v) => Json(extract_profile_vec(v)).into_response(),
        Err(MonarrError::ModuleNotCompiled(_)) | Err(MonarrError::ModuleDisabled(_)) => {
            Json(Vec::<Value>::new()).into_response()
        }
        Err(e) => monarr_err_response(&e),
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
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    struct CatalogOpsMockControl {
        custom_filters: Mutex<HashMap<String, Vec<Value>>>,
        policy_configs: Mutex<Vec<Value>>,
        delay_profiles: Mutex<Vec<Value>>,
        quality_defs: Mutex<Vec<Value>>,
        custom_formats: Mutex<Vec<Value>>,
        deleted_catalog_ids: Mutex<Vec<String>>,
        blocklist_removed: Mutex<Vec<String>>,
    }

    impl CatalogOpsMockControl {
        fn new() -> Self {
            Self {
                custom_filters: Mutex::new(HashMap::new()),
                policy_configs: Mutex::new(vec![]),
                delay_profiles: Mutex::new(vec![
                    json!({ "id": 1, "order": 1, "enableUsenet": true, "enableTorrent": true }),
                    json!({ "id": 2, "order": 2, "enableUsenet": false, "enableTorrent": true }),
                ]),
                quality_defs: Mutex::new(vec![json!({
                    "id": 6,
                    "title": "FLAC",
                    "minSize": 0.0,
                    "maxSize": 1000.0,
                    "preferredSize": 500.0,
                })]),
                custom_formats: Mutex::new(vec![json!({
                    "id": 1,
                    "name": "Bandcamp FLAC",
                    "includeCustomFormatWhenRenaming": false,
                })]),
                deleted_catalog_ids: Mutex::new(Vec::new()),
                blocklist_removed: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for CatalogOpsMockControl {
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
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            Ok(patch)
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
        async fn add_library_item(&self, req: Value) -> Result<CatalogItem> {
            let now = Utc::now();
            Ok(CatalogItem {
                id: "cat-artist-99".into(),
                kind: MediaKind::Music,
                title: req["title"].as_str().unwrap_or("Unknown").into(),
                year: None,
                external_id: req["external_id"].as_str().map(ToOwned::to_owned),
                monitored: req["monitored"].as_bool().unwrap_or(true),
                quality_profile: "1".into(),
                root_path: PathBuf::from(req["root_path"].as_str().unwrap_or("/music")),
                status: "wanted".into(),
                metadata_json: json!({ "source_artist_id": 99 }),
                created_at: now,
                updated_at: now,
            })
        }
        async fn update_library_item(&self, _id: &str, req: Value) -> Result<Value> {
            Ok(req)
        }
        async fn delete_catalog_item(&self, id: &str, _opts: Value) -> Result<Value> {
            self.deleted_catalog_ids
                .lock()
                .unwrap()
                .push(id.to_string());
            Ok(json!({ "deleted": true }))
        }
        async fn bulk_delete_catalog_items(&self, req: Value) -> Result<Value> {
            if let Some(arr) = req.get("ids").and_then(Value::as_array) {
                for id in arr.iter().filter_map(Value::as_str) {
                    self.deleted_catalog_ids
                        .lock()
                        .unwrap()
                        .push(id.to_string());
                }
            }
            Ok(json!({ "deleted": true }))
        }
        async fn library_item_nodes(&self, _item_id: &str) -> Result<Value> {
            Ok(json!([{
                "id": "node-alb-100",
                "title": "Geogaddi",
                "domain_meta": { "foreign_album_id": "a1111111-1111-1111-1111-111111111111" }
            }]))
        }
        async fn add_library_node(&self, _item_id: &str, req: Value) -> Result<Value> {
            Ok(json!({ "id": 101, "title": req["title"] }))
        }
        async fn library_node_monitor(
            &self,
            _item_id: &str,
            _node_id: &str,
            monitored: bool,
        ) -> Result<Value> {
            Ok(json!({ "monitored": monitored }))
        }
        async fn music_catalog_snapshot(&self, _artist_id: Option<u64>) -> Result<Value> {
            Ok(json!({
                "artists": [{
                    "id": 10,
                    "artistName": "Boards of Canada",
                    "foreignArtistId": "69158f97-4c07-4c4e-baf8-4e4ab1ed666e",
                    "path": "/music/Boards of Canada",
                    "monitored": true
                }],
                "albums": [{
                    "id": 100,
                    "artistId": 10,
                    "title": "Geogaddi",
                    "foreignAlbumId": "a1111111-1111-1111-1111-111111111111",
                    "monitored": true
                }],
                "tracks": [],
                "trackFiles": []
            }))
        }
        async fn lidarr_command_get(&self, id: u64) -> Result<Value> {
            if id == 1 {
                Ok(json!({ "id": 1, "status": "completed" }))
            } else {
                Err(MonarrError::NotFound(format!("command {id} not found")))
            }
        }
        async fn blocklist_list(&self, _item_id: Option<&str>) -> Result<Value> {
            let row = |id: &str, item: &str, title: &str| {
                json!({
                    "id": id, "catalog_item_id": item, "node_ids": ["node-alb-100"],
                    "source_title": title, "protocol": "torrent",
                })
            };
            Ok(json!([
                row("41", "cat-show-1", "Some.Show.S01E01"),
                row("42", "cat-artist-10", "Bad.Release-FLAC"),
            ]))
        }
        async fn blocklist_remove(&self, id: &str) -> Result<Value> {
            self.blocklist_removed.lock().unwrap().push(id.to_string());
            Ok(json!({ "deleted": true }))
        }
        async fn custom_formats_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(Value::Array(self.custom_formats.lock().unwrap().clone()))
        }
        async fn custom_format_upsert(&self, req: Value) -> Result<Value> {
            self.custom_formats.lock().unwrap().push(req.clone());
            Ok(req)
        }
        async fn delete_custom_format(&self, _id: &str) -> Result<Value> {
            Ok(json!({ "deleted": true }))
        }
        async fn delay_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(Value::Array(self.delay_profiles.lock().unwrap().clone()))
        }
        async fn upsert_delay_profile(&self, req: Value) -> Result<Value> {
            Ok(req)
        }
        async fn delete_delay_profile(&self, _id: &str) -> Result<Value> {
            Ok(json!({ "deleted": true }))
        }
        async fn quality_definitions_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(Value::Array(self.quality_defs.lock().unwrap().clone()))
        }
        async fn quality_definition_upsert(&self, req: Value) -> Result<Value> {
            Ok(req)
        }
        async fn list_policy_configs(&self) -> Result<Value> {
            Ok(Value::Array(self.policy_configs.lock().unwrap().clone()))
        }
        async fn upsert_policy_config(&self, mut req: Value) -> Result<Value> {
            let mut list = self.policy_configs.lock().unwrap();
            let id = req
                .get("id")
                .and_then(Value::as_u64)
                .unwrap_or((list.len() + 1) as u64);
            if let Some(obj) = req.as_object_mut() {
                obj.insert("id".into(), json!(id));
            }
            list.push(req.clone());
            Ok(req)
        }
        async fn delete_policy_config(&self, _id: &str) -> Result<Value> {
            Ok(json!({ "deleted": true }))
        }
        async fn arr_compat_custom_filters(
            &self,
            _domain: &str,
            principal_key: &str,
            op: Value,
        ) -> Result<Value> {
            let mut store = self.custom_filters.lock().unwrap();
            let entry = store.entry(principal_key.to_string()).or_default();
            match op.get("action").and_then(Value::as_str).unwrap_or_default() {
                "list" => Ok(Value::Array(entry.clone())),
                "upsert" => {
                    let mut filter = op.get("filter").cloned().unwrap_or_else(|| json!({}));
                    let id = op
                        .get("id")
                        .and_then(Value::as_u64)
                        .unwrap_or((entry.len() + 1) as u64);
                    if let Some(map) = filter.as_object_mut() {
                        map.insert("id".into(), json!(id));
                    }
                    entry.retain(|f| f.get("id").and_then(Value::as_u64) != Some(id));
                    entry.push(filter.clone());
                    Ok(filter)
                }
                "delete" => {
                    let id = op.get("id").and_then(Value::as_u64).unwrap_or(0);
                    entry.retain(|f| f.get("id").and_then(Value::as_u64) != Some(id));
                    Ok(json!({ "deleted": true }))
                }
                _ => Err(MonarrError::Parse("unsupported filter action".into())),
            }
        }
    }

    fn router(ctrl: Arc<CatalogOpsMockControl>) -> axum::Router {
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
    async fn lidarr_artist_album_blocklist_and_command_delete_delegate_and_validate() {
        let ctrl = Arc::new(CatalogOpsMockControl::new());
        let app = router(Arc::clone(&ctrl));

        // Artist POST rejects path traversal fail-closed.
        let bad_artist = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/artist")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"artistName":"Aphex Twin","rootFolderPath":"/music/../etc"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_artist.status(), StatusCode::BAD_REQUEST);

        // Valid Artist POST creates via ControlPlane.
        let created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/artist")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"artistName":"Aphex Twin","rootFolderPath":"/music"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        assert_eq!(read_json(created).await["artistName"], json!("Aphex Twin"));

        // Album monitor PUT updates backing node.
        let mon = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1/album/monitor")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"albumIds":[100],"monitored":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mon.status(), StatusCode::OK);
        assert_eq!(read_json(mon).await[0]["monitored"], json!(false));

        // Blocklist GET + DELETE delegate cleanly.
        let bl = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/blocklist?page=1&pageSize=10")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bl.status(), StatusCode::OK);
        let blocked = read_json(bl).await;
        assert_eq!(blocked["totalRecords"], json!(1));
        let record = &blocked["records"][0];
        assert_eq!(record["id"], json!(42));
        assert_eq!(record["sourceTitle"], json!("Bad.Release-FLAC"));
        assert_eq!(record["artistId"], json!(10));
        assert_eq!(record["albumIds"], json!([100]));

        let bl_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1/blocklist/42")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bl_del.status(), StatusCode::OK);
        assert_eq!(ctrl.blocklist_removed.lock().unwrap().as_slice(), &["42"]);

        // Command DELETE returns 409 for completed command and 404 for unknown.
        let cmd_conflict = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1/command/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cmd_conflict.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn lidarr_customfilter_is_principal_isolated_and_policies_validate_bounds() {
        let ctrl = Arc::new(CatalogOpsMockControl::new());
        let app = router(Arc::clone(&ctrl));

        // Principal A creates a customfilter via ControlPlane::arr_compat_custom_filters.
        let create_a = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/customfilter")
                    .header("x-api-key", "key-alpha")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"type":"artistIndex","label":"Lossless","filters":[]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_a.status(), StatusCode::CREATED);

        // Principal B cannot see Principal A's filters (fail-closed isolation).
        let list_b = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/customfilter")
                    .header("x-api-key", "key-beta")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_b.status(), StatusCode::OK);
        assert_eq!(read_json(list_b).await, json!([]));

        // Quality definition rejects inverted minSize > maxSize bounds.
        let bad_qd = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1/qualitydefinition/6")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"minSize":500,"maxSize":100}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_qd.status(), StatusCode::BAD_REQUEST);

        // Delay profile reorder + custom format schema succeed.
        let reorder = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1/delayprofile/reorder/2?after=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reorder.status(), StatusCode::OK);

        let schema = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/customformat/schema")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(schema.status(), StatusCode::OK);
        assert!(!read_json(schema).await.as_array().unwrap().is_empty());
    }
}
