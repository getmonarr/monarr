use crate::{parse_rfc3339_opt_utc, parse_rfc3339_utc, Database};
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result};
use rusqlite::{params, OptionalExtension};
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;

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
    parse_rfc3339_opt_utc(raw.as_deref())
}

fn de_has_nonempty_str<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    struct NonEmptyStrVisitor;
    impl<'de> Visitor<'de> for NonEmptyStrVisitor {
        type Value = bool;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_str<E>(self, v: &str) -> std::result::Result<bool, E> {
            Ok(!v.trim().is_empty())
        }
        fn visit_string<E>(self, v: String) -> std::result::Result<bool, E> {
            Ok(!v.trim().is_empty())
        }
        fn visit_bool<E>(self, _: bool) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_i64<E>(self, _: i64) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_u64<E>(self, _: u64) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_f64<E>(self, _: f64) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_unit<E>(self) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_none<E>(self) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<bool, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(false)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<bool, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(false)
        }
    }
    deserializer.deserialize_any(NonEmptyStrVisitor)
}

fn de_has_u64<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    struct U64Visitor;
    impl<'de> Visitor<'de> for U64Visitor {
        type Value = bool;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_u64<E>(self, _: u64) -> std::result::Result<bool, E> {
            Ok(true)
        }
        fn visit_i64<E>(self, v: i64) -> std::result::Result<bool, E> {
            Ok(v >= 0)
        }
        fn visit_f64<E>(self, _: f64) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_bool<E>(self, _: bool) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_str<E>(self, _: &str) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_string<E>(self, _: String) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_unit<E>(self) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_none<E>(self) -> std::result::Result<bool, E> {
            Ok(false)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<bool, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(false)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<bool, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(false)
        }
    }
    deserializer.deserialize_any(U64Visitor)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CoverageMetaFields {
    #[serde(deserialize_with = "de_has_nonempty_str")]
    poster_url: bool,
    #[serde(deserialize_with = "de_has_nonempty_str")]
    fanart_url: bool,
    #[serde(deserialize_with = "de_has_nonempty_str")]
    overview: bool,
    #[serde(deserialize_with = "de_has_u64")]
    tmdb_id: bool,
    #[serde(deserialize_with = "de_has_u64")]
    tvdb_id: bool,
    #[serde(deserialize_with = "de_has_u64")]
    tvmaze_id: bool,
    #[serde(deserialize_with = "de_has_nonempty_str")]
    imdb_id: bool,
}

type RawArtworkTuple = (
    String,
    String,
    i32,
    String,
    String,
    Option<String>,
    i64,
    Option<i64>,
    Option<i64>,
    Option<String>,
    String,
);

fn map_raw_artwork(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawArtworkTuple> {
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
    ))
}

fn build_artwork_row(r: RawArtworkTuple) -> CatalogArtworkRow {
    CatalogArtworkRow {
        catalog_item_id: r.0,
        kind: r.1,
        season_number: r.2,
        source: r.3,
        source_ref: r.4,
        cache_key: r.5,
        pinned: r.6 != 0,
        width: r.7,
        height: r.8,
        etag: r.9,
        updated_at: parse_rfc3339_utc(&r.10),
    }
}

type RawSyncStateTuple = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    Option<String>,
    Option<String>,
);

fn map_raw_sync_state(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawSyncStateTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
    ))
}

fn build_sync_state_row(r: RawSyncStateTuple) -> MetadataSyncStateRow {
    MetadataSyncStateRow {
        catalog_item_id: r.0,
        provider_used: r.1,
        last_attempted_at: parse_dt_opt(r.2),
        last_succeeded_at: parse_dt_opt(r.3),
        next_retry_at: parse_dt_opt(r.4),
        failure_count: r.5,
        last_error: r.6,
        etag: r.7,
    }
}

