use crate::Database;
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogArtworkRow {
    pub catalog_item_id: String,
    pub kind: String,
    pub season_number: i32,
    pub source: String,
    pub source_ref: String,
    pub cache_key: Option<String>,
    pub pinned: bool,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub etag: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataSyncStateRow {
    pub catalog_item_id: String,
    pub provider_used: Option<String>,
    pub last_attempted_at: Option<DateTime<Utc>>,
    pub last_succeeded_at: Option<DateTime<Utc>>,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub failure_count: i64,
    pub last_error: Option<String>,
    pub etag: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataCoverageStats {
    pub total_items: usize,
    pub missing_poster: usize,
    pub missing_fanart: usize,
    pub missing_overview: usize,
    pub missing_external_ids: usize,
    pub pinned_artwork_count: usize,
    pub due_backfill_count: usize,
}

fn parse_dt_opt(raw: Option<String>) -> Option<DateTime<Utc>> {
    raw.and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|d| d.with_timezone(&Utc))
}

fn map_artwork_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CatalogArtworkRow> {
    let pinned_i: i64 = row.get(6)?;
    let updated_raw: String = row.get(10)?;
    let updated_at = DateTime::parse_from_rfc3339(&updated_raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    Ok(CatalogArtworkRow {
        catalog_item_id: row.get(0)?,
        kind: row.get(1)?,
        season_number: row.get(2)?,
        source: row.get(3)?,
        source_ref: row.get(4)?,
        cache_key: row.get(5)?,
        pinned: pinned_i != 0,
        width: row.get(7)?,
        height: row.get(8)?,
        etag: row.get(9)?,
        updated_at,
    })
}

fn map_sync_state_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MetadataSyncStateRow> {
    Ok(MetadataSyncStateRow {
        catalog_item_id: row.get(0)?,
        provider_used: row.get(1)?,
        last_attempted_at: parse_dt_opt(row.get(2)?),
        last_succeeded_at: parse_dt_opt(row.get(3)?),
        next_retry_at: parse_dt_opt(row.get(4)?),
        failure_count: row.get(5)?,
        last_error: row.get(6)?,
        etag: row.get(7)?,
    })
}

impl Database {
    /// Upsert a catalog artwork record. When `respect_pin` is `true`, an existing
    /// row with `pinned = 1` is preserved and `Ok(false)` is returned.
    pub async fn upsert_catalog_artwork(
        &self,
        row: &CatalogArtworkRow,
        respect_pin: bool,
    ) -> Result<bool> {
        let r = row.clone();
        self.with_conn(move |conn| {
            if respect_pin {
                let is_pinned: Option<i64> = conn
                    .query_row(
                        "SELECT pinned FROM catalog_artwork
                         WHERE catalog_item_id = ?1 AND kind = ?2 AND season_number = ?3",
                        params![r.catalog_item_id, r.kind, r.season_number],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if is_pinned == Some(1) {
                    return Ok(false);
                }
            }
            conn.execute(
                "INSERT INTO catalog_artwork
                    (catalog_item_id, kind, season_number, source, source_ref, cache_key, pinned, width, height, etag, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(catalog_item_id, kind, season_number) DO UPDATE SET
                    source = excluded.source,
                    source_ref = excluded.source_ref,
                    cache_key = excluded.cache_key,
                    pinned = excluded.pinned,
                    width = excluded.width,
                    height = excluded.height,
                    etag = excluded.etag,
                    updated_at = excluded.updated_at",
                params![
                    r.catalog_item_id,
                    r.kind,
                    r.season_number,
                    r.source,
                    r.source_ref,
                    r.cache_key,
                    if r.pinned { 1 } else { 0 },
                    r.width,
                    r.height,
                    r.etag,
                    r.updated_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(true)
        })
        .await
    }

    pub async fn unpin_catalog_artwork(
        &self,
        item_id: &str,
        kind: &str,
        season_number: i32,
    ) -> Result<bool> {
        let item_id = item_id.to_string();
        let kind = kind.to_string();
        self.with_conn(move |conn| {
            let changed = conn
                .execute(
                    "UPDATE catalog_artwork SET pinned = 0, updated_at = ?4
                     WHERE catalog_item_id = ?1 AND kind = ?2 AND season_number = ?3",
                    params![item_id, kind, season_number, Utc::now().to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn get_catalog_artwork(
        &self,
        item_id: &str,
        kind: &str,
        season_number: i32,
    ) -> Result<Option<CatalogArtworkRow>> {
        let item_id = item_id.to_string();
        let kind = kind.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT catalog_item_id, kind, season_number, source, source_ref, cache_key, pinned, width, height, etag, updated_at
                 FROM catalog_artwork
                 WHERE catalog_item_id = ?1 AND kind = ?2 AND season_number = ?3",
                params![item_id, kind, season_number],
                map_artwork_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_catalog_artwork_for_item(
        &self,
        item_id: &str,
    ) -> Result<Vec<CatalogArtworkRow>> {
        let item_id = item_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT catalog_item_id, kind, season_number, source, source_ref, cache_key, pinned, width, height, etag, updated_at
                     FROM catalog_artwork
                     WHERE catalog_item_id = ?1
                     ORDER BY kind ASC, season_number ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![item_id], map_artwork_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn list_all_catalog_artwork(&self) -> Result<Vec<CatalogArtworkRow>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT catalog_item_id, kind, season_number, source, source_ref, cache_key, pinned, width, height, etag, updated_at
                     FROM catalog_artwork",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_artwork_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn upsert_metadata_sync_state(&self, row: &MetadataSyncStateRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO metadata_sync_state
                    (catalog_item_id, provider_used, last_attempted_at, last_succeeded_at, next_retry_at, failure_count, last_error, etag)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(catalog_item_id) DO UPDATE SET
                    provider_used = excluded.provider_used,
                    last_attempted_at = excluded.last_attempted_at,
                    last_succeeded_at = COALESCE(excluded.last_succeeded_at, metadata_sync_state.last_succeeded_at),
                    next_retry_at = excluded.next_retry_at,
                    failure_count = excluded.failure_count,
                    last_error = excluded.last_error,
                    etag = COALESCE(excluded.etag, metadata_sync_state.etag)",
                params![
                    r.catalog_item_id,
                    r.provider_used,
                    r.last_attempted_at.map(|d| d.to_rfc3339()),
                    r.last_succeeded_at.map(|d| d.to_rfc3339()),
                    r.next_retry_at.map(|d| d.to_rfc3339()),
                    r.failure_count,
                    r.last_error,
                    r.etag,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn get_metadata_sync_state(
        &self,
        item_id: &str,
    ) -> Result<Option<MetadataSyncStateRow>> {
        let item_id = item_id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT catalog_item_id, provider_used, last_attempted_at, last_succeeded_at, next_retry_at, failure_count, last_error, etag
                 FROM metadata_sync_state WHERE catalog_item_id = ?1",
                params![item_id],
                map_sync_state_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_metadata_sync_states(&self) -> Result<Vec<MetadataSyncStateRow>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT catalog_item_id, provider_used, last_attempted_at, last_succeeded_at, next_retry_at, failure_count, last_error, etag
                     FROM metadata_sync_state",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], map_sync_state_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn metadata_coverage_stats(&self) -> Result<MetadataCoverageStats> {
        self.with_conn(move |conn| {
            let mut art_posters = HashSet::<String>::new();
            let mut art_fanarts = HashSet::<String>::new();
            let mut pinned_count = 0usize;
            {
                let mut stmt = conn
                    .prepare("SELECT catalog_item_id, kind, pinned FROM catalog_artwork")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows.flatten() {
                    if r.1 == "poster" {
                        art_posters.insert(r.0.clone());
                    } else if r.1 == "fanart" {
                        art_fanarts.insert(r.0.clone());
                    }
                    if r.2 != 0 {
                        pinned_count += 1;
                    }
                }
            }

            let mut ext_ids = HashSet::<String>::new();
            {
                let mut stmt = conn
                    .prepare("SELECT DISTINCT catalog_item_id FROM external_ids")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows.flatten() {
                    ext_ids.insert(r);
                }
            }

            let now = Utc::now();
            let mut sync_blocked = HashSet::<String>::new();
            {
                let mut stmt = conn
                    .prepare("SELECT catalog_item_id, next_retry_at FROM metadata_sync_state")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows.flatten() {
                    if let Some(next_dt) = parse_dt_opt(r.1) {
                        if next_dt > now {
                            sync_blocked.insert(r.0);
                        }
                    }
                }
            }

            let mut stats = MetadataCoverageStats {
                pinned_artwork_count: pinned_count,
                ..Default::default()
            };
            let mut stmt = conn
                .prepare("SELECT id, kind, metadata_json FROM catalog_items")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in rows.flatten() {
                if !matches!(r.1.as_str(), "tv" | "movie") {
                    continue;
                }
                stats.total_items += 1;
                let meta: serde_json::Value =
                    serde_json::from_str(&r.2).unwrap_or_else(|_| serde_json::json!({}));
                let has_poster = art_posters.contains(&r.0)
                    || meta
                        .get("poster_url")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty());
                let has_fanart = art_fanarts.contains(&r.0)
                    || meta
                        .get("fanart_url")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty());
                let has_overview = meta
                    .get("overview")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty());
                let has_ext = ext_ids.contains(&r.0)
                    || meta.get("tmdb_id").and_then(|v| v.as_u64()).is_some()
                    || meta.get("tvdb_id").and_then(|v| v.as_u64()).is_some()
                    || meta.get("tvmaze_id").and_then(|v| v.as_u64()).is_some()
                    || meta
                        .get("imdb_id")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty());

                if !has_poster {
                    stats.missing_poster += 1;
                }
                if !has_fanart {
                    stats.missing_fanart += 1;
                }
                if !has_overview {
                    stats.missing_overview += 1;
                }
                if !has_ext {
                    stats.missing_external_ids += 1;
                }
                if (!has_poster || !has_fanart || !has_overview || !has_ext)
                    && !sync_blocked.contains(&r.0)
                {
                    stats.due_backfill_count += 1;
                }
            }
            Ok(stats)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{CatalogItem, MediaKind};
    use serde_json::json;
    use std::path::PathBuf;

    #[tokio::test]
    async fn metadata_artwork_pin_and_sync_state_round_trip() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let item = CatalogItem {
            id: "mov-meta-1".to_string(),
            kind: MediaKind::Movie,
            title: "Arrival".to_string(),
            year: Some(2016),
            external_id: Some("tmdb:329865".to_string()),
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: PathBuf::from("/media/movies"),
            status: "wanted".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();

        let pinned_row = CatalogArtworkRow {
            catalog_item_id: "mov-meta-1".to_string(),
            kind: "poster".to_string(),
            season_number: -1,
            source: "custom".to_string(),
            source_ref: "https://image.tmdb.org/t/p/w342/pinned.jpg".to_string(),
            cache_key: Some("mov-meta-1:poster:-1".to_string()),
            pinned: true,
            width: Some(342),
            height: Some(513),
            etag: None,
            updated_at: now,
        };
        assert!(db.upsert_catalog_artwork(&pinned_row, true).await.unwrap());

        // Attempting non-forced refresh must respect pin=1.
        let overwrite_attempt = CatalogArtworkRow {
            source: "tmdb".to_string(),
            source_ref: "https://image.tmdb.org/t/p/w342/auto.jpg".to_string(),
            pinned: false,
            ..pinned_row.clone()
        };
        assert!(!db
            .upsert_catalog_artwork(&overwrite_attempt, true)
            .await
            .unwrap());
        let stored = db
            .get_catalog_artwork("mov-meta-1", "poster", -1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.source, "custom");
        assert!(stored.pinned);

        // Unpin then allow auto update.
        assert!(db
            .unpin_catalog_artwork("mov-meta-1", "poster", -1)
            .await
            .unwrap());
        assert!(db
            .upsert_catalog_artwork(&overwrite_attempt, true)
            .await
            .unwrap());
        let stored2 = db
            .get_catalog_artwork("mov-meta-1", "poster", -1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored2.source, "tmdb");
        assert!(!stored2.pinned);

        // Sync state round-trip & coverage stats.
        let sync_row = MetadataSyncStateRow {
            catalog_item_id: "mov-meta-1".to_string(),
            provider_used: Some("tmdb".to_string()),
            last_attempted_at: Some(now),
            last_succeeded_at: Some(now),
            next_retry_at: None,
            failure_count: 0,
            last_error: None,
            etag: Some("W/\"123\"".to_string()),
        };
        db.upsert_metadata_sync_state(&sync_row).await.unwrap();
        let got_sync = db
            .get_metadata_sync_state("mov-meta-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got_sync.provider_used.as_deref(), Some("tmdb"));

        let cov = db.metadata_coverage_stats().await.unwrap();
        assert_eq!(cov.total_items, 1);
        assert_eq!(cov.missing_poster, 0);
        assert_eq!(cov.missing_fanart, 1);
        assert_eq!(cov.missing_overview, 1);
    }
}
