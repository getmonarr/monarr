use crate::Database;
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexSectionRow {
    pub section_key: String,
    pub title: String,
    pub section_type: String,
    pub uuid: Option<String>,
    pub locations: Vec<String>,
    pub item_count: i64,
    pub last_synced_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexItemRow {
    pub rating_key: String,
    pub section_key: String,
    pub item_type: String,
    pub parent_rating_key: Option<String>,
    pub title: String,
    pub year: Option<u16>,
    pub catalog_item_id: Option<String>,
    pub catalog_node_id: Option<String>,
    pub match_confidence: Option<String>,
    pub file_path: Option<String>,
    pub guids: Vec<String>,
    pub thumb_path: Option<String>,
    pub art_path: Option<String>,
    pub view_count: i64,
    pub last_viewed_at: Option<DateTime<Utc>>,
    pub added_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

fn parse_dt_opt(raw: Option<String>) -> Option<DateTime<Utc>> {
    raw.and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|d| d.with_timezone(&Utc))
}

fn map_plex_item_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PlexItemRow> {
    let year_i: Option<i64> = row.get(5)?;
    let guids_raw: String = row.get(10)?;
    let guids: Vec<String> = serde_json::from_str(&guids_raw).unwrap_or_default();
    let updated_raw: String = row.get(16)?;
    let updated_at = DateTime::parse_from_rfc3339(&updated_raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    Ok(PlexItemRow {
        rating_key: row.get(0)?,
        section_key: row.get(1)?,
        item_type: row.get(2)?,
        parent_rating_key: row.get(3)?,
        title: row.get(4)?,
        year: year_i.and_then(|y| u16::try_from(y).ok()),
        catalog_item_id: row.get(6)?,
        catalog_node_id: row.get(7)?,
        match_confidence: row.get(8)?,
        file_path: row.get(9)?,
        guids,
        thumb_path: row.get(11)?,
        art_path: row.get(12)?,
        view_count: row.get(13)?,
        last_viewed_at: parse_dt_opt(row.get(14)?),
        added_at: parse_dt_opt(row.get(15)?),
        updated_at,
    })
}

impl Database {
    pub async fn upsert_plex_sections_batch(&self, sections: &[PlexSectionRow]) -> Result<()> {
        if sections.is_empty() {
            return Ok(());
        }
        let sections = sections.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for sec in &sections {
                let locs_json =
                    serde_json::to_string(&sec.locations).unwrap_or_else(|_| "[]".to_string());
                tx.execute(
                    "INSERT INTO plex_sections (
                        section_key, title, section_type, uuid, locations_json, item_count, last_synced_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(section_key) DO UPDATE SET
                        title = excluded.title,
                        section_type = excluded.section_type,
                        uuid = excluded.uuid,
                        locations_json = excluded.locations_json,
                        item_count = excluded.item_count,
                        last_synced_at = excluded.last_synced_at",
                    params![
                        sec.section_key,
                        sec.title,
                        sec.section_type,
                        sec.uuid,
                        locs_json,
                        sec.item_count,
                        sec.last_synced_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_plex_sections(&self) -> Result<Vec<PlexSectionRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT section_key, title, section_type, uuid, locations_json, item_count, last_synced_at
                     FROM plex_sections ORDER BY CAST(section_key AS INTEGER), section_key",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let locs_raw: String = row.get(4)?;
                    let locations: Vec<String> = serde_json::from_str(&locs_raw).unwrap_or_default();
                    let ts_raw: String = row.get(6)?;
                    let last_synced_at = DateTime::parse_from_rfc3339(&ts_raw)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now());
                    Ok(PlexSectionRow {
                        section_key: row.get(0)?,
                        title: row.get(1)?,
                        section_type: row.get(2)?,
                        uuid: row.get(3)?,
                        locations,
                        item_count: row.get(5)?,
                        last_synced_at,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn upsert_plex_items_batch(&self, items: &[PlexItemRow]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let items = items.to_vec();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for it in &items {
                let guids_json =
                    serde_json::to_string(&it.guids).unwrap_or_else(|_| "[]".to_string());
                tx.execute(
                    "INSERT INTO plex_items (
                        rating_key, section_key, item_type, parent_rating_key, title, year,
                        catalog_item_id, catalog_node_id, match_confidence, file_path,
                        guid_json, thumb_path, art_path, view_count, last_viewed_at,
                        added_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
                     ON CONFLICT(rating_key) DO UPDATE SET
                        section_key = excluded.section_key,
                        item_type = excluded.item_type,
                        parent_rating_key = excluded.parent_rating_key,
                        title = excluded.title,
                        year = excluded.year,
                        catalog_item_id = excluded.catalog_item_id,
                        catalog_node_id = excluded.catalog_node_id,
                        match_confidence = excluded.match_confidence,
                        file_path = excluded.file_path,
                        guid_json = excluded.guid_json,
                        thumb_path = excluded.thumb_path,
                        art_path = excluded.art_path,
                        view_count = excluded.view_count,
                        last_viewed_at = excluded.last_viewed_at,
                        added_at = excluded.added_at,
                        updated_at = excluded.updated_at",
                    params![
                        it.rating_key,
                        it.section_key,
                        it.item_type,
                        it.parent_rating_key,
                        it.title,
                        it.year.map(i64::from),
                        it.catalog_item_id,
                        it.catalog_node_id,
                        it.match_confidence,
                        it.file_path,
                        guids_json,
                        it.thumb_path,
                        it.art_path,
                        it.view_count,
                        it.last_viewed_at.map(|d| d.to_rfc3339()),
                        it.added_at.map(|d| d.to_rfc3339()),
                        it.updated_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn prune_stale_plex_items_in_section(
        &self,
        section_key: &str,
        keep_rating_keys: &HashSet<String>,
    ) -> Result<usize> {
        let section_key = section_key.to_string();
        let keep = keep_rating_keys.clone();
        self.with_conn(move |conn| {
            let existing: Vec<String> = {
                let mut stmt = conn
                    .prepare("SELECT rating_key FROM plex_items WHERE section_key = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![section_key], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                rows.filter_map(std::result::Result::ok).collect()
            };
            let to_delete: Vec<String> = existing
                .into_iter()
                .filter(|rk| !keep.contains(rk))
                .collect();
            if to_delete.is_empty() {
                return Ok(0);
            }
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut deleted = 0usize;
            for rk in &to_delete {
                deleted += tx
                    .execute("DELETE FROM plex_items WHERE rating_key = ?1", params![rk])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(deleted)
        })
        .await
    }

    pub async fn list_plex_items(&self, section_key: Option<&str>) -> Result<Vec<PlexItemRow>> {
        let sec_opt = section_key.map(ToOwned::to_owned);
        self.with_conn(move |conn| {
            let mut out = Vec::new();
            if let Some(sec) = sec_opt {
                let mut stmt = conn
                    .prepare(
                        "SELECT rating_key, section_key, item_type, parent_rating_key, title, year,
                                catalog_item_id, catalog_node_id, match_confidence, file_path,
                                guid_json, thumb_path, art_path, view_count, last_viewed_at,
                                added_at, updated_at
                         FROM plex_items WHERE section_key = ?1 ORDER BY title",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![sec], map_plex_item_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            } else {
                let mut stmt = conn
                    .prepare(
                        "SELECT rating_key, section_key, item_type, parent_rating_key, title, year,
                                catalog_item_id, catalog_node_id, match_confidence, file_path,
                                guid_json, thumb_path, art_path, view_count, last_viewed_at,
                                added_at, updated_at
                         FROM plex_items ORDER BY title",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], map_plex_item_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_plex_item_for_catalog(
        &self,
        catalog_item_id: &str,
    ) -> Result<Option<PlexItemRow>> {
        let cid = catalog_item_id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT rating_key, section_key, item_type, parent_rating_key, title, year,
                        catalog_item_id, catalog_node_id, match_confidence, file_path,
                        guid_json, thumb_path, art_path, view_count, last_viewed_at,
                        added_at, updated_at
                 FROM plex_items
                 WHERE catalog_item_id = ?1 AND item_type IN ('show', 'movie')
                 LIMIT 1",
                params![cid],
                map_plex_item_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn get_plex_item_by_rating_key(
        &self,
        rating_key: &str,
    ) -> Result<Option<PlexItemRow>> {
        let rk = rating_key.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT rating_key, section_key, item_type, parent_rating_key, title, year,
                        catalog_item_id, catalog_node_id, match_confidence, file_path,
                        guid_json, thumb_path, art_path, view_count, last_viewed_at,
                        added_at, updated_at
                 FROM plex_items WHERE rating_key = ?1",
                params![rk],
                map_plex_item_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// Returns `true` only if `dedup_key` was newly inserted (idempotent guard for watch history sync).
    pub async fn record_plex_watch_ingested_if_new(
        &self,
        dedup_key: &str,
        rating_key: &str,
        account_name: &str,
        viewed_at: DateTime<Utc>,
        catalog_item_id: Option<&str>,
    ) -> Result<bool> {
        let dedup_key = dedup_key.to_string();
        let rating_key = rating_key.to_string();
        let account_name = account_name.to_string();
        let viewed_str = viewed_at.to_rfc3339();
        let cat_opt = catalog_item_id.map(ToOwned::to_owned);
        self.with_conn(move |conn| {
            let changed = conn
                .execute(
                    "INSERT OR IGNORE INTO plex_watch_ingested (
                        dedup_key, rating_key, account_name, viewed_at, catalog_item_id, ingested_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        dedup_key,
                        rating_key,
                        account_name,
                        viewed_str,
                        cat_opt,
                        Utc::now().to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn list_all_external_ids(&self) -> Result<Vec<monarr_core::ExternalIdRef>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT catalog_item_id, scheme, value FROM external_ids")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let scheme_raw: String = row.get(1)?;
                    let scheme = match scheme_raw.as_str() {
                        "imdb" => monarr_core::ExternalIdScheme::Imdb,
                        "tmdb" => monarr_core::ExternalIdScheme::Tmdb,
                        "tvdb" => monarr_core::ExternalIdScheme::Tvdb,
                        "tvmaze" => monarr_core::ExternalIdScheme::TvMaze,
                        "anilist" => monarr_core::ExternalIdScheme::AniList,
                        "mal" => monarr_core::ExternalIdScheme::Mal,
                        "anidb" => monarr_core::ExternalIdScheme::AniDb,
                        "musicbrainz_artist" => monarr_core::ExternalIdScheme::MusicBrainzArtist,
                        "musicbrainz_release_group" => {
                            monarr_core::ExternalIdScheme::MusicBrainzReleaseGroup
                        }
                        "isbn13" => monarr_core::ExternalIdScheme::Isbn13,
                        "asin" => monarr_core::ExternalIdScheme::Asin,
                        "comicvine" => monarr_core::ExternalIdScheme::ComicVine,
                        "mangadex" => monarr_core::ExternalIdScheme::MangaDex,
                        "stashdb" => monarr_core::ExternalIdScheme::StashDb,
                        "tpdb" => monarr_core::ExternalIdScheme::Tpdb,
                        "youtube_channel" => monarr_core::ExternalIdScheme::YouTubeChannel,
                        _ => monarr_core::ExternalIdScheme::RssFeed,
                    };
                    Ok(monarr_core::ExternalIdRef {
                        catalog_item_id: row.get(0)?,
                        scheme,
                        value: row.get(2)?,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_or_init_kv_string(
        &self,
        key: &str,
        generate: impl FnOnce() -> String,
    ) -> Result<String> {
        if let Some(Value::String(existing)) = self.get_kv(key).await? {
            if !existing.is_empty() {
                return Ok(existing);
            }
        }
        let val = generate();
        self.set_kv(key, &Value::String(val.clone())).await?;
        Ok(val)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn plex_sections_items_and_watch_dedup_round_trip() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        db.upsert_plex_sections_batch(&[PlexSectionRow {
            section_key: "2".into(),
            title: "TV Shows".into(),
            section_type: "show".into(),
            uuid: Some("sec-uuid-2".into()),
            locations: vec!["/share/Media/TV".into()],
            item_count: 1,
            last_synced_at: now,
        }])
        .await
        .unwrap();

        let secs = db.list_plex_sections().await.unwrap();
        assert_eq!(secs.len(), 1);
        assert_eq!(secs[0].locations, vec!["/share/Media/TV"]);

        db.upsert_plex_items_batch(&[
            PlexItemRow {
                rating_key: "100".into(),
                section_key: "2".into(),
                item_type: "show".into(),
                parent_rating_key: None,
                title: "Severance".into(),
                year: Some(2022),
                catalog_item_id: Some("sonarr:371980".into()),
                catalog_node_id: None,
                match_confidence: Some("exact_guid".into()),
                file_path: Some("/share/Media/TV/Severance".into()),
                guids: vec!["tvdb://371980".into()],
                thumb_path: Some("/library/metadata/100/thumb/123".into()),
                art_path: None,
                view_count: 3,
                last_viewed_at: Some(now),
                added_at: Some(now),
                updated_at: now,
            },
            PlexItemRow {
                rating_key: "101".into(),
                section_key: "2".into(),
                item_type: "show".into(),
                parent_rating_key: None,
                title: "Stale Show".into(),
                year: Some(2020),
                catalog_item_id: None,
                catalog_node_id: None,
                match_confidence: None,
                file_path: None,
                guids: vec![],
                thumb_path: None,
                art_path: None,
                view_count: 0,
                last_viewed_at: None,
                added_at: None,
                updated_at: now,
            },
        ])
        .await
        .unwrap();

        let mut keep = HashSet::new();
        keep.insert("100".to_string());
        let pruned = db
            .prune_stale_plex_items_in_section("2", &keep)
            .await
            .unwrap();
        assert_eq!(pruned, 1);

        let matched = db
            .get_plex_item_for_catalog("sonarr:371980")
            .await
            .unwrap()
            .expect("plex item found");
        assert_eq!(matched.rating_key, "100");
        assert_eq!(matched.view_count, 3);

        // Dedup guard returns true once, then false.
        assert!(db
            .record_plex_watch_ingested_if_new(
                "100:1:1700000000",
                "100",
                "Alice",
                now,
                Some("sonarr:371980")
            )
            .await
            .unwrap());
        assert!(!db
            .record_plex_watch_ingested_if_new(
                "100:1:1700000000",
                "100",
                "Alice",
                now,
                Some("sonarr:371980")
            )
            .await
            .unwrap());
    }
}
