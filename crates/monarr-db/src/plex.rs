use crate::{collect_rows, parse_rfc3339_opt_utc, parse_rfc3339_utc, Database};
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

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

type RawPlexItemTuple = (
    String,
    String,
    String,
    Option<String>,
    String,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    i64,
    Option<String>,
    Option<String>,
    String,
);

fn map_raw_plex_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawPlexItemTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
        row.get(14)?,
        row.get(15)?,
        row.get(16)?,
    ))
}

fn build_plex_item(r: RawPlexItemTuple) -> PlexItemRow {
    PlexItemRow {
        rating_key: r.0,
        section_key: r.1,
        item_type: r.2,
        parent_rating_key: r.3,
        title: r.4,
        year: r.5.and_then(|y| u16::try_from(y).ok()),
        catalog_item_id: r.6,
        catalog_node_id: r.7,
        match_confidence: r.8,
        file_path: r.9,
        guids: serde_json::from_str(&r.10).unwrap_or_default(),
        thumb_path: r.11,
        art_path: r.12,
        view_count: r.13,
        last_viewed_at: parse_rfc3339_opt_utc(r.14.as_deref()),
        added_at: parse_rfc3339_opt_utc(r.15.as_deref()),
        updated_at: parse_rfc3339_utc(&r.16),
    }
}

impl Database {
    pub async fn upsert_plex_sections_batch(&self, sections: &[PlexSectionRow]) -> Result<()> {
        if sections.is_empty() {
            return Ok(());
        }
        let prepared: Vec<_> = sections
            .iter()
            .map(|sec| {
                (
                    sec.section_key.clone(),
                    sec.title.clone(),
                    sec.section_type.clone(),
                    sec.uuid.clone(),
                    serde_json::to_string(&sec.locations).unwrap_or_else(|_| "[]".to_string()),
                    sec.item_count,
                    sec.last_synced_at.to_rfc3339(),
                )
            })
            .collect();
        self.with_conn_background(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            {
                let mut stmt = tx
                    .prepare_cached(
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
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for sec in &prepared {
                    stmt.execute(params![sec.0, sec.1, sec.2, sec.3, sec.4, sec.5, sec.6])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn list_plex_sections(&self) -> Result<Vec<PlexSectionRow>> {
        self.with_conn_map(
            |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT section_key, title, section_type, uuid, locations_json, item_count, last_synced_at
                         FROM plex_sections ORDER BY CAST(section_key AS INTEGER), section_key",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, [], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, String>(6)?,
                    ))
                })
            },
            |raw| {
                Ok(raw
                    .into_iter()
                    .map(|r| PlexSectionRow {
                        section_key: r.0,
                        title: r.1,
                        section_type: r.2,
                        uuid: r.3,
                        locations: serde_json::from_str(&r.4).unwrap_or_default(),
                        item_count: r.5,
                        last_synced_at: parse_rfc3339_utc(&r.6),
                    })
                    .collect())
            },
        )
        .await
    }

