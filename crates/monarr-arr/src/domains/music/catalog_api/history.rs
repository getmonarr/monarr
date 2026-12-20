use monarr_core::{
    lidarr_history_event_type, redact_url_secrets, LidarrHistoryQuery, MonarrError, Result,
};
use monarr_db::Database;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};

const ENTITY_HISTORY: &str = "history";
const MAX_DOWNLOAD_ID_LEN: usize = 256;

/// Project native `grab_history` records for music into Lidarr v1 history JSON,
/// warming `music_catalog_snapshot` for the requested scope, validating artist/album
/// relationships, assigning persistent compat IDs, and applying optional pagination.
pub async fn music_history_records(db: &Database, query: LidarrHistoryQuery) -> Result<Value> {
    if let Some(page) = query.page {
        if page == 0 || query.page_size == 0 {
            return Err(MonarrError::Policy(
                "history page and pageSize must be positive".to_string(),
            ));
        }
    }

    let unique_artist_ids: BTreeSet<u64> = query.artist_ids.iter().copied().collect();
    let scope_artist_id = (unique_artist_ids.len() == 1)
        .then(|| unique_artist_ids.iter().next().copied())
        .flatten();

    let mut snapshot = super::music_catalog_snapshot(db, scope_artist_id).await?;
    let artists_by_id = index_snapshot_entities(&mut snapshot, "artists")?;
    let albums_by_id = index_snapshot_entities(&mut snapshot, "albums")?;
    let tracks_by_id = index_snapshot_entities(&mut snapshot, "tracks")?;

    validate_requested_scope(&query, &artists_by_id, &albums_by_id)?;

    let mut matched = db.filtered_music_history(&query).await?;
    matched.retain(|(_, artist_cid, album_cid, _)| {
        artists_by_id.contains_key(artist_cid)
            && (query.artist_ids.is_empty() || query.artist_ids.contains(artist_cid))
            && query
                .album_id
                .is_none_or(|req_album_id| *album_cid == Some(req_album_id))
    });

    let total_records = matched.len();
    let compat_entries: Vec<(String, Option<u64>)> = matched
        .iter()
        .map(|(row, _, _, _)| (row.id.clone(), None))
        .collect();
    let history_compat_map = if compat_entries.is_empty() {
        HashMap::new()
    } else {
        db.get_or_assign_compat_ids_batch(super::COMPAT_DOMAIN, ENTITY_HISTORY, &compat_entries)
            .await?
    };

    let (offset, limit) = match query.page {
        Some(page) => {
            let page_size = query.page_size as usize;
            let offset = (page as usize).saturating_sub(1).saturating_mul(page_size);
            (offset, Some(page_size))
        }
        None => (0, None),
    };

    let slice = matched.into_iter().skip(offset);
    let projected: Vec<Value> = match limit {
        Some(n) => slice
            .take(n)
            .map(|entry| {
                project_history_record(
                    entry,
                    &history_compat_map,
                    &artists_by_id,
                    &albums_by_id,
                    &tracks_by_id,
                    &query,
                )
            })
            .collect::<Result<Vec<_>>>()?,
        None => slice
            .map(|entry| {
                project_history_record(
                    entry,
                    &history_compat_map,
                    &artists_by_id,
                    &albums_by_id,
                    &tracks_by_id,
                    &query,
                )
            })
            .collect::<Result<Vec<_>>>()?,
    };

    match query.page {
        Some(page) => Ok(json!({
            "page": page,
            "pageSize": query.page_size,
            "sortKey": "date",
            "sortDirection": if query.ascending { "ascending" } else { "descending" },
            "totalRecords": total_records,
            "records": projected,
        })),
        None => Ok(Value::Array(projected)),
    }
}

fn index_snapshot_entities(snapshot: &mut Value, key: &str) -> Result<HashMap<u64, Value>> {
    let items = snapshot
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .ok_or_else(|| {
            MonarrError::Policy(format!("invalid music catalog snapshot: missing '{key}'"))
        })?;
    let mut map = HashMap::with_capacity(items.len());
    for item in items {
        if let Some(id) = item.get("id").and_then(Value::as_u64) {
            map.insert(id, item);
        }
    }
    Ok(map)
}

