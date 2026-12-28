use crate::{collect_rows, parse_rfc3339_opt_utc, parse_rfc3339_utc, Database};
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result};
use ring::digest::{digest, SHA256};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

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

const PLEX_ITEM_COLUMNS: &str =
    "rating_key, section_key, item_type, parent_rating_key, title, year,
    catalog_item_id, catalog_node_id, match_confidence, file_path,
    guid_json, thumb_path, art_path, view_count, last_viewed_at,
    added_at, updated_at";

const PLEX_ITEM_VISIBLE_PREDICATE: &str = "(
    NOT (
        (
            plex_items.catalog_item_id IS NOT NULL
            AND TRIM(plex_items.catalog_item_id) != ''
            AND EXISTS (
                SELECT 1
                FROM catalog_items c
                WHERE TRIM(c.id) = TRIM(plex_items.catalog_item_id)
                  AND monarr_restricted_kind(c.kind)
            )
        )
        OR (
            plex_items.catalog_node_id IS NOT NULL
            AND TRIM(plex_items.catalog_node_id) != ''
            AND EXISTS (
                SELECT 1
                FROM catalog_nodes n
                JOIN catalog_items c ON TRIM(c.id) = TRIM(n.catalog_item_id)
                WHERE TRIM(n.id) = TRIM(plex_items.catalog_node_id)
                  AND monarr_restricted_kind(c.kind)
            )
        )
    )
)";

const KV_ACTIVE_SERVER_SCOPE: &str = "plex.active_server_scope.v1";
const KV_SERVER_SNAPSHOT_PREFIX: &str = "plex.sync_snapshot.v1.";
const KV_SCOPED_PROJECTION_PREFIX: &str = "plex.history_projection.v1.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedCombinedHistorySnapshot {
    pub plex_observed: u64,
    pub local_stops: u64,
    pub projection_complete: bool,
    pub watermark_epoch: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ProjectionCompleteness {
    Unknown,
    Complete,
}

#[derive(Debug, Deserialize)]
struct StoredProjectedEvent {
    section_key: String,
    account_id: String,
    viewed_at_epoch: i64,
}

#[derive(Debug, Deserialize)]
struct ScopedHistoryProjectionState {
    server_scope_fp: String,
    account_scope_fp: String,
    completeness: ProjectionCompleteness,
    #[serde(default)]
    per_library_watermarks: BTreeMap<String, i64>,
    #[serde(default)]
    events: BTreeMap<String, StoredProjectedEvent>,
}

#[derive(Debug, Deserialize)]
struct PlexSectionSnapshot {
    section_key: String,
    uuid: Option<String>,
    item_count: usize,
    rating_keys: Vec<String>,
    last_complete_sync_at: String,
}