    pub async fn upsert_plex_items_batch(&self, items: &[PlexItemRow]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let prepared: Vec<_> = items
            .iter()
            .map(|it| {
                (
                    it.rating_key.clone(),
                    it.section_key.clone(),
                    it.item_type.clone(),
                    it.parent_rating_key.clone(),
                    it.title.clone(),
                    it.year.map(i64::from),
                    it.catalog_item_id.clone(),
                    it.catalog_node_id.clone(),
                    it.match_confidence.clone(),
                    it.file_path.clone(),
                    serde_json::to_string(&it.guids).unwrap_or_else(|_| "[]".to_string()),
                    it.thumb_path.clone(),
                    it.art_path.clone(),
                    it.view_count,
                    it.last_viewed_at.map(|d| d.to_rfc3339()),
                    it.added_at.map(|d| d.to_rfc3339()),
                    it.updated_at.to_rfc3339(),
                )
            })
            .collect();
        self.with_conn_background(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            {
                let mut stmt = tx
                    .prepare_cached(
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
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for it in &prepared {
                    stmt.execute(params![
                        it.0, it.1, it.2, it.3, it.4, it.5, it.6, it.7, it.8, it.9, it.10, it.11,
                        it.12, it.13, it.14, it.15, it.16,
                    ])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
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
                    .prepare_cached("SELECT rating_key FROM plex_items WHERE section_key = ?1")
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
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut deleted = 0usize;
            {
                let mut stmt = tx
                    .prepare_cached("DELETE FROM plex_items WHERE rating_key = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for rk in &to_delete {
                    deleted += stmt
                        .execute(params![rk])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(deleted)
        })
        .await
    }

    pub async fn list_plex_items(&self, section_key: Option<&str>) -> Result<Vec<PlexItemRow>> {
        const PLEX_CHUNK: i64 = 1_000;
        let sec_opt = section_key.map(ToOwned::to_owned);
        let mut all = Vec::new();
        let mut cursor: Option<(String, String)> = None;

        loop {
            let sec_clone = sec_opt.clone();
            let cur = cursor.clone();
            let (rows, last_key) = self
                .with_conn_map(
                    move |conn| {
                        let sql = match (sec_clone.is_some(), cur.is_some()) {
                            (true, true) => {
                                "SELECT rating_key, section_key, item_type, parent_rating_key, title, year,
                                        catalog_item_id, catalog_node_id, match_confidence, file_path,
                                        guid_json, thumb_path, art_path, view_count, last_viewed_at,
                                        added_at, updated_at
                                 FROM plex_items
                                 WHERE section_key = ?1 AND (title, rating_key) > (?2, ?3)
                                 ORDER BY title ASC, rating_key ASC
                                 LIMIT ?4"
                            }
                            (true, false) => {
                                "SELECT rating_key, section_key, item_type, parent_rating_key, title, year,
                                        catalog_item_id, catalog_node_id, match_confidence, file_path,
                                        guid_json, thumb_path, art_path, view_count, last_viewed_at,
                                        added_at, updated_at
                                 FROM plex_items
                                 WHERE section_key = ?1
                                 ORDER BY title ASC, rating_key ASC
                                 LIMIT ?2"
                            }
                            (false, true) => {
                                "SELECT rating_key, section_key, item_type, parent_rating_key, title, year,
                                        catalog_item_id, catalog_node_id, match_confidence, file_path,
                                        guid_json, thumb_path, art_path, view_count, last_viewed_at,
                                        added_at, updated_at
                                 FROM plex_items
                                 WHERE (title, rating_key) > (?1, ?2)
                                 ORDER BY title ASC, rating_key ASC
                                 LIMIT ?3"
                            }
                            (false, false) => {
                                "SELECT rating_key, section_key, item_type, parent_rating_key, title, year,
                                        catalog_item_id, catalog_node_id, match_confidence, file_path,
                                        guid_json, thumb_path, art_path, view_count, last_viewed_at,
                                        added_at, updated_at
                                 FROM plex_items
                                 ORDER BY title ASC, rating_key ASC
                                 LIMIT ?1"
                            }
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        match (sec_clone, cur) {
                            (Some(sec), Some((title, rk))) => collect_rows(
                                &mut stmt,
                                params![sec, title, rk, PLEX_CHUNK],
                                map_raw_plex_item,
                            ),
                            (Some(sec), None) => {
                                collect_rows(&mut stmt, params![sec, PLEX_CHUNK], map_raw_plex_item)
                            }
                            (None, Some((title, rk))) => collect_rows(
                                &mut stmt,
                                params![title, rk, PLEX_CHUNK],
                                map_raw_plex_item,
                            ),
                            (None, None) => {
                                collect_rows(&mut stmt, params![PLEX_CHUNK], map_raw_plex_item)
                            }
                        }
                    },
                    |raw| {
                        let last_key = raw.last().map(|r| (r.4.clone(), r.0.clone()));
                        let items: Vec<PlexItemRow> =
                            raw.into_iter().map(build_plex_item).collect();
                        Ok((items, last_key))
                    },
                )
                .await?;

            let batch_len = rows.len();
            all.extend(rows);
            cursor = last_key;
            if batch_len < PLEX_CHUNK as usize {
                break;
            }
        }

        Ok(all)
    }

    pub async fn get_plex_item_for_catalog(
        &self,
        catalog_item_id: &str,
    ) -> Result<Option<PlexItemRow>> {
        let cid = catalog_item_id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT rating_key, section_key, item_type, parent_rating_key, title, year,
                                catalog_item_id, catalog_node_id, match_confidence, file_path,
                                guid_json, thumb_path, art_path, view_count, last_viewed_at,
                                added_at, updated_at
                         FROM plex_items
                         WHERE catalog_item_id = ?1 AND item_type IN ('show', 'movie')
                         LIMIT 1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![cid], map_raw_plex_item)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |raw| Ok(raw.map(build_plex_item)),
        )
        .await
    }

    pub async fn get_plex_item_by_rating_key(
        &self,
        rating_key: &str,
    ) -> Result<Option<PlexItemRow>> {
        let rk = rating_key.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT rating_key, section_key, item_type, parent_rating_key, title, year,
                                catalog_item_id, catalog_node_id, match_confidence, file_path,
                                guid_json, thumb_path, art_path, view_count, last_viewed_at,
                                added_at, updated_at
                         FROM plex_items WHERE rating_key = ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![rk], map_raw_plex_item)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |raw| Ok(raw.map(build_plex_item)),
        )
        .await
    }

    /// Resolve `rating_key -> catalog_item_id` for a set of Plex rating keys using
    /// chunked `IN (...)` queries instead of scanning the full `plex_items` table.
    pub async fn resolve_plex_catalog_ids_by_rating_keys(
        &self,
        keys: &[String],
    ) -> Result<HashMap<String, String>> {
        const CHUNK_SIZE: usize = 500;
        let mut unique = HashSet::with_capacity(keys.len());
        let mut deduped = Vec::with_capacity(keys.len());
        for key in keys {
            if !key.is_empty() && unique.insert(key.as_str()) {
                deduped.push(key.clone());
            }
        }
        if deduped.is_empty() {
            return Ok(HashMap::new());
        }

        let mut resolved = HashMap::new();
        for chunk in deduped.chunks(CHUNK_SIZE) {
            let chunk_owned = chunk.to_vec();
            let pairs = self
                .with_conn(move |conn| {
                    let placeholders: String = (1..=chunk_owned.len())
                        .map(|i| format!("?{i}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sql = format!(
                        "SELECT rating_key, catalog_item_id
                         FROM plex_items
                         WHERE rating_key IN ({placeholders})
                           AND catalog_item_id IS NOT NULL"
                    );
                    let mut stmt = conn
                        .prepare(&sql)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map(rusqlite::params_from_iter(chunk_owned.iter()), |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut out = Vec::new();
                    for row in rows {
                        out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                    Ok(out)
                })
                .await?;
            for (rk, cid) in pairs {
                resolved.insert(rk, cid);
            }
        }
        Ok(resolved)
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
        const EXT_CHUNK: i64 = 4_000;
        let mut all = Vec::new();
        let mut cursor = 0i64;

        loop {
            let (rows, last_rowid) = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT rowid, catalog_item_id, scheme, value
                                 FROM external_ids
                                 WHERE rowid > ?1
                                 ORDER BY rowid ASC
                                 LIMIT ?2",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        collect_rows(&mut stmt, params![cursor, EXT_CHUNK], |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                            ))
                        })
                    },
                    move |raw| {
                        let last_rowid = raw.last().map(|r| r.0).unwrap_or(cursor);
                        let items: Vec<monarr_core::ExternalIdRef> = raw
                            .into_iter()
                            .map(|(_, catalog_item_id, scheme_raw, value)| {
                                let scheme = match scheme_raw.as_str() {
                                    "imdb" => monarr_core::ExternalIdScheme::Imdb,
                                    "tmdb" => monarr_core::ExternalIdScheme::Tmdb,
                                    "tvdb" => monarr_core::ExternalIdScheme::Tvdb,
                                    "tvmaze" => monarr_core::ExternalIdScheme::TvMaze,
                                    "anilist" => monarr_core::ExternalIdScheme::AniList,
                                    "mal" => monarr_core::ExternalIdScheme::Mal,
                                    "anidb" => monarr_core::ExternalIdScheme::AniDb,
                                    "musicbrainz_artist" => {
                                        monarr_core::ExternalIdScheme::MusicBrainzArtist
                                    }
                                    "musicbrainz_release_group" => {
                                        monarr_core::ExternalIdScheme::MusicBrainzReleaseGroup
                                    }
                                    "isbn13" => monarr_core::ExternalIdScheme::Isbn13,
                                    "asin" => monarr_core::ExternalIdScheme::Asin,
                                    "comicvine" => monarr_core::ExternalIdScheme::ComicVine,
                                    "mangadex" => monarr_core::ExternalIdScheme::MangaDex,
                                    "stashdb" => monarr_core::ExternalIdScheme::StashDb,
                                    "tpdb" => monarr_core::ExternalIdScheme::Tpdb,
                                    "youtube_channel" => {
                                        monarr_core::ExternalIdScheme::YouTubeChannel
                                    }
                                    _ => monarr_core::ExternalIdScheme::RssFeed,
                                };
                                monarr_core::ExternalIdRef {
                                    catalog_item_id,
                                    scheme,
                                    value,
                                }
                            })
                            .collect();
                        Ok((items, last_rowid))
                    },
                )
                .await?;

            let batch_len = rows.len();
            all.extend(rows);
            if batch_len < EXT_CHUNK as usize {
                break;
            }
            cursor = last_rowid;
        }

        Ok(all)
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

    #[tokio::test]
    async fn resolve_plex_catalog_ids_by_rating_keys_chunks_and_filters_nulls() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let mut items = Vec::with_capacity(605);
        let mut keys = Vec::with_capacity(610);
        for i in 0..605usize {
            let rk = format!("rk-{i}");
            let cid = if i % 5 == 0 {
                None
            } else {
                Some(format!("cat-{i}"))
            };
            items.push(PlexItemRow {
                rating_key: rk.clone(),
                section_key: "1".into(),
                item_type: "movie".into(),
                parent_rating_key: None,
                title: format!("Movie {i}"),
                year: Some(2024),
                catalog_item_id: cid,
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
            });
            keys.push(rk);
        }
        db.upsert_plex_items_batch(&items).await.unwrap();
        keys.push(String::new());
        keys.push("rk-1".into());
        keys.push("missing-rk".into());

        let resolved = db
            .resolve_plex_catalog_ids_by_rating_keys(&keys)
            .await
            .unwrap();
        assert_eq!(resolved.len(), 484);
        assert_eq!(resolved.get("rk-1").map(String::as_str), Some("cat-1"));
        assert_eq!(resolved.get("rk-604").map(String::as_str), Some("cat-604"));
        assert!(!resolved.contains_key("rk-0"));
        assert!(!resolved.contains_key("missing-rk"));
    }
}
