use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::{DateTime, Datelike, Timelike, Utc, Weekday};
use monarr_core::config::CollectionsModuleConfig;
use monarr_core::{
    redact_url_secrets, ArrModuleMeta, CatalogItem, CollectionRule, EventBus, ExternalIdRef,
    ExternalIdScheme, MediaInfoSummary, MediaKind, Module, ModuleId, MonarrError, MonarrEvent,
    PostImportProcessor, Result, SafetyVerdict,
};
use monarr_db::plex::PlexItemRow;
use monarr_db::{Database, MovieCollectionRow};
use monarr_kernel::admission::{AdmissionKind, SharedAdmissionController};
use monarr_kernel::http::{validate_http_url, HostRateLimiter, HttpClientPool};
use monarr_kernel::memory::{
    ContainerMemoryBudget, LruCache, MemoryPressureLevel, MemoryPressureMonitor,
};
use monarr_storage::artwork::{validate_allowed_upstream_artwork_url, validate_image_magic};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

// ============================================================================
// Backwards-Compatible Legacy DTOs
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionSyncEntry {
    pub collection_id: String,
    pub collection_name: String,
    pub matched_titles: Vec<String>,
    pub matched_rating_keys: Vec<String>,
    pub overlay_label: Option<String>,
    pub synced: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionSyncReport {
    pub plex_url: String,
    pub section_id: u32,
    pub dry_run: bool,
    pub collections_evaluated: usize,
    pub collections_synced: usize,
    pub items_tagged: usize,
    pub entries: Vec<CollectionSyncEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaterializedCollection {
    pub id: String,
    pub name: String,
    pub media_kind: MediaKind,
    pub overlay_label: Option<String>,
    pub matched_item_ids: Vec<String>,
    pub matched_titles: Vec<String>,
}

// ============================================================================
// Submodule 1: 0027 SQLite CRUD & Telemetry Readers (`db`)
// ============================================================================

pub mod db {
    use super::*;
    use monarr_db::rusqlite::{params, OptionalExtension};

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct KometaRuleRow {
        pub id: String,
        pub name: String,
        /// `"collection"` or `"overlay"`
        pub rule_kind: String,
        /// `"movie"`, `"tv"`, or `"channel_feed"`
        pub media_kind: String,
        pub enabled: bool,
        pub priority: i32,
        pub plex_section_keys: Vec<String>,
        pub include_channel_feeds: bool,
        /// One of: `smart_filter`, `dynamic_studio`, `dynamic_decade`, `dynamic_genre`,
        /// `tmdb_franchise`, `tmdb_discover`, `tmdb_chart`, `tmdb_list`, `import_list`,
        /// `awards`, `overlay_badge`
        pub builder_type: String,
        pub builder_config_json: Value,
        pub presentation_json: Value,
        pub overlay_style_json: Value,
        pub schedule_cron: Option<String>,
        pub source_yaml_hash: Option<String>,
        pub created_at: DateTime<Utc>,
        pub updated_at: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct KometaCollectionMemberRow {
        pub rule_id: String,
        pub collection_name: String,
        pub plex_section_key: String,
        pub plex_collection_rating_key: Option<String>,
        pub plex_item_rating_key: String,
        pub catalog_item_id: Option<String>,
        /// `"exact_guid"`, `"plex_db_link"`, or `"path"`
        pub match_source: String,
        pub synced_at: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct KometaOverlayStateRow {
        pub plex_item_rating_key: String,
        pub plex_section_key: String,
        pub catalog_item_id: Option<String>,
        pub original_rel_path: String,
        pub original_sha256: String,
        pub original_plex_thumb_path: Option<String>,
        pub applied_hash: Option<String>,
        pub applied_badges: Vec<String>,
        pub applied_plex_thumb_path: Option<String>,
        pub applied_at: Option<DateTime<Utc>>,
        pub last_error: Option<String>,
        pub updated_at: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct MediaInfoDetailsRecord {
        pub catalog_item_id: String,
        pub media_file_id: String,
        pub quality_label: String,
        pub edition: Option<String>,
        pub mediainfo: Option<MediaInfoSummary>,
        pub mediainfo_fingerprint: Option<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ImportListItemRecord {
        pub list_id: String,
        pub scheme: String,
        pub external_id: String,
        pub kind: String,
        pub title: String,
        pub year: Option<u16>,
        pub rank: Option<i64>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct LocalWatchStat {
        pub catalog_item_id: String,
        pub kind: MediaKind,
        pub title: String,
        pub year: Option<u16>,
        pub watch_count: i64,
        pub last_watched_at: Option<DateTime<Utc>>,
    }

    fn parse_dt(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now())
    }

    fn parse_dt_opt(raw: Option<String>) -> Option<DateTime<Utc>> {
        raw.and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|d| d.with_timezone(&Utc))
    }

    fn map_rule_row(
        row: &monarr_db::rusqlite::Row<'_>,
    ) -> monarr_db::rusqlite::Result<KometaRuleRow> {
        let secs_raw: String = row.get(6)?;
        let builder_raw: String = row.get(9)?;
        let pres_raw: String = row.get(10)?;
        let ov_raw: String = row.get(11)?;
        let created_raw: String = row.get(14)?;
        let updated_raw: String = row.get(15)?;
        Ok(KometaRuleRow {
            id: row.get(0)?,
            name: row.get(1)?,
            rule_kind: row.get(2)?,
            media_kind: row.get(3)?,
            enabled: row.get::<_, i64>(4)? != 0,
            priority: row.get(5)?,
            plex_section_keys: serde_json::from_str(&secs_raw).unwrap_or_default(),
            include_channel_feeds: row.get::<_, i64>(7)? != 0,
            builder_type: row.get(8)?,
            builder_config_json: serde_json::from_str(&builder_raw).unwrap_or_else(|_| json!({})),
            presentation_json: serde_json::from_str(&pres_raw).unwrap_or_else(|_| json!({})),
            overlay_style_json: serde_json::from_str(&ov_raw).unwrap_or_else(|_| json!({})),
            schedule_cron: row.get(12)?,
            source_yaml_hash: row.get(13)?,
            created_at: parse_dt(&created_raw),
            updated_at: parse_dt(&updated_raw),
        })
    }

    fn map_overlay_row(
        row: &monarr_db::rusqlite::Row<'_>,
    ) -> monarr_db::rusqlite::Result<KometaOverlayStateRow> {
        let badges_raw: String = row.get(7)?;
        let updated_raw: String = row.get(11)?;
        Ok(KometaOverlayStateRow {
            plex_item_rating_key: row.get(0)?,
            plex_section_key: row.get(1)?,
            catalog_item_id: row.get(2)?,
            original_rel_path: row.get(3)?,
            original_sha256: row.get(4)?,
            original_plex_thumb_path: row.get(5)?,
            applied_hash: row.get(6)?,
            applied_badges: serde_json::from_str(&badges_raw).unwrap_or_default(),
            applied_plex_thumb_path: row.get(8)?,
            applied_at: parse_dt_opt(row.get(9)?),
            last_error: row.get(10)?,
            updated_at: parse_dt(&updated_raw),
        })
    }

    pub async fn list_kometa_rules(
        db: &Database,
        rule_kind: Option<&str>,
        enabled_only: bool,
    ) -> Result<Vec<KometaRuleRow>> {
        let kind_opt = rule_kind.map(ToOwned::to_owned);
        db.with_conn(move |conn| {
            let mut sql = String::from(
                "SELECT id, name, rule_kind, media_kind, enabled, priority,
                        plex_section_keys_json, include_channel_feeds, builder_type,
                        builder_config_json, presentation_json, overlay_style_json,
                        schedule_cron, source_yaml_hash, created_at, updated_at
                 FROM kometa_rules",
            );
            let mut clauses = Vec::new();
            if kind_opt.is_some() {
                clauses.push("rule_kind = ?1");
            }
            if enabled_only {
                clauses.push("enabled = 1");
            }
            if !clauses.is_empty() {
                sql.push_str(" WHERE ");
                sql.push_str(&clauses.join(" AND "));
            }
            sql.push_str(" ORDER BY priority DESC, name ASC");

            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = match kind_opt {
                Some(k) => stmt.query_map(params![k], map_rule_row),
                None => stmt.query_map([], map_rule_row),
            }
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_kometa_rule(db: &Database, id: &str) -> Result<Option<KometaRuleRow>> {
        let id_s = id.to_string();
        db.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, name, rule_kind, media_kind, enabled, priority,
                        plex_section_keys_json, include_channel_feeds, builder_type,
                        builder_config_json, presentation_json, overlay_style_json,
                        schedule_cron, source_yaml_hash, created_at, updated_at
                 FROM kometa_rules WHERE id = ?1",
                params![id_s],
                map_rule_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn upsert_kometa_rule(db: &Database, rule: &KometaRuleRow) -> Result<()> {
        let rule = rule.clone();
        db.with_conn(move |conn| {
            let secs_json =
                serde_json::to_string(&rule.plex_section_keys).unwrap_or_else(|_| "[]".to_string());
            let builder_json = serde_json::to_string(&rule.builder_config_json)
                .unwrap_or_else(|_| "{}".to_string());
            let pres_json =
                serde_json::to_string(&rule.presentation_json).unwrap_or_else(|_| "{}".to_string());
            let ov_json = serde_json::to_string(&rule.overlay_style_json)
                .unwrap_or_else(|_| "{}".to_string());
            conn.execute(
                "INSERT INTO kometa_rules (
                    id, name, rule_kind, media_kind, enabled, priority,
                    plex_section_keys_json, include_channel_feeds, builder_type,
                    builder_config_json, presentation_json, overlay_style_json,
                    schedule_cron, source_yaml_hash, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    rule_kind = excluded.rule_kind,
                    media_kind = excluded.media_kind,
                    enabled = excluded.enabled,
                    priority = excluded.priority,
                    plex_section_keys_json = excluded.plex_section_keys_json,
                    include_channel_feeds = excluded.include_channel_feeds,
                    builder_type = excluded.builder_type,
                    builder_config_json = excluded.builder_config_json,
                    presentation_json = excluded.presentation_json,
                    overlay_style_json = excluded.overlay_style_json,
                    schedule_cron = excluded.schedule_cron,
                    source_yaml_hash = excluded.source_yaml_hash,
                    updated_at = excluded.updated_at",
                params![
                    rule.id,
                    rule.name,
                    rule.rule_kind,
                    rule.media_kind,
                    i64::from(rule.enabled),
                    rule.priority,
                    secs_json,
                    i64::from(rule.include_channel_feeds),
                    rule.builder_type,
                    builder_json,
                    pres_json,
                    ov_json,
                    rule.schedule_cron,
                    rule.source_yaml_hash,
                    rule.created_at.to_rfc3339(),
                    rule.updated_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn delete_kometa_rule(db: &Database, id: &str) -> Result<bool> {
        let id_s = id.to_string();
        db.with_conn(move |conn| {
            let n = conn
                .execute("DELETE FROM kometa_rules WHERE id = ?1", params![id_s])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(n > 0)
        })
        .await
    }

    pub async fn list_kometa_collection_members(
        db: &Database,
        rule_id: &str,
        collection_name: Option<&str>,
    ) -> Result<Vec<KometaCollectionMemberRow>> {
        let rid = rule_id.to_string();
        let cname = collection_name.map(ToOwned::to_owned);
        db.with_conn(move |conn| {
            let mapper = |row: &monarr_db::rusqlite::Row<'_>| -> monarr_db::rusqlite::Result<KometaCollectionMemberRow> {
                let synced_raw: String = row.get(7)?;
                Ok(KometaCollectionMemberRow {
                    rule_id: row.get(0)?,
                    collection_name: row.get(1)?,
                    plex_section_key: row.get(2)?,
                    plex_collection_rating_key: row.get(3)?,
                    plex_item_rating_key: row.get(4)?,
                    catalog_item_id: row.get(5)?,
                    match_source: row.get(6)?,
                    synced_at: parse_dt(&synced_raw),
                })
            };
            let mut out = Vec::new();
            if let Some(col) = cname {
                let mut stmt = conn
                    .prepare(
                        "SELECT rule_id, collection_name, plex_section_key, plex_collection_rating_key,
                                plex_item_rating_key, catalog_item_id, match_source, synced_at
                         FROM kometa_collection_members
                         WHERE rule_id = ?1 AND collection_name = ?2
                         ORDER BY plex_item_rating_key ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![rid, col], mapper)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            } else {
                let mut stmt = conn
                    .prepare(
                        "SELECT rule_id, collection_name, plex_section_key, plex_collection_rating_key,
                                plex_item_rating_key, catalog_item_id, match_source, synced_at
                         FROM kometa_collection_members
                         WHERE rule_id = ?1
                         ORDER BY collection_name ASC, plex_item_rating_key ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![rid], mapper)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            }
            Ok(out)
        })
        .await
    }

    pub async fn replace_kometa_collection_members_batch(
        db: &Database,
        rule_id: &str,
        collection_name: &str,
        section_key: &str,
        members: &[KometaCollectionMemberRow],
    ) -> Result<()> {
        let rid = rule_id.to_string();
        let cname = collection_name.to_string();
        let skey = section_key.to_string();
        let members = members.to_vec();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "DELETE FROM kometa_collection_members
                 WHERE rule_id = ?1 AND collection_name = ?2 AND plex_section_key = ?3",
                params![rid, cname, skey],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            for m in &members {
                tx.execute(
                    "INSERT INTO kometa_collection_members (
                        rule_id, collection_name, plex_section_key, plex_collection_rating_key,
                        plex_item_rating_key, catalog_item_id, match_source, synced_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        m.rule_id,
                        m.collection_name,
                        m.plex_section_key,
                        m.plex_collection_rating_key,
                        m.plex_item_rating_key,
                        m.catalog_item_id,
                        m.match_source,
                        m.synced_at.to_rfc3339(),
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

    pub async fn get_kometa_overlay_state(
        db: &Database,
        rating_key: &str,
    ) -> Result<Option<KometaOverlayStateRow>> {
        let rk = rating_key.to_string();
        db.with_conn(move |conn| {
            conn.query_row(
                "SELECT plex_item_rating_key, plex_section_key, catalog_item_id,
                        original_rel_path, original_sha256, original_plex_thumb_path,
                        applied_hash, applied_badges_json, applied_plex_thumb_path,
                        applied_at, last_error, updated_at
                 FROM kometa_overlay_state WHERE plex_item_rating_key = ?1",
                params![rk],
                map_overlay_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn list_kometa_overlay_states(
        db: &Database,
        section_key: Option<&str>,
    ) -> Result<Vec<KometaOverlayStateRow>> {
        let sec = section_key.map(ToOwned::to_owned);
        db.with_conn(move |conn| {
            let mut out = Vec::new();
            if let Some(s) = sec {
                let mut stmt = conn
                    .prepare(
                        "SELECT plex_item_rating_key, plex_section_key, catalog_item_id,
                                original_rel_path, original_sha256, original_plex_thumb_path,
                                applied_hash, applied_badges_json, applied_plex_thumb_path,
                                applied_at, last_error, updated_at
                         FROM kometa_overlay_state
                         WHERE plex_section_key = ?1
                         ORDER BY updated_at DESC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![s], map_overlay_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            } else {
                let mut stmt = conn
                    .prepare(
                        "SELECT plex_item_rating_key, plex_section_key, catalog_item_id,
                                original_rel_path, original_sha256, original_plex_thumb_path,
                                applied_hash, applied_badges_json, applied_plex_thumb_path,
                                applied_at, last_error, updated_at
                         FROM kometa_overlay_state
                         ORDER BY updated_at DESC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], map_overlay_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
            }
            Ok(out)
        })
        .await
    }

    pub async fn upsert_kometa_overlay_state(
        db: &Database,
        row: &KometaOverlayStateRow,
    ) -> Result<()> {
        let row = row.clone();
        db.with_conn(move |conn| {
            let badges_json =
                serde_json::to_string(&row.applied_badges).unwrap_or_else(|_| "[]".to_string());
            conn.execute(
                "INSERT INTO kometa_overlay_state (
                    plex_item_rating_key, plex_section_key, catalog_item_id,
                    original_rel_path, original_sha256, original_plex_thumb_path,
                    applied_hash, applied_badges_json, applied_plex_thumb_path,
                    applied_at, last_error, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(plex_item_rating_key) DO UPDATE SET
                    plex_section_key = excluded.plex_section_key,
                    catalog_item_id = excluded.catalog_item_id,
                    original_rel_path = excluded.original_rel_path,
                    original_sha256 = excluded.original_sha256,
                    original_plex_thumb_path = excluded.original_plex_thumb_path,
                    applied_hash = excluded.applied_hash,
                    applied_badges_json = excluded.applied_badges_json,
                    applied_plex_thumb_path = excluded.applied_plex_thumb_path,
                    applied_at = excluded.applied_at,
                    last_error = excluded.last_error,
                    updated_at = excluded.updated_at",
                params![
                    row.plex_item_rating_key,
                    row.plex_section_key,
                    row.catalog_item_id,
                    row.original_rel_path,
                    row.original_sha256,
                    row.original_plex_thumb_path,
                    row.applied_hash,
                    badges_json,
                    row.applied_plex_thumb_path,
                    row.applied_at.map(|d| d.to_rfc3339()),
                    row.last_error,
                    row.updated_at.to_rfc3339(),
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    pub async fn clear_kometa_overlay_applied(db: &Database, rating_key: &str) -> Result<()> {
        let rk = rating_key.to_string();
        let now = Utc::now().to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE kometa_overlay_state
                 SET applied_hash = NULL,
                     applied_badges_json = '[]',
                     applied_plex_thumb_path = NULL,
                     applied_at = NULL,
                     last_error = NULL,
                     updated_at = ?2
                 WHERE plex_item_rating_key = ?1",
                params![rk, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
    }

    /// Load best active `MediaInfoSummary` + `edition` per `catalog_item_id` from `0020` tables.
    pub async fn load_item_mediainfo_map(
        db: &Database,
    ) -> Result<HashMap<String, MediaInfoDetailsRecord>> {
        db.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT mf.catalog_item_id, mf.id, mf.quality_label,
                            mfd.edition, mfd.mediainfo_json, mfd.mediainfo_fingerprint
                     FROM media_files mf
                     LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                     WHERE COALESCE(mf.superseded, 0) = 0
                     ORDER BY mf.score DESC, mf.size_bytes DESC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| {
                    let mi_raw: Option<String> = r.get(4)?;
                    let mediainfo = mi_raw
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<MediaInfoSummary>(s).ok());
                    Ok(MediaInfoDetailsRecord {
                        catalog_item_id: r.get(0)?,
                        media_file_id: r.get(1)?,
                        quality_label: r.get(2)?,
                        edition: r.get(3)?,
                        mediainfo,
                        mediainfo_fingerprint: r.get(5)?,
                    })
                })
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let mut map: HashMap<String, MediaInfoDetailsRecord> = HashMap::new();
            for r in rows {
                let rec = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                let replace = match map.get(&rec.catalog_item_id) {
                    None => true,
                    Some(existing) => {
                        let new_h = rec
                            .mediainfo
                            .as_ref()
                            .and_then(|m| m.video_height)
                            .unwrap_or(0);
                        let old_h = existing
                            .mediainfo
                            .as_ref()
                            .and_then(|m| m.video_height)
                            .unwrap_or(0);
                        (rec.mediainfo.is_some() && existing.mediainfo.is_none()) || new_h > old_h
                    }
                };
                if replace {
                    map.insert(rec.catalog_item_id.clone(), rec);
                }
            }
            Ok(map)
        })
        .await
    }

    pub async fn load_catalog_tags_map(db: &Database) -> Result<HashMap<String, Vec<String>>> {
        db.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT ct.catalog_item_id, t.label
                     FROM catalog_tags ct
                     JOIN tags t ON t.id = ct.tag_id",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out: HashMap<String, Vec<String>> = HashMap::new();
            for r in rows {
                let (cid, label) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                out.entry(cid).or_default().push(label);
            }
            Ok(out)
        })
        .await
    }

    pub async fn load_import_list_items(
        db: &Database,
        list_id: &str,
    ) -> Result<Vec<ImportListItemRecord>> {
        let lid = list_id.to_string();
        db.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT list_id, scheme, external_id, kind, title, year, rank
                     FROM import_list_items
                     WHERE list_id = ?1
                     ORDER BY COALESCE(rank, 999999) ASC, title ASC
                     LIMIT 2000",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map(params![lid], |r| {
                    let year_i: Option<i64> = r.get(5)?;
                    Ok(ImportListItemRecord {
                        list_id: r.get(0)?,
                        scheme: r.get(1)?,
                        external_id: r.get(2)?,
                        kind: r.get(3)?,
                        title: r.get(4)?,
                        year: year_i.and_then(|y| u16::try_from(y).ok()),
                        rank: r.get(6)?,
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

    /// Reads Monarr local watch telemetry (`watch_events` + `catalog_items`) so Tautulli-style
    /// "Most Watched" / "Popular" collections work natively without requiring Tautulli.
    pub async fn load_local_watch_stats(
        db: &Database,
        days: Option<u32>,
        limit: usize,
    ) -> Result<Vec<LocalWatchStat>> {
        let cutoff = days.map(|d| (Utc::now() - chrono::Duration::days(i64::from(d))).to_rfc3339());
        let lim = limit.clamp(1, 500) as i64;
        db.with_conn(move |conn| {
            let sql = if cutoff.is_some() {
                "SELECT ci.id, ci.kind, ci.title, ci.year, COUNT(we.id) AS cnt, MAX(we.watched_at) AS last_w
                 FROM watch_events we
                 JOIN catalog_items ci ON ci.id = we.catalog_item_id
                 WHERE we.watched_at >= ?1
                 GROUP BY ci.id
                 ORDER BY cnt DESC, last_w DESC
                 LIMIT ?2"
            } else {
                "SELECT ci.id, ci.kind, ci.title, ci.year, COUNT(we.id) AS cnt, MAX(we.watched_at) AS last_w
                 FROM watch_events we
                 JOIN catalog_items ci ON ci.id = we.catalog_item_id
                 GROUP BY ci.id
                 ORDER BY cnt DESC, last_w DESC
                 LIMIT ?1"
            };
            let mut stmt = conn
                .prepare(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mapper = |r: &monarr_db::rusqlite::Row<'_>| -> monarr_db::rusqlite::Result<LocalWatchStat> {
                let kind_s: String = r.get(1)?;
                let year_i: Option<i64> = r.get(3)?;
                let last_w: Option<String> = r.get(5)?;
                Ok(LocalWatchStat {
                    catalog_item_id: r.get(0)?,
                    kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
                    title: r.get(2)?,
                    year: year_i.and_then(|y| u16::try_from(y).ok()),
                    watch_count: r.get(4)?,
                    last_watched_at: parse_dt_opt(last_w),
                })
            };
            let rows = match cutoff {
                Some(c) => stmt.query_map(params![c, lim], mapper),
                None => stmt.query_map(params![lim], mapper),
            }
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn is_catalog_artwork_pinned(db: &Database, catalog_item_id: &str) -> Result<bool> {
        let cid = catalog_item_id.to_string();
        db.with_conn(move |conn| {
            let pinned: Option<i64> = conn
                .query_row(
                    "SELECT pinned FROM catalog_artwork
                     WHERE catalog_item_id = ?1 AND kind = 'poster' AND season_number = -1",
                    params![cid],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(pinned.unwrap_or(0) != 0)
        })
        .await
    }
}

// ============================================================================
// Submodule 2: Kometa YAML Parser, Smart Filters, Schedules & Dynamic Builders
// ============================================================================

pub mod rules {
    use super::db::{KometaRuleRow, MediaInfoDetailsRecord};
    use super::*;
    use serde_yaml_ng::Value as YamlValue;

    pub const MAX_KOMETA_YAML_BYTES: usize = 256 * 1024;
    pub const MAX_YAML_DEPTH: usize = 16;
    pub const MAX_YAML_ALIASES: usize = 64;

    #[derive(Debug, Clone, Serialize, Deserialize, Default)]
    #[serde(default)]
    pub struct CollectionPresentationConfig {
        pub summary: Option<String>,
        pub sort_title: Option<String>,
        /// Plex collection mode: `-1` default, `0` hide, `1` hide_items, `2` show_items.
        pub collection_mode: Option<i32>,
        /// Plex collection order: `0` release, `1` alpha, `2` custom.
        pub collection_order: Option<i32>,
        /// `"sync"` or `"append"`
        pub sync_mode: String,
        pub minimum_items: usize,
        pub delete_if_empty: bool,
        pub delete_not_scheduled: bool,
        pub url_poster: Option<String>,
        pub labels: Vec<String>,
        pub sync_labels: bool,
        pub radarr_add_missing: bool,
        pub sonarr_add_missing: bool,
        pub visible_library: Option<bool>,
        pub visible_home: Option<bool>,
        pub visible_shared: Option<bool>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, Default)]
    #[serde(default)]
    pub struct KometaMetadataOverride {
        pub key: String,
        pub title: Option<String>,
        pub sort_title: Option<String>,
        pub original_title: Option<String>,
        pub summary: Option<String>,
        pub tagline: Option<String>,
        pub content_rating: Option<String>,
        pub critic_rating: Option<f64>,
        pub audience_rating: Option<f64>,
        pub studio: Option<String>,
        pub genres: Option<Vec<String>>,
        pub labels: Option<Vec<String>>,
        pub sync_labels: bool,
        pub url_poster: Option<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[serde(tag = "op", rename_all = "snake_case")]
    pub enum KometaLibraryOpSpec {
        MassCriticRatingUpdate { source: String },
        MassAudienceRatingUpdate { source: String },
        MassGenreUpdate { source: String },
        MassContentRatingUpdate { source: String },
        SplitDuplicates,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(default)]
    pub struct KometaPlaylistSpec {
        pub title: String,
        pub playlist_type: String,
        pub sync_mode: String,
        pub libraries: Vec<String>,
        pub schedule: Option<String>,
        pub builder_config_json: Value,
    }

    impl Default for KometaPlaylistSpec {
        fn default() -> Self {
            Self {
                title: String::new(),
                playlist_type: "video".to_string(),
                sync_mode: "sync".to_string(),
                libraries: Vec::new(),
                schedule: None,
                builder_config_json: json!({}),
            }
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(default)]
    pub struct KometaDynamicCollectionSpec {
        pub key: String,
        /// `decade`, `genre`, `director`, `studio`, `network`, `collection`
        pub dynamic_type: String,
        pub media_kind: String,
        pub include: Vec<String>,
        pub exclude: Vec<String>,
        pub min_count: usize,
        pub title_format: Option<String>,
        pub presentation: CollectionPresentationConfig,
    }

    impl Default for KometaDynamicCollectionSpec {
        fn default() -> Self {
            Self {
                key: String::new(),
                dynamic_type: "genre".to_string(),
                media_kind: "movie".to_string(),
                include: Vec::new(),
                exclude: Vec::new(),
                min_count: 1,
                title_format: None,
                presentation: CollectionPresentationConfig {
                    sync_mode: "sync".to_string(),
                    minimum_items: 1,
                    ..Default::default()
                },
            }
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, Default)]
    pub struct KometaParsedConfig {
        pub rules: Vec<KometaRuleRow>,
        pub dynamic_collections: Vec<KometaDynamicCollectionSpec>,
        pub playlists: Vec<KometaPlaylistSpec>,
        pub metadata_overrides: HashMap<String, KometaMetadataOverride>,
        pub library_operations: Vec<KometaLibraryOpSpec>,
        pub warnings: Vec<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[serde(tag = "op", content = "args", rename_all = "snake_case")]
    pub enum SmartFilterExpr {
        All(Vec<SmartFilterExpr>),
        Any(Vec<SmartFilterExpr>),
        Not(Box<SmartFilterExpr>),
        Predicate(FilterPredicate),
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[serde(tag = "field", rename_all = "snake_case")]
    pub enum FilterPredicate {
        YearEq { value: u16 },
        YearGte { value: u16 },
        YearLte { value: u16 },
        YearBetween { min: u16, max: u16 },
        Decade { decade: u16 },
        Genre { value: String },
        Studio { value: String },
        Network { value: String },
        Director { value: String },
        Actor { value: String },
        Certification { value: String },
        OriginalLanguage { value: String },
        Tag { value: String },
        QualityProfile { value: String },
        Status { value: String },
        Resolution { value: String },
        Hdr { value: String },
        AudioCodec { value: String },
        AudioAtmos { value: bool },
        AudioDtsX { value: bool },
        AudioLanguage { value: String },
        Edition { value: String },
        TmdbRatingGte { value: f64 },
        VoteCountGte { value: u64 },
        PlexUnwatched { value: bool },
        PlexAddedWithinDays { days: u32 },
        TitleContains { value: String },
    }

    pub struct FilterEvalContext<'a> {
        pub item: &'a CatalogItem,
        pub mediainfo: Option<&'a MediaInfoDetailsRecord>,
        pub tags: &'a [String],
        pub plex: Option<&'a PlexItemRow>,
        pub now: DateTime<Utc>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct CronSchedule {
        pub minutes: Vec<u32>,
        pub hours: Vec<u32>,
        pub days_of_month: Vec<u32>,
        pub months: Vec<u32>,
        pub days_of_week: Vec<u32>,
    }

    impl CronSchedule {
        pub fn parse(expr: &str) -> Result<Self> {
            let parts: Vec<&str> = expr.split_whitespace().collect();
            if parts.len() != 5 {
                return Err(MonarrError::Parse(format!(
                    "cron schedule '{expr}' must have exactly 5 fields"
                )));
            }
            Ok(Self {
                minutes: parse_cron_field(parts[0], 0, 59)?,
                hours: parse_cron_field(parts[1], 0, 23)?,
                days_of_month: parse_cron_field(parts[2], 1, 31)?,
                months: parse_cron_field(parts[3], 1, 12)?,
                days_of_week: parse_cron_field(parts[4], 0, 6)?,
            })
        }

        pub fn matches(&self, dt: DateTime<Utc>) -> bool {
            let min = dt.minute();
            let hr = dt.hour();
            let dom = dt.day();
            let mon = dt.month();
            let dow = dt.weekday().num_days_from_sunday();
            self.minutes.contains(&min)
                && self.hours.contains(&hr)
                && self.days_of_month.contains(&dom)
                && self.months.contains(&mon)
                && self.days_of_week.contains(&dow)
        }
    }

    fn parse_cron_field(field: &str, min: u32, max: u32) -> Result<Vec<u32>> {
        let mut out = Vec::new();
        for token in field.split(',') {
            let token = token.trim();
            if token == "*" {
                out.extend(min..=max);
                continue;
            }
            if let Some(step_s) = token.strip_prefix("*/") {
                let step: u32 =
                    step_s.parse().ok().filter(|&v| v > 0).ok_or_else(|| {
                        MonarrError::Parse(format!("invalid cron step '{field}'"))
                    })?;
                let mut v = min;
                while v <= max {
                    out.push(v);
                    v = v.saturating_add(step);
                }
                continue;
            }
            if let Some((a_s, b_s)) = token.split_once('-') {
                let a: u32 = a_s
                    .parse()
                    .map_err(|_| MonarrError::Parse(format!("invalid cron range '{field}'")))?;
                let b: u32 = b_s
                    .parse()
                    .map_err(|_| MonarrError::Parse(format!("invalid cron range '{field}'")))?;
                if a > b || a < min || b > max {
                    return Err(MonarrError::Parse(format!(
                        "cron range '{field}' out of bounds {min}..={max}"
                    )));
                }
                out.extend(a..=b);
                continue;
            }
            let val: u32 = token
                .parse()
                .map_err(|_| MonarrError::Parse(format!("invalid cron value '{field}'")))?;
            if val < min || val > max {
                return Err(MonarrError::Parse(format!(
                    "cron value '{val}' out of bounds {min}..={max}"
                )));
            }
            out.push(val);
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum KometaSchedule {
        All,
        Never,
        Daily,
        Weekly(Vec<Weekday>),
        Monthly(u32),
        Cron(CronSchedule),
    }

    impl KometaSchedule {
        pub fn parse(raw: &str) -> Result<Self> {
            let s = raw.trim();
            let lower = s.to_ascii_lowercase();
            if lower.is_empty() || lower == "all" || lower == "daily" {
                return Ok(if lower == "daily" {
                    Self::Daily
                } else {
                    Self::All
                });
            }
            if lower == "never" {
                return Ok(Self::Never);
            }
            if let Some(inner) = lower
                .strip_prefix("weekly(")
                .and_then(|x| x.strip_suffix(')'))
            {
                let mut days = Vec::new();
                for d in inner.split('|').flat_map(|p| p.split(',')) {
                    let wd = match d.trim() {
                        "mon" | "monday" => Weekday::Mon,
                        "tue" | "tuesday" => Weekday::Tue,
                        "wed" | "wednesday" => Weekday::Wed,
                        "thu" | "thursday" => Weekday::Thu,
                        "fri" | "friday" => Weekday::Fri,
                        "sat" | "saturday" => Weekday::Sat,
                        "sun" | "sunday" => Weekday::Sun,
                        other => {
                            return Err(MonarrError::Parse(format!(
                                "invalid weekly schedule weekday '{other}'"
                            )))
                        }
                    };
                    days.push(wd);
                }
                return Ok(Self::Weekly(days));
            }
            if let Some(inner) = lower
                .strip_prefix("monthly(")
                .and_then(|x| x.strip_suffix(')'))
            {
                let day: u32 = inner
                    .trim()
                    .parse()
                    .ok()
                    .filter(|&d| (1..=31).contains(&d))
                    .ok_or_else(|| {
                        MonarrError::Parse(format!("invalid monthly schedule day '{inner}'"))
                    })?;
                return Ok(Self::Monthly(day));
            }
            Ok(Self::Cron(CronSchedule::parse(s)?))
        }

        pub fn is_due_at(&self, dt: DateTime<Utc>) -> bool {
            match self {
                Self::All | Self::Daily => true,
                Self::Never => false,
                Self::Weekly(days) => days.contains(&dt.weekday()),
                Self::Monthly(day) => dt.day() == *day,
                Self::Cron(c) => c.matches(dt),
            }
        }
    }

    pub fn parse_collection_mode(v: &YamlValue) -> Option<i32> {
        if let Some(n) = v.as_i64() {
            return i32::try_from(n).ok().filter(|m| (-1..=2).contains(m));
        }
        let s = v.as_str()?.trim().to_ascii_lowercase();
        match s.as_str() {
            "default" => Some(-1),
            "hide" => Some(0),
            "hide_items" | "hideitems" => Some(1),
            "show_items" | "showitems" => Some(2),
            _ => None,
        }
    }

    pub fn parse_collection_order(v: &YamlValue) -> Option<i32> {
        if let Some(n) = v.as_i64() {
            return i32::try_from(n).ok().filter(|o| (0..=2).contains(o));
        }
        let s = v.as_str()?.trim().to_ascii_lowercase();
        match s.as_str() {
            "release" => Some(0),
            "alpha" | "alphabetical" => Some(1),
            "custom" => Some(2),
            _ => None,
        }
    }

    fn yaml_to_json(v: &YamlValue, depth: usize) -> Result<Value> {
        if depth > MAX_YAML_DEPTH {
            return Err(MonarrError::Parse(format!(
                "YAML nesting depth exceeds maximum ({MAX_YAML_DEPTH})"
            )));
        }
        match v {
            YamlValue::Null => Ok(Value::Null),
            YamlValue::Bool(b) => Ok(Value::Bool(*b)),
            YamlValue::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Ok(json!(i))
                } else if let Some(u) = n.as_u64() {
                    Ok(json!(u))
                } else if let Some(f) = n.as_f64() {
                    Ok(json!(f))
                } else {
                    Ok(Value::Null)
                }
            }
            YamlValue::String(s) => Ok(Value::String(s.clone())),
            YamlValue::Sequence(seq) => {
                let mut arr = Vec::with_capacity(seq.len());
                for item in seq {
                    arr.push(yaml_to_json(item, depth + 1)?);
                }
                Ok(Value::Array(arr))
            }
            YamlValue::Mapping(map) => {
                let mut obj = serde_json::Map::new();
                for (k, val) in map {
                    let key_s = match k {
                        YamlValue::String(s) => s.clone(),
                        YamlValue::Number(n) => n.to_string(),
                        YamlValue::Bool(b) => b.to_string(),
                        _ => continue,
                    };
                    obj.insert(key_s, yaml_to_json(val, depth + 1)?);
                }
                Ok(Value::Object(obj))
            }
            YamlValue::Tagged(tagged) => yaml_to_json(&tagged.value, depth + 1),
        }
    }

    fn check_yaml_safety(raw: &str) -> Result<()> {
        if raw.len() > MAX_KOMETA_YAML_BYTES {
            return Err(MonarrError::Parse(format!(
                "Kometa YAML ({} bytes) exceeds 256 KiB cap",
                raw.len()
            )));
        }
        let mut alias_count = 0usize;
        let mut anchor_count = 0usize;
        for line in raw.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') {
                continue;
            }
            for tok in trimmed.split_whitespace() {
                if tok.starts_with('&') && tok.len() > 1 {
                    anchor_count += 1;
                } else if tok.starts_with('*') && tok.len() > 1 {
                    alias_count += 1;
                }
            }
        }
        if anchor_count > MAX_YAML_ALIASES || alias_count > MAX_YAML_ALIASES {
            return Err(MonarrError::Policy(format!(
                "Kometa YAML exceeds safe anchor/alias limit ({MAX_YAML_ALIASES})"
            )));
        }
        Ok(())
    }

    fn yaml_string_list(v: &YamlValue) -> Vec<String> {
        match v {
            YamlValue::String(s) => s
                .split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect(),
            YamlValue::Sequence(seq) => seq
                .iter()
                .filter_map(|i| i.as_str().map(|s| s.trim().to_string()))
                .filter(|x| !x.is_empty())
                .collect(),
            _ => Vec::new(),
        }
    }

    fn slug_id(prefix: &str, name: &str) -> String {
        let slug: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let compact: String = slug
            .split('-')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        let mut h = Sha256::new();
        h.update(name.as_bytes());
        let short = hex::encode(&h.finalize()[..4]);
        format!("{prefix}-{compact}-{short}")
    }

    fn parse_presentation_from_map(
        map: &serde_yaml_ng::Mapping,
        warnings: &mut Vec<String>,
        col_name: &str,
    ) -> Result<CollectionPresentationConfig> {
        let mut pres = CollectionPresentationConfig {
            sync_mode: "sync".to_string(),
            minimum_items: 1,
            ..Default::default()
        };
        if let Some(s) = map.get("summary").and_then(YamlValue::as_str) {
            pres.summary = Some(s.to_string());
        }
        if let Some(st) = map.get("sort_title").and_then(YamlValue::as_str) {
            pres.sort_title = Some(st.to_string());
        }
        if let Some(m) = map.get("collection_mode").and_then(parse_collection_mode) {
            pres.collection_mode = Some(m);
        }
        if let Some(o) = map.get("collection_order").and_then(parse_collection_order) {
            pres.collection_order = Some(o);
        }
        if let Some(sm) = map.get("sync_mode").and_then(YamlValue::as_str) {
            let norm = sm.trim().to_ascii_lowercase();
            if norm == "append" || norm == "sync" {
                pres.sync_mode = norm;
            } else {
                warnings.push(format!(
                    "collection '{col_name}': unsupported sync_mode '{sm}', defaulting to 'sync'"
                ));
            }
        }
        if let Some(min) = map.get("minimum_items").and_then(YamlValue::as_u64) {
            pres.minimum_items = (min as usize).max(1);
        }
        if let Some(del) = map
            .get("delete_below_minimum")
            .or_else(|| map.get("delete_if_empty"))
            .and_then(YamlValue::as_bool)
        {
            pres.delete_if_empty = del;
        }
        if let Some(dns) = map.get("delete_not_scheduled").and_then(YamlValue::as_bool) {
            pres.delete_not_scheduled = dns;
        }
        if let Some(rad) = map.get("radarr_add_missing").and_then(YamlValue::as_bool) {
            pres.radarr_add_missing = rad;
        }
        if let Some(son) = map.get("sonarr_add_missing").and_then(YamlValue::as_bool) {
            pres.sonarr_add_missing = son;
        }
        if let Some(v) = map.get("visible_library").and_then(YamlValue::as_bool) {
            pres.visible_library = Some(v);
        }
        if let Some(v) = map.get("visible_home").and_then(YamlValue::as_bool) {
            pres.visible_home = Some(v);
        }
        if let Some(v) = map.get("visible_shared").and_then(YamlValue::as_bool) {
            pres.visible_shared = Some(v);
        }
        if let Some(lbl_sync) = map.get("label.sync") {
            pres.labels = yaml_string_list(lbl_sync);
            pres.sync_labels = true;
        } else if let Some(lbl) = map.get("label") {
            pres.labels = yaml_string_list(lbl);
            pres.sync_labels = false;
        }
        if let Some(poster) = map.get("url_poster").and_then(YamlValue::as_str) {
            let trimmed = poster.trim();
            if !trimmed.is_empty() {
                validate_allowed_upstream_artwork_url(trimmed, None)?;
                pres.url_poster = Some(trimmed.to_string());
            }
        }
        Ok(pres)
    }

    fn smart_filter_from_yaml_map(map: &serde_yaml_ng::Mapping) -> Result<SmartFilterExpr> {
        let mut preds = Vec::new();
        for (k, v) in map {
            let Some(key) = k.as_str() else {
                continue;
            };
            let key_lc = key.trim().to_ascii_lowercase();
            match key_lc.as_str() {
                "all" => {
                    if let Some(sub) = v.as_mapping() {
                        preds.push(smart_filter_from_yaml_map(sub)?);
                    }
                }
                "any" => {
                    if let Some(seq) = v.as_sequence() {
                        let mut subs = Vec::new();
                        for item in seq {
                            if let Some(sub) = item.as_mapping() {
                                subs.push(smart_filter_from_yaml_map(sub)?);
                            }
                        }
                        preds.push(SmartFilterExpr::Any(subs));
                    } else if let Some(sub) = v.as_mapping() {
                        let mut subs = Vec::new();
                        for (sk, sv) in sub {
                            let mut one = serde_yaml_ng::Mapping::new();
                            one.insert(sk.clone(), sv.clone());
                            subs.push(smart_filter_from_yaml_map(&one)?);
                        }
                        preds.push(SmartFilterExpr::Any(subs));
                    }
                }
                "not" => {
                    if let Some(sub) = v.as_mapping() {
                        preds.push(SmartFilterExpr::Not(Box::new(smart_filter_from_yaml_map(
                            sub,
                        )?)));
                    }
                }
                "year" => {
                    if let Some(y) = v.as_u64().and_then(|n| u16::try_from(n).ok()) {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::YearEq {
                            value: y,
                        }));
                    }
                }
                "year.gte" => {
                    if let Some(y) = v.as_u64().and_then(|n| u16::try_from(n).ok()) {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::YearGte {
                            value: y,
                        }));
                    }
                }
                "year.lte" => {
                    if let Some(y) = v.as_u64().and_then(|n| u16::try_from(n).ok()) {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::YearLte {
                            value: y,
                        }));
                    }
                }
                "decade" => {
                    if let Some(d) = v.as_u64().and_then(|n| u16::try_from(n).ok()) {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::Decade {
                            decade: d,
                        }));
                    } else if let Some(s) = v.as_str() {
                        if let Ok(d) = s.trim_end_matches('s').parse::<u16>() {
                            preds.push(SmartFilterExpr::Predicate(FilterPredicate::Decade {
                                decade: d,
                            }));
                        }
                    }
                }
                "genre" => {
                    for g in yaml_string_list(v) {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::Genre {
                            value: g,
                        }));
                    }
                }
                "studio" => {
                    for st in yaml_string_list(v) {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::Studio {
                            value: st,
                        }));
                    }
                }
                "network" => {
                    for nw in yaml_string_list(v) {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::Network {
                            value: nw,
                        }));
                    }
                }
                "director" => {
                    for dr in yaml_string_list(v) {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::Director {
                            value: dr,
                        }));
                    }
                }
                "actor" => {
                    for ac in yaml_string_list(v) {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::Actor {
                            value: ac,
                        }));
                    }
                }
                "content_rating" | "certification" => {
                    for cr in yaml_string_list(v) {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::Certification {
                            value: cr,
                        }));
                    }
                }
                "original_language" | "language" => {
                    for lg in yaml_string_list(v) {
                        preds.push(SmartFilterExpr::Predicate(
                            FilterPredicate::OriginalLanguage { value: lg },
                        ));
                    }
                }
                "tag" => {
                    for tg in yaml_string_list(v) {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::Tag {
                            value: tg,
                        }));
                    }
                }
                "resolution" => {
                    if let Some(r) = v.as_str() {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::Resolution {
                            value: r.to_string(),
                        }));
                    }
                }
                "hdr" => {
                    if let Some(h) = v.as_str() {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::Hdr {
                            value: h.to_string(),
                        }));
                    }
                }
                "audio_language" => {
                    for lg in yaml_string_list(v) {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::AudioLanguage {
                            value: lg,
                        }));
                    }
                }
                "critic_rating.gte" | "tmdb_rating.gte" | "audience_rating.gte" => {
                    if let Some(r) = v.as_f64() {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::TmdbRatingGte {
                            value: r,
                        }));
                    }
                }
                "unplayed" | "plex_unwatched" => {
                    if let Some(b) = v.as_bool() {
                        preds.push(SmartFilterExpr::Predicate(FilterPredicate::PlexUnwatched {
                            value: b,
                        }));
                    }
                }
                "added" | "added_within_days" => {
                    if let Some(d) = v.as_u64().and_then(|n| u32::try_from(n).ok()) {
                        preds.push(SmartFilterExpr::Predicate(
                            FilterPredicate::PlexAddedWithinDays { days: d },
                        ));
                    }
                }
                _ => {}
            }
        }
        if preds.len() == 1 {
            Ok(preds.remove(0))
        } else {
            Ok(SmartFilterExpr::All(preds))
        }
    }

    /// Parse a Kometa YAML config/collection/overlay file into normalized Monarr rules + specs.
    /// Rejects payloads > 256 KiB, excessive YAML anchors/aliases, and non-allowlisted `url_poster`s.
    pub fn parse_kometa_yaml(raw: &str) -> Result<KometaParsedConfig> {
        check_yaml_safety(raw)?;
        let mut hasher = Sha256::new();
        hasher.update(raw.as_bytes());
        let yaml_hash = hex::encode(hasher.finalize());

        let doc: YamlValue = serde_yaml_ng::from_str(raw)
            .map_err(|e| MonarrError::Parse(format!("invalid Kometa YAML: {e}")))?;
        let _ = yaml_to_json(&doc, 0)?;

        let Some(root) = doc.as_mapping() else {
            return Err(MonarrError::Parse(
                "Kometa YAML root must be a mapping".into(),
            ));
        };

        let mut parsed = KometaParsedConfig::default();
        let now = Utc::now();

        // Determine default media_kind from `libraries:` if present
        let mut default_media_kind = "movie".to_string();
        if let Some(libs) = root.get("libraries").and_then(YamlValue::as_mapping) {
            for (lib_name_v, lib_body) in libs {
                let lib_name = lib_name_v
                    .as_str()
                    .unwrap_or("Library")
                    .to_ascii_lowercase();
                if lib_name.contains("tv")
                    || lib_name.contains("show")
                    || lib_name.contains("anime")
                {
                    default_media_kind = "tv".to_string();
                }
                if let Some(lib_map) = lib_body.as_mapping() {
                    if let Some(ops) = lib_map.get("operations").and_then(YamlValue::as_mapping) {
                        for (ok, ov) in ops {
                            let Some(op_name) = ok.as_str() else {
                                continue;
                            };
                            match op_name {
                                "mass_critic_rating_update" => {
                                    parsed.library_operations.push(
                                        KometaLibraryOpSpec::MassCriticRatingUpdate {
                                            source: ov.as_str().unwrap_or("tmdb").to_string(),
                                        },
                                    );
                                }
                                "mass_audience_rating_update" => {
                                    parsed.library_operations.push(
                                        KometaLibraryOpSpec::MassAudienceRatingUpdate {
                                            source: ov.as_str().unwrap_or("tmdb").to_string(),
                                        },
                                    );
                                }
                                "mass_genre_update" => {
                                    parsed.library_operations.push(
                                        KometaLibraryOpSpec::MassGenreUpdate {
                                            source: ov.as_str().unwrap_or("tmdb").to_string(),
                                        },
                                    );
                                }
                                "mass_content_rating_update" => {
                                    parsed.library_operations.push(
                                        KometaLibraryOpSpec::MassContentRatingUpdate {
                                            source: ov.as_str().unwrap_or("omdb").to_string(),
                                        },
                                    );
                                }
                                "split_duplicates" if ov.as_bool().unwrap_or(false) => {
                                    parsed
                                        .library_operations
                                        .push(KometaLibraryOpSpec::SplitDuplicates);
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        // 1. Parse `collections:`
        if let Some(cols) = root.get("collections").and_then(YamlValue::as_mapping) {
            for (col_key, col_val) in cols {
                let Some(col_name) = col_key.as_str().map(str::trim).filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let Some(map) = col_val.as_mapping() else {
                    parsed.warnings.push(format!(
                        "collection '{col_name}' is not a YAML mapping; skipped"
                    ));
                    continue;
                };

                let pres = parse_presentation_from_map(map, &mut parsed.warnings, col_name)?;
                let schedule = map
                    .get("schedule")
                    .and_then(YamlValue::as_str)
                    .map(ToOwned::to_owned);
                let media_kind = map
                    .get("media_kind")
                    .and_then(YamlValue::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| matches!(s.as_str(), "movie" | "tv" | "channel_feed"))
                    .unwrap_or_else(|| default_media_kind.clone());

                let (builder_type, builder_cfg) =
                    extract_collection_builder(map, &mut parsed.warnings, col_name)?;
                let pres_json = serde_json::to_value(&pres).unwrap_or_else(|_| json!({}));

                parsed.rules.push(KometaRuleRow {
                    id: slug_id("kcol", col_name),
                    name: col_name.to_string(),
                    rule_kind: "collection".to_string(),
                    media_kind: media_kind.clone(),
                    enabled: true,
                    priority: map
                        .get("priority")
                        .and_then(YamlValue::as_i64)
                        .and_then(|p| i32::try_from(p).ok())
                        .unwrap_or(50),
                    plex_section_keys: map
                        .get("plex_section_keys")
                        .map(yaml_string_list)
                        .unwrap_or_default(),
                    include_channel_feeds: map
                        .get("include_channel_feeds")
                        .and_then(YamlValue::as_bool)
                        .unwrap_or(false),
                    builder_type,
                    builder_config_json: builder_cfg,
                    presentation_json: pres_json,
                    overlay_style_json: json!({}),
                    schedule_cron: schedule,
                    source_yaml_hash: Some(yaml_hash.clone()),
                    created_at: now,
                    updated_at: now,
                });
            }
        }

        // 2. Parse `dynamic_collections:`
        if let Some(dyns) = root
            .get("dynamic_collections")
            .and_then(YamlValue::as_mapping)
        {
            for (k, v) in dyns {
                let Some(key_name) = k.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let Some(map) = v.as_mapping() else {
                    continue;
                };
                let dyn_type = map
                    .get("type")
                    .and_then(YamlValue::as_str)
                    .unwrap_or("genre")
                    .trim()
                    .to_ascii_lowercase();
                let data_map = map.get("data").and_then(YamlValue::as_mapping);
                let include = data_map
                    .and_then(|d| d.get("include"))
                    .map(yaml_string_list)
                    .unwrap_or_default();
                let exclude = data_map
                    .and_then(|d| d.get("exclude"))
                    .map(yaml_string_list)
                    .unwrap_or_default();
                let min_count = data_map
                    .and_then(|d| d.get("min_count").or_else(|| d.get("minimum_items")))
                    .and_then(YamlValue::as_u64)
                    .or_else(|| map.get("minimum_items").and_then(YamlValue::as_u64))
                    .unwrap_or(1)
                    .max(1) as usize;
                let pres = parse_presentation_from_map(map, &mut parsed.warnings, key_name)?;
                let title_format = map
                    .get("title_format")
                    .and_then(YamlValue::as_str)
                    .map(ToOwned::to_owned);
                let media_kind = map
                    .get("media_kind")
                    .and_then(YamlValue::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| matches!(s.as_str(), "movie" | "tv" | "channel_feed"))
                    .unwrap_or_else(|| default_media_kind.clone());

                let builder_type = match dyn_type.as_str() {
                    "decade" => "dynamic_decade",
                    "studio" | "network" => "dynamic_studio",
                    "collection" | "franchise" => "tmdb_franchise",
                    _ => "dynamic_genre",
                }
                .to_string();

                let spec = KometaDynamicCollectionSpec {
                    key: key_name.to_string(),
                    dynamic_type: dyn_type.clone(),
                    media_kind: media_kind.clone(),
                    include: include.clone(),
                    exclude: exclude.clone(),
                    min_count,
                    title_format: title_format.clone(),
                    presentation: pres.clone(),
                };
                parsed.dynamic_collections.push(spec.clone());

                parsed.rules.push(KometaRuleRow {
                    id: slug_id("kdyn", key_name),
                    name: key_name.to_string(),
                    rule_kind: "collection".to_string(),
                    media_kind,
                    enabled: true,
                    priority: 45,
                    plex_section_keys: Vec::new(),
                    include_channel_feeds: false,
                    builder_type,
                    builder_config_json: json!({
                        "dynamic_type": dyn_type,
                        "include": include,
                        "exclude": exclude,
                        "min_count": min_count,
                        "title_format": title_format,
                    }),
                    presentation_json: serde_json::to_value(&pres).unwrap_or_else(|_| json!({})),
                    overlay_style_json: json!({}),
                    schedule_cron: map
                        .get("schedule")
                        .and_then(YamlValue::as_str)
                        .map(ToOwned::to_owned),
                    source_yaml_hash: Some(yaml_hash.clone()),
                    created_at: now,
                    updated_at: now,
                });
            }
        }

        // 3. Parse `playlists:`
        if let Some(pls) = root.get("playlists").and_then(YamlValue::as_mapping) {
            for (k, v) in pls {
                let Some(title) = k.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let Some(map) = v.as_mapping() else {
                    continue;
                };
                let sync_mode = map
                    .get("sync_mode")
                    .and_then(YamlValue::as_str)
                    .unwrap_or("sync")
                    .to_ascii_lowercase();
                let playlist_type = map
                    .get("playlist_type")
                    .and_then(YamlValue::as_str)
                    .unwrap_or("video")
                    .to_ascii_lowercase();
                let libraries = map
                    .get("libraries")
                    .map(yaml_string_list)
                    .unwrap_or_default();
                let schedule = map
                    .get("schedule")
                    .and_then(YamlValue::as_str)
                    .map(ToOwned::to_owned);
                let builder_cfg = yaml_to_json(v, 1)?;
                parsed.playlists.push(KometaPlaylistSpec {
                    title: title.to_string(),
                    playlist_type,
                    sync_mode,
                    libraries,
                    schedule,
                    builder_config_json: builder_cfg,
                });
            }
        }

        // 4. Parse `overlays:`
        if let Some(ovs) = root.get("overlays").and_then(YamlValue::as_mapping) {
            for (k, v) in ovs {
                let Some(ov_name) = k.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let Some(map) = v.as_mapping() else {
                    continue;
                };
                let style_json = yaml_to_json(v, 1)?;
                let builder_cfg = if let Some(sf) = map
                    .get("smart_filter")
                    .or_else(|| map.get("filters"))
                    .and_then(YamlValue::as_mapping)
                {
                    let expr = smart_filter_from_yaml_map(sf)?;
                    json!({ "smart_filter": expr })
                } else {
                    json!({})
                };
                let media_kind = map
                    .get("media_kind")
                    .and_then(YamlValue::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| matches!(s.as_str(), "movie" | "tv" | "channel_feed"))
                    .unwrap_or_else(|| default_media_kind.clone());

                parsed.rules.push(KometaRuleRow {
                    id: slug_id("kov", ov_name),
                    name: ov_name.to_string(),
                    rule_kind: "overlay".to_string(),
                    media_kind,
                    enabled: true,
                    priority: 50,
                    plex_section_keys: Vec::new(),
                    include_channel_feeds: false,
                    builder_type: "overlay_badge".to_string(),
                    builder_config_json: builder_cfg,
                    presentation_json: json!({}),
                    overlay_style_json: style_json,
                    schedule_cron: map
                        .get("schedule")
                        .and_then(YamlValue::as_str)
                        .map(ToOwned::to_owned),
                    source_yaml_hash: Some(yaml_hash.clone()),
                    created_at: now,
                    updated_at: now,
                });
            }
        }

        // 5. Parse `metadata:` overrides
        if let Some(metas) = root.get("metadata").and_then(YamlValue::as_mapping) {
            for (k, v) in metas {
                let Some(item_key) = k.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let Some(map) = v.as_mapping() else {
                    continue;
                };
                let mut ov = KometaMetadataOverride {
                    key: item_key.to_string(),
                    title: map
                        .get("title")
                        .and_then(YamlValue::as_str)
                        .map(ToOwned::to_owned),
                    sort_title: map
                        .get("sort_title")
                        .and_then(YamlValue::as_str)
                        .map(ToOwned::to_owned),
                    original_title: map
                        .get("original_title")
                        .and_then(YamlValue::as_str)
                        .map(ToOwned::to_owned),
                    summary: map
                        .get("summary")
                        .and_then(YamlValue::as_str)
                        .map(ToOwned::to_owned),
                    tagline: map
                        .get("tagline")
                        .and_then(YamlValue::as_str)
                        .map(ToOwned::to_owned),
                    content_rating: map
                        .get("content_rating")
                        .and_then(YamlValue::as_str)
                        .map(ToOwned::to_owned),
                    critic_rating: map.get("critic_rating").and_then(YamlValue::as_f64),
                    audience_rating: map.get("audience_rating").and_then(YamlValue::as_f64),
                    studio: map
                        .get("studio")
                        .and_then(YamlValue::as_str)
                        .map(ToOwned::to_owned),
                    genres: map.get("genres").map(yaml_string_list),
                    labels: map
                        .get("label.sync")
                        .or_else(|| map.get("labels"))
                        .or_else(|| map.get("label"))
                        .map(yaml_string_list),
                    sync_labels: map.contains_key("label.sync"),
                    url_poster: None,
                };
                if let Some(p) = map.get("url_poster").and_then(YamlValue::as_str) {
                    let trimmed = p.trim();
                    if !trimmed.is_empty() {
                        validate_allowed_upstream_artwork_url(trimmed, None)?;
                        ov.url_poster = Some(trimmed.to_string());
                    }
                }
                parsed.metadata_overrides.insert(item_key.to_string(), ov);
            }
        }

        Ok(parsed)
    }

    fn extract_collection_builder(
        map: &serde_yaml_ng::Mapping,
        warnings: &mut Vec<String>,
        col_name: &str,
    ) -> Result<(String, Value)> {
        if let Some(sf) = map
            .get("smart_filter")
            .or_else(|| map.get("plex_search"))
            .or_else(|| map.get("filters"))
            .and_then(YamlValue::as_mapping)
        {
            let expr = smart_filter_from_yaml_map(sf)?;
            return Ok(("smart_filter".to_string(), json!({ "smart_filter": expr })));
        }
        if let Some(col_id) = map
            .get("tmdb_collection")
            .or_else(|| map.get("tmdb_collection_details"))
        {
            return Ok((
                "tmdb_franchise".to_string(),
                json!({ "tmdb_collection_id": yaml_to_json(col_id, 1)? }),
            ));
        }
        if let Some(list_v) = map
            .get("tmdb_list")
            .or_else(|| map.get("tmdb_list_details"))
        {
            return Ok((
                "tmdb_list".to_string(),
                json!({ "list_id": yaml_to_json(list_v, 1)? }),
            ));
        }
        if let Some(disc) = map.get("tmdb_discover") {
            return Ok((
                "tmdb_discover".to_string(),
                json!({ "params": yaml_to_json(disc, 1)? }),
            ));
        }
        for (chart_key, chart_name) in [
            ("tmdb_popular", "popular"),
            ("tmdb_trending_daily", "trending_daily"),
            ("tmdb_trending_weekly", "trending_weekly"),
            ("tmdb_top_rated", "top_rated"),
        ] {
            if let Some(limit_v) = map.get(chart_key) {
                return Ok((
                    "tmdb_chart".to_string(),
                    json!({ "chart": chart_name, "limit": yaml_to_json(limit_v, 1)? }),
                ));
            }
        }
        for (ext_key, provider) in [
            ("trakt_trending", "trakt_trending"),
            ("trakt_popular", "trakt_popular"),
            ("trakt_watched", "trakt_watched"),
            ("trakt_list", "trakt_list"),
            ("trakt_userlist", "trakt_userlist"),
            ("trakt_watchlist", "trakt_watchlist"),
            ("imdb_list", "imdb_list"),
            ("imdb_chart", "imdb_chart"),
            ("imdb_search", "imdb_search"),
            ("mdblist_list", "mdblist_list"),
            ("tautulli_popular", "tautulli_popular"),
            ("tautulli_watched", "tautulli_watched"),
        ] {
            if let Some(val) = map.get(ext_key) {
                return Ok((
                    "import_list".to_string(),
                    json!({ "provider": provider, "spec": yaml_to_json(val, 1)? }),
                ));
            }
        }
        if let Some(aw) = map.get("awards").or_else(|| map.get("oscars")) {
            return Ok((
                "awards".to_string(),
                json!({ "spec": yaml_to_json(aw, 1)? }),
            ));
        }
        if map.keys().any(|k| {
            k.as_str()
                .is_some_and(|s| s.contains("template") || s.contains("jinja"))
        }) {
            warnings.push(format!(
                "collection '{col_name}': Jinja/template directives are ignored; defaulting to smart_filter"
            ));
        }
        Ok(("smart_filter".to_string(), json!({})))
    }

    pub fn evaluate_smart_filter(expr: &SmartFilterExpr, ctx: &FilterEvalContext<'_>) -> bool {
        match expr {
            SmartFilterExpr::All(list) => list.iter().all(|e| evaluate_smart_filter(e, ctx)),
            SmartFilterExpr::Any(list) => list.iter().any(|e| evaluate_smart_filter(e, ctx)),
            SmartFilterExpr::Not(inner) => !evaluate_smart_filter(inner, ctx),
            SmartFilterExpr::Predicate(pred) => evaluate_predicate(pred, ctx),
        }
    }

    fn meta_str_list(meta: &Value, keys: &[&str]) -> Vec<String> {
        let mut out = Vec::new();
        for key in keys {
            if let Some(v) = meta.get(*key) {
                if let Some(arr) = v.as_array() {
                    for el in arr {
                        if let Some(s) = el.as_str() {
                            out.push(s.to_string());
                        } else if let Some(name) = el.get("name").and_then(Value::as_str) {
                            out.push(name.to_string());
                        }
                    }
                } else if let Some(s) = v.as_str() {
                    out.push(s.to_string());
                }
            }
        }
        out
    }

    fn evaluate_predicate(pred: &FilterPredicate, ctx: &FilterEvalContext<'_>) -> bool {
        let meta = &ctx.item.metadata_json;
        let mi = ctx.mediainfo.and_then(|m| m.mediainfo.as_ref());
        match pred {
            FilterPredicate::YearEq { value } => ctx.item.year == Some(*value),
            FilterPredicate::YearGte { value } => ctx.item.year.is_some_and(|y| y >= *value),
            FilterPredicate::YearLte { value } => ctx.item.year.is_some_and(|y| y <= *value),
            FilterPredicate::YearBetween { min, max } => {
                ctx.item.year.is_some_and(|y| y >= *min && y <= *max)
            }
            FilterPredicate::Decade { decade } => {
                ctx.item.year.is_some_and(|y| (y / 10) * 10 == *decade)
            }
            FilterPredicate::Genre { value } => meta_str_list(meta, &["genres", "genre"])
                .iter()
                .any(|g| g.eq_ignore_ascii_case(value)),
            FilterPredicate::Studio { value } => {
                meta_str_list(meta, &["studios", "studio", "production_companies"])
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(value))
            }
            FilterPredicate::Network { value } => meta_str_list(meta, &["networks", "network"])
                .iter()
                .any(|n| n.eq_ignore_ascii_case(value)),
            FilterPredicate::Director { value } => meta_str_list(meta, &["directors", "director"])
                .iter()
                .any(|d| d.eq_ignore_ascii_case(value)),
            FilterPredicate::Actor { value } => meta_str_list(meta, &["actors", "cast"])
                .iter()
                .any(|a| a.eq_ignore_ascii_case(value)),
            FilterPredicate::Certification { value } => meta
                .get("certification")
                .or_else(|| meta.get("content_rating"))
                .and_then(Value::as_str)
                .is_some_and(|c| c.eq_ignore_ascii_case(value)),
            FilterPredicate::OriginalLanguage { value } => meta
                .get("original_language")
                .and_then(Value::as_str)
                .is_some_and(|l| l.eq_ignore_ascii_case(value)),
            FilterPredicate::Tag { value } => {
                ctx.tags.iter().any(|t| t.eq_ignore_ascii_case(value))
            }
            FilterPredicate::QualityProfile { value } => ctx
                .item
                .quality_profile
                .to_ascii_lowercase()
                .contains(&value.to_ascii_lowercase()),
            FilterPredicate::Status { value } => ctx.item.status.eq_ignore_ascii_case(value),
            FilterPredicate::Resolution { value } => {
                let target = value.trim().to_ascii_lowercase();
                let height = mi.and_then(|m| m.video_height).unwrap_or(0);
                let qlabel = ctx
                    .mediainfo
                    .map(|m| m.quality_label.to_ascii_lowercase())
                    .unwrap_or_default();
                match target.as_str() {
                    "4k" | "2160p" | "uhd" => {
                        height >= 2100
                            || qlabel.contains("2160")
                            || qlabel.contains("4k")
                            || qlabel.contains("uhd")
                    }
                    "1080p" | "fhd" => (1000..2100).contains(&height) || qlabel.contains("1080"),
                    "720p" | "hd" => (680..1000).contains(&height) || qlabel.contains("720"),
                    "sd" => (height > 0 && height < 680) || qlabel.contains("480"),
                    other => qlabel.contains(other),
                }
            }
            FilterPredicate::Hdr { value } => {
                let target = value.trim().to_ascii_lowercase();
                let drt = mi
                    .and_then(|m| m.video_dynamic_range_type.as_deref())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                let dr = mi
                    .and_then(|m| m.video_dynamic_range.as_deref())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                match target.as_str() {
                    "dv" | "dolby_vision" | "dolby vision" => drt.contains("dv"),
                    "hdr10+" => drt.contains("hdr10+"),
                    "hdr10" => drt.contains("hdr10"),
                    "hlg" => drt.contains("hlg"),
                    "hdr" => dr == "hdr" || (!drt.is_empty() && drt != "sdr"),
                    "sdr" => dr == "sdr" || drt == "sdr",
                    other => drt.contains(other),
                }
            }
            FilterPredicate::AudioCodec { value } => mi
                .and_then(|m| m.audio_codec.as_deref())
                .is_some_and(|c| c.to_ascii_lowercase().contains(&value.to_ascii_lowercase())),
            FilterPredicate::AudioAtmos { value } => mi.is_some_and(|m| m.audio_atmos == *value),
            FilterPredicate::AudioDtsX { value } => mi.is_some_and(|m| m.audio_dts_x == *value),
            FilterPredicate::AudioLanguage { value } => mi.is_some_and(|m| {
                m.audio_languages
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(value))
            }),
            FilterPredicate::Edition { value } => ctx
                .mediainfo
                .and_then(|m| m.edition.as_deref())
                .is_some_and(|ed| {
                    ed.to_ascii_lowercase()
                        .contains(&value.to_ascii_lowercase())
                }),
            FilterPredicate::TmdbRatingGte { value } => meta
                .get("vote_average")
                .or_else(|| meta.get("tmdb_rating"))
                .and_then(Value::as_f64)
                .is_some_and(|r| r >= *value),
            FilterPredicate::VoteCountGte { value } => meta
                .get("vote_count")
                .and_then(Value::as_u64)
                .is_some_and(|c| c >= *value),
            FilterPredicate::PlexUnwatched { value } => {
                ctx.plex.is_some_and(|p| (p.view_count == 0) == *value)
            }
            FilterPredicate::PlexAddedWithinDays { days } => ctx
                .plex
                .and_then(|p| p.added_at)
                .is_some_and(|added| (ctx.now - added).num_days() <= i64::from(*days)),
            FilterPredicate::TitleContains { value } => ctx
                .item
                .title
                .to_ascii_lowercase()
                .contains(&value.to_ascii_lowercase()),
        }
    }

    #[derive(Debug, Clone)]
    pub struct MaterializedDynamicGroup {
        pub collection_name: String,
        pub items: Vec<CatalogItem>,
        pub presentation: CollectionPresentationConfig,
    }

    /// Generate 1->N dynamic collections (`decade`, `genre`, `studio`, `network`, `director`,
    /// `tmdb_franchise`) while strictly excluding `MediaKind::ChannelFeed` unless opted in.
    pub fn materialize_dynamic_collections(
        rule: &KometaRuleRow,
        items: &[CatalogItem],
        movie_collections: &[MovieCollectionRow],
    ) -> Vec<MaterializedDynamicGroup> {
        let mut pres: CollectionPresentationConfig =
            serde_json::from_value(rule.presentation_json.clone()).unwrap_or_default();
        if pres.sync_mode.is_empty() {
            pres.sync_mode = "sync".to_string();
        }
        let min_count = rule
            .builder_config_json
            .get("min_count")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or_else(|| pres.minimum_items.max(1));

        let include: HashSet<String> = rule
            .builder_config_json
            .get("include")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                    .collect()
            })
            .unwrap_or_default();
        let exclude: HashSet<String> = rule
            .builder_config_json
            .get("exclude")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                    .collect()
            })
            .unwrap_or_default();

        let target_kind = MediaKind::parse(&rule.media_kind).unwrap_or(MediaKind::Movie);
        let title_fmt = rule
            .builder_config_json
            .get("title_format")
            .and_then(Value::as_str);

        let dyn_type = rule
            .builder_config_json
            .get("dynamic_type")
            .and_then(Value::as_str)
            .unwrap_or(match rule.builder_type.as_str() {
                "dynamic_decade" => "decade",
                "dynamic_studio" => "studio",
                "tmdb_franchise" => "collection",
                _ => "genre",
            });

        let mc_by_tmdb: HashMap<u64, &MovieCollectionRow> = movie_collections
            .iter()
            .map(|mc| (mc.tmdb_id, mc))
            .collect();

        let mut grouped: BTreeMap<String, Vec<CatalogItem>> = BTreeMap::new();
        for item in items {
            // Hard ChannelFeed exclusion guard for movie/tv rules unless opted in.
            if item.kind == MediaKind::ChannelFeed
                && !rule.include_channel_feeds
                && target_kind != MediaKind::ChannelFeed
            {
                continue;
            }
            if item.kind != target_kind {
                continue;
            }

            let keys: Vec<String> = match dyn_type {
                "decade" => item
                    .year
                    .map(|y| vec![format!("{}s", (y / 10) * 10)])
                    .unwrap_or_default(),
                "studio" => meta_str_list(
                    &item.metadata_json,
                    &["studios", "studio", "production_companies"],
                ),
                "network" => meta_str_list(&item.metadata_json, &["networks", "network"]),
                "director" => meta_str_list(&item.metadata_json, &["directors", "director"]),
                "collection" | "franchise" => {
                    if let Some(cid) = item
                        .metadata_json
                        .get("collection_tmdb_id")
                        .and_then(Value::as_u64)
                    {
                        let title = item
                            .metadata_json
                            .get("collection_title")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                            .or_else(|| mc_by_tmdb.get(&cid).map(|mc| mc.title.clone()))
                            .unwrap_or_else(|| format!("Collection {cid}"));
                        vec![title]
                    } else if let Some(ct) = item
                        .metadata_json
                        .get("collection_title")
                        .and_then(Value::as_str)
                    {
                        vec![ct.to_string()]
                    } else {
                        Vec::new()
                    }
                }
                _ => meta_str_list(&item.metadata_json, &["genres", "genre"]),
            };

            for raw_k in keys {
                let k_norm = raw_k.trim().to_ascii_lowercase();
                if k_norm.is_empty() {
                    continue;
                }
                if !include.is_empty() && !include.contains(&k_norm) {
                    continue;
                }
                if exclude.contains(&k_norm) {
                    continue;
                }
                let formatted = match title_fmt {
                    Some(fmt) => fmt.replace("<<key_name>>", raw_k.trim()),
                    None => raw_k.trim().to_string(),
                };
                let bucket = grouped.entry(formatted).or_default();
                if !bucket.iter().any(|existing| existing.id == item.id) {
                    bucket.push(item.clone());
                }
            }
        }

        grouped
            .into_iter()
            .filter(|(_, members)| members.len() >= min_count.max(1))
            .map(|(collection_name, members)| MaterializedDynamicGroup {
                collection_name,
                items: members,
                presentation: pres.clone(),
            })
            .collect()
    }
}