fn validate_requested_scope(
    query: &LidarrHistoryQuery,
    artists_by_id: &HashMap<u64, Value>,
    albums_by_id: &HashMap<u64, Value>,
) -> Result<()> {
    for &aid in &query.artist_ids {
        if aid == 0
            || i32::try_from(aid).is_err()
            || (query.page.is_none() && !artists_by_id.contains_key(&aid))
        {
            return Err(MonarrError::NotFound(format!("artist {aid} not found")));
        }
    }

    if let Some(album_id) = query.album_id {
        if album_id == 0 || i32::try_from(album_id).is_err() {
            return Err(MonarrError::NotFound(format!("album {album_id} not found")));
        }
        if let Some(album) = albums_by_id.get(&album_id) {
            let album_artist_id = album.get("artistId").and_then(Value::as_u64);
            let valid_owner = album_artist_id.is_some_and(|owner| {
                artists_by_id.contains_key(&owner)
                    && (query.artist_ids.is_empty() || query.artist_ids.contains(&owner))
            });
            if !valid_owner {
                return Err(MonarrError::NotFound(format!("album {album_id} not found")));
            }
        } else if query.page.is_none() {
            return Err(MonarrError::NotFound(format!("album {album_id} not found")));
        }
    }

    Ok(())
}

fn project_history_record(
    (row, artist_cid, album_cid, track_cid): (
        monarr_core::GrabHistoryRecord,
        u64,
        Option<u64>,
        Option<u64>,
    ),
    history_compat_map: &HashMap<String, u64>,
    artists_by_id: &HashMap<u64, Value>,
    albums_by_id: &HashMap<u64, Value>,
    tracks_by_id: &HashMap<u64, Value>,
    query: &LidarrHistoryQuery,
) -> Result<Value> {
    let raw_history_id = *history_compat_map.get(&row.id).ok_or_else(|| {
        MonarrError::Policy(format!("missing history compat id for '{}'", row.id))
    })?;
    let history_id = super::compat_id_i32(raw_history_id, ENTITY_HISTORY, &row.id)?;
    let artist_id = super::compat_id_i32(artist_cid, super::ENTITY_ARTIST, &row.catalog_item_id)?;

    let mut obj = Map::new();
    obj.insert("id".to_string(), json!(history_id));
    obj.insert("date".to_string(), json!(row.created_at.to_rfc3339()));
    obj.insert(
        "eventType".to_string(),
        json!(lidarr_history_event_type(&row.outcome)),
    );
    obj.insert(
        "sourceTitle".to_string(),
        json!(sanitize_source_title(&row.release_title)),
    );
    obj.insert("artistId".to_string(), json!(artist_id));

    if let Some(aid) = album_cid {
        let album_id = super::compat_id_i32(aid, super::ENTITY_ALBUM, &row.catalog_item_id)?;
        obj.insert("albumId".to_string(), json!(album_id));
    }
    if let Some(tid) = track_cid {
        let track_id = super::compat_id_i32(tid, super::ENTITY_TRACK, &row.catalog_item_id)?;
        obj.insert("trackId".to_string(), json!(track_id));
    }
    if let Some(download_id) = safe_download_id(row.info_hash.as_deref()) {
        obj.insert("downloadId".to_string(), json!(download_id));
    }

    if query.include_artist {
        if let Some(artist) = artists_by_id.get(&artist_cid) {
            obj.insert("artist".to_string(), artist.clone());
        }
    }
    if query.include_album {
        if let Some(aid) = album_cid {
            if let Some(album) = albums_by_id
                .get(&aid)
                .filter(|a| a.get("artistId").and_then(Value::as_u64) == Some(artist_cid))
            {
                obj.insert("album".to_string(), album.clone());
            }
        }
    }
    if query.include_track {
        if let Some(tid) = track_cid {
            if let Some(track) = tracks_by_id.get(&tid).filter(|t| {
                t.get("artistId").and_then(Value::as_u64) == Some(artist_cid)
                    && album_cid
                        .is_none_or(|aid| t.get("albumId").and_then(Value::as_u64) == Some(aid))
            }) {
                obj.insert("track".to_string(), track.clone());
            }
        }
    }

    Ok(Value::Object(obj))
}