impl Database {
    /// Upsert a catalog artwork record on an existing SQLite connection (such as an
    /// active transaction). When `respect_pin` is `true`, an existing row with
    /// `pinned = 1` is preserved and `Ok(false)` is returned.
    pub fn upsert_catalog_artwork_in(
        conn: &rusqlite::Connection,
        r: &CatalogArtworkRow,
        respect_pin: bool,
    ) -> Result<bool> {
        if respect_pin {
            let is_pinned: Option<i64> = conn
                .query_row(
                    "SELECT pinned FROM catalog_artwork
                     WHERE catalog_item_id = ?1 AND kind = ?2 AND season_number = ?3
                     AND EXISTS (SELECT 1 FROM catalog_items c WHERE c.id = catalog_item_id AND NOT monarr_restricted_kind(c.kind))",
                    params![r.catalog_item_id, r.kind, r.season_number],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if is_pinned == Some(1) {
                return Ok(false);
            }
        }
        let changed = conn.execute(
            "INSERT INTO catalog_artwork
                (catalog_item_id, kind, season_number, source, source_ref, cache_key, pinned, width, height, etag, updated_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11 FROM catalog_items
             WHERE id = ?1 AND NOT monarr_restricted_kind(kind)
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
        Ok(changed > 0)
    }

    /// Upsert a catalog artwork record. When `respect_pin` is `true`, an existing
    /// row with `pinned = 1` is preserved and `Ok(false)` is returned.
    pub async fn upsert_catalog_artwork(
        &self,
        row: &CatalogArtworkRow,
        respect_pin: bool,
    ) -> Result<bool> {
        let r = row.clone();
        self.with_conn(move |conn| Self::upsert_catalog_artwork_in(conn, &r, respect_pin))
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
                     WHERE catalog_item_id = ?1 AND kind = ?2 AND season_number = ?3
                         AND EXISTS (SELECT 1 FROM catalog_items c WHERE c.id = catalog_item_id AND NOT monarr_restricted_kind(c.kind))",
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
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT catalog_item_id, kind, season_number, source, source_ref, cache_key, pinned, width, height, etag, updated_at
                         FROM catalog_artwork
                         WHERE catalog_item_id = ?1 AND kind = ?2 AND season_number = ?3
                         AND EXISTS (SELECT 1 FROM catalog_items c WHERE c.id = catalog_item_id AND NOT monarr_restricted_kind(c.kind))",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![item_id, kind, season_number], map_raw_artwork)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |raw| Ok(raw.map(build_artwork_row)),
        )
        .await
    }

    pub async fn list_catalog_artwork_for_item(
        &self,
        item_id: &str,
    ) -> Result<Vec<CatalogArtworkRow>> {
        let item_id = item_id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT catalog_item_id, kind, season_number, source, source_ref, cache_key, pinned, width, height, etag, updated_at
                         FROM catalog_artwork
                         WHERE catalog_item_id = ?1
                         AND EXISTS (SELECT 1 FROM catalog_items c WHERE c.id = catalog_item_id AND NOT monarr_restricted_kind(c.kind))
                         ORDER BY kind ASC, season_number ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![item_id], map_raw_artwork)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            },
            |raw| Ok(raw.into_iter().map(build_artwork_row).collect()),
        )
        .await
    }

    /// Page artwork only, without enumerating seasons or unrelated titles.
    pub async fn catalog_window_artwork(&self, ids: &[&str]) -> Result<Vec<CatalogArtworkRow>> {
        let ids = serde_json::json!(ids).to_string();
        self.with_conn_map(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT catalog_item_id, kind, season_number, source, source_ref, cache_key, pinned, width, height, etag, updated_at
                 FROM catalog_artwork
                 WHERE catalog_item_id IN (SELECT value FROM json_each(?1))
                   AND season_number < 0
                   AND EXISTS (SELECT 1 FROM catalog_items c WHERE c.id = catalog_item_id AND NOT monarr_restricted_kind(c.kind))
                 ORDER BY catalog_item_id, kind, season_number"
            ).map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt.query_map(params![ids], map_raw_artwork)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e| MonarrError::Database(e.to_string()))
        }, |raw| Ok(raw.into_iter().map(build_artwork_row).collect())).await
    }

    pub async fn list_all_catalog_artwork(&self) -> Result<Vec<CatalogArtworkRow>> {
        const ARTWORK_CHUNK: i64 = 1_000;
        let mut all = Vec::new();
        let mut cursor: Option<(String, String, i32)> = None;

        loop {
            let cur = cursor.clone();
            let (rows, last_key) = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = if cur.is_some() {
                            conn.prepare_cached(
                                "SELECT catalog_item_id, kind, season_number, source, source_ref, cache_key, pinned, width, height, etag, updated_at
                                 FROM catalog_artwork
                                 WHERE (catalog_item_id, kind, season_number) > (?1, ?2, ?3)
                                   AND EXISTS (SELECT 1 FROM catalog_items c WHERE c.id = catalog_item_id AND NOT monarr_restricted_kind(c.kind))
                                 ORDER BY catalog_item_id ASC, kind ASC, season_number ASC
                                 LIMIT ?4",
                            )
                        } else {
                            conn.prepare_cached(
                                "SELECT catalog_item_id, kind, season_number, source, source_ref, cache_key, pinned, width, height, etag, updated_at
                                 FROM catalog_artwork
                                 WHERE EXISTS (SELECT 1 FROM catalog_items c WHERE c.id = catalog_item_id AND NOT monarr_restricted_kind(c.kind))
                                 ORDER BY catalog_item_id ASC, kind ASC, season_number ASC
                                 LIMIT ?1",
                            )
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let rows = if let Some((cid, kind, season)) = cur {
                            stmt.query_map(
                                params![cid, kind, season, ARTWORK_CHUNK],
                                map_raw_artwork,
                            )
                        } else {
                            stmt.query_map(params![ARTWORK_CHUNK], map_raw_artwork)
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let mut out = Vec::new();
                        for r in rows {
                            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                        Ok(out)
                    },
                    |raw| {
                        let last_key = raw.last().map(|r| (r.0.clone(), r.1.clone(), r.2));
                        let out: Vec<CatalogArtworkRow> =
                            raw.into_iter().map(build_artwork_row).collect();
                        Ok((out, last_key))
                    },
                )
                .await?;

            let batch_len = rows.len();
            all.extend(rows);
            cursor = last_key;
            if batch_len < ARTWORK_CHUNK as usize {
                break;
            }
        }

        Ok(all)
    }

    pub async fn upsert_metadata_sync_state(&self, row: &MetadataSyncStateRow) -> Result<()> {
        let r = row.clone();
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "INSERT INTO metadata_sync_state
                    (catalog_item_id, provider_used, last_attempted_at, last_succeeded_at, next_retry_at, failure_count, last_error, etag)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 FROM catalog_items
                 WHERE id = ?1 AND NOT monarr_restricted_kind(kind)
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
            if changed == 0 {
                return Err(MonarrError::NotFound("catalog item".into()));
            }
            Ok(())
        })
        .await
    }

    pub async fn get_metadata_sync_state(
        &self,
        item_id: &str,
    ) -> Result<Option<MetadataSyncStateRow>> {
        let item_id = item_id.to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT catalog_item_id, provider_used, last_attempted_at, last_succeeded_at, next_retry_at, failure_count, last_error, etag
                         FROM metadata_sync_state WHERE catalog_item_id = ?1
                         AND EXISTS (SELECT 1 FROM catalog_items c WHERE c.id = catalog_item_id AND NOT monarr_restricted_kind(c.kind))",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                stmt.query_row(params![item_id], map_raw_sync_state)
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            },
            |raw| Ok(raw.map(build_sync_state_row)),
        )
        .await
    }

    pub async fn list_metadata_sync_states(&self) -> Result<Vec<MetadataSyncStateRow>> {
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT catalog_item_id, provider_used, last_attempted_at, last_succeeded_at, next_retry_at, failure_count, last_error, etag
                         FROM metadata_sync_state
                         WHERE EXISTS (SELECT 1 FROM catalog_items c WHERE c.id = catalog_item_id AND NOT monarr_restricted_kind(c.kind))",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], map_raw_sync_state)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            },
            |raw| Ok(raw.into_iter().map(build_sync_state_row).collect()),
        )
        .await
    }

    pub async fn metadata_coverage_stats(&self) -> Result<MetadataCoverageStats> {
        const CATALOG_CHUNK: i64 = 100;
        const INDEX_CHUNK: i64 = 1_000;

        let now = Utc::now();
        let pinned_count: usize = self
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT COUNT(*) FROM catalog_artwork WHERE pinned != 0
                        AND EXISTS (SELECT 1 FROM catalog_items c WHERE c.id = catalog_item_id AND NOT monarr_restricted_kind(c.kind))")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let count: i64 = stmt
                    .query_row([], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(usize::try_from(count.max(0)).unwrap_or(0))
            })
            .await?;

        let mut art_posters = HashSet::<String>::new();
        let mut art_fanarts = HashSet::<String>::new();
        for kind in ["poster", "fanart"] {
            let mut art_cursor: Option<String> = None;
            loop {
                let cur = art_cursor.clone();
                let chunk = self
                    .with_conn(move |conn| {
                        let mut stmt = if cur.is_some() {
                            conn.prepare_cached(
                                "SELECT catalog_item_id
                                 FROM catalog_artwork
                                 WHERE kind = ?1 AND catalog_item_id > ?2
                                 GROUP BY catalog_item_id
                                 ORDER BY catalog_item_id ASC
                                 LIMIT ?3",
                            )
                        } else {
                            conn.prepare_cached(
                                "SELECT catalog_item_id
                                 FROM catalog_artwork
                                 WHERE kind = ?1
                                 GROUP BY catalog_item_id
                                 ORDER BY catalog_item_id ASC
                                 LIMIT ?2",
                            )
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let mut out = Vec::new();
                        if let Some(last_id) = cur {
                            let rows = stmt
                                .query_map(params![kind, last_id, INDEX_CHUNK], |row| {
                                    row.get::<_, String>(0)
                                })
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            for r in rows {
                                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                            }
                        } else {
                            let rows = stmt
                                .query_map(params![kind, INDEX_CHUNK], |row| {
                                    row.get::<_, String>(0)
                                })
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            for r in rows {
                                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                            }
                        }
                        Ok(out)
                    })
                    .await?;
                let batch_len = chunk.len();
                if let Some(last) = chunk.last() {
                    art_cursor = Some(last.clone());
                }
                if kind == "poster" {
                    art_posters.extend(chunk);
                } else {
                    art_fanarts.extend(chunk);
                }
                if batch_len < INDEX_CHUNK as usize {
                    break;
                }
            }
        }

        let mut ext_ids = HashSet::<String>::new();
        let mut ext_cursor: Option<String> = None;
        loop {
            let cur = ext_cursor.clone();
            let chunk = self
                .with_conn(move |conn| {
                    let mut stmt = if cur.is_some() {
                        conn.prepare_cached(
                            "SELECT catalog_item_id
                             FROM external_ids
                             WHERE catalog_item_id > ?1
                             GROUP BY catalog_item_id
                             ORDER BY catalog_item_id ASC
                             LIMIT ?2",
                        )
                    } else {
                        conn.prepare_cached(
                            "SELECT catalog_item_id
                             FROM external_ids
                             GROUP BY catalog_item_id
                             ORDER BY catalog_item_id ASC
                             LIMIT ?1",
                        )
                    }
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut out = Vec::new();
                    if let Some(last_id) = cur {
                        let rows = stmt
                            .query_map(params![last_id, INDEX_CHUNK], |row| row.get::<_, String>(0))
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for r in rows {
                            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                    } else {
                        let rows = stmt
                            .query_map(params![INDEX_CHUNK], |row| row.get::<_, String>(0))
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for r in rows {
                            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                    }
                    Ok(out)
                })
                .await?;
            let batch_len = chunk.len();
            if let Some(last) = chunk.last() {
                ext_cursor = Some(last.clone());
            }
            ext_ids.extend(chunk);
            if batch_len < INDEX_CHUNK as usize {
                break;
            }
        }

        let mut sync_blocked = HashSet::<String>::new();
        let mut retry_cursor: Option<(String, String)> = None;
        loop {
            let cur = retry_cursor.clone();
            let chunk = self
                .with_conn(move |conn| {
                    let mut stmt = if cur.is_some() {
                        conn.prepare_cached(
                            "SELECT next_retry_at, catalog_item_id
                             FROM metadata_sync_state
                             WHERE next_retry_at IS NOT NULL
                               AND (next_retry_at, catalog_item_id) > (?1, ?2)
                             ORDER BY next_retry_at ASC, catalog_item_id ASC
                             LIMIT ?3",
                        )
                    } else {
                        conn.prepare_cached(
                            "SELECT next_retry_at, catalog_item_id
                             FROM metadata_sync_state
                             WHERE next_retry_at IS NOT NULL
                             ORDER BY next_retry_at ASC, catalog_item_id ASC
                             LIMIT ?1",
                        )
                    }
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let mut out = Vec::new();
                    if let Some((last_retry, last_id)) = cur {
                        let rows = stmt
                            .query_map(params![last_retry, last_id, INDEX_CHUNK], |row| {
                                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                            })
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for r in rows {
                            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                    } else {
                        let rows = stmt
                            .query_map(params![INDEX_CHUNK], |row| {
                                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                            })
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for r in rows {
                            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                    }
                    Ok(out)
                })
                .await?;
            let batch_len = chunk.len();
            if let Some(last) = chunk.last() {
                retry_cursor = Some(last.clone());
            }
            for (retry_raw, id) in chunk {
                if let Some(next_dt) = parse_rfc3339_opt_utc(Some(&retry_raw)) {
                    if next_dt > now {
                        sync_blocked.insert(id);
                    }
                }
            }
            if batch_len < INDEX_CHUNK as usize {
                break;
            }
        }

        let art_posters = std::sync::Arc::new(art_posters);
        let art_fanarts = std::sync::Arc::new(art_fanarts);
        let ext_ids = std::sync::Arc::new(ext_ids);
        let sync_blocked = std::sync::Arc::new(sync_blocked);

        let mut stats = MetadataCoverageStats {
            pinned_artwork_count: pinned_count,
            ..Default::default()
        };
        let mut cursor: Option<String> = None;

        loop {
            let cur = cursor.clone();
            let posters = art_posters.clone();
            let fanarts = art_fanarts.clone();
            let exts = ext_ids.clone();
            let blocked = sync_blocked.clone();

            let (batch_len, last_id, chunk_stats) = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = if cur.is_some() {
                            conn.prepare_cached(
                                "SELECT id, metadata_json
                                 FROM catalog_items
                                 WHERE kind IN ('tv', 'movie') AND id > ?1
                                 ORDER BY id ASC
                                 LIMIT ?2",
                            )
                        } else {
                            conn.prepare_cached(
                                "SELECT id, metadata_json
                                 FROM catalog_items
                                 WHERE kind IN ('tv', 'movie')
                                 ORDER BY id ASC
                                 LIMIT ?1",
                            )
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let map_row =
                            |row: &rusqlite::Row<'_>| -> rusqlite::Result<(String, String)> {
                                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                            };
                        let rows = if let Some(last_id) = cur {
                            stmt.query_map(params![last_id, CATALOG_CHUNK], map_row)
                        } else {
                            stmt.query_map(params![CATALOG_CHUNK], map_row)
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let mut out = Vec::new();
                        for r in rows {
                            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                        Ok(out)
                    },
                    move |catalog_rows| {
                        let batch_len = catalog_rows.len();
                        let last_id = catalog_rows.last().map(|(id, _)| id.clone());
                        let mut cs = MetadataCoverageStats {
                            total_items: batch_len,
                            ..Default::default()
                        };
                        for (id, meta_raw) in catalog_rows {
                            let meta: CoverageMetaFields =
                                serde_json::from_str(&meta_raw).unwrap_or_default();
                            let has_poster = meta.poster_url || posters.contains(&id);
                            let has_fanart = meta.fanart_url || fanarts.contains(&id);
                            let has_overview = meta.overview;
                            let has_ext = meta.tmdb_id
                                || meta.tvdb_id
                                || meta.tvmaze_id
                                || meta.imdb_id
                                || exts.contains(&id);

                            if !has_poster {
                                cs.missing_poster += 1;
                            }
                            if !has_fanart {
                                cs.missing_fanart += 1;
                            }
                            if !has_overview {
                                cs.missing_overview += 1;
                            }
                            if !has_ext {
                                cs.missing_external_ids += 1;
                            }
                            if (!has_poster || !has_fanart || !has_overview || !has_ext)
                                && !blocked.contains(&id)
                            {
                                cs.due_backfill_count += 1;
                            }
                        }
                        Ok((batch_len, last_id, cs))
                    },
                )
                .await?;

            stats.total_items += chunk_stats.total_items;
            stats.missing_poster += chunk_stats.missing_poster;
            stats.missing_fanart += chunk_stats.missing_fanart;
            stats.missing_overview += chunk_stats.missing_overview;
            stats.missing_external_ids += chunk_stats.missing_external_ids;
            stats.due_backfill_count += chunk_stats.due_backfill_count;

            cursor = last_id;
            if batch_len < CATALOG_CHUNK as usize {
                break;
            }
        }

        Ok(stats)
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

        // Old snapshots can contain disabled records with cached artwork.
        assert!(db.upsert_catalog_artwork(&pinned_row, false).await.unwrap());
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'xxx' WHERE id = 'mov-meta-1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(db
            .get_catalog_artwork(&item.id, "poster", -1)
            .await
            .unwrap()
            .is_none());
        assert!(db
            .list_catalog_artwork_for_item(&item.id)
            .await
            .unwrap()
            .is_empty());
        assert!(db.list_all_catalog_artwork().await.unwrap().is_empty());
        assert!(!db
            .unpin_catalog_artwork(&item.id, "poster", -1)
            .await
            .unwrap());
        assert!(!db
            .upsert_catalog_artwork(&overwrite_attempt, false)
            .await
            .unwrap());
        assert!(db
            .get_metadata_sync_state(&item.id)
            .await
            .unwrap()
            .is_none());
        assert!(db.list_metadata_sync_states().await.unwrap().is_empty());
        assert!(db.upsert_metadata_sync_state(&sync_row).await.is_err());
        assert_eq!(
            db.metadata_coverage_stats()
                .await
                .unwrap()
                .pinned_artwork_count,
            0
        );
    }

    #[tokio::test]
    async fn coverage_stats_zero_dom_handles_edge_case_metadata_json() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();

        let mk_item = |id: &str, kind: MediaKind, meta: serde_json::Value| CatalogItem {
            id: id.to_string(),
            kind,
            title: id.to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: PathBuf::from("/media"),
            status: "wanted".to_string(),
            metadata_json: meta,
            created_at: now,
            updated_at: now,
        };

        // 1. Blank poster_url, numeric tmdb_id=0 (valid u64 -> has_ext=true), overview present
        db.upsert_catalog_item(&mk_item(
            "tv-edge-1",
            MediaKind::Tv,
            json!({
                "poster_url": "   ",
                "fanart_url": null,
                "overview": "Plot",
                "tmdb_id": 0,
                "extra": { "nested": [1, 2, 3] }
            }),
        ))
        .await
        .unwrap();

        // 2. Negative tvdb_id (-1) & wrong types must not fail or count as present
        db.upsert_catalog_item(&mk_item(
            "mov-edge-2",
            MediaKind::Movie,
            json!({
                "poster_url": 123,
                "fanart_url": "https://img/f.jpg",
                "overview": "",
                "tvdb_id": -1,
                "imdb_id": "  "
            }),
        ))
        .await
        .unwrap();

        // 3. Non-video item ("music") should be ignored by SQL filter
        db.upsert_catalog_item(&mk_item(
            "music-ignored",
            MediaKind::Music,
            json!({ "overview": "Album" }),
        ))
        .await
        .unwrap();

        // 4. Malformed raw metadata_json must fall back safely via unwrap_or_default()
        db.upsert_catalog_item(&mk_item("mov-bad-json", MediaKind::Movie, json!({})))
            .await
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET metadata_json = '{not-valid-json' WHERE id = 'mov-bad-json'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let cov = db.metadata_coverage_stats().await.unwrap();
        assert_eq!(cov.total_items, 3);
        assert_eq!(cov.missing_poster, 3);
        assert_eq!(cov.missing_fanart, 2);
        assert_eq!(cov.missing_overview, 2);
        assert_eq!(cov.missing_external_ids, 2);
        assert_eq!(cov.due_backfill_count, 3);
    }

    #[tokio::test]
    async fn upsert_catalog_artwork_in_rolls_back_with_immediate_transaction() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let item = CatalogItem {
            id: "mov-tx-rollback-1".to_string(),
            kind: MediaKind::Movie,
            title: "Dune".to_string(),
            year: Some(2021),
            external_id: Some("tmdb:438631".to_string()),
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: PathBuf::from("/media/movies"),
            status: "wanted".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();

        let artwork = CatalogArtworkRow {
            catalog_item_id: item.id.clone(),
            kind: "poster".to_string(),
            season_number: -1,
            source: "tmdb".to_string(),
            source_ref: "https://image.tmdb.org/t/p/w342/dune.jpg".to_string(),
            cache_key: Some("mov-tx-rollback-1:poster:-1".to_string()),
            pinned: false,
            width: Some(342),
            height: Some(513),
            etag: None,
            updated_at: now,
        };

        let art_for_tx = artwork.clone();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let inserted = Database::upsert_catalog_artwork_in(&tx, &art_for_tx, true)?;
            assert!(inserted);
            tx.rollback()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        assert!(db
            .get_catalog_artwork(&item.id, "poster", -1)
            .await
            .unwrap()
            .is_none());
    }
}