// ============================================================================
// Submodule 3: External Builder Connectors (`connectors`)
// ============================================================================

pub mod connectors {
    use super::db::load_local_watch_stats;
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct ExternalMediaCandidate {
        pub scheme: String,
        pub external_id: String,
        pub kind: MediaKind,
        pub title: String,
        pub year: Option<u16>,
        pub rank: usize,
    }

    #[derive(Debug, Clone, Default)]
    pub struct ExternalBuilderConfig {
        pub tmdb_api_key: Option<String>,
        pub tmdb_base_url: Option<String>,
        pub trakt_client_id: Option<String>,
        pub trakt_base_url: Option<String>,
        pub mdblist_api_key: Option<String>,
        pub mdblist_base_url: Option<String>,
        pub imdb_base_url: Option<String>,
        pub tautulli_url: Option<String>,
        pub tautulli_api_key: Option<String>,
        pub allow_private_urls: bool,
    }

    /// Decoupled metadata provider trait injected by `bin/monarr/src/runtime.rs` to share
    /// `monarr-media`'s `TmdbClient` and `ImportListSyncEngine` without Cargo cycles.
    #[async_trait]
    pub trait CollectionMetadataProvider: Send + Sync {
        async fn tmdb_discover(
            &self,
            kind: MediaKind,
            params: &Value,
            max_pages: u32,
        ) -> Result<Vec<u64>>;
        async fn tmdb_chart(
            &self,
            kind: MediaKind,
            chart: &str,
            max_pages: u32,
        ) -> Result<Vec<u64>>;
        async fn tmdb_list(
            &self,
            list_id: &str,
        ) -> Result<(Option<String>, Option<String>, Vec<(MediaKind, u64)>)>;
        async fn sync_import_list(&self, list_id: &str) -> Result<()>;
    }