fn sanitize_source_title(raw: &str) -> String {
    let redacted = redact_url_secrets(raw.trim());
    redacted.chars().filter(|c| !c.is_control()).collect()
}

fn safe_download_id(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_DOWNLOAD_ID_LEN {
        return None;
    }
    if trimmed.chars().any(|c| {
        c.is_control()
            || c.is_whitespace()
            || !c.is_ascii()
            || matches!(
                c,
                ':' | '/' | '\\' | '?' | '#' | '@' | '&' | '=' | '[' | ']'
            )
    }) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "none"
            | "null"
            | "nil"
            | "n/a"
            | "na"
            | "unknown"
            | "dummy"
            | "test"
            | "placeholder"
            | "undefined"
    ) || lower.starts_with("__monarr_secret_ref_")
        || lower.bytes().all(|b| b == b'0')
    {
        return None;
    }
    Some(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, NodeStatus};
    use monarr_db::rusqlite::params;
    use std::fs;
    use std::path::Path;

    fn make_artist(id: &str, root: &Path, mbid: &str, source_id: i64) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.to_string(),
            kind: MediaKind::Music,
            title: "Test Artist".to_string(),
            year: Some(2024),
            external_id: Some(format!("musicbrainz_artist:{mbid}")),
            monitored: true,
            quality_profile: "lossless".to_string(),
            root_path: root.to_path_buf(),
            status: "wanted".to_string(),
            metadata_json: json!({
                "foreign_artist_id": mbid,
                "source_artist_id": source_id,
            }),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_album_node(id: &str, artist_id: &str, title: &str, foreign_id: &str) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: artist_id.to_string(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Album,
            index_number: None,
            secondary_index: None,
            title: title.to_string(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({
                "foreign_album_id": foreign_id,
                "album_type": "Album",
            }),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_edition_node(
        id: &str,
        artist_id: &str,
        album_id: &str,
        title: &str,
        foreign_id: &str,
        monitored: bool,
    ) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: artist_id.to_string(),
            parent_node_id: Some(album_id.to_string()),
            node_kind: CatalogNodeKind::Edition,
            index_number: None,
            secondary_index: None,
            title: title.to_string(),
            monitored,
            air_or_release_at: None,
            status: if monitored {
                NodeStatus::Wanted
            } else {
                NodeStatus::Unmonitored
            },
            cutoff_met: false,
            domain_meta: json!({
                "foreign_release_id": foreign_id,
            }),
            created_at: now,
            updated_at: now,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_track_node(
        id: &str,
        artist_id: &str,
        edition_id: &str,
        medium: i32,
        position: i32,
        monitored: bool,
        status: NodeStatus,
        foreign_track_id: &str,
        recording_id: &str,
    ) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: artist_id.to_string(),
            parent_node_id: Some(edition_id.to_string()),
            node_kind: CatalogNodeKind::Track,
            index_number: Some(position),
            secondary_index: Some(medium),
            title: format!("Track {medium}-{position}"),
            monitored,
            air_or_release_at: None,
            status,
            cutoff_met: status == NodeStatus::Available,
            domain_meta: json!({
                "edition_id": edition_id,
                "foreign_track_id": foreign_track_id,
                "recording_id": recording_id,
                "track_number": position.to_string(),
            }),
            created_at: now,
            updated_at: now,
        }
    }

    struct GrabHistorySeed<'a> {
        id: &'a str,
        artist_id: &'a str,
        node_id: Option<&'a str>,
        info_hash: Option<&'a str>,
        release_title: &'a str,
        outcome: &'a str,
        reason: Option<&'a str>,
        created_at: chrono::DateTime<Utc>,
    }

    async fn insert_grab_history_row(db: &Database, seed: GrabHistorySeed<'_>) -> Result<()> {
        let id = seed.id.to_string();
        let artist_id = seed.artist_id.to_string();
        let node_id = seed.node_id.map(str::to_string);
        let info_hash = seed.info_hash.map(str::to_string);
        let release_title = seed.release_title.to_string();
        let outcome = seed.outcome.to_string();
        let reason = seed.reason.map(str::to_string);
        let created_at = seed.created_at.to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO grab_history (id, indexer_id, catalog_item_id, node_id, info_hash, release_title, score, outcome, reason, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    id,
                    "idx-1",
                    artist_id,
                    node_id,
                    info_hash,
                    release_title,
                    100,
                    outcome,
                    reason,
                    created_at,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn lidarr_history_bare_array_pagination_and_persistent_compat_ids() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("lidarr-history.sqlite");
        let root = dir.path().join("music-root");
        fs::create_dir_all(&root)?;

        let db = Database::open(&db_path)?;
        let artist = make_artist("art-1", &root, "mb-art-1", 42);
        db.upsert_catalog_item(&artist).await?;
        let album = make_album_node("alb-1", &artist.id, "Album One", "mb-rg-1");
        let edition =
            make_edition_node("ed-1", &artist.id, &album.id, "Standard", "mb-rel-1", true);
        let track = make_track_node(
            "trk-1",
            &artist.id,
            &edition.id,
            1,
            1,
            true,
            NodeStatus::Wanted,
            "mb-trk-1",
            "mb-rec-1",
        );
        db.upsert_catalog_nodes_batch(&[album.clone(), edition, track.clone()])
            .await?;

        let base = Utc::now() - Duration::hours(3);
        insert_grab_history_row(
            &db,
            GrabHistorySeed {
                id: "hist-uuid-1",
                artist_id: &artist.id,
                node_id: Some(&album.id),
                info_hash: Some("0123456789abcdef0123456789abcdef01234567"),
                release_title: "Artist - Album One [FLAC]",
                outcome: "snatched",
                reason: Some("internal-reason-must-not-leak"),
                created_at: base,
            },
        )
        .await?;
        insert_grab_history_row(
            &db,
            GrabHistorySeed {
                id: "hist-uuid-2",
                artist_id: &artist.id,
                node_id: Some(&track.id),
                info_hash: Some("https://user:secret@tracker.test/dl?passkey=xyz"),
                release_title: "Artist - Track 1 [FLAC]",
                outcome: "imported",
                reason: Some("/secret/path/must/not/leak"),
                created_at: base + Duration::minutes(10),
            },
        )
        .await?;
        insert_grab_history_row(
            &db,
            GrabHistorySeed {
                id: "hist-uuid-3",
                artist_id: &artist.id,
                node_id: None,
                info_hash: Some("dummy"),
                release_title: "Artist - Album One [MP3]",
                outcome: "failed",
                reason: None,
                created_at: base + Duration::minutes(20),
            },
        )
        .await?;

        // page: None returns bare array and ignores page_size.
        let bare = music_history_records(
            &db,
            LidarrHistoryQuery {
                page: None,
                page_size: 1,
                ..Default::default()
            },
        )
        .await?;
        let arr = bare.as_array().expect("bare array expected");
        assert_eq!(arr.len(), 3);
        // Descending order by default.
        assert_eq!(arr[0]["eventType"], json!("downloadFailed"));
        assert_eq!(arr[1]["eventType"], json!("downloadImported"));
        assert_eq!(arr[2]["eventType"], json!("grabbed"));

        // Safe downloadId kept; URI credentials & dummy omitted; no quality/score/reason/UUIDs.
        assert!(arr[0].get("downloadId").is_none());
        assert!(arr[1].get("downloadId").is_none());
        assert_eq!(
            arr[2]["downloadId"],
            json!("0123456789abcdef0123456789abcdef01234567")
        );
        for rec in arr {
            let id = rec["id"].as_i64().unwrap();
            assert!(id > 0 && id <= i64::from(i32::MAX));
            assert_eq!(rec["artistId"], json!(42));
            assert!(rec.get("quality").is_none());
            assert!(rec.get("score").is_none());
            assert!(rec.get("reason").is_none());
            assert!(rec.get("indexerId").is_none());
            assert!(rec.get("catalog_item_id").is_none());
        }
        assert!(arr[1]["albumId"].as_i64().unwrap() > 0);
        assert!(arr[1]["trackId"].as_i64().unwrap() > 0);
        assert!(arr[2]["albumId"].as_i64().unwrap() > 0);
        assert!(arr[2].get("trackId").is_none());

        // Paginated ascending response preserves persistent compat IDs.
        let paged = music_history_records(
            &db,
            LidarrHistoryQuery {
                ascending: true,
                page: Some(2),
                page_size: 2,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(paged["page"], json!(2));
        assert_eq!(paged["pageSize"], json!(2));
        assert_eq!(paged["sortKey"], json!("date"));
        assert_eq!(paged["sortDirection"], json!("ascending"));
        assert_eq!(paged["totalRecords"], json!(3));
        let records = paged["records"].as_array().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["id"], arr[0]["id"]);

        Ok(())
    }

    #[tokio::test]
    async fn lidarr_history_include_flags_and_scope_validation_404() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root1 = dir.path().join("music-1");
        let root2 = dir.path().join("music-2");
        fs::create_dir_all(&root1)?;
        fs::create_dir_all(&root2)?;

        let db = Database::open_in_memory()?;
        let artist1 = make_artist("art-1", &root1, "mb-art-1", 10);
        let artist2 = make_artist("art-2", &root2, "mb-art-2", 20);
        db.upsert_catalog_item(&artist1).await?;
        db.upsert_catalog_item(&artist2).await?;

        let album1 = make_album_node("alb-1", &artist1.id, "Album 1", "mb-rg-1");
        let ed1 = make_edition_node("ed-1", &artist1.id, &album1.id, "Ed 1", "mb-rel-1", true);
        let track1 = make_track_node(
            "trk-1",
            &artist1.id,
            &ed1.id,
            1,
            1,
            true,
            NodeStatus::Wanted,
            "mb-trk-1",
            "mb-rec-1",
        );
        let album2 = make_album_node("alb-2", &artist2.id, "Album 2", "mb-rg-2");
        db.upsert_catalog_nodes_batch(&[album1, ed1, track1.clone(), album2])
            .await?;

        insert_grab_history_row(
            &db,
            GrabHistorySeed {
                id: "hist-1",
                artist_id: &artist1.id,
                node_id: Some(&track1.id),
                info_hash: Some("abcdef0123456789abcdef0123456789abcdef01"),
                release_title: "Artist 1 - Track 1",
                outcome: "snatched",
                reason: None,
                created_at: Utc::now(),
            },
        )
        .await?;

        let snap = super::super::music_catalog_snapshot(&db, None).await?;
        let album1_cid = snap["albums"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["artistId"] == json!(10))
            .unwrap()["id"]
            .as_u64()
            .unwrap();
        let album2_cid = snap["albums"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["artistId"] == json!(20))
            .unwrap()["id"]
            .as_u64()
            .unwrap();

        let included = music_history_records(
            &db,
            LidarrHistoryQuery {
                artist_ids: vec![10],
                album_id: Some(album1_cid),
                include_artist: true,
                include_album: true,
                include_track: true,
                ..Default::default()
            },
        )
        .await?;
        let recs = included.as_array().unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0]["artist"]["id"], json!(10));
        assert_eq!(recs[0]["album"]["id"], json!(album1_cid));
        assert_eq!(recs[0]["track"]["artistId"], json!(10));

        // Unknown artist, unknown album, and mismatched artist/album all return NotFound (404).
        let err_artist = music_history_records(
            &db,
            LidarrHistoryQuery {
                artist_ids: vec![999_999],
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err_artist, MonarrError::NotFound(_)),
            "{err_artist:?}"
        );

        let err_album = music_history_records(
            &db,
            LidarrHistoryQuery {
                album_id: Some(999_999),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err_album, MonarrError::NotFound(_)),
            "{err_album:?}"
        );

        let err_mismatch = music_history_records(
            &db,
            LidarrHistoryQuery {
                artist_ids: vec![10],
                album_id: Some(album2_cid),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err_mismatch, MonarrError::NotFound(_)),
            "{err_mismatch:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn lidarr_history_paged_list_mixed_and_all_unknown_artist_ids() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root1 = dir.path().join("music-1");
        let root2 = dir.path().join("music-2");
        fs::create_dir_all(&root1)?;
        fs::create_dir_all(&root2)?;

        let db = Database::open_in_memory()?;
        let artist1 = make_artist("art-1", &root1, "mb-art-1", 10);
        let artist2 = make_artist("art-2", &root2, "mb-art-2", 20);
        db.upsert_catalog_item(&artist1).await?;
        db.upsert_catalog_item(&artist2).await?;

        let album1 = make_album_node("alb-1", &artist1.id, "Album 1", "mb-rg-1");
        let album2 = make_album_node("alb-2", &artist2.id, "Album 2", "mb-rg-2");
        db.upsert_catalog_nodes_batch(&[album1.clone(), album2.clone()])
            .await?;

        let now = Utc::now();
        insert_grab_history_row(
            &db,
            GrabHistorySeed {
                id: "hist-1",
                artist_id: &artist1.id,
                node_id: Some(&album1.id),
                info_hash: None,
                release_title: "Artist 1 - Album 1",
                outcome: "snatched",
                reason: None,
                created_at: now,
            },
        )
        .await?;
        insert_grab_history_row(
            &db,
            GrabHistorySeed {
                id: "hist-2",
                artist_id: &artist2.id,
                node_id: Some(&album2.id),
                info_hash: None,
                release_title: "Artist 2 - Album 2",
                outcome: "snatched",
                reason: None,
                created_at: now + Duration::minutes(1),
            },
        )
        .await?;

        let snap = super::super::music_catalog_snapshot(&db, None).await?;
        let album2_cid = snap["albums"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["artistId"] == json!(20))
            .unwrap()["id"]
            .as_u64()
            .unwrap();

        // Paged list with mixed known + unknown artistIds returns matching rows for known IDs.
        let mixed = music_history_records(
            &db,
            LidarrHistoryQuery {
                artist_ids: vec![10, 999_999],
                page: Some(1),
                page_size: 20,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(mixed["totalRecords"], json!(1));
        let mixed_records = mixed["records"].as_array().unwrap();
        assert_eq!(mixed_records.len(), 1);
        assert_eq!(mixed_records[0]["artistId"], json!(10));

        // Paged list with all-unknown artistIds returns 200 empty without broadening.
        let all_unknown_single = music_history_records(
            &db,
            LidarrHistoryQuery {
                artist_ids: vec![999_999],
                page: Some(1),
                page_size: 20,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(all_unknown_single["totalRecords"], json!(0));
        assert!(all_unknown_single["records"].as_array().unwrap().is_empty());

        let all_unknown_multi = music_history_records(
            &db,
            LidarrHistoryQuery {
                artist_ids: vec![888_888, 999_999],
                page: Some(1),
                page_size: 20,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(all_unknown_multi["totalRecords"], json!(0));
        assert!(all_unknown_multi["records"].as_array().unwrap().is_empty());

        // Foreign album guard remains enforced even on paged list with mixed artistIds.
        let err_foreign_album = music_history_records(
            &db,
            LidarrHistoryQuery {
                artist_ids: vec![10, 999_999],
                album_id: Some(album2_cid),
                page: Some(1),
                page_size: 20,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err_foreign_album, MonarrError::NotFound(_)),
            "{err_foreign_album:?}"
        );

        // Unpaged single-artist (/history/artist) unknown remains 404.
        let err_unpaged_single = music_history_records(
            &db,
            LidarrHistoryQuery {
                artist_ids: vec![999_999],
                page: None,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err_unpaged_single, MonarrError::NotFound(_)),
            "{err_unpaged_single:?}"
        );

        Ok(())
    }
}
