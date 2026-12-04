use crate::client::{
    PlexClient, PlexCollectionInfo, PlexMetadataUpdate, PlexPlaylistInfo,
};
use monarr_core::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexCollectionSyncRequest {
    pub section_key: String,
    /// `1` for movies, `2` for TV shows.
    pub plex_type: u8,
    pub collection_name: String,
    pub desired_rating_keys: Vec<String>,
    /// `"sync"` (add missing + remove stale) or `"append"` (add missing only).
    pub sync_mode: String,
    pub minimum_items: usize,
    pub delete_if_empty: bool,
    pub summary: Option<String>,
    pub sort_title: Option<String>,
    pub collection_mode: Option<i32>,
    pub collection_sort: Option<i32>,
    pub labels: Vec<String>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlexCollectionSyncOutcome {
    pub collection_name: String,
    pub collection_rating_key: Option<String>,
    pub created: bool,
    pub deleted: bool,
    pub to_add: Vec<String>,
    pub to_remove: Vec<String>,
    pub unchanged: Vec<String>,
    pub labels_synced: bool,
    pub metadata_updated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexPlaylistSyncRequest {
    pub title: String,
    /// `"video"` or `"audio"`.
    pub playlist_type: String,
    pub desired_rating_keys: Vec<String>,
    /// `"sync"` or `"append"`.
    pub sync_mode: String,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlexPlaylistSyncOutcome {
    pub title: String,
    pub playlist_rating_key: Option<String>,
    pub created: bool,
    pub to_add: Vec<String>,
    pub cleared_and_rebuilt: bool,
    pub unchanged: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PlexLibraryOperation {
    MassCriticRatingUpdate { rating: f64 },
    MassAudienceRatingUpdate { rating: f64 },
    MassGenreUpdate { genres: Vec<String> },
    MassContentRatingUpdate { content_rating: String },
    SplitDuplicates,
}

/// Non-destructive Plex collection, playlist, label, metadata, and artwork synchronizer.
pub struct PlexCollectionSyncer<'a> {
    client: &'a PlexClient,
}

impl<'a> PlexCollectionSyncer<'a> {
    pub fn new(client: &'a PlexClient) -> Self {
        Self { client }
    }

    pub async fn sync_collection(
        &self,
        req: &PlexCollectionSyncRequest,
        existing_collections: Option<&[PlexCollectionInfo]>,
        cached_machine_id: Option<&str>,
    ) -> Result<PlexCollectionSyncOutcome> {
        let fetched;
        let collections = match existing_collections {
            Some(cols) => cols,
            None => {
                fetched = self.client.list_collections(&req.section_key).await?;
                &fetched
            }
        };

        let target_norm = req.collection_name.trim().to_ascii_lowercase();
        let existing = collections
            .iter()
            .find(|c| c.title.trim().to_ascii_lowercase() == target_norm);

        let desired_set: HashSet<&str> = req
            .desired_rating_keys
            .iter()
            .map(String::as_str)
            .collect();
        let min_items = req.minimum_items.max(1);

        let mut outcome = PlexCollectionSyncOutcome {
            collection_name: req.collection_name.clone(),
            collection_rating_key: existing.map(|c| c.rating_key.clone()),
            ..Default::default()
        };

        if let Some(col) = existing {
            let live_members = self.client.collection_items(&col.rating_key).await?;
            let live_set: HashSet<&str> = live_members.iter().map(String::as_str).collect();

            for rk in &req.desired_rating_keys {
                if live_set.contains(rk.as_str()) {
                    if !outcome.unchanged.contains(rk) {
                        outcome.unchanged.push(rk.clone());
                    }
                } else if !outcome.to_add.contains(rk) {
                    outcome.to_add.push(rk.clone());
                }
            }

            let is_sync_mode = !req.sync_mode.eq_ignore_ascii_case("append");
            if is_sync_mode {
                for rk in &live_members {
                    if !desired_set.contains(rk.as_str()) && !outcome.to_remove.contains(rk) {
                        outcome.to_remove.push(rk.clone());
                    }
                }
            }

            if req.dry_run {
                return Ok(outcome);
            }

            if req.desired_rating_keys.is_empty() && req.delete_if_empty {
                self.client.delete_collection(&col.rating_key).await?;
                outcome.deleted = true;
                return Ok(outcome);
            }

            if !outcome.to_add.is_empty() {
                let mid = match cached_machine_id {
                    Some(m) => m.to_string(),
                    None => self.client.identity().await?.machine_identifier,
                };
                self.client
                    .add_items_to_collection(&mid, &col.rating_key, &outcome.to_add)
                    .await?;
            }

            for rk in &outcome.to_remove {
                self.client
                    .remove_item_from_collection(&col.rating_key, rk)
                    .await?;
            }

            if req.summary.is_some()
                || req.sort_title.is_some()
                || req.collection_mode.is_some()
                || req.collection_sort.is_some()
            {
                self.client
                    .update_collection_metadata(
                        &col.rating_key,
                        req.summary.as_deref(),
                        req.sort_title.as_deref(),
                        req.collection_mode,
                        req.collection_sort,
                    )
                    .await?;
                outcome.metadata_updated = true;
            }

            if !req.labels.is_empty() {
                self.client
                    .sync_collection_labels(&req.section_key, &col.rating_key, &req.labels)
                    .await?;
                outcome.labels_synced = true;
            }

            return Ok(outcome);
        }

        // Collection does not exist yet in Plex.
        if req.desired_rating_keys.len() < min_items {
            return Ok(outcome);
        }
        outcome.to_add = req.desired_rating_keys.clone();
        if req.dry_run {
            return Ok(outcome);
        }

        let mid = match cached_machine_id {
            Some(m) => m.to_string(),
            None => self.client.identity().await?.machine_identifier,
        };
        let created = self
            .client
            .create_collection(
                &mid,
                &req.section_key,
                req.plex_type,
                &req.collection_name,
                &req.desired_rating_keys,
            )
            .await?;
        outcome.created = true;
        outcome.collection_rating_key = Some(created.rating_key.clone());

        if req.summary.is_some()
            || req.sort_title.is_some()
            || req.collection_mode.is_some()
            || req.collection_sort.is_some()
        {
            self.client
                .update_collection_metadata(
                    &created.rating_key,
                    req.summary.as_deref(),
                    req.sort_title.as_deref(),
                    req.collection_mode,
                    req.collection_sort,
                )
                .await?;
            outcome.metadata_updated = true;
        }
        if !req.labels.is_empty() {
            self.client
                .sync_collection_labels(&req.section_key, &created.rating_key, &req.labels)
                .await?;
            outcome.labels_synced = true;
        }

        Ok(outcome)
    }

    pub async fn sync_playlist(
        &self,
        req: &PlexPlaylistSyncRequest,
        existing_playlists: Option<&[PlexPlaylistInfo]>,
        cached_machine_id: Option<&str>,
    ) -> Result<PlexPlaylistSyncOutcome> {
        let fetched;
        let playlists = match existing_playlists {
            Some(p) => p,
            None => {
                fetched = self.client.list_playlists().await?;
                &fetched
            }
        };
        let target_norm = req.title.trim().to_ascii_lowercase();
        let existing = playlists
            .iter()
            .find(|p| p.title.trim().to_ascii_lowercase() == target_norm);

        let mut outcome = PlexPlaylistSyncOutcome {
            title: req.title.clone(),
            playlist_rating_key: existing.map(|p| p.rating_key.clone()),
            ..Default::default()
        };

        if let Some(pl) = existing {
            let live = self.client.playlist_items(&pl.rating_key).await?;
            let live_set: HashSet<&str> = live.iter().map(String::as_str).collect();
            let is_sync = !req.sync_mode.eq_ignore_ascii_case("append");

            if is_sync && live != req.desired_rating_keys {
                outcome.to_add = req.desired_rating_keys.clone();
                outcome.cleared_and_rebuilt = true;
                if req.dry_run {
                    return Ok(outcome);
                }
                self.client.clear_playlist(&pl.rating_key).await?;
                if !req.desired_rating_keys.is_empty() {
                    let mid = match cached_machine_id {
                        Some(m) => m.to_string(),
                        None => self.client.identity().await?.machine_identifier,
                    };
                    self.client
                        .add_items_to_playlist(&mid, &pl.rating_key, &req.desired_rating_keys)
                        .await?;
                }
            } else {
                for rk in &req.desired_rating_keys {
                    if live_set.contains(rk.as_str()) {
                        outcome.unchanged += 1;
                    } else if !outcome.to_add.contains(rk) {
                        outcome.to_add.push(rk.clone());
                    }
                }
                if !req.dry_run && !outcome.to_add.is_empty() {
                    let mid = match cached_machine_id {
                        Some(m) => m.to_string(),
                        None => self.client.identity().await?.machine_identifier,
                    };
                    self.client
                        .add_items_to_playlist(&mid, &pl.rating_key, &outcome.to_add)
                        .await?;
                }
            }
            return Ok(outcome);
        }

        if req.desired_rating_keys.is_empty() {
            return Ok(outcome);
        }
        outcome.to_add = req.desired_rating_keys.clone();
        if req.dry_run {
            return Ok(outcome);
        }
        let mid = match cached_machine_id {
            Some(m) => m.to_string(),
            None => self.client.identity().await?.machine_identifier,
        };
        let created = self
            .client
            .create_playlist(
                &mid,
                &req.title,
                &req.playlist_type,
                &req.desired_rating_keys,
            )
            .await?;
        outcome.created = true;
        outcome.playlist_rating_key = Some(created.rating_key);
        Ok(outcome)
    }

    pub async fn execute_library_operation(
        &self,
        section_key: &str,
        plex_type: u8,
        rating_key: &str,
        op: &PlexLibraryOperation,
        dry_run: bool,
    ) -> Result<()> {
        if dry_run {
            return Ok(());
        }
        match op {
            PlexLibraryOperation::MassCriticRatingUpdate { rating } => {
                if !(0.0..=10.0).contains(rating) {
                    return Err(MonarrError::Parse(
                        "critic rating must be between 0.0 and 10.0".into(),
                    ));
                }
                self.client
                    .update_item_metadata(
                        section_key,
                        plex_type,
                        rating_key,
                        &PlexMetadataUpdate {
                            rating: Some(*rating),
                            lock_fields: true,
                            ..Default::default()
                        },
                    )
                    .await
            }
            PlexLibraryOperation::MassAudienceRatingUpdate { rating } => {
                if !(0.0..=10.0).contains(rating) {
                    return Err(MonarrError::Parse(
                        "audience rating must be between 0.0 and 10.0".into(),
                    ));
                }
                self.client
                    .update_item_metadata(
                        section_key,
                        plex_type,
                        rating_key,
                        &PlexMetadataUpdate {
                            audience_rating: Some(*rating),
                            lock_fields: true,
                            ..Default::default()
                        },
                    )
                    .await
            }
            PlexLibraryOperation::MassGenreUpdate { genres } => {
                self.client
                    .update_item_metadata(
                        section_key,
                        plex_type,
                        rating_key,
                        &PlexMetadataUpdate {
                            genres: Some(genres.clone()),
                            lock_fields: true,
                            ..Default::default()
                        },
                    )
                    .await
            }
            PlexLibraryOperation::MassContentRatingUpdate { content_rating } => {
                self.client
                    .update_item_metadata(
                        section_key,
                        plex_type,
                        rating_key,
                        &PlexMetadataUpdate {
                            content_rating: Some(content_rating.clone()),
                            lock_fields: true,
                            ..Default::default()
                        },
                    )
                    .await
            }
            PlexLibraryOperation::SplitDuplicates => {
                self.client.split_duplicates(rating_key).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Bytes,
        extract::{Path as AxumPath, Query},
        http::{header, HeaderMap, StatusCode},
        routing::{delete, get, post, put},
        Json, Router,
    };
    use monarr_core::SecretString;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn collection_sync_creates_chunks_50_removes_stale_updates_meta_and_uploads_poster() {
        let requests: Arc<Mutex<Vec<(String, String, Option<String>)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let reqs_srv = requests.clone();

        let collections_state: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec![
            "10".into(),
            "stale-99".into(),
        ]));
        let cols_srv = collections_state.clone();
        let uploaded_poster: Arc<Mutex<Option<(String, Vec<u8>)>>> = Arc::new(Mutex::new(None));
        let up_srv = uploaded_poster.clone();

        let app = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": { "machineIdentifier": "mid-123" }
                    }))
                }),
            )
            .route(
                "/library/sections/{sec}/collections",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("X-Plex-Token").and_then(|v| v.to_str().ok()),
                        Some("tok-secret")
                    );
                    Json(json!({
                        "MediaContainer": {
                            "totalSize": 1,
                            "Metadata": [{
                                "ratingKey": "col-500",
                                "title": "A24",
                                "smart": "0",
                                "childCount": 2,
                                "collectionMode": -1
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/library/collections/{col}/children",
                get(move || {
                    let cols_srv = cols_srv.clone();
                    async move {
                        let members: Vec<_> = cols_srv
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|rk| json!({ "ratingKey": rk, "title": format!("Item {rk}") }))
                            .collect();
                        Json(json!({
                            "MediaContainer": {
                                "totalSize": members.len(),
                                "Metadata": members
                            }
                        }))
                    }
                }),
            )
            .route(
                "/library/collections",
                post({
                    let reqs_srv = reqs_srv.clone();
                    move |Query(q): Query<HashMap<String, String>>, headers: HeaderMap| async move {
                        assert!(!q.contains_key("X-Plex-Token"));
                        assert_eq!(
                            headers.get("X-Plex-Token").and_then(|v| v.to_str().ok()),
                            Some("tok-secret")
                        );
                        reqs_srv.lock().unwrap().push((
                            "POST".into(),
                            "/library/collections".into(),
                            q.get("uri").cloned(),
                        ));
                        Json(json!({
                            "MediaContainer": {
                                "Metadata": [{
                                    "ratingKey": "col-new",
                                    "title": q.get("title").cloned().unwrap_or_default(),
                                    "smart": false,
                                    "childCount": 0
                                }]
                            }
                        }))
                    }
                }),
            )
            .route(
                "/library/collections/{col}/items",
                put({
                    let reqs_srv = reqs_srv.clone();
                    move |AxumPath(col): AxumPath<String>, Query(q): Query<HashMap<String, String>>| async move {
                        reqs_srv.lock().unwrap().push((
                            "PUT".into(),
                            format!("/library/collections/{col}/items"),
                            q.get("uri").cloned(),
                        ));
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/library/collections/{col}/items/{rk}",
                delete({
                    let reqs_srv = reqs_srv.clone();
                    move |AxumPath((col, rk)): AxumPath<(String, String)>| async move {
                        reqs_srv.lock().unwrap().push((
                            "DELETE".into(),
                            format!("/library/collections/{col}/items/{rk}"),
                            None,
                        ));
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/library/collections/{col}",
                put({
                    let reqs_srv = reqs_srv.clone();
                    move |AxumPath(col): AxumPath<String>| async move {
                        reqs_srv.lock().unwrap().push((
                            "PUT".into(),
                            format!("/library/collections/{col}"),
                            None,
                        ));
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/library/metadata/{col}/prefs",
                put({
                    let reqs_srv = reqs_srv.clone();
                    move |AxumPath(col): AxumPath<String>| async move {
                        reqs_srv.lock().unwrap().push((
                            "PUT".into(),
                            format!("/library/metadata/{col}/prefs"),
                            None,
                        ));
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/library/sections/{sec}/all",
                put({
                    let reqs_srv = reqs_srv.clone();
                    move |AxumPath(sec): AxumPath<String>, Query(q): Query<HashMap<String, String>>| async move {
                        // Must never use destructive collection[0].tag.tag overwrite!
                        assert!(!q.contains_key("collection[0].tag.tag"));
                        reqs_srv.lock().unwrap().push((
                            "PUT".into(),
                            format!("/library/sections/{sec}/all"),
                            q.get("label[0].tag.tag").cloned(),
                        ));
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/library/metadata/{rk}/posters",
                post(move |AxumPath(rk): AxumPath<String>, headers: HeaderMap, body: Bytes| {
                    let up_srv = up_srv.clone();
                    async move {
                        let ct = headers
                            .get(header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        *up_srv.lock().unwrap() = Some((ct, body.to_vec()));
                        Json(json!({ "ok": true, "rk": rk }))
                    }
                }),
            )
            .route(
                "/library/metadata/{rk}",
                get(|AxumPath(rk): AxumPath<String>| async move {
                    Json(json!({
                        "MediaContainer": {
                            "Metadata": [{
                                "ratingKey": rk,
                                "title": "Test",
                                "thumb": "/library/metadata/10/thumb/uploaded-999"
                            }]
                        }
                    }))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok-secret"),
            "cid".into(),
        )
        .unwrap();
        let syncer = PlexCollectionSyncer::new(&client);

        // 1. Existing collection with 120 desired items -> keeps "10", removes "stale-99",
        //    adds 119 items across 3 chunks (50 + 50 + 19).
        let mut desired = vec!["10".to_string()];
        for i in 100..219 {
            desired.push(i.to_string());
        }
        let outcome = syncer
            .sync_collection(
                &PlexCollectionSyncRequest {
                    section_key: "1".into(),
                    plex_type: 1,
                    collection_name: "A24".into(),
                    desired_rating_keys: desired,
                    sync_mode: "sync".into(),
                    minimum_items: 1,
                    delete_if_empty: false,
                    summary: Some("Curated A24".into()),
                    sort_title: Some("!A24".into()),
                    collection_mode: Some(1),
                    collection_sort: Some(0),
                    labels: vec!["Kometa".into()],
                    dry_run: false,
                },
                None,
                Some("mid-123"),
            )
            .await
            .unwrap();

        assert!(!outcome.created);
        assert_eq!(outcome.unchanged, vec!["10".to_string()]);
        assert_eq!(outcome.to_remove, vec!["stale-99".to_string()]);
        assert_eq!(outcome.to_add.len(), 119);
        assert!(outcome.metadata_updated);
        assert!(outcome.labels_synced);

        let reqs = requests.lock().unwrap();
        let put_item_calls: Vec<_> = reqs
            .iter()
            .filter(|(m, p, _)| m == "PUT" && p == "/library/collections/col-500/items")
            .collect();
        assert_eq!(put_item_calls.len(), 3);
        assert!(reqs
            .iter()
            .any(|(m, p, _)| m == "DELETE" && p == "/library/collections/col-500/items/stale-99"));

        // 2. Dry-run create collection makes zero mutating calls.
        let before_count = reqs.len();
        drop(reqs);
        let dry_out = syncer
            .sync_collection(
                &PlexCollectionSyncRequest {
                    section_key: "1".into(),
                    plex_type: 1,
                    collection_name: "New Sci-Fi".into(),
                    desired_rating_keys: vec!["1".into(), "2".into()],
                    sync_mode: "sync".into(),
                    minimum_items: 1,
                    delete_if_empty: false,
                    summary: None,
                    sort_title: None,
                    collection_mode: None,
                    collection_sort: None,
                    labels: vec![],
                    dry_run: true,
                },
                None,
                Some("mid-123"),
            )
            .await
            .unwrap();
        assert_eq!(dry_out.to_add.len(), 2);
        assert_eq!(requests.lock().unwrap().len(), before_count);

        // 3. Poster upload returns updated thumb path.
        let mut jpg = vec![0xFFu8, 0xD8, 0xFF, 0xE0];
        jpg.extend_from_slice(b"test-jpeg");
        let thumb = client
            .upload_poster("10", jpg.clone(), "image/jpeg")
            .await
            .unwrap();
        assert_eq!(
            thumb.as_deref(),
            Some("/library/metadata/10/thumb/uploaded-999")
        );
        let up = uploaded_poster.lock().unwrap().clone().unwrap();
        assert_eq!(up.0, "image/jpeg");
        assert_eq!(up.1, jpg);
    }

    #[tokio::test]
    async fn playlist_sync_library_ops_and_overlay_4_mib_cap() {
        let ops_hits: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let ops_srv = ops_hits.clone();

        let app = Router::new()
            .without_v07_checks()
            .route(
                "/playlists",
                get(|| async { Json(json!({ "MediaContainer": { "Metadata": [] } })) }).post(
                    {
                        let ops_srv = ops_srv.clone();
                        move |Query(q): Query<HashMap<String, String>>| async move {
                            ops_srv.lock().unwrap().push((
                                "POST /playlists".into(),
                                q.get("title").cloned().unwrap_or_default(),
                            ));
                            Json(json!({
                                "MediaContainer": {
                                    "Metadata": [{
                                        "ratingKey": "pl-1",
                                        "title": q.get("title").cloned().unwrap_or_default(),
                                        "playlistType": "video",
                                        "smart": false,
                                        "leafCount": 2
                                    }]
                                }
                            }))
                        }
                    },
                ),
            )
            .route(
                "/library/sections/{sec}/all",
                put({
                    let ops_srv = ops_srv.clone();
                    move |AxumPath(sec): AxumPath<String>, Query(q): Query<HashMap<String, String>>| async move {
                        ops_srv.lock().unwrap().push((
                            format!("PUT /library/sections/{sec}/all"),
                            format!("{q:?}"),
                        ));
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/library/metadata/{rk}/split",
                put({
                    let ops_srv = ops_srv.clone();
                    move |AxumPath(rk): AxumPath<String>| async move {
                        ops_srv
                            .lock()
                            .unwrap()
                            .push((format!("PUT /library/metadata/{rk}/split"), String::new()));
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/photo/:/transcode",
                get(|| async {
                    // 4.5 MiB JPEG exceeds OVERLAY_SOURCE_MAX_BYTES (4 MiB)
                    let mut big = vec![0u8; 4 * 1024 * 1024 + 512];
                    big[0..4].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
                    (
                        [(header::CONTENT_TYPE, "image/jpeg")],
                        big,
                    )
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        let syncer = PlexCollectionSyncer::new(&client);

        let pl_out = syncer
            .sync_playlist(
                &PlexPlaylistSyncRequest {
                    title: "Weekend Binge".into(),
                    playlist_type: "video".into(),
                    desired_rating_keys: vec!["11".into(), "12".into()],
                    sync_mode: "sync".into(),
                    dry_run: false,
                },
                None,
                Some("mid-1"),
            )
            .await
            .unwrap();
        assert!(pl_out.created);
        assert_eq!(pl_out.playlist_rating_key.as_deref(), Some("pl-1"));

        syncer
            .execute_library_operation(
                "1",
                1,
                "42",
                &PlexLibraryOperation::MassCriticRatingUpdate { rating: 8.7 },
                false,
            )
            .await
            .unwrap();
        syncer
            .execute_library_operation("1", 1, "42", &PlexLibraryOperation::SplitDuplicates, false)
            .await
            .unwrap();

        let err = client
            .fetch_overlay_source_poster("/library/metadata/42/thumb/1", 1000, 1500)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("4 MiB cap"));
        assert_eq!(ops_hits.lock().unwrap().len(), 3);
    }
}