    /// Optional callback for `radarr_add_missing` / `sonarr_add_missing` items resolved by builders.
    #[async_trait]
    pub trait MissingMediaAdder: Send + Sync {
        async fn add_missing_candidates(
            &self,
            kind: MediaKind,
            candidates: &[ExternalMediaCandidate],
            dry_run: bool,
        ) -> Result<usize>;
    }

    /// External chart/list connectors using `monarr_kernel::http::HttpClientPool` + `HostRateLimiter`.
    #[derive(Clone)]
    pub struct ExternalBuilderClient {
        pool: HttpClientPool,
        limiter: HostRateLimiter,
        cfg: ExternalBuilderConfig,
    }

    impl ExternalBuilderClient {
        pub fn new(pool: HttpClientPool, cfg: ExternalBuilderConfig) -> Self {
            Self {
                pool,
                limiter: HostRateLimiter::new(120, 20),
                cfg,
            }
        }

        async fn get_json(&self, raw_url: &str, headers: &[(&str, &str)]) -> Result<Value> {
            let parsed = validate_http_url(raw_url, self.cfg.allow_private_urls)?;
            self.limiter.acquire_for_url(&parsed).await;
            let client = if self.cfg.allow_private_urls {
                self.pool.no_proxy()
            } else {
                self.pool.standard()
            };
            let mut req = client.get(parsed);
            for (k, v) in headers {
                req = req.header(*k, *v);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| MonarrError::Network(format!("external builder GET failed: {e}")))?;
            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                return Err(MonarrError::Policy(format!(
                    "external builder auth rejected (HTTP {})",
                    status.as_u16()
                )));
            }
            if status == StatusCode::TOO_MANY_REQUESTS {
                return Err(MonarrError::RateLimited {
                    retry_after_ms: 30_000,
                });
            }
            if !status.is_success() {
                return Err(MonarrError::Network(format!(
                    "external builder HTTP {}",
                    status.as_u16()
                )));
            }
            resp.json::<Value>()
                .await
                .map_err(|e| MonarrError::Parse(format!("invalid builder JSON: {e}")))
        }

        async fn get_text(&self, raw_url: &str) -> Result<String> {
            let parsed = validate_http_url(raw_url, self.cfg.allow_private_urls)?;
            self.limiter.acquire_for_url(&parsed).await;
            let client = if self.cfg.allow_private_urls {
                self.pool.no_proxy()
            } else {
                self.pool.standard()
            };
            let resp = client
                .get(parsed)
                .header("Accept", "text/html,application/json")
                .send()
                .await
                .map_err(|e| MonarrError::Network(format!("external builder GET failed: {e}")))?;
            if !resp.status().is_success() {
                return Err(MonarrError::Network(format!(
                    "external builder HTTP {}",
                    resp.status().as_u16()
                )));
            }
            resp.text()
                .await
                .map_err(|e| MonarrError::Network(format!("read builder text failed: {e}")))
        }

        /// Fetch TMDb charts (`popular`, `trending_daily`, `trending_weekly`, `top_rated`).
        pub async fn fetch_tmdb_chart(
            &self,
            kind: MediaKind,
            chart: &str,
            max_pages: u32,
        ) -> Result<Vec<ExternalMediaCandidate>> {
            let api_key = self
                .cfg
                .tmdb_api_key
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| MonarrError::Config("TMDB API key not configured".into()))?;
            let base = self
                .cfg
                .tmdb_base_url
                .as_deref()
                .unwrap_or("https://api.themoviedb.org/3")
                .trim_end_matches('/');
            let mt = if kind == MediaKind::Tv { "tv" } else { "movie" };
            let endpoint = match chart.trim().to_ascii_lowercase().as_str() {
                "trending_daily" | "trending_day" => format!("trending/{mt}/day"),
                "trending_weekly" | "trending_week" => format!("trending/{mt}/week"),
                "top_rated" => format!("{mt}/top_rated"),
                _ => format!("{mt}/popular"),
            };

            let mut out = Vec::new();
            let pages = max_pages.clamp(1, 5);
            for page in 1..=pages {
                let url = format!("{base}/{endpoint}?api_key={api_key}&page={page}");
                let val = self.get_json(&url, &[]).await?;
                let results = val
                    .get("results")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if results.is_empty() {
                    break;
                }
                for item in results {
                    if let Some(id) = item.get("id").and_then(Value::as_u64) {
                        let title = item
                            .get("title")
                            .or_else(|| item.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("Unknown")
                            .to_string();
                        let year = item
                            .get("release_date")
                            .or_else(|| item.get("first_air_date"))
                            .and_then(Value::as_str)
                            .and_then(|d| d.get(..4))
                            .and_then(|y| y.parse::<u16>().ok());
                        let rank = out.len() + 1;
                        out.push(ExternalMediaCandidate {
                            scheme: "tmdb".to_string(),
                            external_id: id.to_string(),
                            kind,
                            title,
                            year,
                            rank,
                        });
                    }
                }
            }
            Ok(out)
        }

        /// Fetch TMDb list items (`GET /3/list/{list_id}`).
        pub async fn fetch_tmdb_list(&self, list_id: &str) -> Result<Vec<ExternalMediaCandidate>> {
            let api_key = self
                .cfg
                .tmdb_api_key
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| MonarrError::Config("TMDB API key not configured".into()))?;
            let base = self
                .cfg
                .tmdb_base_url
                .as_deref()
                .unwrap_or("https://api.themoviedb.org/3")
                .trim_end_matches('/');
            let url = format!("{base}/list/{}?api_key={api_key}", list_id.trim());
            let val = self.get_json(&url, &[]).await?;
            let items = val
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(id) = item.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let kind = match item.get("media_type").and_then(Value::as_str) {
                    Some("tv") => MediaKind::Tv,
                    _ => MediaKind::Movie,
                };
                let title = item
                    .get("title")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown")
                    .to_string();
                let year = item
                    .get("release_date")
                    .or_else(|| item.get("first_air_date"))
                    .and_then(Value::as_str)
                    .and_then(|d| d.get(..4))
                    .and_then(|y| y.parse::<u16>().ok());
                out.push(ExternalMediaCandidate {
                    scheme: "tmdb".to_string(),
                    external_id: id.to_string(),
                    kind,
                    title,
                    year,
                    rank: out.len() + 1,
                });
            }
            Ok(out)
        }

        /// Fetch Trakt trending/popular/watched charts.
        pub async fn fetch_trakt_chart(
            &self,
            kind: MediaKind,
            chart: &str,
            limit: usize,
        ) -> Result<Vec<ExternalMediaCandidate>> {
            let client_id = self
                .cfg
                .trakt_client_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| MonarrError::Config("Trakt client_id not configured".into()))?;
            let base = self
                .cfg
                .trakt_base_url
                .as_deref()
                .unwrap_or("https://api.trakt.tv")
                .trim_end_matches('/');
            let mt = if kind == MediaKind::Tv {
                "shows"
            } else {
                "movies"
            };
            let endpoint = match chart.trim().to_ascii_lowercase().as_str() {
                "popular" => "popular",
                "watched" => "watched/weekly",
                _ => "trending",
            };
            let lim = limit.clamp(1, 200);
            let url = format!("{base}/{mt}/{endpoint}?limit={lim}");
            let val = self
                .get_json(
                    &url,
                    &[
                        ("trakt-api-key", client_id),
                        ("trakt-api-version", "2"),
                        ("Content-Type", "application/json"),
                    ],
                )
                .await?;
            parse_trakt_items_array(&val, kind)
        }

        /// Fetch Trakt user list or watchlist (`users/{user}/lists/{slug}/items` or `users/{user}/watchlist`).
        pub async fn fetch_trakt_user_list(
            &self,
            user: &str,
            list_slug: Option<&str>,
            kind: MediaKind,
        ) -> Result<Vec<ExternalMediaCandidate>> {
            let client_id = self
                .cfg
                .trakt_client_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| MonarrError::Config("Trakt client_id not configured".into()))?;
            let base = self
                .cfg
                .trakt_base_url
                .as_deref()
                .unwrap_or("https://api.trakt.tv")
                .trim_end_matches('/');
            let path = match list_slug.filter(|s| !s.trim().is_empty()) {
                Some(slug) => format!("users/{user}/lists/{slug}/items"),
                None => format!("users/{user}/watchlist"),
            };
            let url = format!("{base}/{path}");
            let val = self
                .get_json(
                    &url,
                    &[
                        ("trakt-api-key", client_id),
                        ("trakt-api-version", "2"),
                        ("Content-Type", "application/json"),
                    ],
                )
                .await?;
            parse_trakt_items_array(&val, kind)
        }

        /// Fetch MDBList list items (`https://mdblist.com/lists/{user}/{list}/json` or API v1).
        pub async fn fetch_mdblist(&self, list_spec: &str) -> Result<Vec<ExternalMediaCandidate>> {
            let base = self
                .cfg
                .mdblist_base_url
                .as_deref()
                .unwrap_or("https://mdblist.com")
                .trim_end_matches('/');
            let trimmed = list_spec.trim().trim_matches('/');
            let mut url = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                if trimmed.ends_with("/json") {
                    trimmed.to_string()
                } else {
                    format!("{trimmed}/json")
                }
            } else if trimmed.chars().all(|c| c.is_ascii_digit()) {
                format!("{base}/api/lists/{trimmed}/items")
            } else {
                format!("{base}/lists/{trimmed}/json")
            };
            if let Some(ref key) = self
                .cfg
                .mdblist_api_key
                .as_deref()
                .filter(|k| !k.is_empty())
            {
                let sep = if url.contains('?') { '&' } else { '?' };
                url.push_str(&format!("{sep}apikey={key}"));
            }
            let val = self.get_json(&url, &[]).await?;
            let arr = val
                .as_array()
                .or_else(|| val.get("items").and_then(Value::as_array))
                .cloned()
                .unwrap_or_default();
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let kind = match item.get("mediatype").and_then(Value::as_str) {
                    Some("show") | Some("tv") => MediaKind::Tv,
                    _ => MediaKind::Movie,
                };
                let title = item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown")
                    .to_string();
                let year = item
                    .get("release_year")
                    .or_else(|| item.get("year"))
                    .and_then(Value::as_u64)
                    .and_then(|y| u16::try_from(y).ok());
                if let Some(imdb) = item
                    .get("imdb_id")
                    .and_then(Value::as_str)
                    .filter(|s| s.starts_with("tt"))
                {
                    out.push(ExternalMediaCandidate {
                        scheme: "imdb".to_string(),
                        external_id: imdb.to_ascii_lowercase(),
                        kind,
                        title,
                        year,
                        rank: out.len() + 1,
                    });
                } else if let Some(tmdb) = item.get("tmdb_id").and_then(Value::as_u64) {
                    out.push(ExternalMediaCandidate {
                        scheme: "tmdb".to_string(),
                        external_id: tmdb.to_string(),
                        kind,
                        title,
                        year,
                        rank: out.len() + 1,
                    });
                }
            }
            Ok(out)
        }

        /// Fetch IMDb chart (`top_250`, `top_movies`, `top_shows`, `popular_movies`, `popular_shows`)
        /// or list (`ls...`) by extracting `tt\d+` IMDb IDs from JSON/HTML safely.
        pub async fn fetch_imdb_chart_or_list(
            &self,
            chart_or_list_id: &str,
            kind: MediaKind,
        ) -> Result<Vec<ExternalMediaCandidate>> {
            let base = self
                .cfg
                .imdb_base_url
                .as_deref()
                .unwrap_or("https://www.imdb.com")
                .trim_end_matches('/');
            let spec = chart_or_list_id.trim();
            let path = match spec.to_ascii_lowercase().as_str() {
                "top_250" | "top_movies" => "chart/top/".to_string(),
                "top_shows" | "top_tv" => "chart/toptv/".to_string(),
                "popular_movies" => "chart/moviemeter/".to_string(),
                "popular_shows" | "popular_tv" => "chart/tvmeter/".to_string(),
                other if other.starts_with("ls") => format!("list/{spec}/"),
                _ => format!("search/title/?title={spec}"),
            };
            let url = format!("{base}/{path}");
            let body = self.get_text(&url).await?;
            Ok(extract_imdb_ids_from_body(&body, kind))
        }

        /// Fetch Tautulli `get_home_stats` (`top_movies`/`popular_movies`/`top_tv`/`popular_tv`)
        /// and optionally merge with Monarr local watch telemetry.
        pub async fn fetch_tautulli_most_watched(
            &self,
            db: Option<&Database>,
            kind: MediaKind,
            days: u32,
            count: usize,
        ) -> Result<Vec<ExternalMediaCandidate>> {
            if let (Some(url_base), Some(api_key)) = (
                self.cfg
                    .tautulli_url
                    .as_deref()
                    .filter(|s| !s.trim().is_empty()),
                self.cfg
                    .tautulli_api_key
                    .as_deref()
                    .filter(|s| !s.trim().is_empty()),
            ) {
                let url = format!(
                    "{}/api/v2?apikey={api_key}&cmd=get_home_stats&time_range={days}&stats_count={count}",
                    url_base.trim_end_matches('/')
                );
                let val = self.get_json(&url, &[]).await?;
                let target_stat = if kind == MediaKind::Tv {
                    "top_tv"
                } else {
                    "top_movies"
                };
                if let Some(stats) = val.pointer("/response/data").and_then(Value::as_array) {
                    let mut out = Vec::new();
                    for bucket in stats {
                        let stat_id = bucket.get("stat_id").and_then(Value::as_str).unwrap_or("");
                        if stat_id == target_stat
                            || stat_id == "popular_movies"
                            || stat_id == "popular_tv"
                        {
                            if let Some(rows) = bucket.get("rows").and_then(Value::as_array) {
                                for r in rows {
                                    let title = r
                                        .get("title")
                                        .and_then(Value::as_str)
                                        .unwrap_or("Unknown")
                                        .to_string();
                                    let year = r
                                        .get("year")
                                        .and_then(Value::as_u64)
                                        .and_then(|y| u16::try_from(y).ok());
                                    if let Some(guid) = r.get("guid").and_then(Value::as_str) {
                                        if let Some((scheme, ext_id)) = parse_guid_pair_simple(guid)
                                        {
                                            out.push(ExternalMediaCandidate {
                                                scheme,
                                                external_id: ext_id,
                                                kind,
                                                title,
                                                year,
                                                rank: out.len() + 1,
                                            });
                                            continue;
                                        }
                                    }
                                    if let Some(rk) = r.get("rating_key").and_then(|v| {
                                        v.as_str()
                                            .map(ToOwned::to_owned)
                                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                                    }) {
                                        out.push(ExternalMediaCandidate {
                                            scheme: "plex".to_string(),
                                            external_id: rk,
                                            kind,
                                            title,
                                            year,
                                            rank: out.len() + 1,
                                        });
                                    }
                                }
                            }
                            if !out.is_empty() {
                                return Ok(out);
                            }
                        }
                    }
                }
            }

            // Native fallback: Monarr local watch telemetry (`watch_events`).
            if let Some(database) = db {
                let stats = load_local_watch_stats(database, Some(days), count).await?;
                return Ok(stats
                    .into_iter()
                    .filter(|s| s.kind == kind)
                    .enumerate()
                    .map(|(idx, s)| ExternalMediaCandidate {
                        scheme: "catalog".to_string(),
                        external_id: s.catalog_item_id,
                        kind: s.kind,
                        title: s.title,
                        year: s.year,
                        rank: idx + 1,
                    })
                    .collect());
            }
            Ok(Vec::new())
        }
    }

    fn parse_trakt_items_array(
        val: &Value,
        default_kind: MediaKind,
    ) -> Result<Vec<ExternalMediaCandidate>> {
        let arr = val
            .as_array()
            .ok_or_else(|| MonarrError::Parse("trakt response is not an array".into()))?;
        let mut out = Vec::with_capacity(arr.len());
        for entry in arr {
            let (kind, media_obj) = if let Some(m) = entry.get("movie") {
                (MediaKind::Movie, m)
            } else if let Some(s) = entry.get("show") {
                (MediaKind::Tv, s)
            } else {
                (default_kind, entry)
            };
            let title = media_obj
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Unknown")
                .to_string();
            let year = media_obj
                .get("year")
                .and_then(Value::as_u64)
                .and_then(|y| u16::try_from(y).ok());
            let ids = media_obj.get("ids").unwrap_or(media_obj);
            if let Some(tmdb) = ids.get("tmdb").and_then(Value::as_u64) {
                out.push(ExternalMediaCandidate {
                    scheme: "tmdb".to_string(),
                    external_id: tmdb.to_string(),
                    kind,
                    title,
                    year,
                    rank: out.len() + 1,
                });
            } else if let Some(imdb) = ids
                .get("imdb")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("tt"))
            {
                out.push(ExternalMediaCandidate {
                    scheme: "imdb".to_string(),
                    external_id: imdb.to_ascii_lowercase(),
                    kind,
                    title,
                    year,
                    rank: out.len() + 1,
                });
            } else if let Some(tvdb) = ids.get("tvdb").and_then(Value::as_u64) {
                out.push(ExternalMediaCandidate {
                    scheme: "tvdb".to_string(),
                    external_id: tvdb.to_string(),
                    kind,
                    title,
                    year,
                    rank: out.len() + 1,
                });
            }
        }
        Ok(out)
    }

    pub fn extract_imdb_ids_from_body(body: &str, kind: MediaKind) -> Vec<ExternalMediaCandidate> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let bytes = body.as_bytes();
        let mut i = 0usize;
        while i + 9 <= bytes.len() && out.len() < 250 {
            if bytes[i] == b't' && bytes[i + 1] == b't' && bytes[i + 2].is_ascii_digit() {
                let mut end = i + 2;
                while end < bytes.len() && bytes[end].is_ascii_digit() && end - i < 14 {
                    end += 1;
                }
                let digits = end - (i + 2);
                if (7..=10).contains(&digits) {
                    if let Ok(tt) = std::str::from_utf8(&bytes[i..end]) {
                        let norm = tt.to_ascii_lowercase();
                        if seen.insert(norm.clone()) {
                            out.push(ExternalMediaCandidate {
                                scheme: "imdb".to_string(),
                                external_id: norm,
                                kind,
                                title: String::new(),
                                year: None,
                                rank: out.len() + 1,
                            });
                        }
                    }
                    i = end;
                    continue;
                }
            }
            i += 1;
        }
        out
    }

    pub(crate) fn parse_guid_pair_simple(raw: &str) -> Option<(String, String)> {
        let lower = raw.trim().to_ascii_lowercase();
        for prefix in ["tmdb://", "tvdb://", "imdb://"] {
            if let Some(rest) = lower.strip_prefix(prefix) {
                let id = rest.split(['?', '/']).next()?.trim();
                if !id.is_empty() {
                    return Some((prefix.trim_end_matches("://").to_string(), id.to_string()));
                }
            }
        }
        if lower.starts_with("tt") && lower[2..].chars().all(|c| c.is_ascii_digit()) {
            return Some(("imdb".to_string(), lower));
        }
        None
    }
}