#[derive(Debug, Deserialize)]
struct PlexServerSnapshot {
    server_scope: String,
    sections: BTreeMap<String, PlexSectionSnapshot>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let sum = digest(&SHA256, bytes);
    let mut hex = String::with_capacity(sum.as_ref().len() * 2);
    for b in sum.as_ref() {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn validate_scoped_ident(raw: &str) -> bool {
    !raw.is_empty() && raw == raw.trim() && !raw.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn validate_scoped_local_stop_params(
    server_scope: &str,
    section_key: &str,
    section_uuid: &str,
    local_profile: &str,
) -> Result<()> {
    if !validate_scoped_ident(server_scope)
        || !validate_scoped_ident(section_key)
        || !validate_scoped_ident(section_uuid)
        || !validate_scoped_ident(local_profile)
    {
        return Err(MonarrError::Policy(
            "invalid scoped local stop query parameters".into(),
        ));
    }
    let Some(machine_id) = server_scope.strip_prefix("machine:") else {
        return Err(MonarrError::Policy(
            "scoped local stop count requires machine server scope".into(),
        ));
    };
    if !validate_scoped_ident(machine_id) {
        return Err(MonarrError::Policy(
            "invalid scoped local stop query parameters".into(),
        ));
    }
    Ok(())
}

fn projection_kv_key(server_scope: &str, account_scope: &str) -> String {
    let canonical = serde_json::json!({
        "server": server_scope,
        "account": Some(account_scope),
    });
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    format!("{KV_SCOPED_PROJECTION_PREFIX}{}", sha256_hex(&bytes))
}

fn account_scope_fingerprint(account_scope: &str) -> String {
    let canonical = serde_json::json!({ "account": Some(account_scope) });
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    sha256_hex(&bytes)
}

fn get_kv_json_tx(tx: &rusqlite::Transaction<'_>, key: &str) -> Result<Option<String>> {
    tx.query_row(
        "SELECT value_json FROM kv_settings WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| MonarrError::Database(e.to_string()))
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
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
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

    /// Retain the same tie order and visibility rules as the full Plex library.
    pub async fn plex_window_items(&self, ids: &[&str]) -> Result<Vec<PlexItemRow>> {
        let ids = serde_json::json!(ids).to_string();
        self.with_conn_map(
            move |conn| {
                let mut stmt = conn
                    .prepare_cached(&format!(
                        "SELECT {PLEX_ITEM_COLUMNS} FROM plex_items
                 WHERE catalog_item_id IN (SELECT value FROM json_each(?1))
                 AND {PLEX_ITEM_VISIBLE_PREDICATE} ORDER BY title, rating_key"
                    ))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                collect_rows(&mut stmt, params![ids], map_raw_plex_item)
            },
            |raw| Ok(raw.into_iter().map(build_plex_item).collect()),
        )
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
                                format!(
                                    "SELECT {PLEX_ITEM_COLUMNS}
                                     FROM plex_items
                                     WHERE section_key = ?1
                                       AND (title, rating_key) > (?2, ?3)
                                       AND {PLEX_ITEM_VISIBLE_PREDICATE}
                                     ORDER BY title ASC, rating_key ASC
                                     LIMIT ?4"
                                )
                            }
                            (true, false) => {
                                format!(
                                    "SELECT {PLEX_ITEM_COLUMNS}
                                     FROM plex_items
                                     WHERE section_key = ?1
                                       AND {PLEX_ITEM_VISIBLE_PREDICATE}
                                     ORDER BY title ASC, rating_key ASC
                                     LIMIT ?2"
                                )
                            }
                            (false, true) => {
                                format!(
                                    "SELECT {PLEX_ITEM_COLUMNS}
                                     FROM plex_items
                                     WHERE (title, rating_key) > (?1, ?2)
                                       AND {PLEX_ITEM_VISIBLE_PREDICATE}
                                     ORDER BY title ASC, rating_key ASC
                                     LIMIT ?3"
                                )
                            }
                            (false, false) => {
                                format!(
                                    "SELECT {PLEX_ITEM_COLUMNS}
                                     FROM plex_items
                                     WHERE {PLEX_ITEM_VISIBLE_PREDICATE}
                                     ORDER BY title ASC, rating_key ASC
                                     LIMIT ?1"
                                )
                            }
                        };
                        let mut stmt = conn
                            .prepare_cached(&sql)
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
                let sql = format!(
                    "SELECT {PLEX_ITEM_COLUMNS}
                     FROM plex_items
                     WHERE catalog_item_id = ?1 AND item_type IN ('show', 'movie')
                       AND {PLEX_ITEM_VISIBLE_PREDICATE}
                     LIMIT 1"
                );
                let mut stmt = conn
                    .prepare_cached(&sql)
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
                let sql = format!(
                    "SELECT {PLEX_ITEM_COLUMNS}
                     FROM plex_items
                     WHERE rating_key = ?1
                       AND {PLEX_ITEM_VISIBLE_PREDICATE}"
                );
                let mut stmt = conn
                    .prepare_cached(&sql)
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
                           AND catalog_item_id IS NOT NULL
                           AND {PLEX_ITEM_VISIBLE_PREDICATE}"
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

    /// Server-qualified idempotent guard for watch history sync.
    ///
    /// Returns:
    /// - `Ok(Some(true))` if `dedup_key` was newly inserted,
    /// - `Ok(Some(false))` if `dedup_key` was already recorded,
    /// - `Ok(None)` if an unscoped `legacy_dedup_key` row already exists in
    ///   `plex_watch_ingested` (explicit hold: server provenance is unprovable,
    ///   so the row is neither replayed nor claimed).
    pub async fn record_plex_watch_ingested_scoped_if_new(
        &self,
        dedup_key: &str,
        legacy_dedup_key: &str,
        rating_key: &str,
        account_name: &str,
        viewed_at: DateTime<Utc>,
        catalog_item_id: Option<&str>,
    ) -> Result<Option<bool>> {
        let dedup_key = dedup_key.to_string();
        let legacy_dedup_key = legacy_dedup_key.to_string();
        let rating_key = rating_key.to_string();
        let account_name = account_name.to_string();
        let cat_opt = catalog_item_id.map(ToOwned::to_owned);
        self.with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let outcome = Self::record_plex_watch_ingested_scoped_if_new_tx(
                &tx,
                &dedup_key,
                &legacy_dedup_key,
                &rating_key,
                &account_name,
                viewed_at,
                cat_opt.as_deref(),
            )?;
            if matches!(outcome, Some(true)) {
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(outcome)
        })
        .await
    }

    /// Synchronous transactional variant of [`Self::record_plex_watch_ingested_scoped_if_new`].
    ///
    /// Executes within the caller-supplied `tx` without committing it.
    pub fn record_plex_watch_ingested_scoped_if_new_tx(
        tx: &rusqlite::Transaction<'_>,
        dedup_key: &str,
        legacy_dedup_key: &str,
        rating_key: &str,
        account_name: &str,
        viewed_at: DateTime<Utc>,
        catalog_item_id: Option<&str>,
    ) -> Result<Option<bool>> {
        let already_scoped = tx
            .query_row(
                "SELECT 1 FROM plex_watch_ingested WHERE dedup_key = ?1 LIMIT 1",
                params![dedup_key],
                |_| Ok(()),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .is_some();
        if already_scoped {
            return Ok(Some(false));
        }
        if legacy_dedup_key != dedup_key {
            let has_legacy = tx
                .query_row(
                    "SELECT 1 FROM plex_watch_ingested WHERE dedup_key = ?1 LIMIT 1",
                    params![legacy_dedup_key],
                    |_| Ok(()),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?
                .is_some();
            if has_legacy {
                return Ok(None);
            }
        }
        let changed = tx
            .execute(
                "INSERT OR IGNORE INTO plex_watch_ingested (
                    dedup_key, rating_key, account_name, viewed_at, catalog_item_id, ingested_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    dedup_key,
                    rating_key,
                    account_name,
                    viewed_at.to_rfc3339(),
                    catalog_item_id,
                    Utc::now().to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(Some(changed > 0))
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
                                "SELECT e.rowid, e.catalog_item_id, e.scheme, e.value
                                 FROM external_ids e
                                 JOIN catalog_items c ON c.id = e.catalog_item_id
                                 WHERE e.rowid > ?1
                                   AND NOT monarr_restricted_kind(c.kind)
                                 ORDER BY e.rowid ASC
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
                        let mut items = Vec::with_capacity(raw.len());
                        for (_, catalog_item_id, scheme_raw, value) in raw {
                            if scheme_raw.trim().is_empty() {
                                return Err(MonarrError::Database(format!(
                                    "empty external_ids scheme for catalog item '{catalog_item_id}'"
                                )));
                            }
                            let scheme = monarr_core::ExternalIdScheme::parse(&scheme_raw);
                            items.push(monarr_core::ExternalIdRef {
                                catalog_item_id,
                                scheme,
                                value,
                            });
                        }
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
        let key_owned = key.to_string();
        let candidate = generate();
        let candidate_json = serde_json::to_string(&Value::String(candidate.clone()))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let now = Utc::now().to_rfc3339();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let existing: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![&key_owned],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some(raw) = existing {
                if let Ok(Value::String(s)) = serde_json::from_str::<Value>(&raw) {
                    if !s.is_empty() {
                        tx.commit()
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        return Ok(s);
                    }
                }
            }
            tx.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                params![&key_owned, &candidate_json, &now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(candidate)
        })
        .await
    }

    fn scoped_local_stop_count_tx(
        tx: &rusqlite::Transaction<'_>,
        server_scope: &str,
        section_key: &str,
        section_uuid: &str,
        local_profile: &str,
    ) -> Result<u64> {
        let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
        let snap_key = format!(
            "{KV_SERVER_SNAPSHOT_PREFIX}{}",
            sha256_hex(server_scope.as_bytes())
        );

        let Some(active_scope_raw) = get_kv_json_tx(tx, KV_ACTIVE_SERVER_SCOPE)? else {
            return Err(MonarrError::Policy(
                "active plex server scope is missing".into(),
            ));
        };
        let active_scope: String = serde_json::from_str(&active_scope_raw)
            .map_err(|_| MonarrError::Policy("malformed active plex server scope".into()))?;
        if active_scope != server_scope {
            return Err(MonarrError::Policy(
                "active plex server scope mismatch".into(),
            ));
        }

        let Some(snap_raw) = get_kv_json_tx(tx, &snap_key)? else {
            return Err(MonarrError::Policy(
                "scoped plex sync snapshot is missing".into(),
            ));
        };
        let snapshot: PlexServerSnapshot = serde_json::from_str(&snap_raw)
            .map_err(|_| MonarrError::Policy("malformed scoped plex sync snapshot".into()))?;
        if snapshot.server_scope != server_scope {
            return Err(MonarrError::Policy(
                "scoped plex sync snapshot server mismatch".into(),
            ));
        }

        let Some(sec_snap) = snapshot.sections.get(section_key) else {
            return Err(MonarrError::Policy(
                "scoped plex section snapshot is missing".into(),
            ));
        };
        if sec_snap.section_key != section_key || sec_snap.uuid.as_deref() != Some(section_uuid) {
            return Err(MonarrError::Policy(
                "scoped plex section snapshot metadata mismatch".into(),
            ));
        }
        let snap_sync_ts = DateTime::parse_from_rfc3339(&sec_snap.last_complete_sync_at)
            .map_err(|_| MonarrError::Policy("malformed plex snapshot sync timestamp".into()))?
            .with_timezone(&Utc);

        let sec_row: Option<(Option<String>, i64, String)> = tx
            .query_row(
                "SELECT uuid, item_count, last_synced_at
                 FROM plex_sections
                 WHERE section_key = ?1",
                params![section_key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(db_err)?;
        let Some((db_uuid, db_item_count, db_last_synced_at)) = sec_row else {
            return Err(MonarrError::Policy(
                "scoped plex section record is missing".into(),
            ));
        };
        if db_uuid.as_deref() != Some(section_uuid) {
            return Err(MonarrError::Policy(
                "scoped plex section uuid mismatch".into(),
            ));
        }
        let db_sync_ts = DateTime::parse_from_rfc3339(&db_last_synced_at)
            .map_err(|_| MonarrError::Policy("malformed plex section sync timestamp".into()))?
            .with_timezone(&Utc);
        if db_sync_ts != snap_sync_ts {
            return Err(MonarrError::Policy(
                "scoped plex section sync is incomplete or stale".into(),
            ));
        }

        let mut snapshot_keys = HashSet::with_capacity(sec_snap.rating_keys.len());
        for rk in &sec_snap.rating_keys {
            if !validate_scoped_ident(rk) || !snapshot_keys.insert(rk.as_str()) {
                return Err(MonarrError::Policy(
                    "malformed plex section snapshot membership".into(),
                ));
            }
        }
        if snapshot_keys.len() != sec_snap.item_count
            || db_item_count < 0
            || usize::try_from(db_item_count).ok() != Some(sec_snap.item_count)
        {
            return Err(MonarrError::Policy(
                "scoped plex section snapshot membership count mismatch".into(),
            ));
        }
        if snapshot_keys.is_empty() {
            return Ok(0);
        }

        let sql = format!(
            "SELECT w.id, plex_items.rating_key
             FROM local_playback_stops s
             JOIN watch_events w ON w.id = s.event_id
             JOIN media_files f ON f.id = w.media_file_id
             JOIN catalog_items ci ON ci.id = w.catalog_item_id
             JOIN plex_items ON plex_items.catalog_item_id = w.catalog_item_id
             WHERE w.profile_name = ?1
               AND f.catalog_item_id = w.catalog_item_id
               AND f.superseded = 0
               AND NOT monarr_restricted_kind(ci.kind)
               AND NOT EXISTS (
                   SELECT 1 FROM catalog_items owner
                   WHERE owner.id = w.catalog_item_id AND monarr_restricted_kind(owner.kind)
               )
               AND NOT EXISTS (
                   SELECT 1 FROM media_files mf
                   JOIN catalog_items owner ON owner.id = mf.catalog_item_id
                   WHERE mf.id = w.media_file_id
                     AND (mf.superseded NOT IN (0, 1) OR monarr_restricted_kind(owner.kind))
               )
               AND plex_items.section_key = ?2
               AND plex_items.match_confidence IN ('exact_guid', 'path')
               AND {PLEX_ITEM_VISIBLE_PREDICATE}"
        );
        let mut stmt = tx.prepare_cached(&sql).map_err(db_err)?;
        let rows = stmt
            .query_map(params![local_profile, section_key], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(db_err)?;
        let mut distinct_events = HashSet::new();
        for row in rows {
            let (event_id, rating_key) = row.map_err(db_err)?;
            if snapshot_keys.contains(rating_key.as_str()) {
                distinct_events.insert(event_id);
            }
        }
        u64::try_from(distinct_events.len())
            .map_err(|_| MonarrError::Database("stop count overflow".into()))
    }

    fn scoped_projection_summary_tx(
        tx: &rusqlite::Transaction<'_>,
        server_scope: &str,
        account_scope: &str,
        section_key: &str,
    ) -> Result<(u64, bool, Option<i64>)> {
        let key = projection_kv_key(server_scope, account_scope);
        let Some(raw) = get_kv_json_tx(tx, &key)? else {
            return Ok((0, false, None));
        };
        let parsed: ScopedHistoryProjectionState = serde_json::from_str(&raw).map_err(|e| {
            MonarrError::Parse(format!("invalid persisted history projection state: {e}"))
        })?;
        let server_scope_fp = sha256_hex(server_scope.as_bytes());
        let account_scope_fp = account_scope_fingerprint(account_scope);
        if parsed.server_scope_fp != server_scope_fp || parsed.account_scope_fp != account_scope_fp
        {
            return Err(MonarrError::Policy(
                "history projection scope fingerprint mismatch".into(),
            ));
        }

        let mut plex_observed = 0u64;
        let mut from_events: Option<i64> = None;
        let mut has_foreign_events = false;
        for ev in parsed.events.values() {
            if ev.account_id.trim() != account_scope {
                has_foreign_events = true;
                continue;
            }
            if ev.section_key == section_key {
                plex_observed = plex_observed.saturating_add(1);
                from_events = Some(
                    from_events.map_or(ev.viewed_at_epoch, |prev| prev.max(ev.viewed_at_epoch)),
                );
            }
        }
        let from_per_library = if !parsed.events.is_empty() && !has_foreign_events {
            parsed.per_library_watermarks.get(section_key).copied()
        } else {
            None
        };
        let watermark_epoch = match (from_events, from_per_library) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let projection_complete = parsed.completeness == ProjectionCompleteness::Complete;
        Ok((plex_observed, projection_complete, watermark_epoch))
    }

    /// Read both the scoped Plex history projection summary (observed count,
    /// projection completeness, watermark) and the scoped verified local stop
    /// count from a single coherent read transaction.
    pub async fn scoped_combined_history_snapshot(
        &self,
        server_scope: &str,
        account_scope: &str,
        section_key: &str,
        section_uuid: &str,
        local_profile: &str,
    ) -> Result<ScopedCombinedHistorySnapshot> {
        validate_scoped_local_stop_params(server_scope, section_key, section_uuid, local_profile)?;
        if !validate_scoped_ident(account_scope) {
            return Err(MonarrError::Policy(
                "invalid scoped combined history query parameters".into(),
            ));
        }

        let server_scope = server_scope.to_string();
        let account_scope = account_scope.to_string();
        let section_key = section_key.to_string();
        let section_uuid = section_uuid.to_string();
        let local_profile = local_profile.to_string();

        self.with_conn(move |conn| {
            let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(db_err)?;
            let local_stops = Self::scoped_local_stop_count_tx(
                &tx,
                &server_scope,
                &section_key,
                &section_uuid,
                &local_profile,
            )?;
            let (plex_observed, projection_complete, watermark_epoch) =
                Self::scoped_projection_summary_tx(
                    &tx,
                    &server_scope,
                    &account_scope,
                    &section_key,
                )?;
            tx.commit().map_err(db_err)?;
            Ok(ScopedCombinedHistorySnapshot {
                plex_observed,
                local_stops,
                projection_complete,
                watermark_epoch,
            })
        })
        .await
    }

    /// Count distinct verified local playback stop events (`local_playback_stops`)
    /// for an exact `machine:<id>` server scope, section key/UUID, and local profile.
    ///
    /// Executes in a single read transaction and holds if the active server scope,
    /// server snapshot, section UUID, or sync completeness check fails.
    pub async fn scoped_local_stop_count(
        &self,
        server_scope: &str,
        section_key: &str,
        section_uuid: &str,
        local_profile: &str,
    ) -> Result<u64> {
        validate_scoped_local_stop_params(server_scope, section_key, section_uuid, local_profile)?;

        let server_scope = server_scope.to_string();
        let section_key = section_key.to_string();
        let section_uuid = section_uuid.to_string();
        let local_profile = local_profile.to_string();

        self.with_conn(move |conn| {
            let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(db_err)?;
            let count = Self::scoped_local_stop_count_tx(
                &tx,
                &server_scope,
                &section_key,
                &section_uuid,
                &local_profile,
            )?;
            tx.commit().map_err(db_err)?;
            Ok(count)
        })
        .await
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

    #[tokio::test]
    async fn get_plex_item_for_catalog_hides_restricted_kinds_and_keeps_allowed_and_orphan() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let now_str = now.to_rfc3339();

        db.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "INSERT INTO catalog_items (
                        id, kind, title, year, external_id, monitored, quality_profile,
                        root_path, status, metadata_json, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for (id, kind, title) in [
                ("sonarr:100", "tv", "Allowed Show"),
                ("whisparr:200", "adult", "Restricted Adult"),
                ("whisparr:201", "XXX", "Restricted XXX"),
            ] {
                stmt.execute(params![
                    id,
                    kind,
                    title,
                    2024i64,
                    None::<String>,
                    1i64,
                    "default",
                    format!("/data/{id}"),
                    "available",
                    "{}",
                    &now_str,
                    &now_str,
                ])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await
        .unwrap();

        let mk_plex = |rk: &str, cid: &str, title: &str| PlexItemRow {
            rating_key: rk.into(),
            section_key: "1".into(),
            item_type: "show".into(),
            parent_rating_key: None,
            title: title.into(),
            year: Some(2024),
            catalog_item_id: Some(cid.into()),
            catalog_node_id: None,
            match_confidence: Some("exact_guid".into()),
            file_path: None,
            guids: vec![],
            thumb_path: Some(format!("/library/metadata/{rk}/thumb/1")),
            art_path: None,
            view_count: 0,
            last_viewed_at: None,
            added_at: None,
            updated_at: now,
        };

        db.upsert_plex_items_batch(&[
            mk_plex("rk-100", "sonarr:100", "Allowed Show"),
            mk_plex("rk-200", "whisparr:200", "Restricted Adult"),
            mk_plex("rk-201", "whisparr:201", "Restricted XXX"),
            mk_plex("rk-300", "orphan:300", "Orphan Show"),
        ])
        .await
        .unwrap();

        let allowed = db.get_plex_item_for_catalog("sonarr:100").await.unwrap();
        assert_eq!(
            allowed.as_ref().map(|r| r.rating_key.as_str()),
            Some("rk-100")
        );

        let orphan = db.get_plex_item_for_catalog("orphan:300").await.unwrap();
        assert_eq!(
            orphan.as_ref().map(|r| r.rating_key.as_str()),
            Some("rk-300")
        );

        assert!(db
            .get_plex_item_for_catalog("whisparr:200")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_plex_item_for_catalog("whisparr:201")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_plex_item_for_catalog("missing:400")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn record_plex_watch_ingested_scoped_if_new_tx_respects_dedup_legacy_and_rollback() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();

        // Dropping the caller transaction rolls back the insert.
        let rolled_back = db
            .with_conn(move |conn| {
                let tx = conn
                    .unchecked_transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let outcome = Database::record_plex_watch_ingested_scoped_if_new_tx(
                    &tx,
                    "srv-1:100:1:1700000000",
                    "100:1:1700000000",
                    "100",
                    "Alice",
                    now,
                    Some("sonarr:100"),
                )?;
                drop(tx);
                Ok(outcome)
            })
            .await
            .unwrap();
        assert_eq!(rolled_back, Some(true));

        // After rollback, the same key is still new when committed, then duplicate.
        let committed = db
            .with_conn(move |conn| {
                let tx = conn
                    .unchecked_transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let first = Database::record_plex_watch_ingested_scoped_if_new_tx(
                    &tx,
                    "srv-1:100:1:1700000000",
                    "100:1:1700000000",
                    "100",
                    "Alice",
                    now,
                    Some("sonarr:100"),
                )?;
                let second_in_tx = Database::record_plex_watch_ingested_scoped_if_new_tx(
                    &tx,
                    "srv-1:100:1:1700000000",
                    "100:1:1700000000",
                    "100",
                    "Alice",
                    now,
                    Some("sonarr:100"),
                )?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((first, second_in_tx))
            })
            .await
            .unwrap();
        assert_eq!(committed, (Some(true), Some(false)));

        // Legacy unscoped row causes None hold for a new scoped key.
        assert!(db
            .record_plex_watch_ingested_if_new(
                "200:1:1700000001",
                "200",
                "Alice",
                now,
                Some("sonarr:200"),
            )
            .await
            .unwrap());
        let legacy_hold = db
            .record_plex_watch_ingested_scoped_if_new(
                "srv-1:200:1:1700000001",
                "200:1:1700000001",
                "200",
                "Alice",
                now,
                Some("sonarr:200"),
            )
            .await
            .unwrap();
        assert_eq!(legacy_hold, None);
    }

    #[tokio::test]
    async fn list_plex_items_and_lookups_hide_restricted_padded_node_and_reclassified_links() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let now_str = now.to_rfc3339();

        db.with_conn({
            let now_str = now_str.clone();
            move |conn| {
                let mut item_stmt = conn
                    .prepare(
                        "INSERT INTO catalog_items (
                            id, kind, title, year, external_id, monitored, quality_profile,
                            root_path, status, metadata_json, created_at, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for (id, kind, title) in [
                    ("sonarr:100", "tv", "Allowed Show"),
                    ("whisparr:200", "adult", "Restricted Adult"),
                    ("whisparr:201", "XXX", "Restricted XXX"),
                    (" whisparr:202 ", "adult", "Padded Catalog Restricted"),
                    ("reclass:500", "tv", "Initially Allowed"),
                ] {
                    item_stmt
                        .execute(params![
                            id,
                            kind,
                            title,
                            2024i64,
                            None::<String>,
                            1i64,
                            "default",
                            format!("/data/{id}"),
                            "available",
                            "{}",
                            &now_str,
                            &now_str,
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }

                let mut node_stmt = conn
                    .prepare(
                        "INSERT INTO catalog_nodes (
                            id, catalog_item_id, parent_node_id, node_kind, index_number,
                            secondary_index, title, monitored, air_or_release_at, status,
                            cutoff_met, domain_meta_json, created_at, updated_at
                         ) VALUES (?1, ?2, NULL, 'episode', 1, 1, ?3, 1, NULL, 'available', 0, '{}', ?4, ?5)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for (nid, cid, title) in [
                    ("node-allowed", "sonarr:100", "Allowed Episode"),
                    ("node-restricted", "whisparr:200", "Restricted Episode"),
                    ("node-reclass", "reclass:500", "Reclass Episode"),
                ] {
                    node_stmt
                        .execute(params![nid, cid, title, &now_str, &now_str])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                Ok(())
            }
        })
        .await
        .unwrap();

        let mk =
            |rk: &str, sec: &str, title: &str, cid: Option<&str>, nid: Option<&str>| PlexItemRow {
                rating_key: rk.into(),
                section_key: sec.into(),
                item_type: "show".into(),
                parent_rating_key: None,
                title: title.into(),
                year: Some(2024),
                catalog_item_id: cid.map(str::to_string),
                catalog_node_id: nid.map(str::to_string),
                match_confidence: cid.map(|_| "exact_guid".to_string()),
                file_path: None,
                guids: vec![],
                thumb_path: None,
                art_path: None,
                view_count: 0,
                last_viewed_at: None,
                added_at: None,
                updated_at: now,
            };

        db.upsert_plex_items_batch(&[
            mk(
                "rk-allowed-direct",
                "1",
                "A Allowed Direct",
                Some("sonarr:100"),
                None,
            ),
            mk(
                "rk-allowed-node",
                "1",
                "B Allowed Node",
                None,
                Some("node-allowed"),
            ),
            mk(
                "rk-restricted-direct",
                "1",
                "C Restricted Direct",
                Some("whisparr:200"),
                None,
            ),
            mk(
                "rk-restricted-padded-cid",
                "1",
                "D Restricted Padded CID",
                Some(" whisparr:201 "),
                None,
            ),
            mk(
                "rk-restricted-padded-cat",
                "1",
                "E Restricted Padded Cat",
                Some("whisparr:202"),
                None,
            ),
            mk(
                "rk-restricted-node",
                "1",
                "F Restricted Node",
                None,
                Some("node-restricted"),
            ),
            mk(
                "rk-restricted-padded-node",
                "1",
                "G Restricted Padded Node",
                Some("orphan:safe-looking"),
                Some(" node-restricted "),
            ),
            mk(
                "rk-reclass-direct",
                "1",
                "H Reclass Direct",
                Some("reclass:500"),
                None,
            ),
            mk(
                "rk-reclass-node",
                "2",
                "I Reclass Node",
                None,
                Some("node-reclass"),
            ),
            mk("rk-unlinked", "1", "J Unlinked Remote", None, None),
            mk("rk-orphan", "2", "K Safe Orphan", Some("orphan:999"), None),
        ])
        .await
        .unwrap();

        let keys = |rows: &[PlexItemRow]| -> Vec<String> {
            rows.iter().map(|r| r.rating_key.clone()).collect()
        };

        let all_before = db.list_plex_items(None).await.unwrap();
        assert_eq!(
            keys(&all_before),
            vec![
                "rk-allowed-direct",
                "rk-allowed-node",
                "rk-reclass-direct",
                "rk-reclass-node",
                "rk-unlinked",
                "rk-orphan",
            ]
        );

        let sec1_before = db.list_plex_items(Some("1")).await.unwrap();
        assert_eq!(
            keys(&sec1_before),
            vec![
                "rk-allowed-direct",
                "rk-allowed-node",
                "rk-reclass-direct",
                "rk-unlinked",
            ]
        );

        for hidden_rk in [
            "rk-restricted-direct",
            "rk-restricted-padded-cid",
            "rk-restricted-padded-cat",
            "rk-restricted-node",
            "rk-restricted-padded-node",
        ] {
            assert!(
                db.get_plex_item_by_rating_key(hidden_rk)
                    .await
                    .unwrap()
                    .is_none(),
                "expected {hidden_rk} to be hidden"
            );
        }
        assert!(db
            .get_plex_item_by_rating_key("rk-unlinked")
            .await
            .unwrap()
            .is_some());
        assert!(db
            .get_plex_item_by_rating_key("rk-reclass-direct")
            .await
            .unwrap()
            .is_some());

        assert!(db
            .get_plex_item_for_catalog("whisparr:200")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_plex_item_for_catalog(" whisparr:201 ")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_plex_item_for_catalog("whisparr:202")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_plex_item_for_catalog("orphan:safe-looking")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            db.get_plex_item_for_catalog("reclass:500")
                .await
                .unwrap()
                .map(|r| r.rating_key),
            Some("rk-reclass-direct".into())
        );
        assert_eq!(
            db.get_plex_item_for_catalog("orphan:999")
                .await
                .unwrap()
                .map(|r| r.rating_key),
            Some("rk-orphan".into())
        );

        let resolved_before = db
            .resolve_plex_catalog_ids_by_rating_keys(&[
                "rk-allowed-direct".into(),
                "rk-restricted-direct".into(),
                "rk-restricted-padded-cid".into(),
                "rk-restricted-padded-cat".into(),
                "rk-restricted-padded-node".into(),
                "rk-reclass-direct".into(),
                "rk-orphan".into(),
            ])
            .await
            .unwrap();
        assert_eq!(resolved_before.len(), 3);
        assert_eq!(
            resolved_before.get("rk-reclass-direct").map(String::as_str),
            Some("reclass:500")
        );

        // Reclassify reclass:500 to a restricted kind without deleting plex_items rows.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'adult' WHERE id = 'reclass:500'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let all_after = db.list_plex_items(None).await.unwrap();
        assert_eq!(
            keys(&all_after),
            vec![
                "rk-allowed-direct",
                "rk-allowed-node",
                "rk-unlinked",
                "rk-orphan",
            ]
        );
        assert_eq!(
            keys(&db.list_plex_items(Some("1")).await.unwrap()),
            vec!["rk-allowed-direct", "rk-allowed-node", "rk-unlinked"]
        );
        assert_eq!(
            keys(&db.list_plex_items(Some("2")).await.unwrap()),
            vec!["rk-orphan"]
        );
        assert!(db
            .get_plex_item_by_rating_key("rk-reclass-direct")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_plex_item_by_rating_key("rk-reclass-node")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_plex_item_for_catalog("reclass:500")
            .await
            .unwrap()
            .is_none());
        let resolved_after = db
            .resolve_plex_catalog_ids_by_rating_keys(&["rk-reclass-direct".into()])
            .await
            .unwrap();
        assert!(resolved_after.is_empty());

        let total_raw_rows: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM plex_items", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(total_raw_rows, 11);
    }

    #[tokio::test]
    async fn list_plex_items_pagination_beyond_1000_hides_restricted_before_limiting() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let now_str = now.to_rfc3339();

        db.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "INSERT INTO catalog_items (
                        id, kind, title, year, external_id, monitored, quality_profile,
                        root_path, status, metadata_json, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, 2024, NULL, 1, 'default', ?4, 'available', '{}', ?5, ?6)",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for (id, kind, title) in [
                ("sonarr:page", "tv", "Allowed Page Show"),
                ("whisparr:page", "adult", "Restricted Page Adult"),
            ] {
                stmt.execute(params![
                    id,
                    kind,
                    title,
                    format!("/data/{id}"),
                    &now_str,
                    &now_str,
                ])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await
        .unwrap();

        let mut batch = Vec::with_capacity(1350);
        for i in 0..1050usize {
            let cid = match i % 3 {
                0 => Some("sonarr:page".to_string()),
                1 => Some("orphan:page".to_string()),
                _ => None,
            };
            batch.push(PlexItemRow {
                rating_key: format!("vis-1-{i:04}"),
                section_key: "1".into(),
                item_type: "show".into(),
                parent_rating_key: None,
                title: format!("Title {:04}", i * 2),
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
        }
        for i in 0..250usize {
            batch.push(PlexItemRow {
                rating_key: format!("hid-1-{i:04}"),
                section_key: "1".into(),
                item_type: "show".into(),
                parent_rating_key: None,
                title: format!("Title {:04}", i * 8 + 1),
                year: Some(2024),
                catalog_item_id: Some("whisparr:page".into()),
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
        }
        for i in 0..40usize {
            batch.push(PlexItemRow {
                rating_key: format!("vis-2-{i:04}"),
                section_key: "2".into(),
                item_type: "movie".into(),
                parent_rating_key: None,
                title: format!("Zeta {i:04}"),
                year: Some(2024),
                catalog_item_id: if i % 2 == 0 {
                    Some("sonarr:page".into())
                } else {
                    None
                },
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
        }
        for i in 0..10usize {
            batch.push(PlexItemRow {
                rating_key: format!("hid-2-{i:04}"),
                section_key: "2".into(),
                item_type: "movie".into(),
                parent_rating_key: None,
                title: format!("Zeta Hidden {i:04}"),
                year: Some(2024),
                catalog_item_id: Some(" whisparr:page ".into()),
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
        }
        db.upsert_plex_items_batch(&batch).await.unwrap();

        let sec1 = db.list_plex_items(Some("1")).await.unwrap();
        assert_eq!(sec1.len(), 1050);
        assert!(sec1.iter().all(|r| !r.rating_key.starts_with("hid-")));
        assert!(sec1.iter().all(|r| r.section_key == "1"));

        let all = db.list_plex_items(None).await.unwrap();
        assert_eq!(all.len(), 1090);
        assert!(all.iter().all(|r| !r.rating_key.starts_with("hid-")));
    }

    async fn setup_scoped_stop_fixture(
        db: &Database,
        server_scope: &str,
        section_key: &str,
        section_uuid: &str,
        rating_keys: &[&str],
        sync_ts: DateTime<Utc>,
    ) {
        let now_str = sync_ts.to_rfc3339();
        db.upsert_plex_sections_batch(&[PlexSectionRow {
            section_key: section_key.to_string(),
            title: "Movies".into(),
            section_type: "movie".into(),
            uuid: Some(section_uuid.to_string()),
            locations: vec!["/data/movies".into()],
            item_count: i64::try_from(rating_keys.len()).unwrap(),
            last_synced_at: sync_ts,
        }])
        .await
        .unwrap();

        db.set_kv(
            KV_ACTIVE_SERVER_SCOPE,
            &Value::String(server_scope.to_string()),
        )
        .await
        .unwrap();

        let snap_key = format!(
            "{KV_SERVER_SNAPSHOT_PREFIX}{}",
            sha256_hex(server_scope.as_bytes())
        );
        let snap_val = serde_json::json!({
            "server_scope": server_scope,
            "origin": "http://127.0.0.1:32400",
            "updated_at": now_str,
            "sections": {
                section_key: {
                    "section_key": section_key,
                    "uuid": section_uuid,
                    "item_count": rating_keys.len(),
                    "rating_keys": rating_keys,
                    "last_complete_sync_at": now_str,
                }
            }
        });
        db.set_kv(&snap_key, &snap_val).await.unwrap();
    }

    async fn seed_catalog_file_and_stop(
        db: &Database,
        cat_id: &str,
        kind: &str,
        file_id: &str,
        superseded: i64,
        event_id: Option<(&str, &str, bool)>,
    ) {
        let cat_id = cat_id.to_string();
        let kind = kind.to_string();
        let file_id = file_id.to_string();
        let event_owned =
            event_id.map(|(eid, prof, is_stop)| (eid.to_string(), prof.to_string(), is_stop));
        let now_str = Utc::now().to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO catalog_items (
                    id, kind, title, year, external_id, monitored, quality_profile,
                    root_path, status, metadata_json, created_at, updated_at
                 ) VALUES (?1, ?2, 'Test Title', 2024, NULL, 1, 'default', ?3, 'available', '{}', ?4, ?4)",
                params![cat_id, kind, format!("/data/{cat_id}"), now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            conn.execute(
                "INSERT OR IGNORE INTO media_files (
                    id, catalog_item_id, path, size_bytes, imported_at, superseded
                 ) VALUES (?1, ?2, ?3, 1024, ?4, ?5)",
                params![file_id, cat_id, format!("/data/{cat_id}/{file_id}.mkv"), now_str, superseded],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            if let Some((eid, prof, is_stop)) = event_owned {
                conn.execute(
                    "INSERT INTO watch_events (
                        id, catalog_item_id, media_file_id, profile_name,
                        position_secs, duration_secs, completed, watched_at
                     ) VALUES (?1, ?2, ?3, ?4, 120.0, 1200.0, 1, ?5)",
                    params![eid, cat_id, file_id, prof, now_str],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                if is_stop {
                    conn.execute(
                        "INSERT INTO local_playback_stops (event_id) VALUES (?1)",
                        params![eid],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    fn mk_scoped_plex_item(
        rating_key: &str,
        section_key: &str,
        cat_id: &str,
        confidence: &str,
        now: DateTime<Utc>,
    ) -> PlexItemRow {
        PlexItemRow {
            rating_key: rating_key.into(),
            section_key: section_key.into(),
            item_type: "movie".into(),
            parent_rating_key: None,
            title: format!("Title {rating_key}"),
            year: Some(2024),
            catalog_item_id: Some(cat_id.into()),
            catalog_node_id: None,
            match_confidence: Some(confidence.into()),
            file_path: None,
            guids: vec![],
            thumb_path: None,
            art_path: None,
            view_count: 0,
            last_viewed_at: None,
            added_at: None,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn scoped_local_stop_count_same_ids() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        setup_scoped_stop_fixture(
            &db,
            "machine:srv-1",
            "1",
            "sec-uuid-1",
            &["rk-1", "rk-2"],
            now,
        )
        .await;

        seed_catalog_file_and_stop(
            &db,
            "radarr:1",
            "movie",
            "mf-1-active",
            0,
            Some(("ev-stop-1", "alice", true)),
        )
        .await;
        seed_catalog_file_and_stop(
            &db,
            "radarr:1",
            "movie",
            "mf-1-superseded",
            1,
            Some(("ev-stop-superseded", "alice", true)),
        )
        .await;
        seed_catalog_file_and_stop(
            &db,
            "radarr:2",
            "movie",
            "mf-2-active",
            0,
            Some(("ev-stop-2", "alice", true)),
        )
        .await;
        // Plain watch_event without local_playback_stops entry must never be counted.
        seed_catalog_file_and_stop(
            &db,
            "radarr:2",
            "movie",
            "mf-2-active",
            0,
            Some(("ev-legacy-only", "alice", false)),
        )
        .await;

        db.upsert_plex_items_batch(&[
            mk_scoped_plex_item("rk-1", "1", "radarr:1", "exact_guid", now),
            mk_scoped_plex_item("rk-2", "1", "radarr:2", "path", now),
        ])
        .await
        .unwrap();

        let count = db
            .scoped_local_stop_count("machine:srv-1", "1", "sec-uuid-1", "alice")
            .await
            .unwrap();
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn scoped_local_stop_count_other_profile() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        setup_scoped_stop_fixture(&db, "machine:srv-1", "1", "sec-uuid-1", &["rk-1"], now).await;

        seed_catalog_file_and_stop(
            &db,
            "radarr:1",
            "movie",
            "mf-1",
            0,
            Some(("ev-alice", "alice", true)),
        )
        .await;
        seed_catalog_file_and_stop(
            &db,
            "radarr:1",
            "movie",
            "mf-1",
            0,
            Some(("ev-bob", "bob", true)),
        )
        .await;
        db.upsert_plex_items_batch(&[mk_scoped_plex_item(
            "rk-1",
            "1",
            "radarr:1",
            "exact_guid",
            now,
        )])
        .await
        .unwrap();

        assert_eq!(
            db.scoped_local_stop_count("machine:srv-1", "1", "sec-uuid-1", "alice")
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            db.scoped_local_stop_count("machine:srv-1", "1", "sec-uuid-1", "carol")
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn scoped_local_stop_count_unrelated_link() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        setup_scoped_stop_fixture(&db, "machine:srv-1", "1", "sec-uuid-1", &["rk-1"], now).await;

        seed_catalog_file_and_stop(
            &db,
            "radarr:sec1",
            "movie",
            "mf-1",
            0,
            Some(("ev-sec1", "alice", true)),
        )
        .await;
        seed_catalog_file_and_stop(
            &db,
            "radarr:sec2",
            "movie",
            "mf-2",
            0,
            Some(("ev-sec2", "alice", true)),
        )
        .await;
        seed_catalog_file_and_stop(
            &db,
            "whisparr:adult",
            "adult",
            "mf-adult",
            0,
            Some(("ev-adult", "alice", true)),
        )
        .await;

        db.upsert_plex_items_batch(&[
            mk_scoped_plex_item("rk-1", "1", "radarr:sec1", "exact_guid", now),
            mk_scoped_plex_item("rk-2", "2", "radarr:sec2", "exact_guid", now),
            mk_scoped_plex_item("rk-3", "1", "whisparr:adult", "exact_guid", now),
        ])
        .await
        .unwrap();

        assert_eq!(
            db.scoped_local_stop_count("machine:srv-1", "1", "sec-uuid-1", "alice")
                .await
                .unwrap(),
            1
        );
        let err = db
            .scoped_local_stop_count("machine:srv-1", "1", "wrong-uuid", "alice")
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(!err.to_string().contains("wrong-uuid"));
        assert!(!err.to_string().contains("alice"));
    }

    #[tokio::test]
    async fn scoped_local_stop_count_partial_coverage() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        setup_scoped_stop_fixture(
            &db,
            "machine:srv-1",
            "1",
            "sec-uuid-1",
            &["rk-1", "rk-2"],
            now,
        )
        .await;

        seed_catalog_file_and_stop(
            &db,
            "radarr:exact",
            "movie",
            "mf-exact",
            0,
            Some(("ev-exact", "alice", true)),
        )
        .await;
        seed_catalog_file_and_stop(
            &db,
            "radarr:fuzzy",
            "movie",
            "mf-fuzzy",
            0,
            Some(("ev-fuzzy", "alice", true)),
        )
        .await;
        seed_catalog_file_and_stop(
            &db,
            "radarr:unsynced",
            "movie",
            "mf-unsynced",
            0,
            Some(("ev-unsynced", "alice", true)),
        )
        .await;

        db.upsert_plex_items_batch(&[
            mk_scoped_plex_item("rk-1", "1", "radarr:exact", "exact_guid", now),
            mk_scoped_plex_item("rk-2", "1", "radarr:fuzzy", "fuzzy", now),
            mk_scoped_plex_item("rk-not-in-snap", "1", "radarr:unsynced", "exact_guid", now),
        ])
        .await
        .unwrap();

        assert_eq!(
            db.scoped_local_stop_count("machine:srv-1", "1", "sec-uuid-1", "alice")
                .await
                .unwrap(),
            1
        );

        // Incomplete/stale sync (section last_synced_at != snapshot last_complete_sync_at) holds.
        db.upsert_plex_sections_batch(&[PlexSectionRow {
            section_key: "1".into(),
            title: "Movies".into(),
            section_type: "movie".into(),
            uuid: Some("sec-uuid-1".into()),
            locations: vec!["/data/movies".into()],
            item_count: 2,
            last_synced_at: now + chrono::Duration::seconds(30),
        }])
        .await
        .unwrap();
        let err = db
            .scoped_local_stop_count("machine:srv-1", "1", "sec-uuid-1", "alice")
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn scoped_local_stop_count_foreign_scope() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        setup_scoped_stop_fixture(&db, "machine:srv-1", "1", "sec-uuid-1", &["rk-1"], now).await;

        let foreign_err = db
            .scoped_local_stop_count("machine:srv-2", "1", "sec-uuid-1", "alice")
            .await
            .unwrap_err();
        assert!(matches!(foreign_err, MonarrError::Policy(_)));
        assert!(!foreign_err.to_string().contains("srv-2"));
        assert!(!foreign_err.to_string().contains("alice"));

        let origin_err = db
            .scoped_local_stop_count("origin:http://127.0.0.1:32400", "1", "sec-uuid-1", "alice")
            .await
            .unwrap_err();
        assert!(matches!(origin_err, MonarrError::Policy(_)));
        assert!(!origin_err.to_string().contains("127.0.0.1"));
    }

    #[tokio::test]
    async fn local_playback_stops_schema_enforces_not_null_fk_and_cascade() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        setup_scoped_stop_fixture(&db, "machine:srv-1", "1", "sec-uuid-1", &["rk-1"], now).await;

        seed_catalog_file_and_stop(
            &db,
            "radarr:1",
            "movie",
            "mf-1",
            0,
            Some(("ev-stop-1", "alice", true)),
        )
        .await;
        db.upsert_plex_items_batch(&[mk_scoped_plex_item(
            "rk-1",
            "1",
            "radarr:1",
            "exact_guid",
            now,
        )])
        .await
        .unwrap();

        assert_eq!(
            db.scoped_local_stop_count("machine:srv-1", "1", "sec-uuid-1", "alice")
                .await
                .unwrap(),
            1
        );

        db.with_conn(|conn| {
            assert!(conn
                .execute(
                    "INSERT INTO local_playback_stops (event_id) VALUES (NULL)",
                    []
                )
                .is_err());
            assert!(conn
                .execute(
                    "INSERT INTO local_playback_stops (event_id) VALUES ('missing-watch-event')",
                    [],
                )
                .is_err());

            conn.execute("DELETE FROM watch_events WHERE id = 'ev-stop-1'", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let remaining: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM local_playback_stops WHERE event_id = 'ev-stop-1'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert_eq!(remaining, 0);
            Ok(())
        })
        .await
        .unwrap();

        assert_eq!(
            db.scoped_local_stop_count("machine:srv-1", "1", "sec-uuid-1", "alice")
                .await
                .unwrap(),
            0
        );
    }
}