// ============================================================================
// Submodule 4: GUID-Based Plex Matcher & Non-Destructive Sync (`sync`)
// ============================================================================

pub mod sync {
    use super::connectors::{parse_guid_pair_simple, ExternalMediaCandidate};
    use super::db::{
        list_kometa_collection_members, replace_kometa_collection_members_batch,
        KometaCollectionMemberRow, KometaRuleRow,
    };
    use super::rules::CollectionPresentationConfig;
    use super::*;

    const PLEX_TRANSPORT_CALL_TIMEOUT: Duration = Duration::from_secs(15);
    const PLEX_TRANSPORT_BATCH_TIMEOUT: Duration = Duration::from_secs(45);
    const PLEX_TRANSPORT_RETRY_BACKOFF: Duration = Duration::from_millis(250);

    pub(super) async fn retry_transient_transport<T, F, Fut>(
        op_name: &str,
        timeout: Duration,
        mut f: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let mut attempt = 0usize;
        loop {
            let res = match tokio::time::timeout(timeout, f()).await {
                Ok(r) => r,
                Err(_) => Err(MonarrError::Network(format!(
                    "plex transport '{op_name}' timed out after {}s",
                    timeout.as_secs()
                ))),
            };
            match res {
                Ok(v) => return Ok(v),
                Err(e @ MonarrError::Network(_)) if attempt == 0 => {
                    attempt += 1;
                    debug!(
                        op = op_name,
                        error = %e,
                        "retrying transient plex transport error"
                    );
                    tokio::time::sleep(PLEX_TRANSPORT_RETRY_BACKOFF).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct TransportSectionInfo {
        pub key: String,
        pub title: String,
        pub section_type: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct TransportCollectionInfo {
        pub rating_key: String,
        pub title: String,
        pub section_key: String,
        pub child_count: u64,
        #[serde(default)]
        pub smart: bool,
    }

    /// Decoupled async Plex transport implemented by `bin/monarr` over `PlexEngine`
    /// (and by mock transports in unit tests).
    #[async_trait]
    pub trait PlexCollectionTransport: Send + Sync {
        async fn machine_id(&self) -> Result<String>;
        async fn list_sections(&self) -> Result<Vec<TransportSectionInfo>>;
        async fn list_collections(&self, section_key: &str)
            -> Result<Vec<TransportCollectionInfo>>;
        async fn collection_items(&self, collection_rating_key: &str) -> Result<Vec<String>>;
        async fn create_collection(
            &self,
            machine_id: &str,
            section_key: &str,
            plex_type: u8,
            title: &str,
            initial_rating_keys: &[String],
        ) -> Result<TransportCollectionInfo>;
        async fn add_items_to_collection(
            &self,
            machine_id: &str,
            collection_rating_key: &str,
            rating_keys: &[String],
        ) -> Result<usize>;
        async fn remove_item_from_collection(
            &self,
            collection_rating_key: &str,
            item_rating_key: &str,
        ) -> Result<()>;
        async fn delete_collection(&self, collection_rating_key: &str) -> Result<()>;
        async fn update_collection_metadata(
            &self,
            collection_rating_key: &str,
            summary: Option<&str>,
            sort_title: Option<&str>,
            collection_mode: Option<i32>,
            collection_sort: Option<i32>,
        ) -> Result<()>;
        async fn sync_collection_labels(
            &self,
            section_key: &str,
            collection_rating_key: &str,
            labels: &[String],
        ) -> Result<()>;
        async fn fetch_overlay_source_poster(
            &self,
            thumb_path: &str,
            max_w: u32,
            max_h: u32,
        ) -> Result<(Vec<u8>, String)>;
        async fn upload_poster(
            &self,
            rating_key: &str,
            bytes: Vec<u8>,
            content_type: &str,
        ) -> Result<Option<String>>;
        fn should_defer_maintenance(&self) -> Option<String>;
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct PlexMatchedItem {
        pub rating_key: String,
        pub section_key: String,
        pub item_type: String,
        pub catalog_item_id: String,
        pub thumb_path: Option<String>,
        pub match_source: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct CollectionDiffEntry {
        pub rule_id: String,
        pub collection_name: String,
        pub plex_section_key: String,
        pub plex_collection_rating_key: Option<String>,
        pub to_add: Vec<String>,
        pub to_remove: Vec<String>,
        pub unchanged: Vec<String>,
        pub unmatched_in_plex: Vec<String>,
        pub created: bool,
        pub deleted: bool,
        pub dry_run: bool,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, Default)]
    pub struct KometaSyncReport {
        pub dry_run: bool,
        pub collections_evaluated: usize,
        pub collections_synced: usize,
        pub items_added: usize,
        pub items_removed: usize,
        pub diffs: Vec<CollectionDiffEntry>,
        pub missing_candidates: Vec<ExternalMediaCandidate>,
    }

    fn kind_compatible(kind: MediaKind, plex_type: &str) -> bool {
        match kind {
            MediaKind::Movie | MediaKind::Adult => plex_type == "movie",
            MediaKind::Tv | MediaKind::ChannelFeed => plex_type == "show",
            _ => true,
        }
    }

    fn normalize_path(p: &str) -> String {
        p.trim().trim_end_matches(['/', '\\']).to_string()
    }

    /// GUID-based Plex matcher replacing fragile lowercase title matching:
    /// 1. Direct `plex_items.catalog_item_id` link (`plex_db_link`)
    /// 2. Exact GUID match (`tmdb://`, `imdb://`, `tvdb://`) (`exact_guid`)
    /// 3. Canonical `file_path` match (`path`)
    ///
    /// Strictly excludes `MediaKind::ChannelFeed` items unless `include_channel_feeds == true`
    /// or `target_kind == MediaKind::ChannelFeed`.
    pub fn match_catalog_items_to_plex(
        items: &[CatalogItem],
        plex_items: &[PlexItemRow],
        external_ids: &[ExternalIdRef],
        target_kind: MediaKind,
        include_channel_feeds: bool,
    ) -> HashMap<String, PlexMatchedItem> {
        let mut by_plex_guid: HashMap<(String, String, String), &PlexItemRow> = HashMap::new();
        let mut by_plex_cat: HashMap<&str, &PlexItemRow> = HashMap::new();
        let mut by_plex_path: HashMap<String, &PlexItemRow> = HashMap::new();

        for p in plex_items {
            if !matches!(p.item_type.as_str(), "movie" | "show") {
                continue;
            }
            if let Some(ref cid) = p.catalog_item_id {
                by_plex_cat.entry(cid.as_str()).or_insert(p);
            }
            for g in &p.guids {
                if let Some((scheme, val)) = parse_guid_pair_simple(g) {
                    by_plex_guid
                        .entry((scheme, val, p.item_type.clone()))
                        .or_insert(p);
                }
            }
            if let Some(ref fp) = p.file_path {
                let norm = normalize_path(fp);
                if !norm.is_empty() {
                    by_plex_path.entry(norm).or_insert(p);
                }
            }
        }

        let mut ext_by_cat: HashMap<&str, Vec<(String, String)>> = HashMap::new();
        for er in external_ids {
            let scheme = match er.scheme {
                ExternalIdScheme::Imdb => "imdb",
                ExternalIdScheme::Tmdb => "tmdb",
                ExternalIdScheme::Tvdb => "tvdb",
                _ => continue,
            };
            ext_by_cat
                .entry(er.catalog_item_id.as_str())
                .or_default()
                .push((scheme.to_string(), er.value.to_ascii_lowercase()));
        }

        let mut matched = HashMap::new();
        for item in items {
            if item.kind == MediaKind::ChannelFeed
                && !include_channel_feeds
                && target_kind != MediaKind::ChannelFeed
            {
                continue;
            }
            if !kind_compatible(
                item.kind,
                if item.kind == MediaKind::Tv {
                    "show"
                } else {
                    "movie"
                },
            ) {
                continue;
            }
            let expected_plex_type =
                if item.kind == MediaKind::Tv || item.kind == MediaKind::ChannelFeed {
                    "show"
                } else {
                    "movie"
                };

            // Priority 1: Direct `plex_items.catalog_item_id` link
            if let Some(p) = by_plex_cat.get(item.id.as_str()) {
                if kind_compatible(item.kind, &p.item_type) {
                    matched.insert(
                        item.id.clone(),
                        PlexMatchedItem {
                            rating_key: p.rating_key.clone(),
                            section_key: p.section_key.clone(),
                            item_type: p.item_type.clone(),
                            catalog_item_id: item.id.clone(),
                            thumb_path: p.thumb_path.clone(),
                            match_source: "plex_db_link".to_string(),
                        },
                    );
                    continue;
                }
            }

            // Priority 2: Exact GUID (`tmdb://`, `imdb://`, `tvdb://`)
            let mut item_guids: Vec<(String, String)> = Vec::new();
            if let Some(ref ext) = item.external_id {
                if let Some(pair) = parse_guid_pair_simple(ext) {
                    item_guids.push(pair);
                }
            }
            for key in ["tmdb_id", "tvdb_id", "imdb_id"] {
                if let Some(v) = item.metadata_json.get(key) {
                    match key {
                        "tmdb_id" => {
                            if let Some(n) = v.as_u64() {
                                item_guids.push(("tmdb".to_string(), n.to_string()));
                            }
                        }
                        "tvdb_id" => {
                            if let Some(n) = v.as_u64() {
                                item_guids.push(("tvdb".to_string(), n.to_string()));
                            }
                        }
                        "imdb_id" => {
                            if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                                item_guids.push(("imdb".to_string(), s.to_ascii_lowercase()));
                            }
                        }
                        _ => {}
                    }
                }
            }
            if let Some(list) = ext_by_cat.get(item.id.as_str()) {
                item_guids.extend(list.iter().cloned());
            }

            let mut found_guid = None;
            for (scheme, val) in item_guids {
                if let Some(p) = by_plex_guid.get(&(scheme, val, expected_plex_type.to_string())) {
                    found_guid = Some(*p);
                    break;
                }
            }
            if let Some(p) = found_guid {
                matched.insert(
                    item.id.clone(),
                    PlexMatchedItem {
                        rating_key: p.rating_key.clone(),
                        section_key: p.section_key.clone(),
                        item_type: p.item_type.clone(),
                        catalog_item_id: item.id.clone(),
                        thumb_path: p.thumb_path.clone(),
                        match_source: "exact_guid".to_string(),
                    },
                );
                continue;
            }

            // Priority 3: Canonical path match (never bare title!)
            let root_norm = normalize_path(&item.root_path.to_string_lossy());
            if !root_norm.is_empty() {
                if let Some(p) = by_plex_path.get(&root_norm) {
                    if kind_compatible(item.kind, &p.item_type) {
                        matched.insert(
                            item.id.clone(),
                            PlexMatchedItem {
                                rating_key: p.rating_key.clone(),
                                section_key: p.section_key.clone(),
                                item_type: p.item_type.clone(),
                                catalog_item_id: item.id.clone(),
                                thumb_path: p.thumb_path.clone(),
                                match_source: "path".to_string(),
                            },
                        );
                    }
                }
            }
        }
        matched
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn reconcile_collection_with_plex(
        db: &Database,
        transport: &dyn PlexCollectionTransport,
        rule: &KometaRuleRow,
        collection_name: &str,
        section_key: &str,
        plex_type: u8,
        desired_matches: &[PlexMatchedItem],
        unmatched_item_ids: &[String],
        presentation: &CollectionPresentationConfig,
        dry_run: bool,
    ) -> Result<CollectionDiffEntry> {
        let live_cols =
            retry_transient_transport("list_collections", PLEX_TRANSPORT_CALL_TIMEOUT, || {
                transport.list_collections(section_key)
            })
            .await?;
        let target_norm = collection_name.trim().to_ascii_lowercase();
        let existing = live_cols
            .iter()
            .find(|c| c.title.trim().to_ascii_lowercase() == target_norm);

        let mut seen_rks = HashSet::with_capacity(desired_matches.len());
        let mut desired_rks = Vec::with_capacity(desired_matches.len());
        for m in desired_matches {
            let rk = m.rating_key.trim();
            if !rk.is_empty() && seen_rks.insert(rk) {
                desired_rks.push(rk.to_string());
            }
        }
        let desired_set: HashSet<&str> = desired_rks.iter().map(String::as_str).collect();
        let min_items = presentation.minimum_items.max(1);

        let mut diff = CollectionDiffEntry {
            rule_id: rule.id.clone(),
            collection_name: collection_name.to_string(),
            plex_section_key: section_key.to_string(),
            plex_collection_rating_key: existing.map(|c| c.rating_key.clone()),
            to_add: Vec::new(),
            to_remove: Vec::new(),
            unchanged: Vec::new(),
            unmatched_in_plex: unmatched_item_ids.to_vec(),
            created: false,
            deleted: false,
            dry_run,
        };

        if let Some(col) = existing {
            if col.smart {
                warn!(
                    rule_id = %rule.id,
                    collection = %collection_name,
                    rating_key = %col.rating_key,
                    "Plex collection is a smart collection; skipping manual item add/remove"
                );
                return Ok(diff);
            }
            let live_members = match retry_transient_transport(
                "collection_items",
                PLEX_TRANSPORT_CALL_TIMEOUT,
                || transport.collection_items(&col.rating_key),
            )
            .await
            {
                Ok(members) => members,
                Err(MonarrError::NotFound(reason)) => {
                    warn!(
                        rule_id = %rule.id,
                        collection = %collection_name,
                        rating_key = %col.rating_key,
                        error = %reason,
                        "Plex collection disappeared during reconcile; skipping"
                    );
                    return Ok(diff);
                }
                Err(e) => return Err(e),
            };
            let live_set: HashSet<&str> = live_members.iter().map(String::as_str).collect();
            for rk in &desired_rks {
                if live_set.contains(rk.as_str()) {
                    if !diff.unchanged.contains(rk) {
                        diff.unchanged.push(rk.clone());
                    }
                } else if !diff.to_add.contains(rk) {
                    diff.to_add.push(rk.clone());
                }
            }
            if !presentation.sync_mode.eq_ignore_ascii_case("append") {
                let tracked_rks: HashSet<String> =
                    list_kometa_collection_members(db, &rule.id, Some(collection_name))
                        .await?
                        .into_iter()
                        .map(|m| m.plex_item_rating_key)
                        .collect();
                for rk in &live_members {
                    // Remove stale items if tracked by Kometa or when sync_mode == "sync" on managed collection
                    if !desired_set.contains(rk.as_str())
                        && (tracked_rks.is_empty() || tracked_rks.contains(rk))
                        && !diff.to_remove.contains(rk)
                    {
                        diff.to_remove.push(rk.clone());
                    }
                }
            }

            if dry_run {
                return Ok(diff);
            }

            if desired_rks.is_empty() && presentation.delete_if_empty {
                retry_transient_transport("delete_collection", PLEX_TRANSPORT_CALL_TIMEOUT, || {
                    transport.delete_collection(&col.rating_key)
                })
                .await?;
                diff.deleted = true;
                replace_kometa_collection_members_batch(
                    db,
                    &rule.id,
                    collection_name,
                    section_key,
                    &[],
                )
                .await?;
                return Ok(diff);
            }

            if !diff.to_add.is_empty() {
                let mid =
                    retry_transient_transport("machine_id", PLEX_TRANSPORT_CALL_TIMEOUT, || {
                        transport.machine_id()
                    })
                    .await?;
                retry_transient_transport(
                    "add_items_to_collection",
                    PLEX_TRANSPORT_BATCH_TIMEOUT,
                    || transport.add_items_to_collection(&mid, &col.rating_key, &diff.to_add),
                )
                .await?;
            }
            for rk in &diff.to_remove {
                retry_transient_transport(
                    "remove_item_from_collection",
                    PLEX_TRANSPORT_CALL_TIMEOUT,
                    || transport.remove_item_from_collection(&col.rating_key, rk),
                )
                .await?;
            }
            if presentation.summary.is_some()
                || presentation.sort_title.is_some()
                || presentation.collection_mode.is_some()
                || presentation.collection_order.is_some()
            {
                retry_transient_transport(
                    "update_collection_metadata",
                    PLEX_TRANSPORT_CALL_TIMEOUT,
                    || {
                        transport.update_collection_metadata(
                            &col.rating_key,
                            presentation.summary.as_deref(),
                            presentation.sort_title.as_deref(),
                            presentation.collection_mode,
                            presentation.collection_order,
                        )
                    },
                )
                .await?;
            }
            if !presentation.labels.is_empty() {
                retry_transient_transport(
                    "sync_collection_labels",
                    PLEX_TRANSPORT_CALL_TIMEOUT,
                    || {
                        transport.sync_collection_labels(
                            section_key,
                            &col.rating_key,
                            &presentation.labels,
                        )
                    },
                )
                .await?;
            }

            let now = Utc::now();
            let member_rows: Vec<KometaCollectionMemberRow> = desired_matches
                .iter()
                .map(|m| KometaCollectionMemberRow {
                    rule_id: rule.id.clone(),
                    collection_name: collection_name.to_string(),
                    plex_section_key: section_key.to_string(),
                    plex_collection_rating_key: Some(col.rating_key.clone()),
                    plex_item_rating_key: m.rating_key.clone(),
                    catalog_item_id: Some(m.catalog_item_id.clone()),
                    match_source: m.match_source.clone(),
                    synced_at: now,
                })
                .collect();
            replace_kometa_collection_members_batch(
                db,
                &rule.id,
                collection_name,
                section_key,
                &member_rows,
            )
            .await?;
            return Ok(diff);
        }

        // Absent in Plex
        if desired_rks.len() < min_items {
            return Ok(diff);
        }
        diff.to_add = desired_rks.clone();
        if dry_run {
            return Ok(diff);
        }

        let mid = retry_transient_transport("machine_id", PLEX_TRANSPORT_CALL_TIMEOUT, || {
            transport.machine_id()
        })
        .await?;
        let created = transport
            .create_collection(&mid, section_key, plex_type, collection_name, &desired_rks)
            .await?;
        diff.created = true;
        diff.plex_collection_rating_key = Some(created.rating_key.clone());

        if presentation.summary.is_some()
            || presentation.sort_title.is_some()
            || presentation.collection_mode.is_some()
            || presentation.collection_order.is_some()
        {
            retry_transient_transport(
                "update_collection_metadata",
                PLEX_TRANSPORT_CALL_TIMEOUT,
                || {
                    transport.update_collection_metadata(
                        &created.rating_key,
                        presentation.summary.as_deref(),
                        presentation.sort_title.as_deref(),
                        presentation.collection_mode,
                        presentation.collection_order,
                    )
                },
            )
            .await?;
        }
        if !presentation.labels.is_empty() {
            retry_transient_transport(
                "sync_collection_labels",
                PLEX_TRANSPORT_CALL_TIMEOUT,
                || {
                    transport.sync_collection_labels(
                        section_key,
                        &created.rating_key,
                        &presentation.labels,
                    )
                },
            )
            .await?;
        }

        let now = Utc::now();
        let member_rows: Vec<KometaCollectionMemberRow> = desired_matches
            .iter()
            .map(|m| KometaCollectionMemberRow {
                rule_id: rule.id.clone(),
                collection_name: collection_name.to_string(),
                plex_section_key: section_key.to_string(),
                plex_collection_rating_key: Some(created.rating_key.clone()),
                plex_item_rating_key: m.rating_key.clone(),
                catalog_item_id: Some(m.catalog_item_id.clone()),
                match_source: m.match_source.clone(),
                synced_at: now,
            })
            .collect();
        replace_kometa_collection_members_batch(
            db,
            &rule.id,
            collection_name,
            section_key,
            &member_rows,
        )
        .await?;
        Ok(diff)
    }
}

// ============================================================================
// Submodule 5: Pure-Rust Non-Destructive Poster Overlay Compositor (`overlays`)
// ============================================================================

pub mod overlays {
    use super::db::{
        clear_kometa_overlay_applied, get_kometa_overlay_state, upsert_kometa_overlay_state,
        KometaOverlayStateRow, MediaInfoDetailsRecord,
    };
    use super::sync::PlexCollectionTransport;
    use super::*;
    use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
    use image::codecs::jpeg::JpegEncoder;
    use image::imageops::FilterType;
    use image::{ImageReader, Limits, RgbaImage};
    use std::io::Cursor;

    pub const MAX_DECODE_WIDTH: u32 = 2400;
    pub const MAX_DECODE_HEIGHT: u32 = 3600;
    pub const MAX_DECODE_ALLOC_BYTES: u64 = 12 * 1024 * 1024;
    const PREVIEW_CACHE_CAP: usize = 8;
    const PREVIEW_CACHE_MAX_TOTAL_BYTES: usize = 1024 * 1024;
    const PREVIEW_CACHE_TTL: Duration = Duration::from_secs(60);

    #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "snake_case")]
    pub enum OverlayCorner {
        TopLeft,
        TopRight,
        BottomLeft,
        BottomRight,
        BottomBar,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(default)]
    pub struct OverlayStyleConfig {
        pub preset: String,
        pub show_resolution: bool,
        pub show_hdr: bool,
        pub show_audio: bool,
        pub show_audio_languages: bool,
        pub show_ratings: bool,
        pub show_status: bool,
        pub show_top_250: bool,
        pub resolution_corner: OverlayCorner,
        pub audio_corner: OverlayCorner,
        pub language_corner: OverlayCorner,
        pub rating_corner: OverlayCorner,
        pub font_path: Option<String>,
        pub font_scale: f32,
        pub badge_opacity: u8,
        pub canvas_width: u32,
        pub canvas_height: u32,
        pub jpeg_quality: u8,
    }

    impl Default for OverlayStyleConfig {
        fn default() -> Self {
            Self {
                preset: "monarr_clean".to_string(),
                show_resolution: true,
                show_hdr: true,
                show_audio: true,
                show_audio_languages: true,
                show_ratings: true,
                show_status: true,
                show_top_250: true,
                resolution_corner: OverlayCorner::TopLeft,
                audio_corner: OverlayCorner::TopRight,
                language_corner: OverlayCorner::BottomLeft,
                rating_corner: OverlayCorner::BottomRight,
                font_path: None,
                font_scale: 1.0,
                badge_opacity: 215,
                canvas_width: 1000,
                canvas_height: 1500,
                jpeg_quality: 90,
            }
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct OverlayBadge {
        pub text: String,
        pub corner: OverlayCorner,
        pub accent_rgba: [u8; 4],
    }

    #[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
    pub struct OverlaySignals {
        pub resolution: Option<String>,
        pub edition: Option<String>,
        pub dynamic_range: Option<String>,
        pub audio_codec_badge: Option<String>,
        pub audio_channels: Option<String>,
        pub audio_languages: Vec<String>,
        pub imdb_rating: Option<f64>,
        pub tmdb_rating: Option<f64>,
        pub rt_rating: Option<u8>,
        pub status_badge: Option<String>,
        pub top_250_rank: Option<u16>,
        pub probe_pending: bool,
    }

    impl OverlaySignals {
        /// Extract deterministic overlay badge signals from `MediaInfoSummary` (`0020`)
        /// and `catalog_items.metadata_json`, falling back safely when `mediainfo_json` is null.
        pub fn from_item_and_mediainfo(
            item: &CatalogItem,
            details: Option<&MediaInfoDetailsRecord>,
        ) -> Self {
            let mut sig = Self::default();
            let mi = details.and_then(|d| d.mediainfo.as_ref());
            sig.probe_pending = mi.is_none();

            if let Some(m) = mi {
                if let Some(h) = m.video_height {
                    sig.resolution = if h >= 2100 {
                        Some("4K".to_string())
                    } else if h >= 1000 {
                        Some("1080P".to_string())
                    } else if h >= 680 {
                        Some("720P".to_string())
                    } else {
                        Some("SD".to_string())
                    };
                }
                if let Some(ref drt) = m.video_dynamic_range_type {
                    let up = drt.trim().to_ascii_uppercase();
                    if up.contains("DV") && up.contains("HDR10+") {
                        sig.dynamic_range = Some("DV + HDR10+".to_string());
                    } else if up.contains("DV") && up.contains("HDR10") {
                        sig.dynamic_range = Some("DV + HDR10".to_string());
                    } else if up.contains("DV") {
                        sig.dynamic_range = Some("DOLBY VISION".to_string());
                    } else if up.contains("HDR10+") {
                        sig.dynamic_range = Some("HDR10+".to_string());
                    } else if up.contains("HDR10") {
                        sig.dynamic_range = Some("HDR10".to_string());
                    } else if up.contains("HLG") {
                        sig.dynamic_range = Some("HLG".to_string());
                    }
                } else if m
                    .video_dynamic_range
                    .as_deref()
                    .is_some_and(|d| d.eq_ignore_ascii_case("HDR"))
                {
                    sig.dynamic_range = Some("HDR".to_string());
                }

                sig.audio_codec_badge = if m.audio_atmos {
                    Some("ATMOS".to_string())
                } else if m.audio_dts_x {
                    Some("DTS:X".to_string())
                } else if let Some(ref ac) = m.audio_codec {
                    let lc = ac.trim().to_ascii_lowercase();
                    if lc.contains("truehd") {
                        Some("TRUEHD".to_string())
                    } else if lc.contains("dts-hd") || lc.contains("dts_hd") || lc == "dtsma" {
                        Some("DTS-HD MA".to_string())
                    } else if lc.contains("eac3") {
                        Some("DD+".to_string())
                    } else if lc.contains("ac3") {
                        Some("DD".to_string())
                    } else if lc.contains("flac") {
                        Some("FLAC".to_string())
                    } else if !lc.is_empty() {
                        Some(lc.to_ascii_uppercase())
                    } else {
                        None
                    }
                } else {
                    None
                };
                sig.audio_channels = m.audio_channels.clone();

                let mut langs = Vec::new();
                for l in &m.audio_languages {
                    let short = short_lang_code(l);
                    if !short.is_empty() && !langs.contains(&short) {
                        langs.push(short);
                    }
                    if langs.len() >= 3 {
                        break;
                    }
                }
                sig.audio_languages = langs;
            } else if let Some(d) = details {
                let ql = d.quality_label.to_ascii_lowercase();
                if ql.contains("2160") || ql.contains("4k") || ql.contains("uhd") {
                    sig.resolution = Some("4K".to_string());
                } else if ql.contains("1080") {
                    sig.resolution = Some("1080P".to_string());
                } else if ql.contains("720") {
                    sig.resolution = Some("720P".to_string());
                }
            }

            if let Some(ed) = details.and_then(|d| d.edition.as_deref()) {
                let up = ed.trim().to_ascii_uppercase();
                if up.contains("IMAX") {
                    sig.edition = Some("IMAX".to_string());
                } else if up.contains("REMUX") {
                    sig.edition = Some("REMUX".to_string());
                } else if up.contains("DIRECTOR") {
                    sig.edition = Some("DIRECTOR'S CUT".to_string());
                } else if up.contains("EXTENDED") {
                    sig.edition = Some("EXTENDED".to_string());
                }
            }

            let meta = &item.metadata_json;
            if let Some(r) = meta.get("imdb_rating").and_then(Value::as_f64) {
                sig.imdb_rating = Some(r);
            }
            if let Some(r) = meta
                .get("vote_average")
                .or_else(|| meta.get("tmdb_rating"))
                .and_then(Value::as_f64)
            {
                let votes = meta
                    .get("vote_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(100);
                if votes >= 50 && r > 0.0 {
                    sig.tmdb_rating = Some(r);
                }
            }
            if let Some(rt) = meta
                .get("rotten_tomatoes")
                .or_else(|| meta.get("rt_critic"))
                .and_then(Value::as_u64)
                .and_then(|n| u8::try_from(n).ok())
            {
                sig.rt_rating = Some(rt.min(100));
            }
            if let Some(rank) = meta
                .get("imdb_top_250_rank")
                .or_else(|| meta.get("top_250_rank"))
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok())
            {
                if (1..=250).contains(&rank) {
                    sig.top_250_rank = Some(rank);
                }
            }

            let st_lc = item.status.trim().to_ascii_lowercase();
            let now_year = Utc::now().year() as u16;
            if st_lc == "returning" || st_lc == "continuing" {
                sig.status_badge = Some("RETURNING".to_string());
            } else if st_lc == "ended" && item.kind == MediaKind::Tv {
                sig.status_badge = Some("ENDING".to_string());
            } else if item.year.is_some_and(|y| y >= now_year) {
                sig.status_badge = Some("NEW".to_string());
            }

            sig
        }

        pub fn active_badges(&self, style: &OverlayStyleConfig) -> Vec<OverlayBadge> {
            let mut badges = Vec::new();
            if style.show_resolution {
                if let Some(ref res) = self.resolution {
                    let text = match self.edition.as_deref() {
                        Some(ed) => format!("{res} {ed}"),
                        None => res.clone(),
                    };
                    badges.push(OverlayBadge {
                        text,
                        corner: style.resolution_corner,
                        accent_rgba: [56, 189, 248, 255],
                    });
                }
            }
            if style.show_hdr {
                if let Some(ref hdr) = self.dynamic_range {
                    let accent = if hdr.contains("DV") || hdr.contains("DOLBY") {
                        [168, 85, 247, 255]
                    } else {
                        [245, 158, 11, 255]
                    };
                    badges.push(OverlayBadge {
                        text: hdr.clone(),
                        corner: style.resolution_corner,
                        accent_rgba: accent,
                    });
                }
            }
            if style.show_audio {
                if let Some(ref ac) = self.audio_codec_badge {
                    let text = match self.audio_channels.as_deref() {
                        Some(ch) if !ch.is_empty() => format!("{ac} {ch}"),
                        _ => ac.clone(),
                    };
                    badges.push(OverlayBadge {
                        text,
                        corner: style.audio_corner,
                        accent_rgba: [34, 197, 94, 255],
                    });
                }
            }
            if style.show_audio_languages && !self.audio_languages.is_empty() {
                let text = if self.audio_languages.len() > 1 {
                    format!("DUAL {}", self.audio_languages.join("/"))
                } else {
                    self.audio_languages[0].clone()
                };
                badges.push(OverlayBadge {
                    text,
                    corner: style.language_corner,
                    accent_rgba: [99, 102, 241, 255],
                });
            }
            if style.show_status {
                if let Some(ref st) = self.status_badge {
                    let accent = match st.as_str() {
                        "NEW" => [16, 185, 129, 255],
                        "ENDING" => [239, 68, 68, 255],
                        _ => [59, 130, 246, 255],
                    };
                    badges.push(OverlayBadge {
                        text: st.clone(),
                        corner: style.language_corner,
                        accent_rgba: accent,
                    });
                }
            }
            if style.show_top_250 {
                if let Some(rank) = self.top_250_rank {
                    badges.push(OverlayBadge {
                        text: format!("TOP 250 #{rank}"),
                        corner: style.rating_corner,
                        accent_rgba: [234, 179, 8, 255],
                    });
                }
            }
            if style.show_ratings {
                if let Some(imdb) = self.imdb_rating {
                    badges.push(OverlayBadge {
                        text: format!("IMDb {imdb:.1}"),
                        corner: style.rating_corner,
                        accent_rgba: [245, 197, 24, 255],
                    });
                }
                if let Some(tmdb) = self.tmdb_rating {
                    badges.push(OverlayBadge {
                        text: format!("TMDb {tmdb:.1}"),
                        corner: style.rating_corner,
                        accent_rgba: [1, 180, 228, 255],
                    });
                }
                if let Some(rt) = self.rt_rating {
                    badges.push(OverlayBadge {
                        text: format!("RT {rt}%"),
                        corner: style.rating_corner,
                        accent_rgba: [250, 50, 10, 255],
                    });
                }
            }
            badges
        }
    }

    fn short_lang_code(raw: &str) -> String {
        match raw.trim().to_ascii_lowercase().as_str() {
            "eng" | "en" | "english" => "EN".to_string(),
            "jpn" | "ja" | "japanese" => "JA".to_string(),
            "spa" | "es" | "spanish" => "ES".to_string(),
            "fra" | "fre" | "fr" | "french" => "FR".to_string(),
            "deu" | "ger" | "de" | "german" => "DE".to_string(),
            "kor" | "ko" | "korean" => "KO".to_string(),
            "zho" | "chi" | "zh" | "chinese" => "ZH".to_string(),
            "ita" | "it" | "italian" => "IT".to_string(),
            "por" | "pt" | "portuguese" => "PT".to_string(),
            "rus" | "ru" | "russian" => "RU".to_string(),
            other if other.len() >= 2 => other[..2].to_ascii_uppercase(),
            _ => String::new(),
        }
    }

    pub fn compute_overlay_config_hash(style: &OverlayStyleConfig) -> String {
        let val = serde_json::to_vec(style).unwrap_or_default();
        let mut h = Sha256::new();
        h.update(&val);
        hex::encode(h.finalize())
    }

    pub fn compute_applied_overlay_hash(
        original_sha256: &str,
        signals: &OverlaySignals,
        style: &OverlayStyleConfig,
        mediainfo_fingerprint: Option<&str>,
    ) -> String {
        let mut badge_strs: Vec<String> = signals
            .active_badges(style)
            .into_iter()
            .map(|b| b.text)
            .collect();
        badge_strs.sort();
        let cfg_hash = compute_overlay_config_hash(style);
        let mut h = Sha256::new();
        h.update(original_sha256.as_bytes());
        h.update(b"|");
        h.update(
            serde_json::to_string(&badge_strs)
                .unwrap_or_default()
                .as_bytes(),
        );
        h.update(b"|");
        h.update(cfg_hash.as_bytes());
        h.update(b"|");
        h.update(mediainfo_fingerprint.unwrap_or("").as_bytes());
        hex::encode(h.finalize())
    }

    pub fn sha256_hex(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        hex::encode(h.finalize())
    }

    /// Disk store for clean un-overlayed original posters under `<data_dir>/artwork/originals/`.
    #[derive(Clone)]
    pub struct OverlayOriginalsStore {
        dir: PathBuf,
        max_bytes: u64,
    }

    impl OverlayOriginalsStore {
        pub fn new(dir: PathBuf, max_mb: u64) -> Result<Self> {
            std::fs::create_dir_all(&dir).map_err(|e| {
                MonarrError::Storage(format!(
                    "failed to create overlay originals dir '{}': {e}",
                    dir.display()
                ))
            })?;
            Ok(Self {
                dir,
                max_bytes: max_mb.max(16) * 1024 * 1024,
            })
        }

        /// Construct without touching the filesystem until `write_atomic` is called,
        /// safe for `--read-only` root filesystems prior to `.with_originals_dir(...)`.
        pub fn new_lazy(dir: PathBuf, max_mb: u64) -> Self {
            Self {
                dir,
                max_bytes: max_mb.max(16) * 1024 * 1024,
            }
        }

        pub fn dir(&self) -> &Path {
            &self.dir
        }

        pub fn sanitized_rel_path(rating_key: &str, content_type: &str) -> String {
            let safe_rk: String = rating_key
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            let ext = match content_type {
                "image/png" => "png",
                "image/webp" => "webp",
                _ => "jpg",
            };
            format!("{safe_rk}.{ext}")
        }

        pub fn resolve_path(&self, rel_path: &str) -> Result<PathBuf> {
            if rel_path.contains("..") || rel_path.contains('/') || rel_path.contains('\\') {
                return Err(MonarrError::Policy(
                    "invalid original poster rel_path".into(),
                ));
            }
            Ok(self.dir.join(rel_path))
        }

        pub fn write_atomic(&self, rel_path: &str, bytes: &[u8]) -> Result<String> {
            let ct = validate_image_magic(bytes).ok_or_else(|| {
                MonarrError::Parse("refusing to backup invalid poster bytes".into())
            })?;
            let _ = ct;
            let target = self.resolve_path(rel_path)?;
            std::fs::create_dir_all(&self.dir).map_err(|e| {
                MonarrError::Storage(format!(
                    "failed to create overlay originals dir '{}': {e}",
                    self.dir.display()
                ))
            })?;
            let tmp = self.dir.join(format!(".tmp-{}", Uuid::new_v4()));
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(&tmp, &target)?;
            Ok(sha256_hex(bytes))
        }

        pub fn read(&self, rel_path: &str) -> Result<Vec<u8>> {
            let path = self.resolve_path(rel_path)?;
            std::fs::read(&path).map_err(|e| {
                MonarrError::NotFound(format!(
                    "clean original '{}' unreadable: {e}",
                    path.display()
                ))
            })
        }

        pub fn total_bytes(&self) -> u64 {
            let Ok(rd) = std::fs::read_dir(&self.dir) else {
                return 0;
            };
            rd.flatten()
                .filter_map(|e| e.metadata().ok().map(|m| m.len()))
                .sum()
        }

        pub fn prune_unreferenced(&self, active_rel_paths: &HashSet<String>) -> Result<usize> {
            let mut total = self.total_bytes();
            if total <= self.max_bytes {
                return Ok(0);
            }
            let mut candidates = Vec::new();
            for ent in std::fs::read_dir(&self.dir)?.flatten() {
                let name = ent.file_name().to_string_lossy().to_string();
                if name.starts_with(".tmp-") || active_rel_paths.contains(&name) {
                    continue;
                }
                if let Ok(meta) = ent.metadata() {
                    candidates.push((
                        ent.path(),
                        meta.len(),
                        meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                    ));
                }
            }
            candidates.sort_by_key(|c| c.2);
            let mut removed = 0usize;
            for (path, sz, _) in candidates {
                if total <= self.max_bytes {
                    break;
                }
                if std::fs::remove_file(&path).is_ok() {
                    total = total.saturating_sub(sz);
                    removed += 1;
                }
            }
            Ok(removed)
        }
    }

    struct CachedPreview {
        jpeg: Vec<u8>,
        created_at: Instant,
    }

    /// Memory-bounded pure-Rust poster overlay compositor using `image` + `ab_glyph` +
    /// `SharedAdmissionController` + `ContainerMemoryBudget`.
    #[derive(Clone)]
    pub struct OverlayCompositor {
        originals: OverlayOriginalsStore,
        admission: SharedAdmissionController,
        pressure: MemoryPressureMonitor,
        render_sem: Arc<Semaphore>,
        custom_font_bytes: Option<Arc<Vec<u8>>>,
        preview_cache: Arc<Mutex<LruCache<String, CachedPreview>>>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct OverlayApplyResult {
        pub rating_key: String,
        pub skipped_unchanged: bool,
        pub uploaded: bool,
        pub applied_hash: String,
        pub badges: Vec<String>,
        pub new_thumb_path: Option<String>,
    }

    impl OverlayCompositor {
        pub fn new(originals: OverlayOriginalsStore, admission: SharedAdmissionController) -> Self {
            Self {
                originals,
                admission,
                pressure: MemoryPressureMonitor::new(ContainerMemoryBudget::detect()),
                render_sem: Arc::new(Semaphore::new(1)),
                custom_font_bytes: None,
                preview_cache: Arc::new(Mutex::new(LruCache::new(PREVIEW_CACHE_CAP))),
            }
        }

        pub fn with_font_bytes(mut self, font_bytes: Vec<u8>) -> Self {
            self.custom_font_bytes = Some(Arc::new(font_bytes));
            self
        }

        pub fn originals_store(&self) -> &OverlayOriginalsStore {
            &self.originals
        }

        /// Render a single poster synchronously in `spawn_blocking`, enforcing `SharedAdmissionController`
        /// (`OverlayRender` + `ImageDecode`) and `ContainerMemoryBudget` pressure checks.
        pub async fn render_poster(
            &self,
            source_bytes: Vec<u8>,
            signals: OverlaySignals,
            style: OverlayStyleConfig,
        ) -> Result<Vec<u8>> {
            if self.pressure.pressure_level() == MemoryPressureLevel::Hard {
                return Err(MonarrError::Internal(
                    "container memory pressure is Hard; deferring overlay render".into(),
                ));
            }
            let _render_permit = self.admission.acquire(AdmissionKind::OverlayRender).await?;
            let _decode_permit = self.admission.acquire(AdmissionKind::ImageDecode).await?;
            let _local_sem = self
                .render_sem
                .acquire()
                .await
                .map_err(|_| MonarrError::Internal("overlay render semaphore closed".into()))?;

            let font_bytes = match self.custom_font_bytes.clone() {
                Some(b) => Some(b),
                None => style
                    .font_path
                    .as_deref()
                    .filter(|p| !p.trim().is_empty())
                    .and_then(|p| std::fs::read(p).ok())
                    .map(Arc::new),
            };

            // On memory-constrained 256 MiB hosts, offload image decode/composite to a short-lived
            // `monarr worker-render-overlay` subprocess so the kernel reclaims 100% of burst arenas on exit.
            let use_subprocess = monarr_kernel::ContainerMemoryBudget::detect().constrained_256m
                && std::env::var("MONARR_OVERLAY_SUBPROCESS").ok().as_deref() != Some("0");
            if use_subprocess {
                let req = OverlayWorkerRequest::from_parts(
                    &source_bytes,
                    signals.clone(),
                    style.clone(),
                    font_bytes.as_deref().map(Vec::as_slice),
                );
                if let Ok(rendered) = render_overlay_in_subprocess(&req).await {
                    return Ok(rendered);
                }
            }

            tokio::task::spawn_blocking(move || {
                render_poster_blocking(
                    &source_bytes,
                    &signals,
                    &style,
                    font_bytes.as_deref().map(Vec::as_slice),
                )
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("overlay render task panicked: {e}")))?
        }

        /// Render or serve cached JPEG preview without mutating Plex.
        pub async fn preview_poster(
            &self,
            cache_key: &str,
            source_bytes: Vec<u8>,
            signals: OverlaySignals,
            style: OverlayStyleConfig,
        ) -> Result<Vec<u8>> {
            {
                let mut guard = self.preview_cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(hit) = guard.get(&cache_key.to_string()) {
                    if hit.created_at.elapsed() < PREVIEW_CACHE_TTL {
                        return Ok(hit.jpeg.clone());
                    }
                }
            }
            let jpeg = self.render_poster(source_bytes, signals, style).await?;
            if jpeg.len() <= PREVIEW_CACHE_MAX_TOTAL_BYTES / 2 {
                let mut guard = self.preview_cache.lock().unwrap_or_else(|e| e.into_inner());
                guard.insert(
                    cache_key.to_string(),
                    CachedPreview {
                        jpeg: jpeg.clone(),
                        created_at: Instant::now(),
                    },
                );
            }
            Ok(jpeg)
        }

        /// Idempotent, non-destructive overlay apply for one Plex item:
        /// - Hash-skips (`0` decodes, `0` Plex HTTP calls) when unchanged
        /// - Backs up clean original before first composite
        /// - Refuses to stack onto already-composited posters if original backup is missing!
        #[allow(clippy::too_many_arguments)]
        pub async fn apply_overlay_for_item(
            &self,
            db: &Database,
            transport: &dyn PlexCollectionTransport,
            plex_item: &PlexItemRow,
            catalog_item: &CatalogItem,
            details: Option<&MediaInfoDetailsRecord>,
            style: &OverlayStyleConfig,
            dry_run: bool,
        ) -> Result<OverlayApplyResult> {
            let signals = OverlaySignals::from_item_and_mediainfo(catalog_item, details);
            let mi_fp = details.and_then(|d| d.mediainfo_fingerprint.as_deref());
            let active_badge_texts: Vec<String> = signals
                .active_badges(style)
                .into_iter()
                .map(|b| b.text)
                .collect();

            let existing_state = get_kometa_overlay_state(db, &plex_item.rating_key).await?;

            // Detect whether Plex poster changed externally or needs initial clean backup.
            let max_w = style.canvas_width.clamp(400, 1200);
            let max_h = style.canvas_height.clamp(600, 1800);
            let (rel_path, original_sha256, original_bytes_opt) = match existing_state.as_ref() {
                Some(st)
                    if st.applied_plex_thumb_path.is_some()
                        && plex_item.thumb_path.is_some()
                        && st.applied_plex_thumb_path != plex_item.thumb_path =>
                {
                    // External poster replacement detected -> re-fetch clean original
                    let thumb = plex_item.thumb_path.as_deref().ok_or_else(|| {
                        MonarrError::NotFound("plex item missing thumb_path".into())
                    })?;
                    let (bytes, ct) =
                        fetch_overlay_poster_with_retry(transport, thumb, max_w, max_h).await?;
                    let rel = OverlayOriginalsStore::sanitized_rel_path(&plex_item.rating_key, &ct);
                    let sha = self.originals.write_atomic(&rel, &bytes)?;
                    (rel, sha, Some(bytes))
                }
                Some(st) => {
                    let computed =
                        compute_applied_overlay_hash(&st.original_sha256, &signals, style, mi_fp);
                    if st.applied_hash.as_deref() == Some(computed.as_str())
                        && st.applied_plex_thumb_path == plex_item.thumb_path
                    {
                        return Ok(OverlayApplyResult {
                            rating_key: plex_item.rating_key.clone(),
                            skipped_unchanged: true,
                            uploaded: false,
                            applied_hash: computed,
                            badges: active_badge_texts,
                            new_thumb_path: st.applied_plex_thumb_path.clone(),
                        });
                    }
                    // Safety invariant: if applied_hash is set and clean original file is missing,
                    // refuse to composite onto an already-badged Plex poster!
                    match self.originals.read(&st.original_rel_path) {
                        Ok(bytes) => (
                            st.original_rel_path.clone(),
                            st.original_sha256.clone(),
                            Some(bytes),
                        ),
                        Err(_) if st.applied_hash.is_some() => {
                            let mut err_row = st.clone();
                            err_row.last_error = Some(
                                "needs_original_refresh: clean original missing; refusing to stack overlay"
                                    .to_string(),
                            );
                            err_row.updated_at = Utc::now();
                            let _ = upsert_kometa_overlay_state(db, &err_row).await;
                            return Err(MonarrError::Policy(
                                "needs_original_refresh: clean original backup missing; refusing to stack overlay"
                                    .into(),
                            ));
                        }
                        Err(_) => {
                            let thumb = plex_item.thumb_path.as_deref().ok_or_else(|| {
                                MonarrError::NotFound("plex item missing thumb_path".into())
                            })?;
                            let (bytes, ct) =
                                fetch_overlay_poster_with_retry(transport, thumb, max_w, max_h)
                                    .await?;
                            let rel = OverlayOriginalsStore::sanitized_rel_path(
                                &plex_item.rating_key,
                                &ct,
                            );
                            let sha = self.originals.write_atomic(&rel, &bytes)?;
                            (rel, sha, Some(bytes))
                        }
                    }
                }
                None => {
                    let thumb = plex_item.thumb_path.as_deref().ok_or_else(|| {
                        MonarrError::NotFound("plex item missing thumb_path".into())
                    })?;
                    let (bytes, ct) =
                        fetch_overlay_poster_with_retry(transport, thumb, max_w, max_h).await?;
                    let rel = OverlayOriginalsStore::sanitized_rel_path(&plex_item.rating_key, &ct);
                    let sha = self.originals.write_atomic(&rel, &bytes)?;
                    (rel, sha, Some(bytes))
                }
            };

            let applied_hash =
                compute_applied_overlay_hash(&original_sha256, &signals, style, mi_fp);
            if dry_run {
                return Ok(OverlayApplyResult {
                    rating_key: plex_item.rating_key.clone(),
                    skipped_unchanged: false,
                    uploaded: false,
                    applied_hash,
                    badges: active_badge_texts,
                    new_thumb_path: plex_item.thumb_path.clone(),
                });
            }

            let source_bytes = match original_bytes_opt {
                Some(b) => b,
                None => self.originals.read(&rel_path)?,
            };
            let rendered_jpeg = self
                .render_poster(source_bytes, signals, style.clone())
                .await?;
            let new_thumb = super::sync::retry_transient_transport(
                "upload_poster",
                Duration::from_secs(30),
                || {
                    transport.upload_poster(
                        &plex_item.rating_key,
                        rendered_jpeg.clone(),
                        "image/jpeg",
                    )
                },
            )
            .await?;

            let now = Utc::now();
            upsert_kometa_overlay_state(
                db,
                &KometaOverlayStateRow {
                    plex_item_rating_key: plex_item.rating_key.clone(),
                    plex_section_key: plex_item.section_key.clone(),
                    catalog_item_id: Some(catalog_item.id.clone()),
                    original_rel_path: rel_path,
                    original_sha256,
                    original_plex_thumb_path: existing_state
                        .as_ref()
                        .and_then(|s| s.original_plex_thumb_path.clone())
                        .or_else(|| plex_item.thumb_path.clone()),
                    applied_hash: Some(applied_hash.clone()),
                    applied_badges: active_badge_texts.clone(),
                    applied_plex_thumb_path: new_thumb
                        .clone()
                        .or_else(|| plex_item.thumb_path.clone()),
                    applied_at: Some(now),
                    last_error: None,
                    updated_at: now,
                },
            )
            .await?;

            Ok(OverlayApplyResult {
                rating_key: plex_item.rating_key.clone(),
                skipped_unchanged: false,
                uploaded: true,
                applied_hash,
                badges: active_badge_texts,
                new_thumb_path: new_thumb,
            })
        }

        /// Revert an item's Plex poster back to its byte-exact clean backed-up original
        /// and clear `applied_hash` in `kometa_overlay_state`.
        pub async fn revert_overlay_for_item(
            &self,
            db: &Database,
            transport: &dyn PlexCollectionTransport,
            rating_key: &str,
            dry_run: bool,
        ) -> Result<bool> {
            let Some(st) = get_kometa_overlay_state(db, rating_key).await? else {
                return Ok(false);
            };
            let clean_bytes = self.originals.read(&st.original_rel_path)?;
            let actual_sha = sha256_hex(&clean_bytes);
            if actual_sha != st.original_sha256 {
                return Err(MonarrError::Storage(format!(
                    "original poster sha256 mismatch: expected {}, actual {actual_sha}",
                    st.original_sha256
                )));
            }
            if dry_run {
                return Ok(true);
            }
            let ct = validate_image_magic(&clean_bytes).unwrap_or("image/jpeg");
            super::sync::retry_transient_transport(
                "revert_upload_poster",
                Duration::from_secs(30),
                || transport.upload_poster(rating_key, clean_bytes.clone(), ct),
            )
            .await?;
            clear_kometa_overlay_applied(db, rating_key).await?;
            Ok(true)
        }
    }

    async fn fetch_overlay_poster_with_retry(
        transport: &dyn PlexCollectionTransport,
        thumb: &str,
        max_w: u32,
        max_h: u32,
    ) -> Result<(Vec<u8>, String)> {
        super::sync::retry_transient_transport(
            "fetch_overlay_source_poster",
            Duration::from_secs(15),
            || transport.fetch_overlay_source_poster(thumb, max_w, max_h),
        )
        .await
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct OverlayWorkerRequest {
        pub source_b64: String,
        pub signals: OverlaySignals,
        pub style: OverlayStyleConfig,
        pub font_b64: Option<String>,
    }

    impl OverlayWorkerRequest {
        pub fn from_parts(
            source_bytes: &[u8],
            signals: OverlaySignals,
            style: OverlayStyleConfig,
            font_bytes: Option<&[u8]>,
        ) -> Self {
            use base64::Engine as _;
            let eng = base64::engine::general_purpose::STANDARD;
            Self {
                source_b64: eng.encode(source_bytes),
                signals,
                style,
                font_b64: font_bytes.map(|b| eng.encode(b)),
            }
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct OverlayWorkerResponse {
        pub ok: bool,
        pub jpeg_b64: Option<String>,
        pub error: Option<String>,
    }

    pub fn render_overlay_via_request(req: &OverlayWorkerRequest) -> Result<Vec<u8>> {
        use base64::Engine as _;
        let eng = base64::engine::general_purpose::STANDARD;
        let source_bytes = eng
            .decode(&req.source_b64)
            .map_err(|e| MonarrError::Parse(format!("invalid source_b64: {e}")))?;
        let font_bytes = match &req.font_b64 {
            Some(f) => Some(
                eng.decode(f)
                    .map_err(|e| MonarrError::Parse(format!("invalid font_b64: {e}")))?,
            ),
            None => None,
        };
        render_poster_blocking(
            &source_bytes,
            &req.signals,
            &req.style,
            font_bytes.as_deref(),
        )
    }

    /// Blocking stdio worker entrypoint for `monarr worker-render-overlay`.
    pub fn run_overlay_worker_stdio() -> Result<()> {
        use base64::Engine as _;
        use std::io::{Read as _, Write as _};
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input)?;
        let resp = match serde_json::from_str::<OverlayWorkerRequest>(&input)
            .map_err(|e| MonarrError::Parse(format!("invalid overlay worker JSON: {e}")))
            .and_then(|req| render_overlay_via_request(&req))
        {
            Ok(jpeg) => OverlayWorkerResponse {
                ok: true,
                jpeg_b64: Some(base64::engine::general_purpose::STANDARD.encode(jpeg)),
                error: None,
            },
            Err(e) => OverlayWorkerResponse {
                ok: false,
                jpeg_b64: None,
                error: Some(e.to_string()),
            },
        };
        let encoded = serde_json::to_vec(&resp)
            .map_err(|e| MonarrError::Internal(format!("overlay response encode failed: {e}")))?;
        let mut out = std::io::stdout();
        out.write_all(&encoded)?;
        out.flush()?;
        Ok(())
    }

    async fn render_overlay_in_subprocess(req: &OverlayWorkerRequest) -> Result<Vec<u8>> {
        use base64::Engine as _;
        use tokio::io::AsyncWriteExt as _;
        let exe = std::env::current_exe()?;
        let payload = serde_json::to_vec(req)
            .map_err(|e| MonarrError::Internal(format!("overlay req serialize failed: {e}")))?;
        let mut child = tokio::process::Command::new(exe)
            .arg("worker-render-overlay")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&payload).await?;
            drop(stdin);
        }
        let output = child.wait_with_output().await?;
        if !output.status.success() {
            return Err(MonarrError::Internal(format!(
                "worker-render-overlay exited with status {}",
                output.status
            )));
        }
        let parsed: OverlayWorkerResponse =
            serde_json::from_slice(&output.stdout).map_err(|e| {
                MonarrError::Parse(format!("worker-render-overlay output invalid: {e}"))
            })?;
        if !parsed.ok {
            return Err(MonarrError::Parse(
                parsed
                    .error
                    .unwrap_or_else(|| "overlay worker failed".into()),
            ));
        }
        let b64 = parsed
            .jpeg_b64
            .ok_or_else(|| MonarrError::Internal("overlay worker missing jpeg_b64".into()))?;
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| MonarrError::Parse(format!("invalid worker jpeg_b64: {e}")))
    }

    pub fn render_poster_blocking(
        source_bytes: &[u8],
        signals: &OverlaySignals,
        style: &OverlayStyleConfig,
        custom_font_bytes: Option<&[u8]>,
    ) -> Result<Vec<u8>> {
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_DECODE_WIDTH);
        limits.max_image_height = Some(MAX_DECODE_HEIGHT);
        limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);

        let mut reader = ImageReader::new(Cursor::new(source_bytes))
            .with_guessed_format()
            .map_err(|e| MonarrError::Parse(format!("poster decode format probe failed: {e}")))?;
        reader.limits(limits);
        let decoded = reader.decode().map_err(|e| {
            MonarrError::Parse(format!("poster decode failed (or exceeds 12 MiB cap): {e}"))
        })?;

        let target_w = style.canvas_width.clamp(400, 1200);
        let target_h = style.canvas_height.clamp(600, 1800);
        let resized = decoded.resize_exact(target_w, target_h, FilterType::Triangle);
        drop(decoded);
        let mut canvas: RgbaImage = resized.to_rgba8();

        let badges = signals.active_badges(style);
        let font_opt = custom_font_bytes.and_then(|b| FontRef::try_from_slice(b).ok());

        let pad_x = (target_w / 32).max(16) as i32;
        let pad_y = (target_h / 38).max(18) as i32;
        let gap = 10i32;
        let scale = (style.font_scale.clamp(0.7, 1.6) * (target_w as f32 / 1000.0)).max(0.6);
        let font_px = (28.0 * scale).round().max(16.0);
        let badge_h = (font_px * 1.65).round() as i32;

        let mut y_top_left = pad_y;
        let mut y_top_right = pad_y;
        let mut y_bot_left = target_h as i32 - pad_y;
        let mut y_bot_right = target_h as i32 - pad_y;
        let mut x_bot_bar = pad_x;

        for badge in &badges {
            let text_w = measure_text_width(&badge.text, font_px, font_opt.as_ref());
            let pill_w = (text_w + (28.0 * scale) as i32).max(56);
            let (bx, by) = match badge.corner {
                OverlayCorner::TopLeft => {
                    let pos = (pad_x, y_top_left);
                    y_top_left += badge_h + gap;
                    pos
                }
                OverlayCorner::TopRight => {
                    let pos = (target_w as i32 - pad_x - pill_w, y_top_right);
                    y_top_right += badge_h + gap;
                    pos
                }
                OverlayCorner::BottomLeft => {
                    y_bot_left -= badge_h;
                    let pos = (pad_x, y_bot_left);
                    y_bot_left -= gap;
                    pos
                }
                OverlayCorner::BottomRight => {
                    y_bot_right -= badge_h;
                    let pos = (target_w as i32 - pad_x - pill_w, y_bot_right);
                    y_bot_right -= gap;
                    pos
                }
                OverlayCorner::BottomBar => {
                    let pos = (x_bot_bar, target_h as i32 - pad_y - badge_h);
                    x_bot_bar += pill_w + gap;
                    pos
                }
            };

            let bg_alpha = style.badge_opacity.clamp(120, 250);
            let bg = if style.preset.eq_ignore_ascii_case("kometa_classic") {
                [10, 12, 18, bg_alpha]
            } else {
                [15, 23, 42, bg_alpha]
            };
            let radius = if style.preset.eq_ignore_ascii_case("kometa_classic") {
                6.0
            } else {
                10.0 * scale
            };
            draw_rounded_rect_alpha(
                &mut canvas,
                bx,
                by,
                pill_w,
                badge_h,
                radius,
                bg,
                badge.accent_rgba,
            );
            // Draw left accent bar inside badge
            draw_rounded_rect_alpha(
                &mut canvas,
                bx + 4,
                by + 5,
                (5.0 * scale).round().max(3.0) as i32,
                (badge_h - 10).max(8),
                2.0,
                badge.accent_rgba,
                badge.accent_rgba,
            );
            let tx = bx + (14.0 * scale).round() as i32;
            let ty = by + ((badge_h as f32 - font_px) * 0.5).round() as i32;
            draw_text(
                &mut canvas,
                tx,
                ty,
                &badge.text,
                font_px,
                [248, 250, 252, 255],
                font_opt.as_ref(),
            );
        }

        let rgb = image::DynamicImage::ImageRgba8(canvas).into_rgb8();
        let mut out = Vec::with_capacity(256 * 1024);
        let q = style.jpeg_quality.clamp(70, 96);
        let mut encoder = JpegEncoder::new_with_quality(&mut out, q);
        encoder
            .encode_image(&rgb)
            .map_err(|e| MonarrError::Internal(format!("poster JPEG encode failed: {e}")))?;
        Ok(out)
    }

    fn blend_pixel(canvas: &mut RgbaImage, x: i32, y: i32, src: [u8; 4]) {
        if x < 0 || y < 0 {
            return;
        }
        let (ux, uy) = (x as u32, y as u32);
        if ux >= canvas.width() || uy >= canvas.height() || src[3] == 0 {
            return;
        }
        let dst = canvas.get_pixel_mut(ux, uy);
        let a = f32::from(src[3]) / 255.0;
        let inv = 1.0 - a;
        dst[0] = (f32::from(src[0]) * a + f32::from(dst[0]) * inv)
            .round()
            .clamp(0.0, 255.0) as u8;
        dst[1] = (f32::from(src[1]) * a + f32::from(dst[1]) * inv)
            .round()
            .clamp(0.0, 255.0) as u8;
        dst[2] = (f32::from(src[2]) * a + f32::from(dst[2]) * inv)
            .round()
            .clamp(0.0, 255.0) as u8;
        dst[3] = 255;
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_rounded_rect_alpha(
        canvas: &mut RgbaImage,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r: f32,
        fill: [u8; 4],
        border_accent: [u8; 4],
    ) {
        let radius = r.min(w as f32 / 2.0).min(h as f32 / 2.0).max(1.0);
        let hw = w as f32 / 2.0;
        let hh = h as f32 / 2.0;
        let cx = x as f32 + hw;
        let cy = y as f32 + hh;

        for py in (y - 1)..=(y + h + 1) {
            for px in (x - 1)..=(x + w + 1) {
                let dx = (px as f32 + 0.5 - cx).abs() - (hw - radius);
                let dy = (py as f32 + 0.5 - cy).abs() - (hh - radius);
                let dist = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() + dx.max(dy).min(0.0)
                    - radius;
                if dist <= 0.5 {
                    let cov = (0.5 - dist).clamp(0.0, 1.0);
                    let is_border = dist > -1.1;
                    let mut col = if is_border {
                        [
                            ((u16::from(fill[0]) + u16::from(border_accent[0])) / 2) as u8,
                            ((u16::from(fill[1]) + u16::from(border_accent[1])) / 2) as u8,
                            ((u16::from(fill[2]) + u16::from(border_accent[2])) / 2) as u8,
                            fill[3],
                        ]
                    } else {
                        fill
                    };
                    col[3] = (f32::from(col[3]) * cov).round() as u8;
                    blend_pixel(canvas, px, py, col);
                }
            }
        }
    }

    fn measure_text_width(text: &str, font_px: f32, font: Option<&FontRef<'_>>) -> i32 {
        if let Some(f) = font {
            let scaled = f.as_scaled(PxScale::from(font_px));
            let mut w = 0.0f32;
            let mut prev = None;
            for ch in text.chars() {
                let gid = scaled.glyph_id(ch);
                if let Some(p) = prev {
                    w += scaled.kern(p, gid);
                }
                w += scaled.h_advance(gid);
                prev = Some(gid);
            }
            return w.ceil() as i32;
        }
        let px_cell = (font_px / 7.0).round().max(2.0) as i32;
        text.chars().count() as i32 * (6 * px_cell)
    }

    fn draw_text(
        canvas: &mut RgbaImage,
        x: i32,
        y: i32,
        text: &str,
        font_px: f32,
        color: [u8; 4],
        font: Option<&FontRef<'_>>,
    ) {
        if let Some(f) = font {
            let scaled = f.as_scaled(PxScale::from(font_px));
            let baseline = y as f32 + scaled.ascent();
            let mut cursor_x = x as f32;
            let mut prev = None;
            for ch in text.chars() {
                let gid = scaled.glyph_id(ch);
                if let Some(p) = prev {
                    cursor_x += scaled.kern(p, gid);
                }
                let glyph = gid.with_scale_and_position(
                    PxScale::from(font_px),
                    ab_glyph::point(cursor_x, baseline),
                );
                if let Some(outlined) = f.outline_glyph(glyph) {
                    let bounds = outlined.px_bounds();
                    outlined.draw(|gx, gy, cov| {
                        let px = bounds.min.x.floor() as i32 + gx as i32;
                        let py = bounds.min.y.floor() as i32 + gy as i32;
                        let mut c = color;
                        c[3] = (f32::from(color[3]) * cov.clamp(0.0, 1.0)).round() as u8;
                        blend_pixel(canvas, px, py, c);
                    });
                }
                cursor_x += scaled.h_advance(gid);
                prev = Some(gid);
            }
            return;
        }

        // Clean built-in 5x7 bitmap fallback font when no TTF/OTF is configured.
        let cell = (font_px / 7.0).round().max(2.0) as i32;
        let mut cursor = x;
        for ch in text.chars() {
            let glyph = bitmap_5x7(ch);
            for (row_idx, bits) in glyph.iter().enumerate() {
                for col_idx in 0..5 {
                    if (bits >> (4 - col_idx)) & 1 == 1 {
                        for dy in 0..cell {
                            for dx in 0..cell {
                                blend_pixel(
                                    canvas,
                                    cursor + col_idx * cell + dx,
                                    y + row_idx as i32 * cell + dy,
                                    color,
                                );
                            }
                        }
                    }
                }
            }
            cursor += 6 * cell;
        }
    }

    fn bitmap_5x7(ch: char) -> [u8; 7] {
        match ch.to_ascii_uppercase() {
            '0' => [
                0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
            ],
            '1' => [
                0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
            ],
            '2' => [
                0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
            ],
            '3' => [
                0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
            ],
            '4' => [
                0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
            ],
            '5' => [
                0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
            ],
            '6' => [
                0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
            ],
            '7' => [
                0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
            ],
            '8' => [
                0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
            ],
            '9' => [
                0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
            ],
            'A' => [
                0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
            ],
            'B' => [
                0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
            ],
            'C' => [
                0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
            ],
            'D' => [
                0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100,
            ],
            'E' => [
                0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
            ],
            'F' => [
                0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
            ],
            'G' => [
                0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
            ],
            'H' => [
                0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
            ],
            'I' => [
                0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
            ],
            'J' => [
                0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100,
            ],
            'K' => [
                0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
            ],
            'L' => [
                0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
            ],
            'M' => [
                0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
            ],
            'N' => [
                0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
            ],
            'O' => [
                0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
            ],
            'P' => [
                0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
            ],
            'Q' => [
                0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
            ],
            'R' => [
                0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
            ],
            'S' => [
                0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
            ],
            'T' => [
                0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
            ],
            'U' => [
                0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
            ],
            'V' => [
                0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
            ],
            'W' => [
                0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
            ],
            'X' => [
                0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
            ],
            'Y' => [
                0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
            ],
            'Z' => [
                0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
            ],
            '.' => [
                0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100,
            ],
            ':' => [
                0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000,
            ],
            '+' => [
                0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000,
            ],
            '-' => [
                0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
            ],
            '/' => [
                0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000,
            ],
            '%' => [
                0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011,
            ],
            '#' => [
                0b01010, 0b11111, 0b01010, 0b01010, 0b11111, 0b01010, 0b00000,
            ],
            '\'' => [
                0b00100, 0b00100, 0b01000, 0b00000, 0b00000, 0b00000, 0b00000,
            ],
            _ => [0b00000; 7],
        }
    }
}

// ============================================================================
// Top-Level CollectionsEngine (Preserves Legacy API + Full Kometa Parity)
// ============================================================================

#[derive(Clone)]
pub struct CollectionsEngine {
    cfg: Arc<RwLock<CollectionsModuleConfig>>,
    db: Database,
    http: reqwest::Client,
    has_custom_http: bool,
    http_pool: HttpClientPool,
    events: Option<EventBus>,
    metadata_provider: Option<Arc<dyn connectors::CollectionMetadataProvider>>,
    missing_adder: Option<Arc<dyn connectors::MissingMediaAdder>>,
    external_builder_cfg: Arc<RwLock<connectors::ExternalBuilderConfig>>,
    wakeup_notify: Arc<RwLock<Option<Arc<tokio::sync::Notify>>>>,
    compositor: overlays::OverlayCompositor,
}

impl CollectionsEngine {
    pub fn new(cfg: CollectionsModuleConfig, db: Database) -> Self {
        let http_pool = HttpClientPool::default();
        let http = http_pool.standard().clone();
        let originals_dir = std::env::temp_dir().join("monarr-kometa-originals");
        let originals =
            overlays::OverlayOriginalsStore::new_lazy(originals_dir, cfg.originals_max_mb);
        let admission = SharedAdmissionController::detect();
        let compositor = overlays::OverlayCompositor::new(originals, admission);
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            http,
            has_custom_http: false,
            http_pool,
            events: None,
            metadata_provider: None,
            missing_adder: None,
            external_builder_cfg: Arc::new(RwLock::new(
                connectors::ExternalBuilderConfig::default(),
            )),
            wakeup_notify: Arc::new(RwLock::new(None)),
            compositor,
        }
    }

    pub fn with_external_builder_config(self, ext_cfg: connectors::ExternalBuilderConfig) -> Self {
        self.update_external_builder_config(ext_cfg);
        self
    }

    pub fn update_external_builder_config(&self, ext_cfg: connectors::ExternalBuilderConfig) {
        if let Ok(mut g) = self.external_builder_cfg.write() {
            *g = ext_cfg;
        }
    }

    pub fn current_external_builder_config(&self) -> connectors::ExternalBuilderConfig {
        self.external_builder_cfg
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn with_wakeup_notify(self, notify: Arc<tokio::sync::Notify>) -> Self {
        self.set_wakeup_notify(notify);
        self
    }

    pub fn set_wakeup_notify(&self, notify: Arc<tokio::sync::Notify>) {
        if let Ok(mut g) = self.wakeup_notify.write() {
            *g = Some(notify);
        }
    }

    fn notify_wakeup(&self) {
        if let Ok(g) = self.wakeup_notify.read() {
            if let Some(ref n) = *g {
                n.notify_one();
            }
        }
    }

    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http = client;
        self.has_custom_http = true;
        self
    }

    pub fn with_http_pool(mut self, pool: HttpClientPool) -> Self {
        self.http = pool.standard().clone();
        self.has_custom_http = false;
        self.http_pool = pool;
        self
    }

    fn plex_http_client_for_url(&self, base_url: &str) -> &reqwest::Client {
        if !self.has_custom_http && validate_http_url(base_url, false).is_err() {
            self.http_pool.no_proxy()
        } else {
            &self.http
        }
    }

    async fn send_plex_http_with_retry<F>(
        &self,
        client: &reqwest::Client,
        op_label: &str,
        url: &str,
        auth_err_prefix: &str,
        mut build_req: F,
    ) -> Result<reqwest::Response>
    where
        F: FnMut(&reqwest::Client) -> reqwest::RequestBuilder,
    {
        const PLEX_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
        const PLEX_HTTP_RETRY_BACKOFF: Duration = Duration::from_millis(250);

        let safe_url = redact_url_secrets(url);
        let mut attempt = 0usize;
        loop {
            let mut req = build_req(client).timeout(PLEX_HTTP_TIMEOUT);
            if attempt > 0 {
                // Force a fresh TCP connection on retry to bypass stale keep-alive sockets.
                req = req.header("Connection", "close");
            }
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                        return Err(MonarrError::Policy(format!(
                            "{auth_err_prefix} (HTTP {})",
                            status.as_u16()
                        )));
                    }
                    let is_transient_status = matches!(status.as_u16(), 408 | 502 | 503 | 504);
                    if is_transient_status && attempt == 0 {
                        attempt += 1;
                        debug!(
                            op = op_label,
                            status = status.as_u16(),
                            url = %safe_url,
                            "retrying transient plex HTTP status"
                        );
                        tokio::time::sleep(PLEX_HTTP_RETRY_BACKOFF).await;
                        continue;
                    }
                    if !status.is_success() {
                        return Err(MonarrError::Network(format!(
                            "{op_label} '{safe_url}' returned HTTP {}",
                            status.as_u16()
                        )));
                    }
                    return Ok(resp);
                }
                Err(e) => {
                    let is_transient_err =
                        e.is_connect() || e.is_timeout() || e.is_request() || e.is_body();
                    if is_transient_err && attempt == 0 {
                        attempt += 1;
                        debug!(
                            op = op_label,
                            url = %safe_url,
                            error = %e,
                            "retrying transient plex HTTP transport error"
                        );
                        tokio::time::sleep(PLEX_HTTP_RETRY_BACKOFF).await;
                        continue;
                    }
                    return Err(MonarrError::Network(format!(
                        "{op_label} '{safe_url}' failed: {e}"
                    )));
                }
            }
        }
    }

    pub fn with_events(mut self, events: EventBus) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_originals_dir(mut self, originals_dir: PathBuf) -> Result<Self> {
        let max_mb = self.current_cfg().originals_max_mb;
        let originals = overlays::OverlayOriginalsStore::new(originals_dir, max_mb)?;
        let admission = SharedAdmissionController::detect();
        self.compositor = overlays::OverlayCompositor::new(originals, admission);
        Ok(self)
    }

    pub fn with_metadata_provider(
        mut self,
        provider: Arc<dyn connectors::CollectionMetadataProvider>,
    ) -> Self {
        self.metadata_provider = Some(provider);
        self
    }

    pub fn with_missing_adder(mut self, adder: Arc<dyn connectors::MissingMediaAdder>) -> Self {
        self.missing_adder = Some(adder);
        self
    }

    pub fn with_font_bytes(mut self, font_bytes: Vec<u8>) -> Self {
        self.compositor = self.compositor.with_font_bytes(font_bytes);
        self
    }

    pub fn current_cfg(&self) -> CollectionsModuleConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn update_cfg(&self, cfg: CollectionsModuleConfig) {
        let mut g = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        *g = cfg;
    }

    pub fn compositor(&self) -> &overlays::OverlayCompositor {
        &self.compositor
    }

    pub fn http_pool(&self) -> &HttpClientPool {
        &self.http_pool
    }

    pub fn default_rules() -> Vec<CollectionRule> {
        vec![
            CollectionRule {
                id: "col-4k-movies".into(),
                name: "4K / UHD Movies".into(),
                media_kind: MediaKind::Movie,
                query_filter: "quality:uhd".into(),
                overlay_label: Some("4K".into()),
            },
            CollectionRule {
                id: "col-recent-tv".into(),
                name: "Recent Series (2022+)".into(),
                media_kind: MediaKind::Tv,
                query_filter: "year>=2022".into(),
                overlay_label: Some("NEW".into()),
            },
            CollectionRule {
                id: "col-wanted".into(),
                name: "Missing / Wanted Movies".into(),
                media_kind: MediaKind::Movie,
                query_filter: "status:wanted".into(),
                overlay_label: None,
            },
        ]
    }

    pub async fn evaluate_collections(
        &self,
        custom_rules: Option<Vec<CollectionRule>>,
    ) -> Result<Vec<MaterializedCollection>> {
        let rules = custom_rules.unwrap_or_else(Self::default_rules);
        let items = self.db.list_catalog_items(None).await?;
        let files = self.db.list_media_files(None).await?;
        let cfg = self.current_cfg();

        let mut out = Vec::with_capacity(rules.len());
        for rule in rules {
            let mut matched_ids = Vec::new();
            let mut matched_titles = Vec::new();
            for item in items.iter().filter(|i| i.kind == rule.media_kind) {
                let matches = if let Some(yr_s) = rule.query_filter.strip_prefix("year>=") {
                    yr_s.parse::<u16>()
                        .is_ok_and(|min_y| item.year.is_some_and(|y| y >= min_y))
                } else if let Some(st) = rule.query_filter.strip_prefix("status:") {
                    item.status.eq_ignore_ascii_case(st)
                } else if let Some(q) = rule.query_filter.strip_prefix("quality:") {
                    let ql = q.to_ascii_lowercase();
                    item.quality_profile.to_ascii_lowercase().contains(&ql)
                        || files.iter().any(|f| {
                            f.catalog_item_id == item.id
                                && (f.quality_label.to_ascii_lowercase().contains(&ql)
                                    || (ql == "uhd" && f.quality_label.contains("2160")))
                        })
                } else {
                    item.title
                        .to_ascii_lowercase()
                        .contains(&rule.query_filter.to_ascii_lowercase())
                };
                if matches {
                    matched_ids.push(item.id.clone());
                    matched_titles.push(item.title.clone());
                }
            }
            out.push(MaterializedCollection {
                id: rule.id,
                name: rule.name,
                media_kind: rule.media_kind,
                overlay_label: rule.overlay_label,
                matched_item_ids: matched_ids,
                matched_titles,
            });
        }

        if !cfg.dry_run {
            if let Ok(val) = serde_json::to_value(&out) {
                let _ = self.db.set_kv("kometa_collections", &val).await;
            }
        }
        Ok(out)
    }

    /// Backwards-compatible legacy Plex sync entrypoint preserved for existing callers & tests.
    pub async fn sync_collections_to_plex(
        &self,
        plex_url: &str,
        plex_token: &str,
        section_id: u32,
        dry_run: Option<bool>,
    ) -> Result<CollectionSyncReport> {
        let effective_dry_run = dry_run.unwrap_or_else(|| self.current_cfg().dry_run);
        let parsed = reqwest::Url::parse(plex_url.trim()).map_err(|e| {
            MonarrError::Config(format!(
                "invalid plex_url '{}': {e}",
                redact_url_secrets(plex_url.trim())
            ))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(MonarrError::Config(
                "plex_url must use http:// or https:// with a valid host".into(),
            ));
        }
        let base_url = plex_url.trim().trim_end_matches('/').to_string();
        let safe_plex_url = redact_url_secrets(&base_url);

        let collections = self.evaluate_collections(None).await?;
        let collections_evaluated = collections.len();

        if effective_dry_run {
            let entries = collections
                .into_iter()
                .map(|col| CollectionSyncEntry {
                    collection_id: col.id,
                    collection_name: col.name,
                    matched_titles: col.matched_titles,
                    matched_rating_keys: Vec::new(),
                    overlay_label: col.overlay_label,
                    synced: false,
                })
                .collect();
            return Ok(CollectionSyncReport {
                plex_url: safe_plex_url,
                section_id,
                dry_run: true,
                collections_evaluated,
                collections_synced: 0,
                items_tagged: 0,
                entries,
            });
        }

        if plex_token.trim().is_empty() {
            return Err(MonarrError::Config(
                "Plex X-Plex-Token must not be empty when syncing live".into(),
            ));
        }

        if let Ok(val) = serde_json::to_value(&collections) {
            let _ = self.db.set_kv("kometa_collections", &val).await;
        }

        let section_url = format!("{base_url}/library/sections/{section_id}/all");
        let plex_http = self.plex_http_client_for_url(&base_url);
        let resp = self
            .send_plex_http_with_retry(
                plex_http,
                "plex section fetch",
                &section_url,
                "plex authentication rejected",
                |c| {
                    c.get(&section_url)
                        .header("Accept", "application/json")
                        .header("X-Plex-Product", "Monarr")
                        .header("X-Plex-Token", plex_token)
                },
            )
            .await?;

        let payload: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("invalid plex section JSON: {e}")))?;

        let mut title_to_keys: HashMap<String, Vec<String>> = HashMap::new();
        if let Some(items) = payload
            .pointer("/MediaContainer/Metadata")
            .and_then(|v| v.as_array())
        {
            for item in items {
                let rating_key = item.get("ratingKey").and_then(|v| {
                    v.as_str()
                        .map(ToOwned::to_owned)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                });
                let title = item.get("title").and_then(|v| v.as_str());
                if let (Some(rk), Some(t)) = (rating_key, title) {
                    title_to_keys
                        .entry(t.trim().to_ascii_lowercase())
                        .or_default()
                        .push(rk);
                }
            }
        }

        let mut entries = Vec::with_capacity(collections.len());
        let mut collections_synced = 0usize;
        let mut items_tagged = 0usize;

        for col in collections {
            let plex_type = match col.media_kind {
                MediaKind::Tv => "2",
                _ => "1",
            };
            let mut matched_rating_keys = Vec::new();
            for title in &col.matched_titles {
                if let Some(keys) = title_to_keys.get(&title.trim().to_ascii_lowercase()) {
                    for rk in keys {
                        if !matched_rating_keys.contains(rk) {
                            matched_rating_keys.push(rk.clone());
                        }
                    }
                }
            }

            let mut col_synced = false;
            for rk in &matched_rating_keys {
                let _put_resp = self
                    .send_plex_http_with_retry(
                        plex_http,
                        "plex collection update",
                        &section_url,
                        "plex authentication rejected during collection sync",
                        |c| {
                            c.put(&section_url)
                                .header("Accept", "application/json")
                                .header("X-Plex-Product", "Monarr")
                                .header("X-Plex-Token", plex_token)
                                .query(&[
                                    ("type", plex_type),
                                    ("id", rk.as_str()),
                                    ("collection[0].tag.tag", col.name.as_str()),
                                    ("collection.locked", "1"),
                                ])
                        },
                    )
                    .await?;
                items_tagged += 1;
                col_synced = true;
            }
            if col_synced {
                collections_synced += 1;
            }
            entries.push(CollectionSyncEntry {
                collection_id: col.id,
                collection_name: col.name,
                matched_titles: col.matched_titles,
                matched_rating_keys,
                overlay_label: col.overlay_label,
                synced: col_synced,
            });
        }

        debug!(
            plex_url = %safe_plex_url,
            section_id,
            collections_synced,
            items_tagged,
            "kometa plex collection sync completed"
        );

        Ok(CollectionSyncReport {
            plex_url: safe_plex_url,
            section_id,
            dry_run: false,
            collections_evaluated,
            collections_synced,
            items_tagged,
            entries,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_rule_groups(
        &self,
        rule: &db::KometaRuleRow,
        target_kind: MediaKind,
        items: &[CatalogItem],
        ext_ids: &[ExternalIdRef],
        mediainfo_map: &HashMap<String, db::MediaInfoDetailsRecord>,
        tags_map: &HashMap<String, Vec<String>>,
        movie_cols: &[monarr_db::MovieCollectionRow],
        plex_by_cat: &HashMap<&str, &PlexItemRow>,
        now: DateTime<Utc>,
        missing_candidates: &mut Vec<connectors::ExternalMediaCandidate>,
    ) -> Result<Vec<rules::MaterializedDynamicGroup>> {
        let is_dynamic = matches!(
            rule.builder_type.as_str(),
            "dynamic_studio" | "dynamic_decade" | "dynamic_genre" | "tmdb_franchise"
        );
        if is_dynamic {
            return Ok(rules::materialize_dynamic_collections(
                rule, items, movie_cols,
            ));
        }

        let mut pres: rules::CollectionPresentationConfig =
            serde_json::from_value(rule.presentation_json.clone()).unwrap_or_default();
        if pres.sync_mode.is_empty() {
            pres.sync_mode = "sync".to_string();
        }

        let mut desired_items = Vec::new();
        if rule.builder_type == "smart_filter" {
            let expr_opt: Option<rules::SmartFilterExpr> = rule
                .builder_config_json
                .get("smart_filter")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            for item in items {
                if item.kind == MediaKind::ChannelFeed
                    && !rule.include_channel_feeds
                    && target_kind != MediaKind::ChannelFeed
                {
                    continue;
                }
                if item.kind != target_kind {
                    continue;
                }
                let ok = match expr_opt.as_ref() {
                    Some(expr) => {
                        let ctx = rules::FilterEvalContext {
                            item,
                            mediainfo: mediainfo_map.get(&item.id),
                            tags: tags_map.get(&item.id).map(Vec::as_slice).unwrap_or(&[]),
                            plex: plex_by_cat.get(item.id.as_str()).copied(),
                            now,
                        };
                        rules::evaluate_smart_filter(expr, &ctx)
                    }
                    None => true,
                };
                if ok {
                    desired_items.push(item.clone());
                }
            }
        } else if rule.builder_type == "import_list"
            && rule.builder_config_json.get("provider").is_none()
        {
            if let Some(lid) = rule
                .builder_config_json
                .get("list_id")
                .and_then(Value::as_str)
            {
                if let Some(ref prov) = self.metadata_provider {
                    let _ = prov.sync_import_list(lid).await;
                }
                let list_items = db::load_import_list_items(&self.db, lid).await?;
                let ext_cands: Vec<connectors::ExternalMediaCandidate> = list_items
                    .into_iter()
                    .map(|li| connectors::ExternalMediaCandidate {
                        scheme: li.scheme,
                        external_id: li.external_id,
                        kind: MediaKind::parse(&li.kind).unwrap_or(target_kind),
                        title: li.title,
                        year: li.year,
                        rank: li.rank.unwrap_or(0).max(0) as usize,
                    })
                    .collect();
                Self::match_external_candidates_to_catalog(
                    &ext_cands,
                    target_kind,
                    rule.include_channel_feeds,
                    items,
                    ext_ids,
                    &pres,
                    &mut desired_items,
                    missing_candidates,
                );
            }
        } else if Self::is_external_list_builder(rule) {
            let ext_cands = self
                .fetch_external_builder_candidates(rule, target_kind)
                .await?;
            Self::match_external_candidates_to_catalog(
                &ext_cands,
                target_kind,
                rule.include_channel_feeds,
                items,
                ext_ids,
                &pres,
                &mut desired_items,
                missing_candidates,
            );
        } else if matches!(
            rule.builder_type.as_str(),
            "tmdb_chart" | "tmdb_discover" | "tmdb_list"
        ) {
            if let Some(ref prov) = self.metadata_provider {
                let tmdb_ids: Vec<u64> = match rule.builder_type.as_str() {
                    "tmdb_chart" => {
                        let chart = rule
                            .builder_config_json
                            .get("chart")
                            .and_then(Value::as_str)
                            .unwrap_or("popular");
                        prov.tmdb_chart(target_kind, chart, 2).await?
                    }
                    "tmdb_discover" => {
                        let params = rule
                            .builder_config_json
                            .get("params")
                            .unwrap_or(&rule.builder_config_json);
                        prov.tmdb_discover(target_kind, params, 2).await?
                    }
                    "tmdb_list" => {
                        let lid = rule
                            .builder_config_json
                            .get("list_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        prov.tmdb_list(lid)
                            .await?
                            .2
                            .into_iter()
                            .map(|(_, id)| id)
                            .collect()
                    }
                    _ => Vec::new(),
                };
                let ext_cands: Vec<connectors::ExternalMediaCandidate> = tmdb_ids
                    .into_iter()
                    .enumerate()
                    .map(|(idx, tid)| connectors::ExternalMediaCandidate {
                        scheme: "tmdb".to_string(),
                        external_id: tid.to_string(),
                        kind: target_kind,
                        title: String::new(),
                        year: None,
                        rank: idx + 1,
                    })
                    .collect();
                Self::match_external_candidates_to_catalog(
                    &ext_cands,
                    target_kind,
                    rule.include_channel_feeds,
                    items,
                    ext_ids,
                    &pres,
                    &mut desired_items,
                    missing_candidates,
                );
            } else {
                let ext_cfg = self.effective_external_builder_config(rule);
                if ext_cfg
                    .tmdb_api_key
                    .as_deref()
                    .is_some_and(|k| !k.trim().is_empty())
                {
                    let client =
                        connectors::ExternalBuilderClient::new(self.http_pool.clone(), ext_cfg);
                    let ext_cands = match rule.builder_type.as_str() {
                        "tmdb_chart" => {
                            let chart = rule
                                .builder_config_json
                                .get("chart")
                                .and_then(Value::as_str)
                                .unwrap_or("popular");
                            client.fetch_tmdb_chart(target_kind, chart, 2).await?
                        }
                        "tmdb_list" => {
                            let lid = rule
                                .builder_config_json
                                .get("list_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            client.fetch_tmdb_list(lid).await?
                        }
                        _ => Vec::new(),
                    };
                    Self::match_external_candidates_to_catalog(
                        &ext_cands,
                        target_kind,
                        rule.include_channel_feeds,
                        items,
                        ext_ids,
                        &pres,
                        &mut desired_items,
                        missing_candidates,
                    );
                }
            }
        }

        Ok(vec![rules::MaterializedDynamicGroup {
            collection_name: rule.name.clone(),
            items: desired_items,
            presentation: pres,
        }])
    }

    /// Local-only dry-run rule evaluation when Plex is not configured (HTTP 200 preview).
    pub async fn dry_run_local_preview(
        &self,
        rule_ids: Option<&[String]>,
    ) -> Result<sync::KometaSyncReport> {
        let all_rules = db::list_kometa_rules(&self.db, Some("collection"), true).await?;
        let rules: Vec<db::KometaRuleRow> = match rule_ids {
            Some(ids) if !ids.is_empty() => all_rules
                .into_iter()
                .filter(|r| ids.contains(&r.id))
                .collect(),
            _ => all_rules,
        };
        let items = self.db.list_catalog_items(None).await?;
        let plex_items = self.db.list_plex_items(None).await?;
        let ext_ids = self.db.list_all_external_ids().await?;
        let mediainfo_map = db::load_item_mediainfo_map(&self.db).await?;
        let tags_map = db::load_catalog_tags_map(&self.db).await?;
        let movie_cols = self.db.list_movie_collections().await?;
        let plex_by_cat: HashMap<&str, &PlexItemRow> = plex_items
            .iter()
            .filter_map(|p| p.catalog_item_id.as_deref().map(|cid| (cid, p)))
            .collect();

        let mut report = sync::KometaSyncReport {
            dry_run: true,
            ..Default::default()
        };
        let now = Utc::now();

        for rule in &rules {
            let target_kind = MediaKind::parse(&rule.media_kind).unwrap_or(MediaKind::Movie);
            let groups = self
                .resolve_rule_groups(
                    rule,
                    target_kind,
                    &items,
                    &ext_ids,
                    &mediainfo_map,
                    &tags_map,
                    &movie_cols,
                    &plex_by_cat,
                    now,
                    &mut report.missing_candidates,
                )
                .await?;
            let section_label = rule
                .plex_section_keys
                .first()
                .cloned()
                .unwrap_or_else(|| "unconfigured".to_string());
            for group in groups {
                let min_items = group.presentation.minimum_items.max(1);
                let to_add: Vec<String> = if group.items.len() >= min_items {
                    group.items.iter().map(|it| it.id.clone()).collect()
                } else {
                    Vec::new()
                };
                let unmatched_in_plex: Vec<String> =
                    group.items.iter().map(|it| it.id.clone()).collect();
                report.collections_evaluated += 1;
                report.items_added += to_add.len();
                report.diffs.push(sync::CollectionDiffEntry {
                    rule_id: rule.id.clone(),
                    collection_name: group.collection_name,
                    plex_section_key: section_label.clone(),
                    plex_collection_rating_key: None,
                    to_add,
                    to_remove: Vec::new(),
                    unchanged: Vec::new(),
                    unmatched_in_plex,
                    created: false,
                    deleted: false,
                    dry_run: true,
                });
            }
        }
        Ok(report)
    }

    /// Full declarative Kometa rule reconciler over `0027` (`kometa_rules`,
    /// `kometa_collection_members`), `plex_items` GUID matching, dynamic builders,
    /// and non-destructive `PlexCollectionTransport`.
    pub async fn reconcile_rules_with_plex(
        &self,
        transport: &dyn sync::PlexCollectionTransport,
        rule_ids: Option<&[String]>,
        section_filter: Option<&str>,
        dry_run: Option<bool>,
        force_during_streams: bool,
    ) -> Result<sync::KometaSyncReport> {
        let cfg = self.current_cfg();
        let effective_dry_run = dry_run.unwrap_or(cfg.dry_run);

        if !effective_dry_run && !force_during_streams {
            if let Some(reason) = transport.should_defer_maintenance() {
                return Err(MonarrError::Policy(format!(
                    "plex maintenance deferred during active playback: {reason}"
                )));
            }
        }

        let all_rules = db::list_kometa_rules(&self.db, Some("collection"), true).await?;
        let rules: Vec<db::KometaRuleRow> = match rule_ids {
            Some(ids) if !ids.is_empty() => all_rules
                .into_iter()
                .filter(|r| ids.contains(&r.id))
                .collect(),
            _ => all_rules,
        };

        let items = self.db.list_catalog_items(None).await?;
        let plex_items = self.db.list_plex_items(section_filter).await?;
        let ext_ids = self.db.list_all_external_ids().await?;
        let mediainfo_map = db::load_item_mediainfo_map(&self.db).await?;
        let tags_map = db::load_catalog_tags_map(&self.db).await?;
        let movie_cols = self.db.list_movie_collections().await?;
        let sections =
            sync::retry_transient_transport("list_sections", Duration::from_secs(15), || {
                transport.list_sections()
            })
            .await?;

        let plex_by_cat: HashMap<&str, &PlexItemRow> = plex_items
            .iter()
            .filter_map(|p| p.catalog_item_id.as_deref().map(|cid| (cid, p)))
            .collect();

        let mut report = sync::KometaSyncReport {
            dry_run: effective_dry_run,
            ..Default::default()
        };
        let now = Utc::now();

        for rule in &rules {
            let target_kind = MediaKind::parse(&rule.media_kind).unwrap_or(MediaKind::Movie);
            let matched_map = sync::match_catalog_items_to_plex(
                &items,
                &plex_items,
                &ext_ids,
                target_kind,
                rule.include_channel_feeds,
            );

            let groups = self
                .resolve_rule_groups(
                    rule,
                    target_kind,
                    &items,
                    &ext_ids,
                    &mediainfo_map,
                    &tags_map,
                    &movie_cols,
                    &plex_by_cat,
                    now,
                    &mut report.missing_candidates,
                )
                .await?;

            let target_sec_type = if target_kind == MediaKind::Tv {
                "show"
            } else {
                "movie"
            };
            let target_sections: Vec<&sync::TransportSectionInfo> = sections
                .iter()
                .filter(|s| s.section_type == target_sec_type)
                .filter(|s| {
                    section_filter.is_none_or(|sf| sf == s.key)
                        && (rule.plex_section_keys.is_empty()
                            || rule.plex_section_keys.contains(&s.key))
                })
                .collect();

            for group in groups {
                for sec in &target_sections {
                    let mut desired_matches = Vec::new();
                    let mut unmatched = Vec::new();
                    for item in &group.items {
                        if let Some(m) = matched_map.get(&item.id) {
                            if m.section_key == sec.key {
                                desired_matches.push(m.clone());
                            }
                        } else {
                            unmatched.push(item.id.clone());
                        }
                    }
                    let plex_type = if target_sec_type == "show" { 2 } else { 1 };
                    let diff = sync::reconcile_collection_with_plex(
                        &self.db,
                        transport,
                        rule,
                        &group.collection_name,
                        &sec.key,
                        plex_type,
                        &desired_matches,
                        &unmatched,
                        &group.presentation,
                        effective_dry_run,
                    )
                    .await?;
                    report.collections_evaluated += 1;
                    if !effective_dry_run
                        && (!diff.to_add.is_empty()
                            || !diff.to_remove.is_empty()
                            || diff.created
                            || diff.deleted)
                    {
                        report.collections_synced += 1;
                        report.items_added += diff.to_add.len();
                        report.items_removed += diff.to_remove.len();
                    }
                    report.diffs.push(diff);
                }
            }
        }

        if !report.missing_candidates.is_empty() {
            if let Some(ref adder) = self.missing_adder {
                let movies: Vec<_> = report
                    .missing_candidates
                    .iter()
                    .filter(|c| c.kind == MediaKind::Movie)
                    .cloned()
                    .collect();
                if !movies.is_empty() {
                    let _ = adder
                        .add_missing_candidates(MediaKind::Movie, &movies, effective_dry_run)
                        .await;
                }
                let shows: Vec<_> = report
                    .missing_candidates
                    .iter()
                    .filter(|c| c.kind == MediaKind::Tv)
                    .cloned()
                    .collect();
                if !shows.is_empty() {
                    let _ = adder
                        .add_missing_candidates(MediaKind::Tv, &shows, effective_dry_run)
                        .await;
                }
            }
        }

        if let Some(ref ev) = self.events {
            ev.publish(MonarrEvent::PostProcessCompleted {
                module: ModuleId::Collections,
                catalog_item_id: String::new(),
                media_file_id: String::new(),
                dry_run: effective_dry_run,
                summary: format!(
                    "Kometa reconciled {} collection(s): {} synced (+{}, -{})",
                    report.collections_evaluated,
                    report.collections_synced,
                    report.items_added,
                    report.items_removed
                ),
                at: Utc::now(),
            });
        }

        Ok(report)
    }

    /// Stage 3 job dispatcher hook compatible with `PostProcessWorker`.
    pub async fn handle_postprocess_job(
        &self,
        job_kind: &str,
        detail: &Value,
        dry_run: bool,
        transport: Option<&dyn sync::PlexCollectionTransport>,
    ) -> Result<Value> {
        let Some(tx) = transport else {
            return Err(MonarrError::Config(
                "Plex transport is required to execute Kometa postprocess job".into(),
            ));
        };
        match job_kind {
            "kometa_collection_sync" => {
                let sec = detail.get("section_key").and_then(Value::as_str);
                let force = detail
                    .get("force_during_streams")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let rep = self
                    .reconcile_rules_with_plex(tx, None, sec, Some(dry_run), force)
                    .await?;
                serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
            }
            "kometa_overlay_render" => {
                let rk = detail
                    .get("rating_key")
                    .and_then(Value::as_str)
                    .ok_or_else(|| MonarrError::Parse("missing rating_key".into()))?;
                let pitem = self
                    .db
                    .get_plex_item_by_rating_key(rk)
                    .await?
                    .ok_or_else(|| MonarrError::NotFound(format!("plex item '{rk}' not found")))?;
                let cid = pitem
                    .catalog_item_id
                    .as_deref()
                    .ok_or_else(|| MonarrError::NotFound("unlinked plex item".into()))?;
                let cat_item = self
                    .db
                    .list_catalog_items(None)
                    .await?
                    .into_iter()
                    .find(|i| i.id == cid)
                    .ok_or_else(|| {
                        MonarrError::NotFound(format!("catalog item '{cid}' not found"))
                    })?;
                if cat_item.kind == MediaKind::ChannelFeed {
                    return Ok(json!({ "skipped": true, "reason": "channel_feed_excluded" }));
                }
                let mi_map = db::load_item_mediainfo_map(&self.db).await?;
                let style = overlays::OverlayStyleConfig::default();
                let res = self
                    .compositor
                    .apply_overlay_for_item(
                        &self.db,
                        tx,
                        &pitem,
                        &cat_item,
                        mi_map.get(cid),
                        &style,
                        dry_run,
                    )
                    .await?;
                serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
            }
            "kometa_overlay_reset" => {
                let rk = detail.get("rating_key").and_then(Value::as_str);
                let mut reverted = 0usize;
                if let Some(rating_key) = rk {
                    if self
                        .compositor
                        .revert_overlay_for_item(&self.db, tx, rating_key, dry_run)
                        .await?
                    {
                        reverted = 1;
                    }
                } else {
                    for st in db::list_kometa_overlay_states(&self.db, None).await? {
                        if st.applied_hash.is_some()
                            && self
                                .compositor
                                .revert_overlay_for_item(
                                    &self.db,
                                    tx,
                                    &st.plex_item_rating_key,
                                    dry_run,
                                )
                                .await?
                        {
                            reverted += 1;
                        }
                    }
                }
                Ok(json!({ "reverted": reverted, "dry_run": dry_run }))
            }
            other => Err(MonarrError::Parse(format!(
                "unsupported Kometa job_kind '{other}'"
            ))),
        }
    }
}

#[async_trait]
impl PostImportProcessor for CollectionsEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Collections)
            .expect("kometa metadata registered")
    }

    fn check_inode_safety(&self, _safety: &SafetyVerdict) -> Result<()> {
        Ok(())
    }

    async fn plan_action(
        &self,
        item: &CatalogItem,
        _file_path: &Path,
        _safety: &SafetyVerdict,
        dry_run: bool,
    ) -> Result<serde_json::Value> {
        let cols = self.evaluate_collections(None).await?;
        let matched: Vec<_> = cols
            .into_iter()
            .filter(|c| c.matched_item_ids.contains(&item.id))
            .map(|c| c.name)
            .collect();
        Ok(serde_json::json!({
            "module": "kometa",
            "catalog_item_id": item.id,
            "matched_collections": matched,
            "apply_overlays": self.current_cfg().apply_overlays,
            "dry_run": dry_run,
        }))
    }
}

#[async_trait]
impl Module for CollectionsEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Collections
    }

    fn display_name(&self) -> &'static str {
        "Smart Collections & Overlays (Kometa)"
    }

    fn description(&self) -> &'static str {
        "Declarative collection builder & overlay planner over shared CatalogItem and MediaFile state"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            apply_overlays = self.current_cfg().apply_overlays,
            schedule = %self.current_cfg().schedule_cron,
            "kometa collections module active"
        );
        let Some(ref bus) = self.events else {
            cancel.cancelled().await;
            return Ok(());
        };
        let mut rx = bus.subscribe();
        let mut minute_tick = tokio::time::interval(Duration::from_secs(60));
        let mut pending_items: HashSet<String> = HashSet::new();
        let mut last_event_at: Option<Instant> = None;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                recv = rx.recv() => {
                    match recv {
                        Ok(MonarrEvent::FileImported { catalog_item_id, .. })
                        | Ok(MonarrEvent::MediaProbed { catalog_item_id, .. }) => {
                            if pending_items.len() < 512 {
                                pending_items.insert(catalog_item_id);
                            }
                            last_event_at = Some(Instant::now());
                        }
                        Ok(MonarrEvent::PlexLibrarySynced { .. }) => {
                            if self.current_cfg().sync_on_plex_library_sync {
                                last_event_at = Some(Instant::now());
                            }
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = minute_tick.tick() => {
                    let cfg = self.current_cfg();
                    if let Some(ts) = last_event_at {
                        if ts.elapsed() >= Duration::from_secs(cfg.debounce_import_secs) {
                            let drained_ids: Vec<String> = pending_items.drain().collect();
                            let count = drained_ids.len();
                            last_event_at = None;
                            debug!(debounced_items = count, "kometa debounce window elapsed");
                            if let Err(e) = self
                                .enqueue_postprocess_sync_jobs(
                                    cfg.dry_run,
                                    "debounce_import",
                                    cfg.apply_overlays,
                                    &drained_ids,
                                )
                                .await
                            {
                                warn!(error = %e, "kometa debounce postprocess job enqueue failed");
                            }
                            if self.wakeup_notify.read().ok().and_then(|g| g.clone()).is_none() {
                                if let Err(e) = self.evaluate_collections(None).await {
                                    warn!(error = %e, "kometa debounce collection evaluation failed");
                                }
                            }
                        }
                    }
                    if let Ok(sched) = rules::KometaSchedule::parse(&cfg.schedule_cron) {
                        if sched.is_due_at(Utc::now()) {
                            if let Err(e) = self
                                .enqueue_postprocess_sync_jobs(
                                    cfg.dry_run,
                                    "cron_schedule",
                                    cfg.apply_overlays,
                                    &[],
                                )
                                .await
                            {
                                warn!(error = %e, "kometa scheduled postprocess job enqueue failed");
                            }
                            if let Err(e) = self.evaluate_collections(None).await {
                                warn!(error = %e, "kometa scheduled collection evaluation failed");
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl CollectionsEngine {
    fn is_external_list_builder(rule: &db::KometaRuleRow) -> bool {
        let prov = rule
            .builder_config_json
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(rule.builder_type.as_str());
        matches!(
            prov,
            "trakt_trending"
                | "trakt_popular"
                | "trakt_watched"
                | "trakt_list"
                | "trakt_userlist"
                | "trakt_watchlist"
                | "trakt"
                | "imdb_list"
                | "imdb_chart"
                | "imdb_search"
                | "imdb"
                | "mdblist_list"
                | "mdblist"
                | "tautulli_popular"
                | "tautulli_watched"
                | "tautulli"
        )
    }

    fn effective_external_builder_config(
        &self,
        rule: &db::KometaRuleRow,
    ) -> connectors::ExternalBuilderConfig {
        let mut cfg = self.current_external_builder_config();
        let bc = &rule.builder_config_json;
        let pick = |key: &str| {
            bc.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        };
        if let Some(v) = pick("tmdb_api_key") {
            cfg.tmdb_api_key = Some(v);
        }
        if let Some(v) = pick("tmdb_base_url") {
            cfg.tmdb_base_url = Some(v);
        }
        if let Some(v) = pick("trakt_client_id") {
            cfg.trakt_client_id = Some(v);
        }
        if let Some(v) = pick("trakt_base_url") {
            cfg.trakt_base_url = Some(v);
        }
        if let Some(v) = pick("mdblist_api_key") {
            cfg.mdblist_api_key = Some(v);
        }
        if let Some(v) = pick("mdblist_base_url") {
            cfg.mdblist_base_url = Some(v);
        }
        if let Some(v) = pick("imdb_base_url") {
            cfg.imdb_base_url = Some(v);
        }
        if let Some(v) = pick("tautulli_url") {
            cfg.tautulli_url = Some(v);
        }
        if let Some(v) = pick("tautulli_api_key") {
            cfg.tautulli_api_key = Some(v);
        }
        if let Some(allow) = bc.get("allow_private_urls").and_then(Value::as_bool) {
            cfg.allow_private_urls = allow;
        }
        cfg
    }

    async fn fetch_external_builder_candidates(
        &self,
        rule: &db::KometaRuleRow,
        target_kind: MediaKind,
    ) -> Result<Vec<connectors::ExternalMediaCandidate>> {
        let provider = rule
            .builder_config_json
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(rule.builder_type.as_str());
        let ext_cfg = self.effective_external_builder_config(rule);
        let client = connectors::ExternalBuilderClient::new(self.http_pool.clone(), ext_cfg);
        let spec_val = rule
            .builder_config_json
            .get("spec")
            .unwrap_or(&rule.builder_config_json);
        let limit = spec_val
            .as_u64()
            .or_else(|| {
                rule.builder_config_json
                    .get("limit")
                    .and_then(Value::as_u64)
            })
            .map(|n| n as usize)
            .unwrap_or(40);
        let spec_str = spec_val
            .as_str()
            .or_else(|| {
                rule.builder_config_json
                    .get("list_id")
                    .and_then(Value::as_str)
            })
            .unwrap_or("");

        match provider {
            "trakt_trending" => {
                client
                    .fetch_trakt_chart(target_kind, "trending", limit)
                    .await
            }
            "trakt_popular" => {
                client
                    .fetch_trakt_chart(target_kind, "popular", limit)
                    .await
            }
            "trakt_watched" => {
                client
                    .fetch_trakt_chart(target_kind, "watched", limit)
                    .await
            }
            "trakt" => {
                let chart = rule
                    .builder_config_json
                    .get("chart")
                    .and_then(Value::as_str)
                    .unwrap_or("trending");
                client.fetch_trakt_chart(target_kind, chart, limit).await
            }
            "trakt_list" | "trakt_userlist" | "trakt_watchlist" => {
                let (user, slug) = if let Some(obj) = spec_val.as_object() {
                    (
                        obj.get("user")
                            .or_else(|| obj.get("username"))
                            .and_then(Value::as_str)
                            .unwrap_or("me"),
                        obj.get("list")
                            .or_else(|| obj.get("slug"))
                            .and_then(Value::as_str),
                    )
                } else if let Some((u, s)) = spec_str.split_once('/') {
                    (u.trim(), Some(s.trim()))
                } else {
                    (
                        spec_str.trim(),
                        if provider == "trakt_watchlist" {
                            None
                        } else {
                            rule.builder_config_json.get("slug").and_then(Value::as_str)
                        },
                    )
                };
                client.fetch_trakt_user_list(user, slug, target_kind).await
            }
            "imdb_list" | "imdb_chart" | "imdb_search" | "imdb" => {
                let chart_or_id = if spec_str.is_empty() {
                    if target_kind == MediaKind::Tv {
                        "top_shows"
                    } else {
                        "top_250"
                    }
                } else {
                    spec_str
                };
                client
                    .fetch_imdb_chart_or_list(chart_or_id, target_kind)
                    .await
            }
            "mdblist_list" | "mdblist" => client.fetch_mdblist(spec_str).await,
            "tautulli_popular" | "tautulli_watched" | "tautulli" => {
                let days = spec_val
                    .get("list_days")
                    .or_else(|| rule.builder_config_json.get("days"))
                    .and_then(Value::as_u64)
                    .map(|d| d as u32)
                    .unwrap_or(30);
                let count = spec_val
                    .get("list_size")
                    .or_else(|| rule.builder_config_json.get("limit"))
                    .and_then(Value::as_u64)
                    .map(|c| c as usize)
                    .unwrap_or(limit);
                client
                    .fetch_tautulli_most_watched(Some(&self.db), target_kind, days, count)
                    .await
            }
            _ => Ok(Vec::new()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn match_external_candidates_to_catalog(
        candidates: &[connectors::ExternalMediaCandidate],
        target_kind: MediaKind,
        include_channel_feeds: bool,
        items: &[CatalogItem],
        ext_ids: &[monarr_core::ExternalIdRef],
        pres: &rules::CollectionPresentationConfig,
        desired_items: &mut Vec<CatalogItem>,
        missing_candidates: &mut Vec<connectors::ExternalMediaCandidate>,
    ) {
        let mut ext_to_cat: HashMap<(String, String), &CatalogItem> = HashMap::new();
        let mut by_id: HashMap<&str, &CatalogItem> = HashMap::new();
        for it in items {
            if it.kind == MediaKind::ChannelFeed && !include_channel_feeds {
                continue;
            }
            by_id.insert(it.id.as_str(), it);
            if it.kind != target_kind {
                continue;
            }
            if let Some(tid) = it.metadata_json.get("tmdb_id").and_then(Value::as_u64) {
                ext_to_cat.insert(("tmdb".into(), tid.to_string()), it);
            }
            if let Some(iid) = it.metadata_json.get("imdb_id").and_then(Value::as_str) {
                ext_to_cat.insert(("imdb".into(), iid.to_ascii_lowercase()), it);
            }
            if let Some(tvdb) = it.metadata_json.get("tvdb_id").and_then(Value::as_u64) {
                ext_to_cat.insert(("tvdb".into(), tvdb.to_string()), it);
            }
        }
        for er in ext_ids {
            if let Some(&it) = by_id.get(er.catalog_item_id.as_str()) {
                if it.kind != target_kind {
                    continue;
                }
                let sch = match er.scheme {
                    ExternalIdScheme::Imdb => "imdb",
                    ExternalIdScheme::Tmdb => "tmdb",
                    ExternalIdScheme::Tvdb => "tvdb",
                    _ => continue,
                };
                ext_to_cat.insert((sch.to_string(), er.value.to_ascii_lowercase()), it);
            }
        }

        let mut seen_ids: HashSet<String> = desired_items.iter().map(|i| i.id.clone()).collect();
        for cand in candidates {
            let key = (
                cand.scheme.to_ascii_lowercase(),
                cand.external_id.to_ascii_lowercase(),
            );
            let matched = if cand.scheme.eq_ignore_ascii_case("catalog") {
                by_id.get(cand.external_id.as_str()).copied()
            } else {
                ext_to_cat.get(&key).copied().or_else(|| {
                    (!cand.title.is_empty()).then(|| {
                        items.iter().find(|it| {
                            it.kind == target_kind
                                && it.title.eq_ignore_ascii_case(cand.title.trim())
                                && (cand.year.is_none() || it.year == cand.year)
                        })
                    })?
                })
            };
            if let Some(it) = matched {
                if seen_ids.insert(it.id.clone()) {
                    desired_items.push(it.clone());
                }
            } else if pres.radarr_add_missing || pres.sonarr_add_missing {
                missing_candidates.push(cand.clone());
            }
        }
    }

    async fn enqueue_postprocess_sync_jobs(
        &self,
        dry_run: bool,
        trigger: &str,
        overlays_enabled: bool,
        item_ids: &[String],
    ) -> Result<()> {
        let now = Utc::now();
        let status = if dry_run { "planned" } else { "queued" }.to_string();
        let mut jobs = vec![monarr_db::PostprocessJobV2Row {
            id: "kometa:collection_sync".to_string(),
            module_id: "collections".to_string(),
            catalog_item_id: None,
            media_file_id: None,
            job_kind: "kometa_collection_sync".to_string(),
            status: status.clone(),
            priority: 40,
            attempts: 0,
            max_attempts: 3,
            next_run_at: now,
            started_at: None,
            finished_at: None,
            lease_owner: None,
            lease_expires_at: None,
            last_error: None,
            inode_lock_checked: true,
            dry_run,
            detail_json: json!({
                "trigger": trigger,
                "catalog_item_ids": item_ids,
            }),
            result_json: json!({}),
            created_at: now,
            updated_at: now,
        }];
        if overlays_enabled {
            jobs.push(monarr_db::PostprocessJobV2Row {
                id: "kometa:overlay_render".to_string(),
                module_id: "collections".to_string(),
                catalog_item_id: None,
                media_file_id: None,
                job_kind: "kometa_overlay_render".to_string(),
                status,
                priority: 30,
                attempts: 0,
                max_attempts: 3,
                next_run_at: now,
                started_at: None,
                finished_at: None,
                lease_owner: None,
                lease_expires_at: None,
                last_error: None,
                inode_lock_checked: true,
                dry_run,
                detail_json: json!({
                    "trigger": trigger,
                    "catalog_item_ids": item_ids,
                }),
                result_json: json!({}),
                created_at: now,
                updated_at: now,
            });
        }
        self.db.insert_postprocess_jobs_v2_batch(&jobs).await?;
        if !dry_run {
            self.notify_wakeup();
        }
        Ok(())
    }
}

// ============================================================================
// Comprehensive Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::connectors::*;
    use super::db::*;
    use super::overlays::*;
    use super::rules::*;
    use super::sync::*;
    use super::*;
    use image::{ImageBuffer, Rgb};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

    fn make_item(
        id: &str,
        kind: MediaKind,
        title: &str,
        year: Option<u16>,
        meta: Value,
    ) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind,
            title: title.into(),
            year,
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from(format!("/library/{id}")),
            status: "available".into(),
            metadata_json: meta,
            created_at: now,
            updated_at: now,
        }
    }

    fn make_plex_item(
        rk: &str,
        sec: &str,
        item_type: &str,
        title: &str,
        cat_id: Option<&str>,
        guids: Vec<String>,
        thumb: Option<&str>,
    ) -> PlexItemRow {
        PlexItemRow {
            rating_key: rk.into(),
            section_key: sec.into(),
            item_type: item_type.into(),
            parent_rating_key: None,
            title: title.into(),
            year: None,
            catalog_item_id: cat_id.map(ToOwned::to_owned),
            catalog_node_id: None,
            match_confidence: None,
            file_path: None,
            guids,
            thumb_path: thumb.map(ToOwned::to_owned),
            art_path: None,
            view_count: 0,
            last_viewed_at: None,
            added_at: Some(Utc::now()),
            updated_at: Utc::now(),
        }
    }

    fn make_test_png(w: u32, h: u32) -> Vec<u8> {
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_fn(w, h, |x, y| Rgb([(x % 250) as u8, (y % 250) as u8, 120]));
        let mut bytes = Vec::new();
        img.write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
        bytes
    }

    #[tokio::test]
    async fn db_0027_crud_roundtrip_cascade_and_watch_telemetry() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_0027.db")).unwrap();
        let now = Utc::now();

        let rule = KometaRuleRow {
            id: "rule-a24".into(),
            name: "A24 Studio".into(),
            rule_kind: "collection".into(),
            media_kind: "movie".into(),
            enabled: true,
            priority: 80,
            plex_section_keys: vec!["1".into()],
            include_channel_feeds: false,
            builder_type: "dynamic_studio".into(),
            builder_config_json: json!({ "dynamic_type": "studio", "include": ["A24"] }),
            presentation_json: json!({ "sync_mode": "sync", "collection_mode": 1 }),
            overlay_style_json: json!({}),
            schedule_cron: Some("0 4 * * *".into()),
            source_yaml_hash: Some("deadbeef".into()),
            created_at: now,
            updated_at: now,
        };
        upsert_kometa_rule(&db, &rule).await.unwrap();
        let fetched = get_kometa_rule(&db, "rule-a24").await.unwrap().unwrap();
        assert_eq!(fetched.name, "A24 Studio");
        assert_eq!(fetched.plex_section_keys, vec!["1".to_string()]);

        let list = list_kometa_rules(&db, Some("collection"), true)
            .await
            .unwrap();
        assert_eq!(list.len(), 1);

        let members = vec![KometaCollectionMemberRow {
            rule_id: "rule-a24".into(),
            collection_name: "A24".into(),
            plex_section_key: "1".into(),
            plex_collection_rating_key: Some("col-1".into()),
            plex_item_rating_key: "rk-1".into(),
            catalog_item_id: Some("cat-1".into()),
            match_source: "exact_guid".into(),
            synced_at: now,
        }];
        replace_kometa_collection_members_batch(&db, "rule-a24", "A24", "1", &members)
            .await
            .unwrap();
        assert_eq!(
            list_kometa_collection_members(&db, "rule-a24", Some("A24"))
                .await
                .unwrap()
                .len(),
            1
        );

        // Cascade delete on kometa_rules removes kometa_collection_members automatically.
        assert!(delete_kometa_rule(&db, "rule-a24").await.unwrap());
        assert!(list_kometa_collection_members(&db, "rule-a24", None)
            .await
            .unwrap()
            .is_empty());

        // Overlay state upsert + clear_applied
        upsert_kometa_overlay_state(
            &db,
            &KometaOverlayStateRow {
                plex_item_rating_key: "rk-99".into(),
                plex_section_key: "1".into(),
                catalog_item_id: Some("cat-99".into()),
                original_rel_path: "rk-99.jpg".into(),
                original_sha256: "abc123".into(),
                original_plex_thumb_path: Some("/library/metadata/99/thumb/1".into()),
                applied_hash: Some("hash-1".into()),
                applied_badges: vec!["4K".into(), "ATMOS".into()],
                applied_plex_thumb_path: Some("/library/metadata/99/thumb/2".into()),
                applied_at: Some(now),
                last_error: None,
                updated_at: now,
            },
        )
        .await
        .unwrap();
        let st = get_kometa_overlay_state(&db, "rk-99")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            st.applied_badges,
            vec!["4K".to_string(), "ATMOS".to_string()]
        );
        clear_kometa_overlay_applied(&db, "rk-99").await.unwrap();
        let cleared = get_kometa_overlay_state(&db, "rk-99")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cleared.applied_hash, None);
        assert!(cleared.applied_badges.is_empty());
        assert_eq!(cleared.original_sha256, "abc123");

        // Local watch stats telemetry query
        let item = make_item(
            "cat-w1",
            MediaKind::Movie,
            "Everything Everywhere",
            Some(2022),
            json!({}),
        );
        db.upsert_catalog_item(&item).await.unwrap();
        db.insert_watch_event(&monarr_core::WatchTelemetryEvent {
            id: "we-1".into(),
            catalog_item_id: "cat-w1".into(),
            media_file_id: "mf-1".into(),
            profile_name: "Alice".into(),
            position_secs: 100.0,
            duration_secs: 100.0,
            completed: true,
            watched_at: now,
        })
        .await
        .unwrap();
        let stats = load_local_watch_stats(&db, Some(30), 10).await.unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].catalog_item_id, "cat-w1");
        assert_eq!(stats[0].watch_count, 1);
    }

    #[test]
    fn yaml_parser_handles_full_kometa_directives_and_guards_bombs_and_ssrf() {
        let yaml = r#"
libraries:
  Movies:
    operations:
      mass_critic_rating_update: tmdb
      mass_genre_update: tmdb
      split_duplicates: true
collections:
  "4K HDR Showcase":
    smart_filter:
      all:
        resolution: 4k
        hdr: dv
        tmdb_rating.gte: 7.5
    sort_title: "!01_4K_HDR"
    collection_mode: hide_items
    collection_order: release
    schedule: daily
    sync_mode: sync
    minimum_items: 2
    label.sync:
      - Kometa
      - Showcase
    url_poster: https://image.tmdb.org/t/p/w500/poster.jpg
  "Trakt Trending Movies":
    trakt_trending: 25
    radarr_add_missing: true
    sync_mode: append
dynamic_collections:
  "Genres":
    type: genre
    data:
      min_count: 3
      exclude:
        - Documentary
    collection_mode: hide
playlists:
  "Weekend Marathon":
    playlist_type: video
    sync_mode: sync
    trakt_popular: 10
overlays:
  "4K Resolution":
    smart_filter:
      resolution: 4k
    overlay:
      name: 4K
      font_size: 40
metadata:
  "Dune (2021)":
    sort_title: "Dune 2"
    content_rating: "PG-13"
    label.sync:
      - SciFi-Top
"#;
        let parsed = parse_kometa_yaml(yaml).unwrap();
        assert_eq!(parsed.rules.len(), 4); // 2 collections + 1 dynamic + 1 overlay
        assert_eq!(parsed.dynamic_collections.len(), 1);
        assert_eq!(parsed.playlists.len(), 1);
        assert_eq!(parsed.library_operations.len(), 3);
        assert!(parsed.metadata_overrides.contains_key("Dune (2021)"));

        let col = parsed
            .rules
            .iter()
            .find(|r| r.name == "4K HDR Showcase")
            .unwrap();
        assert_eq!(col.builder_type, "smart_filter");
        assert_eq!(col.presentation_json["sort_title"], "!01_4K_HDR");
        assert_eq!(col.presentation_json["collection_mode"], 1);
        assert_eq!(col.presentation_json["collection_order"], 0);
        assert_eq!(col.presentation_json["sync_labels"], true);
        assert_eq!(col.schedule_cron.as_deref(), Some("daily"));

        let trakt_col = parsed
            .rules
            .iter()
            .find(|r| r.name == "Trakt Trending Movies")
            .unwrap();
        assert_eq!(trakt_col.presentation_json["radarr_add_missing"], true);
        assert_eq!(trakt_col.presentation_json["sync_mode"], "append");

        // Reject > 256 KiB YAML
        let huge = "a: 1\n".repeat(70_000);
        assert!(parse_kometa_yaml(&huge).is_err());

        // Reject SSRF url_poster
        let ssrf_yaml = r#"
collections:
  Evil:
    url_poster: http://169.254.169.254/latest/meta-data/
"#;
        assert!(parse_kometa_yaml(ssrf_yaml).is_err());

        // Reject excessive anchors/aliases
        let mut alias_bomb = String::from("a: &x 1\nb:\n");
        for i in 0..80 {
            alias_bomb.push_str(&format!("  k{i}: *x\n"));
        }
        assert!(parse_kometa_yaml(&alias_bomb).is_err());
    }

    #[test]
    fn smart_filter_and_dynamic_collections_exclude_channel_feed() {
        let now = Utc::now();
        let dune_2021 = make_item(
            "m-dune-21",
            MediaKind::Movie,
            "Dune",
            Some(2021),
            json!({
                "studios": ["Legendary Pictures"],
                "genres": ["Science Fiction"],
                "vote_average": 8.1,
                "vote_count": 9000
            }),
        );
        let kids_yt = make_item(
            "yt-kids",
            MediaKind::ChannelFeed,
            "SciShow Kids",
            Some(2021),
            json!({ "genres": ["Science Fiction"], "studios": ["Legendary Pictures"] }),
        );
        let mi = MediaInfoDetailsRecord {
            catalog_item_id: "m-dune-21".into(),
            media_file_id: "mf-1".into(),
            quality_label: "Bluray-2160p".into(),
            edition: Some("IMAX".into()),
            mediainfo: Some(MediaInfoSummary {
                video_height: Some(2160),
                video_dynamic_range: Some("HDR".into()),
                video_dynamic_range_type: Some("DV HDR10".into()),
                audio_codec: Some("truehd".into()),
                audio_channels: Some("7.1".into()),
                audio_atmos: true,
                audio_languages: vec!["eng".into(), "jpn".into()],
                ..Default::default()
            }),
            mediainfo_fingerprint: Some("1:2:3:4".into()),
        };

        let expr = SmartFilterExpr::All(vec![
            SmartFilterExpr::Predicate(FilterPredicate::Decade { decade: 2020 }),
            SmartFilterExpr::Predicate(FilterPredicate::Resolution { value: "4k".into() }),
            SmartFilterExpr::Predicate(FilterPredicate::Hdr { value: "dv".into() }),
            SmartFilterExpr::Predicate(FilterPredicate::AudioAtmos { value: true }),
            SmartFilterExpr::Predicate(FilterPredicate::AudioLanguage {
                value: "jpn".into(),
            }),
            SmartFilterExpr::Predicate(FilterPredicate::TmdbRatingGte { value: 8.0 }),
        ]);

        assert!(evaluate_smart_filter(
            &expr,
            &FilterEvalContext {
                item: &dune_2021,
                mediainfo: Some(&mi),
                tags: &["SciFi".into()],
                plex: None,
                now,
            }
        ));

        // ChannelFeed MUST be excluded from movie/tv dynamic collections unless opted in.
        let studio_rule = KometaRuleRow {
            id: "dyn-studio".into(),
            name: "Studios".into(),
            rule_kind: "collection".into(),
            media_kind: "movie".into(),
            enabled: true,
            priority: 50,
            plex_section_keys: vec![],
            include_channel_feeds: false,
            builder_type: "dynamic_studio".into(),
            builder_config_json: json!({ "dynamic_type": "studio", "min_count": 1 }),
            presentation_json: json!({}),
            overlay_style_json: json!({}),
            schedule_cron: None,
            source_yaml_hash: None,
            created_at: now,
            updated_at: now,
        };
        let groups = materialize_dynamic_collections(&studio_rule, &[dune_2021, kids_yt], &[]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].collection_name, "Legendary Pictures");
        assert_eq!(groups[0].items.len(), 1);
        assert_eq!(groups[0].items[0].id, "m-dune-21");
    }

    struct MockPlexTransport {
        sections: Vec<TransportSectionInfo>,
        collections: Mutex<Vec<TransportCollectionInfo>>,
        members: Mutex<HashMap<String, Vec<String>>>,
        posters: Mutex<HashMap<String, Vec<u8>>>,
        source_posters: HashMap<String, Vec<u8>>,
        write_calls: AtomicUsize,
        source_fetch_calls: AtomicUsize,
    }

    #[async_trait]
    impl PlexCollectionTransport for MockPlexTransport {
        async fn machine_id(&self) -> Result<String> {
            Ok("mock-mid-1".into())
        }
        async fn list_sections(&self) -> Result<Vec<TransportSectionInfo>> {
            Ok(self.sections.clone())
        }
        async fn list_collections(
            &self,
            section_key: &str,
        ) -> Result<Vec<TransportCollectionInfo>> {
            Ok(self
                .collections
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.section_key == section_key)
                .cloned()
                .collect())
        }
        async fn collection_items(&self, collection_rating_key: &str) -> Result<Vec<String>> {
            Ok(self
                .members
                .lock()
                .unwrap()
                .get(collection_rating_key)
                .cloned()
                .unwrap_or_default())
        }
        async fn create_collection(
            &self,
            _machine_id: &str,
            section_key: &str,
            _plex_type: u8,
            title: &str,
            initial_rating_keys: &[String],
        ) -> Result<TransportCollectionInfo> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            let rk = format!("col-{}", self.collections.lock().unwrap().len() + 1);
            let info = TransportCollectionInfo {
                rating_key: rk.clone(),
                title: title.to_string(),
                section_key: section_key.to_string(),
                child_count: initial_rating_keys.len() as u64,
                smart: false,
            };
            self.collections.lock().unwrap().push(info.clone());
            self.members
                .lock()
                .unwrap()
                .insert(rk, initial_rating_keys.to_vec());
            Ok(info)
        }
        async fn add_items_to_collection(
            &self,
            _machine_id: &str,
            collection_rating_key: &str,
            rating_keys: &[String],
        ) -> Result<usize> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            let mut g = self.members.lock().unwrap();
            let list = g.entry(collection_rating_key.to_string()).or_default();
            for rk in rating_keys {
                if !list.contains(rk) {
                    list.push(rk.clone());
                }
            }
            Ok(rating_keys.len())
        }
        async fn remove_item_from_collection(
            &self,
            collection_rating_key: &str,
            item_rating_key: &str,
        ) -> Result<()> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(list) = self.members.lock().unwrap().get_mut(collection_rating_key) {
                list.retain(|x| x != item_rating_key);
            }
            Ok(())
        }
        async fn delete_collection(&self, collection_rating_key: &str) -> Result<()> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            self.collections
                .lock()
                .unwrap()
                .retain(|c| c.rating_key != collection_rating_key);
            Ok(())
        }
        async fn update_collection_metadata(
            &self,
            _collection_rating_key: &str,
            _summary: Option<&str>,
            _sort_title: Option<&str>,
            _collection_mode: Option<i32>,
            _collection_sort: Option<i32>,
        ) -> Result<()> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn sync_collection_labels(
            &self,
            _section_key: &str,
            _collection_rating_key: &str,
            _labels: &[String],
        ) -> Result<()> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn fetch_overlay_source_poster(
            &self,
            thumb_path: &str,
            _max_w: u32,
            _max_h: u32,
        ) -> Result<(Vec<u8>, String)> {
            self.source_fetch_calls.fetch_add(1, Ordering::SeqCst);
            let bytes = self
                .source_posters
                .get(thumb_path)
                .cloned()
                .ok_or_else(|| MonarrError::NotFound("mock source poster missing".into()))?;
            Ok((bytes, "image/png".into()))
        }
        async fn upload_poster(
            &self,
            rating_key: &str,
            bytes: Vec<u8>,
            _content_type: &str,
        ) -> Result<Option<String>> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            self.posters
                .lock()
                .unwrap()
                .insert(rating_key.to_string(), bytes);
            Ok(Some(format!(
                "/library/metadata/{rating_key}/thumb/updated"
            )))
        }
        fn should_defer_maintenance(&self) -> Option<String> {
            None
        }
    }

    #[tokio::test]
    async fn guid_matcher_disambiguates_remakes_and_non_destructive_sync() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_sync_guid.db")).unwrap();
        let now = Utc::now();

        // Both titled "Dune" — must match strictly by TMDb GUID without cross-contamination!
        let dune_1984 = make_item(
            "cat-dune-1984",
            MediaKind::Movie,
            "Dune",
            Some(1984),
            json!({ "tmdb_id": 841, "genres": ["Classic Sci-Fi"] }),
        );
        let dune_2021 = make_item(
            "cat-dune-2021",
            MediaKind::Movie,
            "Dune",
            Some(2021),
            json!({ "tmdb_id": 438631, "genres": ["Modern Sci-Fi"] }),
        );
        let kids_yt = make_item(
            "cat-yt-1",
            MediaKind::ChannelFeed,
            "SciShow",
            Some(2021),
            json!({ "tmdb_id": 438631 }),
        );
        db.upsert_catalog_item(&dune_1984).await.unwrap();
        db.upsert_catalog_item(&dune_2021).await.unwrap();
        db.upsert_catalog_item(&kids_yt).await.unwrap();

        let p_1984 = make_plex_item(
            "rk-1984",
            "1",
            "movie",
            "Dune",
            None,
            vec!["tmdb://841".into()],
            None,
        );
        let p_2021 = make_plex_item(
            "rk-2021",
            "1",
            "movie",
            "Dune",
            None,
            vec!["tmdb://438631".into()],
            None,
        );
        db.upsert_plex_items_batch(&[p_1984, p_2021]).await.unwrap();

        upsert_kometa_rule(
            &db,
            &KometaRuleRow {
                id: "rule-modern".into(),
                name: "Modern Dune".into(),
                rule_kind: "collection".into(),
                media_kind: "movie".into(),
                enabled: true,
                priority: 50,
                plex_section_keys: vec!["1".into()],
                include_channel_feeds: false,
                builder_type: "smart_filter".into(),
                builder_config_json: json!({
                    "smart_filter": SmartFilterExpr::Predicate(FilterPredicate::YearGte { value: 2020 })
                }),
                presentation_json: json!({ "sync_mode": "sync", "labels": ["Kometa"] }),
                overlay_style_json: json!({}),
                schedule_cron: None,
                source_yaml_hash: None,
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .unwrap();

        let transport = MockPlexTransport {
            sections: vec![TransportSectionInfo {
                key: "1".into(),
                title: "Movies".into(),
                section_type: "movie".into(),
            }],
            collections: Mutex::new(vec![TransportCollectionInfo {
                rating_key: "col-1".into(),
                title: "Modern Dune".into(),
                section_key: "1".into(),
                child_count: 1,
                smart: false,
            }]),
            members: Mutex::new(HashMap::from([("col-1".into(), vec!["rk-1984".into()])])),
            posters: Mutex::new(HashMap::new()),
            source_posters: HashMap::new(),
            write_calls: AtomicUsize::new(0),
            source_fetch_calls: AtomicUsize::new(0),
        };

        let engine = CollectionsEngine::new(CollectionsModuleConfig::default(), db.clone());

        // 1. Dry-run produces exact diff with ZERO Plex writes.
        let dry_rep = engine
            .reconcile_rules_with_plex(&transport, None, Some("1"), Some(true), false)
            .await
            .unwrap();
        assert!(dry_rep.dry_run);
        assert_eq!(transport.write_calls.load(Ordering::SeqCst), 0);
        assert_eq!(dry_rep.diffs[0].to_add, vec!["rk-2021".to_string()]);
        assert_eq!(dry_rep.diffs[0].to_remove, vec!["rk-1984".to_string()]);

        // 2. Live sync adds rk-2021, removes stale rk-1984, and persists kometa_collection_members.
        let live_rep = engine
            .reconcile_rules_with_plex(&transport, None, Some("1"), Some(false), false)
            .await
            .unwrap();
        assert!(!live_rep.dry_run);
        assert_eq!(live_rep.items_added, 1);
        assert_eq!(live_rep.items_removed, 1);
        assert_eq!(
            transport.members.lock().unwrap().get("col-1").unwrap(),
            &vec!["rk-2021".to_string()]
        );
        let stored_members =
            list_kometa_collection_members(&db, "rule-modern", Some("Modern Dune"))
                .await
                .unwrap();
        assert_eq!(stored_members.len(), 1);
        assert_eq!(stored_members[0].plex_item_rating_key, "rk-2021");
        assert_eq!(stored_members[0].match_source, "exact_guid");
    }

    #[tokio::test]
    async fn external_connectors_resolve_tmdb_trakt_imdb_mdblist_and_tautulli() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let (ct, body) = if path.starts_with("/tmdb/trending/movie/day") {
                        (
                            "application/json",
                            json!({
                                "results": [{ "id": 438631, "title": "Dune", "release_date": "2021-09-15" }]
                            })
                            .to_string(),
                        )
                    } else if path.starts_with("/tmdb/list/123") {
                        (
                            "application/json",
                            json!({
                                "items": [{ "id": 603, "media_type": "movie", "title": "The Matrix", "release_date": "1999-03-31" }]
                            })
                            .to_string(),
                        )
                    } else if path.starts_with("/trakt/movies/trending") {
                        (
                            "application/json",
                            json!([{
                                "watchers": 420,
                                "movie": { "title": "Interstellar", "year": 2014, "ids": { "tmdb": 157336, "imdb": "tt0816692" } }
                            }])
                            .to_string(),
                        )
                    } else if path.starts_with("/trakt/users/alice/lists/scifi/items") {
                        (
                            "application/json",
                            json!([{
                                "movie": { "title": "Arrival", "year": 2016, "ids": { "tmdb": 329865 } }
                            }])
                            .to_string(),
                        )
                    } else if path.starts_with("/mdblist/lists/alice/top/json") {
                        (
                            "application/json",
                            json!([{ "title": "Blade Runner 2049", "year": 2017, "mediatype": "movie", "imdb_id": "tt1856101", "tmdb_id": 335984 }])
                                .to_string(),
                        )
                    } else if path.starts_with("/imdb/chart/top/") {
                        (
                            "text/html",
                            "<a href=\"/title/tt0111161/\">Shawshank</a><a href=\"/title/tt0068646/\">Godfather</a>".to_string(),
                        )
                    } else if path.starts_with("/tautulli/api/v2") {
                        (
                            "application/json",
                            json!({
                                "response": {
                                    "data": [{
                                        "stat_id": "top_movies",
                                        "rows": [{ "title": "Oppenheimer", "year": 2023, "guid": "tmdb://872585" }]
                                    }]
                                }
                            })
                            .to_string(),
                        )
                    } else {
                        ("application/json", "{}".to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let client = ExternalBuilderClient::new(
            HttpClientPool::default(),
            ExternalBuilderConfig {
                tmdb_api_key: Some("tmdb-key".into()),
                tmdb_base_url: Some(format!("http://{addr}/tmdb")),
                trakt_client_id: Some("trakt-id".into()),
                trakt_base_url: Some(format!("http://{addr}/trakt")),
                mdblist_api_key: None,
                mdblist_base_url: Some(format!("http://{addr}/mdblist")),
                imdb_base_url: Some(format!("http://{addr}/imdb")),
                tautulli_url: Some(format!("http://{addr}/tautulli")),
                tautulli_api_key: Some("taut-key".into()),
                allow_private_urls: true,
            },
        );

        let tmdb_chart = client
            .fetch_tmdb_chart(MediaKind::Movie, "trending_daily", 1)
            .await
            .unwrap();
        assert_eq!(tmdb_chart[0].external_id, "438631");

        let tmdb_list = client.fetch_tmdb_list("123").await.unwrap();
        assert_eq!(tmdb_list[0].external_id, "603");

        let trakt_trend = client
            .fetch_trakt_chart(MediaKind::Movie, "trending", 10)
            .await
            .unwrap();
        assert_eq!(trakt_trend[0].external_id, "157336");

        let trakt_list = client
            .fetch_trakt_user_list("alice", Some("scifi"), MediaKind::Movie)
            .await
            .unwrap();
        assert_eq!(trakt_list[0].external_id, "329865");

        let mdb = client.fetch_mdblist("alice/top").await.unwrap();
        assert_eq!(mdb[0].scheme, "imdb");
        assert_eq!(mdb[0].external_id, "tt1856101");

        let imdb = client
            .fetch_imdb_chart_or_list("top_250", MediaKind::Movie)
            .await
            .unwrap();
        assert_eq!(imdb.len(), 2);
        assert_eq!(imdb[0].external_id, "tt0111161");

        let taut = client
            .fetch_tautulli_most_watched(None, MediaKind::Movie, 30, 10)
            .await
            .unwrap();
        assert_eq!(taut[0].scheme, "tmdb");
        assert_eq!(taut[0].external_id, "872585");
        server.abort();
    }

    #[tokio::test]
    async fn overlay_compositor_backups_original_hash_skips_reverts_and_enforces_limits() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_overlay.db")).unwrap();
        let originals_dir = dir.path().join("originals");
        let originals = OverlayOriginalsStore::new(originals_dir, 64).unwrap();
        let compositor = OverlayCompositor::new(originals, SharedAdmissionController::detect());

        let clean_png = make_test_png(400, 600);
        let clean_sha = sha256_hex(&clean_png);
        let thumb_path = "/library/metadata/101/thumb/orig";

        let item = make_item(
            "cat-101",
            MediaKind::Movie,
            "Blade Runner 2049",
            Some(2017),
            json!({ "vote_average": 8.0, "vote_count": 12000, "imdb_rating": 8.0, "rotten_tomatoes": 88, "imdb_top_250_rank": 190 }),
        );
        let pitem = make_plex_item(
            "101",
            "1",
            "movie",
            "Blade Runner 2049",
            Some("cat-101"),
            vec!["tmdb://335984".into()],
            Some(thumb_path),
        );
        let details = MediaInfoDetailsRecord {
            catalog_item_id: "cat-101".into(),
            media_file_id: "mf-101".into(),
            quality_label: "Bluray-2160p".into(),
            edition: Some("IMAX".into()),
            mediainfo: Some(MediaInfoSummary {
                video_height: Some(2160),
                video_dynamic_range: Some("HDR".into()),
                video_dynamic_range_type: Some("DV HDR10".into()),
                audio_codec: Some("truehd".into()),
                audio_channels: Some("7.1".into()),
                audio_atmos: true,
                audio_languages: vec!["eng".into()],
                ..Default::default()
            }),
            mediainfo_fingerprint: Some("10:20:30:40".into()),
        };

        let transport = MockPlexTransport {
            sections: vec![],
            collections: Mutex::new(vec![]),
            members: Mutex::new(HashMap::new()),
            posters: Mutex::new(HashMap::new()),
            source_posters: HashMap::from([(thumb_path.to_string(), clean_png.clone())]),
            write_calls: AtomicUsize::new(0),
            source_fetch_calls: AtomicUsize::new(0),
        };
        let style = OverlayStyleConfig {
            canvas_width: 600,
            canvas_height: 900,
            ..Default::default()
        };

        // 1. First apply backs up clean original, composites badges, and uploads JPEG.
        let r1 = compositor
            .apply_overlay_for_item(
                &db,
                &transport,
                &pitem,
                &item,
                Some(&details),
                &style,
                false,
            )
            .await
            .unwrap();
        assert!(!r1.skipped_unchanged);
        assert!(r1.uploaded);
        assert!(r1.badges.iter().any(|b| b.contains("4K")));
        assert!(r1.badges.iter().any(|b| b.contains("DV + HDR10")));
        assert!(r1.badges.iter().any(|b| b.contains("ATMOS")));
        assert!(r1.badges.iter().any(|b| b.contains("IMDb 8.0")));
        let uploaded_1 = transport
            .posters
            .lock()
            .unwrap()
            .get("101")
            .unwrap()
            .clone();
        assert_eq!(validate_image_magic(&uploaded_1), Some("image/jpeg"));

        // 2. Second apply with updated thumb_path matching applied_plex_thumb_path -> hash-skips with 0 fetches/uploads!
        let mut pitem_after = pitem.clone();
        pitem_after.thumb_path = r1.new_thumb_path.clone();
        let before_writes = transport.write_calls.load(Ordering::SeqCst);
        let before_fetches = transport.source_fetch_calls.load(Ordering::SeqCst);
        let r2 = compositor
            .apply_overlay_for_item(
                &db,
                &transport,
                &pitem_after,
                &item,
                Some(&details),
                &style,
                false,
            )
            .await
            .unwrap();
        assert!(r2.skipped_unchanged);
        assert!(!r2.uploaded);
        assert_eq!(transport.write_calls.load(Ordering::SeqCst), before_writes);
        assert_eq!(
            transport.source_fetch_calls.load(Ordering::SeqCst),
            before_fetches
        );

        // 3. Revert uploads byte-exact clean original and clears applied_hash.
        let reverted = compositor
            .revert_overlay_for_item(&db, &transport, "101", false)
            .await
            .unwrap();
        assert!(reverted);
        let reverted_bytes = transport
            .posters
            .lock()
            .unwrap()
            .get("101")
            .unwrap()
            .clone();
        assert_eq!(sha256_hex(&reverted_bytes), clean_sha);
        let st = get_kometa_overlay_state(&db, "101").await.unwrap().unwrap();
        assert_eq!(st.applied_hash, None);

        // 4. Oversized poster (> 2400x3600) is rejected cleanly by image::Limits before OOM.
        let huge_png = make_test_png(2600, 3800);
        let sig = OverlaySignals::from_item_and_mediainfo(&item, Some(&details));
        let err = compositor
            .render_poster(huge_png, sig.clone(), style.clone())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("12 MiB cap") || err.to_string().contains("decode failed")
        );

        // 5. OverlayWorkerRequest JSON round-trip renders valid JPEG identically.
        let req = OverlayWorkerRequest::from_parts(&make_test_png(800, 1200), sig, style, None);
        let jpeg_out = render_overlay_via_request(&req).unwrap();
        assert_eq!(validate_image_magic(&jpeg_out), Some("image/jpeg"));
    }

    #[tokio::test]
    async fn sync_collections_to_plex_retries_transient_put_reset_and_rejects_auth() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let put_attempts = Arc::new(AtomicUsize::new(0));
        let saw_retry_conn_close = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let auth_fail_mode = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let put_cnt = Arc::clone(&put_attempts);
        let conn_close_flag = Arc::clone(&saw_retry_conn_close);
        let auth_flag = Arc::clone(&auth_fail_mode);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("GET /library/sections/1/all") {
                    let body = serde_json::json!({
                        "MediaContainer": {
                            "Metadata": [{ "ratingKey": "777", "title": "Dune: Part Two" }]
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                } else if first_line.starts_with("PUT /library/sections/1/all") {
                    let attempt = put_cnt.fetch_add(1, Ordering::SeqCst) + 1;
                    if auth_flag.load(Ordering::SeqCst) {
                        let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.shutdown().await;
                    } else if attempt == 1 {
                        // Drop socket abruptly without HTTP response to simulate connection reset / stale socket.
                        drop(sock);
                    } else {
                        if req.to_ascii_lowercase().contains("connection: close") {
                            conn_close_flag.store(true, Ordering::SeqCst);
                        }
                        let resp =
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.shutdown().await;
                    }
                }
            }
        });

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_put_retry.db")).unwrap();
        let mut uhd_item = make_item(
            "mv-dune2",
            MediaKind::Movie,
            "Dune: Part Two",
            Some(2024),
            json!({}),
        );
        uhd_item.quality_profile = "uhd-remux".into();
        db.upsert_catalog_item(&uhd_item).await.unwrap();

        let kometa = CollectionsEngine::new(CollectionsModuleConfig::default(), db);
        let plex_url = format!("http://{addr}");

        // 1. First PUT fails with EOF/connection reset; single retry succeeds with Connection: close.
        let rep = kometa
            .sync_collections_to_plex(&plex_url, "tok-1", 1, Some(false))
            .await
            .unwrap();
        assert_eq!(rep.items_tagged, 1); // 4K / UHD Movies
        assert_eq!(put_attempts.load(Ordering::SeqCst), 2); // 1 failed PUT + 1 succeeded retry PUT
        assert!(saw_retry_conn_close.load(Ordering::SeqCst));

        // 2. HTTP 401 fails immediately without retrying.
        put_attempts.store(0, Ordering::SeqCst);
        auth_fail_mode.store(true, Ordering::SeqCst);
        let err = kometa
            .sync_collections_to_plex(&plex_url, "bad-tok", 1, Some(false))
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(put_attempts.load(Ordering::SeqCst), 1);

        server.abort();
    }

    #[tokio::test]
    async fn reconcile_collection_with_plex_retries_transient_put_network_error() {
        struct FlakyPutTransport {
            add_calls: AtomicUsize,
            meta_calls: AtomicUsize,
            label_calls: AtomicUsize,
            fail_auth: std::sync::atomic::AtomicBool,
        }

        #[async_trait]
        impl PlexCollectionTransport for FlakyPutTransport {
            async fn machine_id(&self) -> Result<String> {
                Ok("mid-1".into())
            }
            async fn list_sections(&self) -> Result<Vec<TransportSectionInfo>> {
                Ok(vec![])
            }
            async fn list_collections(
                &self,
                section_key: &str,
            ) -> Result<Vec<TransportCollectionInfo>> {
                Ok(vec![TransportCollectionInfo {
                    rating_key: "col-99".into(),
                    title: "Sci-Fi".into(),
                    section_key: section_key.into(),
                    child_count: 0,
                    smart: false,
                }])
            }
            async fn collection_items(&self, _collection_rating_key: &str) -> Result<Vec<String>> {
                Ok(vec![])
            }
            async fn create_collection(
                &self,
                _machine_id: &str,
                _section_key: &str,
                _plex_type: u8,
                _title: &str,
                _initial_rating_keys: &[String],
            ) -> Result<TransportCollectionInfo> {
                unreachable!()
            }
            async fn add_items_to_collection(
                &self,
                _machine_id: &str,
                _collection_rating_key: &str,
                rating_keys: &[String],
            ) -> Result<usize> {
                let n = self.add_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if self.fail_auth.load(Ordering::SeqCst) {
                    return Err(MonarrError::Policy("plex auth rejected".into()));
                }
                if n == 1 {
                    return Err(MonarrError::Network(
                        "plex PUT 'http://127.0.0.1:32400/library/collections/col-99/items' failed: connection reset".into(),
                    ));
                }
                Ok(rating_keys.len())
            }
            async fn remove_item_from_collection(
                &self,
                _collection_rating_key: &str,
                _item_rating_key: &str,
            ) -> Result<()> {
                Ok(())
            }
            async fn delete_collection(&self, _collection_rating_key: &str) -> Result<()> {
                Ok(())
            }
            async fn update_collection_metadata(
                &self,
                _collection_rating_key: &str,
                _summary: Option<&str>,
                _sort_title: Option<&str>,
                _collection_mode: Option<i32>,
                _collection_sort: Option<i32>,
            ) -> Result<()> {
                let n = self.meta_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return Err(MonarrError::Network("transient metadata PUT error".into()));
                }
                Ok(())
            }
            async fn sync_collection_labels(
                &self,
                _section_key: &str,
                _collection_rating_key: &str,
                _labels: &[String],
            ) -> Result<()> {
                let n = self.label_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return Err(MonarrError::Network("transient labels PUT error".into()));
                }
                Ok(())
            }
            async fn fetch_overlay_source_poster(
                &self,
                _thumb_path: &str,
                _max_w: u32,
                _max_h: u32,
            ) -> Result<(Vec<u8>, String)> {
                unreachable!()
            }
            async fn upload_poster(
                &self,
                _rating_key: &str,
                _bytes: Vec<u8>,
                _content_type: &str,
            ) -> Result<Option<String>> {
                unreachable!()
            }
            fn should_defer_maintenance(&self) -> Option<String> {
                None
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_transport_retry.db")).unwrap();
        let now = Utc::now();
        let rule = KometaRuleRow {
            id: "rule-scifi".into(),
            name: "Sci-Fi".into(),
            rule_kind: "collection".into(),
            media_kind: "movie".into(),
            enabled: true,
            priority: 50,
            plex_section_keys: vec!["1".into()],
            include_channel_feeds: false,
            builder_type: "smart_filter".into(),
            builder_config_json: json!({}),
            presentation_json: json!({}),
            overlay_style_json: json!({}),
            schedule_cron: None,
            source_yaml_hash: None,
            created_at: now,
            updated_at: now,
        };
        upsert_kometa_rule(&db, &rule).await.unwrap();
        let pres = CollectionPresentationConfig {
            sync_mode: "sync".into(),
            summary: Some("Best sci-fi".into()),
            labels: vec!["Kometa".into()],
            ..Default::default()
        };
        let desired = vec![PlexMatchedItem {
            rating_key: "rk-1".into(),
            section_key: "1".into(),
            item_type: "movie".into(),
            catalog_item_id: "cat-1".into(),
            thumb_path: None,
            match_source: "exact_guid".into(),
        }];

        let tx = FlakyPutTransport {
            add_calls: AtomicUsize::new(0),
            meta_calls: AtomicUsize::new(0),
            label_calls: AtomicUsize::new(0),
            fail_auth: std::sync::atomic::AtomicBool::new(false),
        };
        let diff = reconcile_collection_with_plex(
            &db,
            &tx,
            &rule,
            "Sci-Fi",
            "1",
            1,
            &desired,
            &[],
            &pres,
            false,
        )
        .await
        .unwrap();
        assert_eq!(diff.to_add, vec!["rk-1".to_string()]);
        assert_eq!(tx.add_calls.load(Ordering::SeqCst), 2);
        assert_eq!(tx.meta_calls.load(Ordering::SeqCst), 2);
        assert_eq!(tx.label_calls.load(Ordering::SeqCst), 2);

        // Non-transient Policy error is never retried.
        tx.add_calls.store(0, Ordering::SeqCst);
        tx.fail_auth.store(true, Ordering::SeqCst);
        let err = reconcile_collection_with_plex(
            &db,
            &tx,
            &rule,
            "Sci-Fi",
            "1",
            1,
            &desired,
            &[],
            &pres,
            false,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(tx.add_calls.load(Ordering::SeqCst), 1);

        // Smart Plex collections skip manual item mutations (0 add/remove calls) and dry_run_local_preview evaluates without Plex.
        let mut smart_tx = MockPlexTransport {
            sections: vec![TransportSectionInfo {
                key: "1".into(),
                title: "Movies".into(),
                section_type: "movie".into(),
            }],
            collections: Mutex::new(vec![TransportCollectionInfo {
                rating_key: "20895".into(),
                title: "Sci-Fi".into(),
                section_key: "1".into(),
                child_count: 5,
                smart: true,
            }]),
            members: Mutex::new(HashMap::new()),
            posters: Mutex::new(HashMap::new()),
            source_posters: HashMap::new(),
            write_calls: AtomicUsize::new(0),
            source_fetch_calls: AtomicUsize::new(0),
        };
        let smart_diff = reconcile_collection_with_plex(
            &db,
            &smart_tx,
            &rule,
            "Sci-Fi",
            "1",
            1,
            &desired,
            &[],
            &pres,
            false,
        )
        .await
        .unwrap();
        assert!(smart_diff.to_add.is_empty());
        assert_eq!(smart_tx.write_calls.load(Ordering::SeqCst), 0);

        let engine = CollectionsEngine::new(CollectionsModuleConfig::default(), db.clone());
        let local_preview = engine.dry_run_local_preview(None).await.unwrap();
        assert!(local_preview.dry_run);
        assert_eq!(local_preview.collections_evaluated, 1);
        let _ = &mut smart_tx;
    }
}
