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
use monarr_kernel::http::{HostRateLimiter, HttpClientPool};
use monarr_kernel::memory::LruCache;
use monarr_storage::artwork::{validate_allowed_upstream_artwork_url, validate_image_magic};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

pub mod claim;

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

    fn redact_builder_config(val: &Value) -> Value {
        let mut cloned = val.clone();
        if let Some(obj) = cloned.as_object_mut() {
            for key in [
                "tmdb_api_key",
                "trakt_client_id",
                "mdblist_api_key",
                "tautulli_api_key",
            ] {
                if let Some(v) = obj.get_mut(key) {
                    if v.as_str().is_some_and(|s| !s.trim().is_empty()) {
                        *v = json!("[REDACTED]");
                    }
                }
            }
        }
        cloned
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
        let builder_parsed = serde_json::from_str(&builder_raw).unwrap_or_else(|_| json!({}));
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
            builder_config_json: redact_builder_config(&builder_parsed),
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

    const PUBLIC_OVERLAY_STATE_SELECT: &str =
        "SELECT kos.plex_item_rating_key, kos.plex_section_key, kos.catalog_item_id,
                kos.original_rel_path, kos.original_sha256, kos.original_plex_thumb_path,
                kos.applied_hash, kos.applied_badges_json, kos.applied_plex_thumb_path,
                kos.applied_at, kos.last_error, kos.updated_at,
                ci_direct.kind,
                pi.catalog_item_id,
                ci_plex.kind
         FROM kometa_overlay_state kos
         LEFT JOIN catalog_items ci_direct ON ci_direct.id = kos.catalog_item_id
         LEFT JOIN plex_items pi ON pi.rating_key = kos.plex_item_rating_key
         LEFT JOIN catalog_items ci_plex ON ci_plex.id = pi.catalog_item_id";

    fn is_public_catalog_kind(raw_kind: &str) -> bool {
        MediaKind::parse(raw_kind).is_some_and(|k| !k.is_restricted())
    }

    fn map_public_overlay_row(
        row: &monarr_db::rusqlite::Row<'_>,
    ) -> monarr_db::rusqlite::Result<Option<KometaOverlayStateRow>> {
        let state = map_overlay_row(row)?;
        let direct_kind: Option<String> = row.get(12)?;
        let plex_cat_id: Option<String> = row.get(13)?;
        let plex_kind: Option<String> = row.get(14)?;

        let direct_ok = match state.catalog_item_id.as_ref() {
            Some(_) => direct_kind.as_deref().is_some_and(is_public_catalog_kind),
            None => true,
        };
        let plex_ok = match plex_cat_id.as_ref() {
            Some(_) => plex_kind.as_deref().is_some_and(is_public_catalog_kind),
            None => true,
        };
        let ids_consistent = match (state.catalog_item_id.as_deref(), plex_cat_id.as_deref()) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let attributed = state.catalog_item_id.is_some() || plex_cat_id.is_some();

        if attributed && direct_ok && plex_ok && ids_consistent {
            Ok(Some(state))
        } else {
            Ok(None)
        }
    }

    /// Public-read variant of `get_kometa_overlay_state` that filters against current
    /// catalog kind (including normalized aliases) so restricted/unattributable rows
    /// cannot be revealed by targeted lookup.
    pub async fn get_public_kometa_overlay_state(
        db: &Database,
        rating_key: &str,
    ) -> Result<Option<KometaOverlayStateRow>> {
        let rk = rating_key.to_string();
        db.with_conn(move |conn| {
            let sql = format!("{PUBLIC_OVERLAY_STATE_SELECT} WHERE kos.plex_item_rating_key = ?1");
            conn.query_row(&sql, params![rk], map_public_overlay_row)
                .optional()
                .map(Option::flatten)
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    /// Public-read variant of `list_kometa_overlay_states` that filters against current
    /// catalog kind (including normalized aliases) while leaving `list_kometa_overlay_states`
    /// intact for internal cleanup/reset operations.
    pub async fn list_public_kometa_overlay_states(
        db: &Database,
        section_key: Option<&str>,
    ) -> Result<Vec<KometaOverlayStateRow>> {
        let sec = section_key.map(ToOwned::to_owned);
        db.with_conn(move |conn| {
            let mut out = Vec::new();
            if let Some(s) = sec {
                let sql = format!(
                    "{PUBLIC_OVERLAY_STATE_SELECT}
                     WHERE kos.plex_section_key = ?1
                     ORDER BY kos.updated_at DESC"
                );
                let mut stmt = conn
                    .prepare(&sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![s], map_public_overlay_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    if let Some(state) = r.map_err(|e| MonarrError::Database(e.to_string()))? {
                        out.push(state);
                    }
                }
            } else {
                let sql = format!(
                    "{PUBLIC_OVERLAY_STATE_SELECT}
                     ORDER BY kos.updated_at DESC"
                );
                let mut stmt = conn
                    .prepare(&sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], map_public_overlay_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                for r in rows {
                    if let Some(state) = r.map_err(|e| MonarrError::Database(e.to_string()))? {
                        out.push(state);
                    }
                }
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
        save_rules(db, std::slice::from_ref(rule), false).await
    }

    /// Import the whole set atomically. A slug or same-name collision must never mutate an existing rule.
    pub async fn save_rules(
        db: &Database,
        rules: &[KometaRuleRow],
        create_only: bool,
    ) -> Result<()> {
        let rules = rules.to_vec();
        db.with_conn(move |conn| {
            let tx=conn.transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                .map_err(|e|MonarrError::Database(e.to_string()))?;
            for rule in rules {
                let conflict:bool=tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM kometa_rules WHERE (id=?1 AND ?2)
                     OR (id<>?1 AND rule_kind=?3 AND lower(trim(name))=lower(trim(?4))))",
                    params![rule.id,create_only,rule.rule_kind,rule.name],|r|r.get(0)
                ).map_err(|e|MonarrError::Database(e.to_string()))?;
                if conflict {return Err(MonarrError::Policy(format!("A rule named '{}' or its ID already exists. Edit that rule instead.",rule.name)));}
                let secs_json =
                    serde_json::to_string(&rule.plex_section_keys).unwrap_or_else(|_| "[]".to_string());
                let builder_json = serde_json::to_string(&rule.builder_config_json)
                    .unwrap_or_else(|_| "{}".to_string());
                let pres_json =
                    serde_json::to_string(&rule.presentation_json).unwrap_or_else(|_| "{}".to_string());
                let ov_json = serde_json::to_string(&rule.overlay_style_json)
                    .unwrap_or_else(|_| "{}".to_string());
                tx.execute(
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
            }
            tx.commit().map_err(|e|MonarrError::Database(e.to_string()))?;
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
        replace_owned_members(
            db,
            rule_id,
            collection_name,
            section_key,
            members,
            None,
            None,
        )
        .await
    }

    pub(super) async fn replace_owned_members(
        db: &Database,
        rule_id: &str,
        collection_name: &str,
        section_key: &str,
        members: &[KometaCollectionMemberRow],
        receipt: Option<(String, Value)>,
        claim: Option<super::claim::KometaClaim>,
    ) -> Result<()> {
        let rid = rule_id.to_string();
        let cname = collection_name.to_string();
        let skey = section_key.to_string();
        let mut seen_rks = HashSet::with_capacity(members.len());
        let mut deduped: Vec<KometaCollectionMemberRow> = Vec::with_capacity(members.len());
        for m in members {
            let rk = m.plex_item_rating_key.trim();
            if !rk.is_empty() && seen_rks.insert(rk.to_string()) {
                deduped.push(m.clone());
            }
        }
        super::claim::guarded_write(db, claim, move |tx| {
            tx.execute(
                "DELETE FROM kometa_collection_members
                 WHERE rule_id = ?1 AND collection_name = ?2 AND plex_section_key = ?3",
                params![rid, cname, skey],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            for m in &deduped {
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
            if let Some((key, value)) = receipt {
                let value_json = serde_json::to_string(&value)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "INSERT INTO kv_settings(key, value_json, updated_at) VALUES(?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json, updated_at=excluded.updated_at",
                    params![key, value_json, Utc::now().to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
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
        upsert_kometa_overlay_state_claimed(db, None, row).await
    }

    pub(super) async fn upsert_kometa_overlay_state_claimed(
        db: &Database,
        claim: Option<super::claim::KometaClaim>,
        row: &KometaOverlayStateRow,
    ) -> Result<()> {
        upsert_overlay_state_and_receipt_claimed(db, claim, row, None).await
    }

    /// Follow a poster upload at once. The next library sync would only do so much later.
    fn set_plex_thumb(
        conn: &monarr_db::rusqlite::Connection,
        rating_key: &str,
        thumb: Option<&str>,
    ) -> Result<()> {
        if let Some(thumb) = thumb {
            conn.execute(
                "UPDATE plex_items SET thumb_path = ?2 WHERE rating_key = ?1",
                params![rating_key, thumb],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }
        Ok(())
    }

    pub(super) async fn upsert_overlay_state_and_receipt_claimed(
        db: &Database,
        claim: Option<super::claim::KometaClaim>,
        row: &KometaOverlayStateRow,
        receipt: Option<(&str, &Value)>,
    ) -> Result<()> {
        let row = row.clone();
        let receipt_owned = receipt.map(|(k, v)| (k.to_string(), v.clone()));
        super::claim::guarded_write(db, claim, move |tx| {
            let badges_json =
                serde_json::to_string(&row.applied_badges).unwrap_or_else(|_| "[]".to_string());
            tx.execute(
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
            // A held row means that Plex shows someone else's poster, so its path has to stay.
            if row.applied_hash.is_some() && row.last_error.is_none() {
                set_plex_thumb(
                    tx,
                    &row.plex_item_rating_key,
                    row.applied_plex_thumb_path.as_deref(),
                )?;
            }
            if let Some((key, value)) = receipt_owned {
                let value_json = serde_json::to_string(&value)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                    params![key, value_json, Utc::now().to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await
    }

    pub async fn clear_kometa_overlay_applied(db: &Database, rating_key: &str) -> Result<()> {
        clear_kometa_overlay_applied_claimed(db, None, rating_key).await
    }

    pub(super) async fn clear_kometa_overlay_applied_claimed(
        db: &Database,
        claim: Option<super::claim::KometaClaim>,
        rating_key: &str,
    ) -> Result<()> {
        clear_overlay_applied_and_receipt_claimed(db, claim, rating_key, None, None).await
    }

    pub(super) async fn clear_overlay_applied_and_receipt_claimed(
        db: &Database,
        claim: Option<super::claim::KometaClaim>,
        rating_key: &str,
        restored_thumb: Option<String>,
        receipt: Option<(&str, &Value)>,
    ) -> Result<()> {
        let rk = rating_key.to_string();
        let now = Utc::now().to_rfc3339();
        let receipt_owned = receipt.map(|(k, v)| (k.to_string(), v.clone()));
        super::claim::guarded_write(db, claim, move |tx| {
            tx.execute(
                "UPDATE kometa_overlay_state
                 SET applied_hash = NULL,
                     applied_badges_json = '[]',
                     applied_plex_thumb_path = NULL,
                     applied_at = NULL,
                     last_error = NULL,
                     original_plex_thumb_path = COALESCE(?3, original_plex_thumb_path),
                     updated_at = ?2
                 WHERE plex_item_rating_key = ?1",
                params![rk, now, restored_thumb],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            set_plex_thumb(tx, &rk, restored_thumb.as_deref())?;
            if let Some((key, value)) = receipt_owned {
                let value_json = serde_json::to_string(&value)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                    params![key, value_json, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await
    }

    /// Load best active `MediaInfoSummary` + `edition` per `catalog_item_id` from `0020` tables.
    pub async fn load_item_mediainfo_map(
        db: &Database,
    ) -> Result<HashMap<String, MediaInfoDetailsRecord>> {
        type RawMediaInfoTuple = (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        db.with_conn_map(
            |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT mf.catalog_item_id, mf.id, mf.quality_label,
                                mfd.edition, mfd.mediainfo_json, mfd.mediainfo_fingerprint
                         FROM media_files mf
                         LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                         WHERE mf.superseded = 0
                         ORDER BY mf.score DESC, mf.size_bytes DESC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut raw: Vec<RawMediaInfoTuple> = Vec::new();
                for r in rows {
                    raw.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(raw)
            },
            |raw| {
                let mut map: HashMap<String, MediaInfoDetailsRecord> = HashMap::new();
                for (
                    catalog_item_id,
                    media_file_id,
                    quality_label,
                    edition,
                    mi_raw,
                    mediainfo_fingerprint,
                ) in raw
                {
                    let mediainfo = mi_raw
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<MediaInfoSummary>(s).ok());
                    let rec = MediaInfoDetailsRecord {
                        catalog_item_id,
                        media_file_id,
                        quality_label,
                        edition,
                        mediainfo,
                        mediainfo_fingerprint,
                    };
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
                            (rec.mediainfo.is_some() && existing.mediainfo.is_none())
                                || new_h > old_h
                        }
                    };
                    if replace {
                        map.insert(rec.catalog_item_id.clone(), rec);
                    }
                }
                Ok(map)
            },
        )
        .await
    }

    pub async fn load_catalog_tags_map(db: &Database) -> Result<HashMap<String, Vec<String>>> {
        db.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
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
        let cutoff = days.map(|d| monarr_core::utc_days_ago(Utc::now(), u64::from(d)).to_rfc3339());
        let lim = limit.clamp(1, 500);
        let lim_i = lim as i64;
        db.with_conn(move |conn| {
            let sql = if cutoff.is_some() {
                "SELECT ci.id, ci.kind, ci.title, ci.year, COUNT(we.id) AS cnt, MAX(we.watched_at) AS last_w
                 FROM watch_events we
                 JOIN catalog_items ci ON ci.id = we.catalog_item_id
                 WHERE we.watched_at >= ?1
                   AND lower(trim(ci.kind)) NOT IN ('adult', 'xxx', 'nsfw', 'hentai', 'erotica')
                 GROUP BY ci.id
                 ORDER BY cnt DESC, last_w DESC
                 LIMIT ?2"
            } else {
                "SELECT ci.id, ci.kind, ci.title, ci.year, COUNT(we.id) AS cnt, MAX(we.watched_at) AS last_w
                 FROM watch_events we
                 JOIN catalog_items ci ON ci.id = we.catalog_item_id
                 WHERE lower(trim(ci.kind)) NOT IN ('adult', 'xxx', 'nsfw', 'hentai', 'erotica')
                 GROUP BY ci.id
                 ORDER BY cnt DESC, last_w DESC
                 LIMIT ?1"
            };
            let mut stmt = conn
                .prepare(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mapper = |r: &monarr_db::rusqlite::Row<'_>| -> monarr_db::rusqlite::Result<Option<LocalWatchStat>> {
                let kind_s: String = r.get(1)?;
                let Some(kind) = MediaKind::parse(&kind_s).filter(|k| !k.is_restricted()) else {
                    return Ok(None);
                };
                let year_i: Option<i64> = r.get(3)?;
                let last_w: Option<String> = r.get(5)?;
                Ok(Some(LocalWatchStat {
                    catalog_item_id: r.get(0)?,
                    kind,
                    title: r.get(2)?,
                    year: year_i.and_then(|y| u16::try_from(y).ok()),
                    watch_count: r.get(4)?,
                    last_watched_at: parse_dt_opt(last_w),
                }))
            };
            let rows = match cutoff {
                Some(c) => stmt.query_map(params![c, lim_i], mapper),
                None => stmt.query_map(params![lim_i], mapper),
            }
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                if let Some(stat) = r.map_err(|e| MonarrError::Database(e.to_string()))? {
                    out.push(stat);
                    if out.len() >= lim {
                        break;
                    }
                }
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
            let mut days_of_week = parse_cron_field(parts[4], 0, 7)?;
            for d in &mut days_of_week {
                if *d == 7 {
                    *d = 0;
                }
            }
            days_of_week.sort_unstable();
            days_of_week.dedup();
            Ok(Self {
                minutes: parse_cron_field(parts[0], 0, 59)?,
                hours: parse_cron_field(parts[1], 0, 23)?,
                days_of_month: parse_cron_field(parts[2], 1, 31)?,
                months: parse_cron_field(parts[3], 1, 12)?,
                days_of_week,
            })
        }

        pub fn matches(&self, dt: DateTime<Utc>) -> bool {
            let min = dt.minute();
            let hr = dt.hour();
            let dom = dt.day();
            let mon = dt.month();
            let dow = dt.weekday().num_days_from_sunday();
            // As in cron, two limited day fields mean either one of them.
            let either_day = self.days_of_month.len() < 31 && self.days_of_week.len() < 7;
            let (dom, dow) = (
                self.days_of_month.contains(&dom),
                self.days_of_week.contains(&dow),
            );
            self.minutes.contains(&min)
                && self.hours.contains(&hr)
                && self.months.contains(&mon)
                && ((dom && dow) || (either_day && (dom || dow)))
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

        /// Returns a deterministic schedule-window slot key when `dt` falls in a due window.
        /// Used to ensure `All`/`Daily`/`Weekly`/`Monthly` windows fire once per slot rather
        /// than on every 60s ticker iteration.
        pub fn slot_key_at(&self, dt: DateTime<Utc>) -> Option<String> {
            match self {
                Self::Never => None,
                Self::All | Self::Daily => Some(format!("day:{}", dt.format("%Y-%m-%d"))),
                Self::Weekly(days) => days
                    .contains(&dt.weekday())
                    .then(|| format!("week-day:{}", dt.format("%Y-%m-%d"))),
                Self::Monthly(day) => {
                    (dt.day() == *day).then(|| format!("month-day:{}", dt.format("%Y-%m-%d")))
                }
                Self::Cron(c) => c
                    .matches(dt)
                    .then(|| format!("cron:{}", dt.format("%Y-%m-%dT%H:%M"))),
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

    fn is_yaml_anchor_or_alias_start(bytes: &[u8], i: usize) -> bool {
        let ch = bytes[i];
        if ch != b'&' && ch != b'*' {
            return false;
        }
        // Only treat `&`/`*` as an anchor/alias token when preceded by a YAML delimiter
        // (start of line/input, whitespace, or flow/mapping punctuation), so plain scalars
        // like `R&B` or `AT&T` never false-positive.
        let preceded_by_delim = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b'\r' | b'\n' | b'[' | b'{' | b',' | b':' | b'-' | b'?'
            );
        if !preceded_by_delim {
            return false;
        }
        // An anchor/alias must be followed by a non-whitespace, non-flow-delimiter char.
        bytes.get(i + 1).is_some_and(|&next| {
            !matches!(
                next,
                b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b'#'
            )
        })
    }

    fn is_block_scalar_indicator(rest: &str) -> bool {
        let trimmed = rest.trim_start_matches([' ', '\t']);
        let Some(first) = trimmed.as_bytes().first().copied() else {
            return false;
        };
        if first != b'|' && first != b'>' {
            return false;
        }
        let after = &trimmed[1..];
        let mut chars = after.chars().peekable();
        while let Some(&c) = chars.peek() {
            if matches!(c, '+' | '-' | '1'..='9') {
                chars.next();
            } else {
                break;
            }
        }
        let tail: String = chars.collect();
        let tail_trimmed = tail.trim_start_matches([' ', '\t']);
        tail_trimmed.is_empty() || tail_trimmed.starts_with('#')
    }

    fn check_yaml_safety(raw: &str) -> Result<()> {
        if raw.len() > MAX_KOMETA_YAML_BYTES {
            return Err(MonarrError::Parse(format!(
                "Kometa YAML ({} bytes) exceeds 256 KiB cap",
                raw.len()
            )));
        }
        let mut block_scalar_indent: Option<usize> = None;
        for line in raw.lines() {
            let line_no_cr = line.trim_end_matches('\r');
            let indent = line_no_cr.bytes().take_while(|&b| b == b' ').count();
            let content = &line_no_cr[indent..];
            if let Some(base_indent) = block_scalar_indent {
                if content.is_empty() || indent > base_indent {
                    continue;
                }
                block_scalar_indent = None;
            }
            if content.is_empty() || content.starts_with('#') {
                continue;
            }
            let bytes = content.as_bytes();
            let mut i = 0usize;
            let mut in_single = false;
            let mut in_double = false;
            while i < bytes.len() {
                let b = bytes[i];
                if in_single {
                    if b == b'\'' {
                        if bytes.get(i + 1) == Some(&b'\'') {
                            i += 2;
                            continue;
                        }
                        in_single = false;
                    }
                    i += 1;
                    continue;
                }
                if in_double {
                    if b == b'\\' {
                        i = (i + 2).min(bytes.len());
                        continue;
                    }
                    if b == b'"' {
                        in_double = false;
                    }
                    i += 1;
                    continue;
                }
                if b == b'\'' {
                    in_single = true;
                    i += 1;
                    continue;
                }
                if b == b'"' {
                    in_double = true;
                    i += 1;
                    continue;
                }
                if b == b'#' && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t')) {
                    break;
                }
                if b == b':'
                    && bytes.get(i + 1).is_none_or(|&n| matches!(n, b' ' | b'\t'))
                    && is_block_scalar_indicator(&content[i + 1..])
                {
                    block_scalar_indent = Some(indent);
                    break;
                }
                if is_yaml_anchor_or_alias_start(bytes, i) {
                    return Err(MonarrError::Policy(
                        "Kometa YAML anchors and aliases are not permitted".into(),
                    ));
                }
                i += 1;
            }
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
            let before = preds.len();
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
            if preds.len() == before {
                return Err(MonarrError::Parse(format!(
                    "Unsupported or incomplete filter '{key}'"
                )));
            }
        }
        if preds.is_empty() {
            return Err(MonarrError::Parse("Add at least one filter".into()));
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
                if style_json
                    .get("font_path")
                    .and_then(Value::as_str)
                    .is_some_and(|p| !p.trim().is_empty())
                {
                    return Err(MonarrError::Policy(
                        "custom overlay font_path is not permitted via API or rule JSON".into(),
                    ));
                }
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
        if map.get("all_items").and_then(YamlValue::as_bool) == Some(true) {
            return Ok(("smart_filter".to_string(), json!({"all_items":true})));
        }
        Err(MonarrError::Parse(format!(
            "Collection '{col_name}' needs a filter or all_items: true"
        )))
    }

    /// None means the caller deliberately selected all items of the target kind.
    pub fn checked_filter(config: &Value) -> Result<Option<SmartFilterExpr>> {
        fn complete(expr: &SmartFilterExpr) -> bool {
            match expr {
                SmartFilterExpr::All(items) | SmartFilterExpr::Any(items) => {
                    !items.is_empty() && items.iter().all(complete)
                }
                SmartFilterExpr::Not(child) => complete(child),
                SmartFilterExpr::Predicate(FilterPredicate::YearBetween { min, max }) => {
                    min <= max && *min > 0
                }
                SmartFilterExpr::Predicate(
                    FilterPredicate::YearEq { value }
                    | FilterPredicate::YearGte { value }
                    | FilterPredicate::YearLte { value },
                ) => *value > 0,
                SmartFilterExpr::Predicate(p) => {
                    serde_json::to_value(p).ok().is_some_and(|value| {
                        value
                            .get("value")
                            .and_then(Value::as_str)
                            .is_none_or(|v| !v.trim().is_empty())
                    })
                }
            }
        }
        let all = config.get("all_items").and_then(Value::as_bool) == Some(true);
        if all && config.get("smart_filter").is_none() {
            return Ok(None);
        }
        let expr = config
            .get("smart_filter")
            .and_then(|v| serde_json::from_value::<SmartFilterExpr>(v.clone()).ok());
        if all || !expr.as_ref().is_some_and(complete) {
            return Err(MonarrError::Parse(
                "Choose a valid filter or explicitly select all titles.".into(),
            ));
        }
        Ok(expr)
    }

    pub fn validate_rule(rule: &KometaRuleRow) -> Result<()> {
        if rule.name.trim().is_empty()
            || !matches!(rule.rule_kind.as_str(), "collection" | "overlay")
            || !matches!(rule.media_kind.as_str(), "movie" | "tv" | "channel_feed")
        {
            return Err(MonarrError::Parse(
                "Specify a name, rule type and supported library.".into(),
            ));
        }
        if let Some(schedule) = &rule.schedule_cron {
            KometaSchedule::parse(schedule)?;
        }
        if rule.builder_type == "smart_filter" || rule.rule_kind == "overlay" {
            checked_filter(&rule.builder_config_json)?;
        }
        if rule.rule_kind == "overlay" {
            super::overlays::selected_style(&rule.overlay_style_json)?;
        }
        if let Some(obj) = rule.builder_config_json.as_object() {
            for forbidden in [
                "allow_private_urls",
                "tmdb_base_url",
                "trakt_base_url",
                "mdblist_base_url",
                "imdb_base_url",
                "tautulli_url",
                "tmdb_api_key",
                "trakt_client_id",
                "mdblist_api_key",
                "tautulli_api_key",
            ] {
                if obj.get(forbidden).is_some_and(|v| !v.is_null()) {
                    return Err(MonarrError::Policy(format!(
                        "collection rule builder_config_json cannot override server setting '{forbidden}'"
                    )));
                }
            }
        }
        Ok(())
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

        let target_tmdb_collection_ids: HashSet<u64> = rule
            .builder_config_json
            .get("tmdb_collection_id")
            .map(|v| {
                let mut ids = HashSet::new();
                let mut push_val = |entry: &Value| {
                    if let Some(n) = entry.as_u64() {
                        ids.insert(n);
                    } else if let Some(s) = entry.as_str() {
                        if let Ok(n) = s.trim().parse::<u64>() {
                            ids.insert(n);
                        }
                    }
                };
                if let Some(arr) = v.as_array() {
                    for entry in arr {
                        push_val(entry);
                    }
                } else {
                    push_val(v);
                }
                ids
            })
            .unwrap_or_default();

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
                        if !target_tmdb_collection_ids.is_empty()
                            && !target_tmdb_collection_ids.contains(&cid)
                        {
                            continue;
                        }
                        let title = item
                            .metadata_json
                            .get("collection_title")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                            .or_else(|| mc_by_tmdb.get(&cid).map(|mc| mc.title.clone()))
                            .unwrap_or_else(|| format!("Collection {cid}"));
                        vec![title]
                    } else if target_tmdb_collection_ids.is_empty() {
                        if let Some(ct) = item
                            .metadata_json
                            .get("collection_title")
                            .and_then(Value::as_str)
                        {
                            vec![ct.to_string()]
                        } else {
                            Vec::new()
                        }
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
        #[cfg(test)]
        test_allow_private_public_apis: bool,
    }

    fn encode_url_path_segment(raw: &str, field: &str) -> Result<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed == "."
            || trimmed == ".."
            || trimmed.contains("..")
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains('?')
            || trimmed.contains('#')
            || trimmed.chars().any(|c| c.is_control())
        {
            return Err(MonarrError::Parse(format!(
                "invalid {field}: contains disallowed path characters"
            )));
        }
        Ok(
            percent_encoding::utf8_percent_encode(trimmed, percent_encoding::NON_ALPHANUMERIC)
                .to_string(),
        )
    }

    impl ExternalBuilderClient {
        pub fn new(pool: HttpClientPool, cfg: ExternalBuilderConfig) -> Self {
            Self {
                pool,
                limiter: HostRateLimiter::new(120, 20),
                cfg,
                #[cfg(test)]
                test_allow_private_public_apis: false,
            }
        }

        #[cfg(test)]
        pub(super) fn with_test_private_public_apis(mut self) -> Self {
            self.test_allow_private_public_apis = true;
            self
        }

        fn public_api_policy(&self) -> monarr_kernel::http::IpScopePolicy {
            #[cfg(test)]
            if self.test_allow_private_public_apis {
                return monarr_kernel::http::IpScopePolicy::AllowPrivateButBlockMetadata;
            }
            monarr_kernel::http::IpScopePolicy::PublicOnly
        }

        fn local_service_policy(&self) -> monarr_kernel::http::IpScopePolicy {
            if self.cfg.allow_private_urls {
                monarr_kernel::http::IpScopePolicy::AllowPrivateButBlockMetadata
            } else {
                monarr_kernel::http::IpScopePolicy::PublicOnly
            }
        }

        async fn get_json_with_policy(
            &self,
            raw_url: &str,
            headers: &[(&str, &str)],
            policy: monarr_kernel::http::IpScopePolicy,
        ) -> Result<Value> {
            const MAX_BUILDER_BODY_BYTES: usize = 4 * 1024 * 1024;
            let parsed = monarr_kernel::http::validate_http_url_with_policy(raw_url, policy)?;
            self.limiter.acquire_for_url(&parsed).await;
            let owned_headers: Vec<(String, String)> = headers
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect();
            let resp = monarr_kernel::http::send_with_ssrf_redirects_with_policy(
                &self.pool,
                reqwest::Method::GET,
                parsed.as_str(),
                policy,
                false,
                5,
                |mut req, same_origin| {
                    if same_origin {
                        for (k, v) in &owned_headers {
                            req = req.header(k.as_str(), v.as_str());
                        }
                    }
                    req
                },
            )
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "external builder GET failed: {}",
                    monarr_kernel::http::redact_error(&e)
                ))
            })?;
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
            let bytes =
                monarr_kernel::http::read_bounded_bytes(resp, MAX_BUILDER_BODY_BYTES).await?;
            serde_json::from_slice::<Value>(&bytes)
                .map_err(|e| MonarrError::Parse(format!("invalid builder JSON: {e}")))
        }

        async fn get_text_with_policy(
            &self,
            raw_url: &str,
            policy: monarr_kernel::http::IpScopePolicy,
        ) -> Result<String> {
            const MAX_BUILDER_BODY_BYTES: usize = 4 * 1024 * 1024;
            let parsed = monarr_kernel::http::validate_http_url_with_policy(raw_url, policy)?;
            self.limiter.acquire_for_url(&parsed).await;
            let resp = monarr_kernel::http::send_with_ssrf_redirects_with_policy(
                &self.pool,
                reqwest::Method::GET,
                parsed.as_str(),
                policy,
                false,
                5,
                |req, _same_origin| req.header("Accept", "text/html,application/json"),
            )
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "external builder GET failed: {}",
                    monarr_kernel::http::redact_error(&e)
                ))
            })?;
            if !resp.status().is_success() {
                return Err(MonarrError::Network(format!(
                    "external builder HTTP {}",
                    resp.status().as_u16()
                )));
            }
            let bytes =
                monarr_kernel::http::read_bounded_bytes(resp, MAX_BUILDER_BODY_BYTES).await?;
            String::from_utf8(bytes)
                .map_err(|e| MonarrError::Parse(format!("invalid builder UTF-8: {e}")))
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
            let policy = self.public_api_policy();
            for page in 1..=pages {
                let mut parsed_url = reqwest::Url::parse(&format!("{base}/{endpoint}"))
                    .map_err(|e| MonarrError::Config(format!("invalid TMDB URL: {e}")))?;
                parsed_url
                    .query_pairs_mut()
                    .append_pair("api_key", api_key)
                    .append_pair("page", &page.to_string());
                let val = self
                    .get_json_with_policy(parsed_url.as_str(), &[], policy)
                    .await?;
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
            let enc_list_id = encode_url_path_segment(list_id, "tmdb list_id")?;
            let mut parsed_url = reqwest::Url::parse(&format!("{base}/list/{enc_list_id}"))
                .map_err(|e| MonarrError::Config(format!("invalid TMDB list URL: {e}")))?;
            parsed_url.query_pairs_mut().append_pair("api_key", api_key);
            let val = self
                .get_json_with_policy(parsed_url.as_str(), &[], self.public_api_policy())
                .await?;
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
                .get_json_with_policy(
                    &url,
                    &[
                        ("trakt-api-key", client_id),
                        ("trakt-api-version", "2"),
                        ("Content-Type", "application/json"),
                    ],
                    self.public_api_policy(),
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
            let enc_user = encode_url_path_segment(user, "trakt user")?;
            let path = match list_slug.filter(|s| !s.trim().is_empty()) {
                Some(slug) => {
                    let enc_slug = encode_url_path_segment(slug, "trakt list slug")?;
                    format!("users/{enc_user}/lists/{enc_slug}/items")
                }
                None => format!("users/{enc_user}/watchlist"),
            };
            let url = format!("{base}/{path}");
            let val = self
                .get_json_with_policy(
                    &url,
                    &[
                        ("trakt-api-key", client_id),
                        ("trakt-api-version", "2"),
                        ("Content-Type", "application/json"),
                    ],
                    self.public_api_policy(),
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
                let candidate = reqwest::Url::parse(trimmed)
                    .map_err(|e| MonarrError::Parse(format!("invalid mdblist URL: {e}")))?;
                let base_parsed = reqwest::Url::parse(base)
                    .map_err(|e| MonarrError::Config(format!("invalid mdblist base URL: {e}")))?;
                let same_origin = candidate
                    .scheme()
                    .eq_ignore_ascii_case(base_parsed.scheme())
                    && candidate
                        .host_str()
                        .zip(base_parsed.host_str())
                        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
                    && candidate.port_or_known_default() == base_parsed.port_or_known_default();
                let is_official_mdblist = candidate.scheme() == "https"
                    && candidate.host_str().is_some_and(|h| {
                        h.eq_ignore_ascii_case("mdblist.com")
                            || h.eq_ignore_ascii_case("api.mdblist.com")
                    });
                if !same_origin && !is_official_mdblist {
                    return Err(MonarrError::Policy(
                        "MDBList URL must match the configured MDBList origin".into(),
                    ));
                }
                if trimmed.ends_with("/json") {
                    trimmed.to_string()
                } else {
                    format!("{trimmed}/json")
                }
            } else if trimmed.chars().all(|c| c.is_ascii_digit()) && !trimmed.is_empty() {
                let enc_id = encode_url_path_segment(trimmed, "mdblist id")?;
                format!("{base}/api/lists/{enc_id}/items")
            } else {
                let mut encoded_segs = Vec::new();
                for seg in trimmed.split('/') {
                    encoded_segs.push(encode_url_path_segment(seg, "mdblist list_id")?);
                }
                format!("{base}/lists/{}/json", encoded_segs.join("/"))
            };
            if let Some(key) = self
                .cfg
                .mdblist_api_key
                .as_deref()
                .filter(|k| !k.is_empty())
            {
                let mut parsed_for_key = reqwest::Url::parse(&url)
                    .map_err(|e| MonarrError::Parse(format!("invalid mdblist URL: {e}")))?;
                parsed_for_key.query_pairs_mut().append_pair("apikey", key);
                url = parsed_for_key.into();
            }
            let val = self
                .get_json_with_policy(&url, &[], self.public_api_policy())
                .await?;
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
            let url = match spec.to_ascii_lowercase().as_str() {
                "top_250" | "top_movies" => format!("{base}/chart/top/"),
                "top_shows" | "top_tv" => format!("{base}/chart/toptv/"),
                "popular_movies" => format!("{base}/chart/moviemeter/"),
                "popular_shows" | "popular_tv" => format!("{base}/chart/tvmeter/"),
                other if other.starts_with("ls") => {
                    let enc_id = encode_url_path_segment(spec, "imdb list_id")?;
                    format!("{base}/list/{enc_id}/")
                }
                _ => {
                    let mut parsed_url = reqwest::Url::parse(&format!("{base}/search/title/"))
                        .map_err(|e| MonarrError::Config(format!("invalid IMDb URL: {e}")))?;
                    parsed_url.query_pairs_mut().append_pair("title", spec);
                    parsed_url.into()
                }
            };
            let body = self
                .get_text_with_policy(&url, self.public_api_policy())
                .await?;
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
                let mut parsed_url =
                    reqwest::Url::parse(&format!("{}/api/v2", url_base.trim_end_matches('/')))
                        .map_err(|e| MonarrError::Config(format!("invalid tautulli URL: {e}")))?;
                parsed_url
                    .query_pairs_mut()
                    .append_pair("apikey", api_key)
                    .append_pair("cmd", "get_home_stats")
                    .append_pair("time_range", &days.to_string())
                    .append_pair("stats_count", &count.to_string());
                let val = self
                    .get_json_with_policy(parsed_url.as_str(), &[], self.local_service_policy())
                    .await?;
                let (target_stat, popular_stat) =
                    if matches!(kind, MediaKind::Tv | MediaKind::ChannelFeed) {
                        ("top_tv", "popular_tv")
                    } else {
                        ("top_movies", "popular_movies")
                    };
                if let Some(stats) = val.pointer("/response/data").and_then(Value::as_array) {
                    let mut out = Vec::new();
                    for bucket in stats {
                        let stat_id = bucket.get("stat_id").and_then(Value::as_str).unwrap_or("");
                        if stat_id == target_stat || stat_id == popular_stat {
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
                let stats = load_local_watch_stats(database, Some(days), 500).await?;
                return Ok(stats
                    .into_iter()
                    .filter(|s| s.kind == kind)
                    .take(count)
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
        list_kometa_collection_members, replace_owned_members, KometaCollectionMemberRow,
        KometaRuleRow,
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
        fn job_claim(&self) -> Option<super::claim::KometaClaim> {
            None
        }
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
            let expected_plex_type =
                if item.kind == MediaKind::Tv || item.kind == MediaKind::ChannelFeed {
                    "show"
                } else {
                    "movie"
                };
            if !kind_compatible(item.kind, expected_plex_type) {
                continue;
            }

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

        let receipt_key = |machine: &str, rating_key: &str| {
            let scope = json!([machine, section_key, rating_key, rule.id, collection_name]);
            format!(
                "kometa.ownership.{}",
                hex::encode(Sha256::digest(scope.to_string()))
            )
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
            let mid = retry_transient_transport("machine_id", PLEX_TRANSPORT_CALL_TIMEOUT, || {
                transport.machine_id()
            })
            .await?;
            if mid.trim().is_empty() {
                return Err(MonarrError::Policy("missing Plex server identity".into()));
            }
            let key = receipt_key(&mid, &col.rating_key);
            let receipt = db.get_kv(&key).await?.unwrap_or(Value::Null);
            let created_by_rule = receipt["created"] == true;
            let recorded: HashSet<&str> = receipt["members"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            // Matching a collection by title is not proof of ownership. The
            // same title can be used in other sections or recreated in Plex.
            let mut owned: HashMap<String, KometaCollectionMemberRow> =
                list_kometa_collection_members(db, &rule.id, Some(collection_name))
                    .await?
                    .into_iter()
                    .filter(|m| {
                        recorded.contains(m.plex_item_rating_key.as_str())
                            && m.plex_section_key == section_key
                            && m.plex_collection_rating_key.as_deref()
                                == Some(col.rating_key.as_str())
                    })
                    .map(|m| (m.plex_item_rating_key.clone(), m))
                    .collect();
            // External lists currently have no complete-snapshot watermark.
            // Truncated or unmatched inputs cannot authorize removal.
            let complete = col.child_count == live_set.len() as u64
                && unmatched_item_ids.is_empty()
                && desired_matches.len() == desired_rks.len()
                && matches!(
                    rule.builder_type.as_str(),
                    "smart_filter" | "dynamic_studio" | "dynamic_decade" | "dynamic_genre"
                );
            let may_remove = complete && presentation.sync_mode.eq_ignore_ascii_case("sync");
            if may_remove {
                for rk in &live_members {
                    if !desired_set.contains(rk.as_str())
                        && owned.contains_key(rk)
                        && !diff.to_remove.contains(rk)
                    {
                        diff.to_remove.push(rk.clone());
                    }
                }
            }

            let delete = desired_rks.len() < min_items
                && presentation.delete_if_empty
                && may_remove
                && (live_members.is_empty()
                    || live_members.iter().all(|rk| owned.contains_key(rk)));
            if delete && !created_by_rule {
                // Membership permission does not extend to an operator's collection.
                diff.to_remove.clear();
                return Ok(diff);
            }
            if delete {
                diff.to_add.clear();
                diff.to_remove.clear();
            }
            if dry_run {
                diff.deleted = delete;
                return Ok(diff);
            }
            if delete {
                retry_transient_transport("delete_collection", PLEX_TRANSPORT_CALL_TIMEOUT, || {
                    transport.delete_collection(&col.rating_key)
                })
                .await?;
                diff.deleted = true;
                replace_owned_members(
                    db,
                    &rule.id,
                    collection_name,
                    section_key,
                    &[],
                    Some((key, Value::Null)),
                    transport.job_claim(),
                )
                .await?;
                return Ok(diff);
            }

            let now = Utc::now();
            let mut receipt_dirty = false;
            if !diff.to_add.is_empty() {
                let added = retry_transient_transport(
                    "add_items_to_collection",
                    PLEX_TRANSPORT_BATCH_TIMEOUT,
                    || transport.add_items_to_collection(&mid, &col.rating_key, &diff.to_add),
                )
                .await?;
                if added != diff.to_add.len() {
                    return Err(MonarrError::Policy(
                        "Plex did not confirm all additions".into(),
                    ));
                }
                for m in desired_matches
                    .iter()
                    .filter(|m| diff.to_add.contains(&m.rating_key))
                {
                    owned.insert(
                        m.rating_key.clone(),
                        KometaCollectionMemberRow {
                            rule_id: rule.id.clone(),
                            collection_name: collection_name.to_string(),
                            plex_section_key: section_key.to_string(),
                            plex_collection_rating_key: Some(col.rating_key.clone()),
                            plex_item_rating_key: m.rating_key.clone(),
                            catalog_item_id: Some(m.catalog_item_id.clone()),
                            match_source: m.match_source.clone(),
                            synced_at: now,
                        },
                    );
                }
                let updated_receipt = json!({
                    "created": created_by_rule,
                    "members": owned.keys().collect::<Vec<_>>(),
                    "presentation_hash": receipt.get("presentation_hash").cloned().unwrap_or(Value::Null),
                });
                let member_rows: Vec<_> = owned.values().cloned().collect();
                replace_owned_members(
                    db,
                    &rule.id,
                    collection_name,
                    section_key,
                    &member_rows,
                    Some((key.clone(), updated_receipt)),
                    transport.job_claim(),
                )
                .await?;
                receipt_dirty = false;
            }

            let mut removed_any = false;
            for rk in &diff.to_remove {
                if let Err(e) = retry_transient_transport(
                    "remove_item_from_collection",
                    PLEX_TRANSPORT_CALL_TIMEOUT,
                    || transport.remove_item_from_collection(&col.rating_key, rk),
                )
                .await
                {
                    if removed_any {
                        let partial_receipt = json!({
                            "created": created_by_rule,
                            "members": owned.keys().collect::<Vec<_>>(),
                            "presentation_hash": receipt.get("presentation_hash").cloned().unwrap_or(Value::Null),
                        });
                        let member_rows: Vec<_> = owned.values().cloned().collect();
                        let _ = replace_owned_members(
                            db,
                            &rule.id,
                            collection_name,
                            section_key,
                            &member_rows,
                            Some((key.clone(), partial_receipt)),
                            transport.job_claim(),
                        )
                        .await;
                    }
                    return Err(e);
                }
                owned.remove(rk);
                removed_any = true;
                receipt_dirty = true;
            }
            if receipt_dirty {
                let updated_receipt = json!({
                    "created": created_by_rule,
                    "members": owned.keys().collect::<Vec<_>>(),
                    "presentation_hash": receipt.get("presentation_hash").cloned().unwrap_or(Value::Null),
                });
                let member_rows: Vec<_> = owned.values().cloned().collect();
                replace_owned_members(
                    db,
                    &rule.id,
                    collection_name,
                    section_key,
                    &member_rows,
                    Some((key.clone(), updated_receipt)),
                    transport.job_claim(),
                )
                .await?;
            }

            let has_pres_updates = presentation.summary.is_some()
                || presentation.sort_title.is_some()
                || presentation.collection_mode.is_some()
                || presentation.collection_order.is_some()
                || !presentation.labels.is_empty();
            if has_pres_updates {
                let pres_payload = json!({
                    "summary": presentation.summary,
                    "sort_title": presentation.sort_title,
                    "collection_mode": presentation.collection_mode,
                    "collection_order": presentation.collection_order,
                    "labels": presentation.labels,
                });
                let pres_hash = hex::encode(Sha256::digest(pres_payload.to_string().as_bytes()));
                let pres_changed = receipt.get("presentation_hash").and_then(Value::as_str)
                    != Some(pres_hash.as_str());
                if pres_changed {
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
                    let final_receipt = json!({
                        "created": created_by_rule,
                        "members": owned.keys().collect::<Vec<_>>(),
                        "presentation_hash": pres_hash,
                    });
                    super::claim::set_kv(db, transport.job_claim(), &key, &final_receipt).await?;
                }
            }
            return Ok(diff);
        }

        // Absent in Plex
        if desired_rks.len() < min_items {
            return Ok(diff);
        }
        diff.to_add = desired_rks.clone();
        if dry_run {
            diff.created = true;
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

        let now = Utc::now();
        let mut seen_member_rks = HashSet::with_capacity(desired_matches.len());
        let member_rows: Vec<KometaCollectionMemberRow> = desired_matches
            .iter()
            .filter(|m| {
                let rk = m.rating_key.trim();
                !rk.is_empty() && seen_member_rks.insert(rk.to_string())
            })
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
        let key = receipt_key(&mid, &created.rating_key);
        replace_owned_members(
            db,
            &rule.id,
            collection_name,
            section_key,
            &member_rows,
            Some((
                key.clone(),
                json!({"created": true, "members": desired_rks}),
            )),
            transport.job_claim(),
        )
        .await?;

        let has_pres_updates = presentation.summary.is_some()
            || presentation.sort_title.is_some()
            || presentation.collection_mode.is_some()
            || presentation.collection_order.is_some()
            || !presentation.labels.is_empty();
        if has_pres_updates {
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
            let pres_payload = json!({
                "summary": presentation.summary,
                "sort_title": presentation.sort_title,
                "collection_mode": presentation.collection_mode,
                "collection_order": presentation.collection_order,
                "labels": presentation.labels,
            });
            let pres_hash = hex::encode(Sha256::digest(pres_payload.to_string().as_bytes()));
            super::claim::set_kv(
                db,
                transport.job_claim(),
                &key,
                &json!({"created": true, "members": desired_rks, "presentation_hash": pres_hash}),
            )
            .await?;
        }
        Ok(diff)
    }
}

// ============================================================================
// Submodule 5: Pure-Rust Non-Destructive Poster Overlay Compositor (`overlays`)
// ============================================================================

pub mod overlays {
    use super::db::{
        clear_overlay_applied_and_receipt_claimed, get_kometa_overlay_state,
        upsert_kometa_overlay_state_claimed, upsert_overlay_state_and_receipt_claimed,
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

    /// Missing badge switches are off for operator and scheduled requests. Reject
    /// malformed switches instead of substituting the compositor's all-on defaults.
    pub fn selected_style(raw: &Value) -> Result<OverlayStyleConfig> {
        let mut style: OverlayStyleConfig = serde_json::from_value(raw.clone())
            .map_err(|e| MonarrError::Parse(format!("Invalid poster style: {e}")))?;
        let on = |k: &str| raw.get(k).and_then(Value::as_bool) == Some(true);
        style.show_resolution = on("show_resolution");
        style.show_hdr = on("show_hdr");
        style.show_audio = on("show_audio");
        style.show_audio_languages = on("show_audio_languages");
        style.show_ratings = on("show_ratings");
        style.show_status = on("show_status");
        style.show_top_250 = on("show_top_250");
        if !(style.show_resolution
            || style.show_hdr
            || style.show_audio
            || style.show_audio_languages
            || style.show_ratings
            || style.show_status
            || style.show_top_250)
        {
            return Err(MonarrError::Policy(
                "Select at least one poster badge.".into(),
            ));
        }
        if style
            .font_path
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty())
        {
            return Err(MonarrError::Policy(
                "custom overlay font_path is not permitted via API or rule JSON".into(),
            ));
        }
        Ok(style)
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
            // Language tags come from media files and need not be ASCII.
            other => other
                .get(..2)
                .map(str::to_ascii_uppercase)
                .unwrap_or_default(),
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

    const MAX_ORIGINAL_POSTER_BYTES: usize = 16 * 1024 * 1024;
    const STALE_TMP_MAX_AGE: Duration = Duration::from_secs(3600);
    const MAX_OVERLAY_WORKER_STDIN_BYTES: usize = 24 * 1024 * 1024;
    const MAX_OVERLAY_WORKER_STDOUT_BYTES: usize = 24 * 1024 * 1024;
    const OVERLAY_WORKER_TIMEOUT: Duration = Duration::from_secs(30);

    #[cfg(unix)]
    fn unix_nofollow_nonblock_flags() -> i32 {
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        {
            0x0100 | 0x0004 // O_NOFOLLOW | O_NONBLOCK
        }
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
        {
            0o400000 | 0o4000 // O_NOFOLLOW | O_NONBLOCK
        }
        #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
        {
            0o100000 | 0o4000 // O_NOFOLLOW | O_NONBLOCK
        }
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly",
            all(
                target_os = "linux",
                any(
                    target_arch = "x86_64",
                    target_arch = "x86",
                    target_arch = "aarch64",
                    target_arch = "arm"
                )
            )
        )))]
        {
            0
        }
    }

    fn open_regular_nofollow_read(path: &Path) -> Result<std::fs::File> {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(unix_nofollow_nonblock_flags());
        }
        let file = opts.open(path).map_err(|e| {
            MonarrError::NotFound(format!(
                "clean original '{}' unreadable: {e}",
                path.display()
            ))
        })?;
        let meta = file.metadata().map_err(|e| {
            MonarrError::NotFound(format!(
                "clean original '{}' unreadable: {e}",
                path.display()
            ))
        })?;
        if !meta.is_file() {
            return Err(MonarrError::Policy(format!(
                "refusing non-regular original poster file '{}'",
                path.display()
            )));
        }
        Ok(file)
    }

    fn fsync_dir(dir: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            let f = std::fs::File::open(dir)?;
            if let Err(e) = f.sync_all() {
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
                ) {
                    return Err(e.into());
                }
            }
        }
        #[cfg(not(unix))]
        let _ = dir;
        Ok(())
    }

    struct TempFileCleanup<'a> {
        path: &'a Path,
        armed: bool,
    }

    impl Drop for TempFileCleanup<'_> {
        fn drop(&mut self) {
            if self.armed {
                let _ = std::fs::remove_file(self.path);
            }
        }
    }

    fn compute_poster_luma16(bytes: &[u8]) -> Option<[u8; 256]> {
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_DECODE_WIDTH);
        limits.max_image_height = Some(MAX_DECODE_HEIGHT);
        limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
        let mut reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .ok()?;
        reader.limits(limits);
        let img = reader.decode().ok()?;
        let small = img.resize_exact(16, 16, FilterType::Triangle).to_luma8();
        let raw = small.into_raw();
        <[u8; 256]>::try_from(raw).ok()
    }

    pub(super) fn compute_poster_visual_sig(bytes: &[u8]) -> Option<String> {
        compute_poster_luma16(bytes).map(hex::encode)
    }

    fn visual_sig_matches_reencoded(expected_hex: &str, candidate_bytes: &[u8]) -> bool {
        let Ok(expected) = hex::decode(expected_hex) else {
            return false;
        };
        if expected.len() != 256 {
            return false;
        }
        let Some(actual) = compute_poster_luma16(candidate_bytes) else {
            return false;
        };
        let mut sum_diff = 0u64;
        let mut max_diff = 0u8;
        for (a, b) in expected.iter().zip(actual.iter()) {
            let d = a.abs_diff(*b);
            sum_diff += u64::from(d);
            if d > max_diff {
                max_diff = d;
            }
        }
        let mean_diff = sum_diff as f64 / 256.0;
        mean_diff <= 3.0 && max_diff <= 16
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
            let ext = match content_type {
                "image/png" => "png",
                "image/webp" => "webp",
                _ => "jpg",
            };
            if !rating_key.is_empty() && rating_key.chars().all(|c| c.is_ascii_alphanumeric()) {
                return format!("{rating_key}.{ext}");
            }
            let safe_rk: String = rating_key
                .chars()
                .take(64)
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            let digest = hex::encode(&Sha256::digest(rating_key.as_bytes())[..6]);
            format!("{safe_rk}_{digest}.{ext}")
        }

        pub fn resolve_path(&self, rel_path: &str) -> Result<PathBuf> {
            if rel_path.is_empty()
                || rel_path == "."
                || rel_path == ".."
                || rel_path.contains("..")
                || rel_path.contains('/')
                || rel_path.contains('\\')
                || rel_path.chars().any(|c| c.is_control())
            {
                return Err(MonarrError::Policy(
                    "invalid original poster rel_path".into(),
                ));
            }
            Ok(self.dir.join(rel_path))
        }

        pub fn write_atomic(&self, rel_path: &str, bytes: &[u8]) -> Result<String> {
            use std::io::Write as _;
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
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600)
                    .custom_flags(unix_nofollow_nonblock_flags());
            }
            let mut file = opts.open(&tmp)?;
            let mut cleanup = TempFileCleanup {
                path: &tmp,
                armed: true,
            };
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &target)?;
            cleanup.armed = false;
            fsync_dir(&self.dir)?;
            Ok(sha256_hex(bytes))
        }

        pub fn read(&self, rel_path: &str) -> Result<Vec<u8>> {
            use std::io::Read as _;
            let path = self.resolve_path(rel_path)?;
            let file = open_regular_nofollow_read(&path)?;
            let mut buf = Vec::new();
            file.take((MAX_ORIGINAL_POSTER_BYTES as u64) + 1)
                .read_to_end(&mut buf)
                .map_err(|e| {
                    MonarrError::NotFound(format!(
                        "clean original '{}' unreadable: {e}",
                        path.display()
                    ))
                })?;
            if buf.len() > MAX_ORIGINAL_POSTER_BYTES {
                return Err(MonarrError::Policy(format!(
                    "original poster '{}' exceeds {} byte cap",
                    path.display(),
                    MAX_ORIGINAL_POSTER_BYTES
                )));
            }
            Ok(buf)
        }

        pub fn total_bytes(&self) -> u64 {
            let Ok(rd) = std::fs::read_dir(&self.dir) else {
                return 0;
            };
            rd.flatten()
                .filter_map(|e| {
                    let meta = std::fs::symlink_metadata(e.path()).ok()?;
                    meta.is_file().then_some(meta.len())
                })
                .sum()
        }

        /// Sum on-disk original poster bytes strictly for the given attributed `rel_paths`.
        /// Foreign, hidden, temporary, or unattributable files in `originals` are never counted.
        pub fn attributed_bytes<'a, I>(&self, rel_paths: I) -> u64
        where
            I: IntoIterator<Item = &'a str>,
        {
            let mut seen = HashSet::new();
            let mut total = 0u64;
            for rel in rel_paths {
                let trimmed = rel.trim();
                if trimmed.is_empty() || !seen.insert(trimmed) {
                    continue;
                }
                if let Ok(path) = self.resolve_path(trimmed) {
                    if let Ok(meta) = std::fs::symlink_metadata(&path) {
                        if meta.is_file() {
                            total = total.saturating_add(meta.len());
                        }
                    }
                }
            }
            total
        }

        pub fn prune_unreferenced(&self, active_rel_paths: &HashSet<String>) -> Result<usize> {
            let mut removed = 0usize;
            let now = std::time::SystemTime::now();
            if let Ok(rd) = std::fs::read_dir(&self.dir) {
                for ent in rd.flatten() {
                    let name = ent.file_name().to_string_lossy().to_string();
                    if name.starts_with(".tmp-") {
                        let path = ent.path();
                        if let Ok(meta) = std::fs::symlink_metadata(&path) {
                            let stale = meta
                                .modified()
                                .ok()
                                .and_then(|m| now.duration_since(m).ok())
                                .is_some_and(|age| age >= STALE_TMP_MAX_AGE);
                            if meta.is_file() && stale && std::fs::remove_file(&path).is_ok() {
                                removed += 1;
                            }
                        }
                    }
                }
            }
            let mut total = self.total_bytes();
            if total <= self.max_bytes {
                return Ok(removed);
            }
            let mut candidates = Vec::new();
            for ent in std::fs::read_dir(&self.dir)?.flatten() {
                let name = ent.file_name().to_string_lossy().to_string();
                if name.starts_with(".tmp-") || active_rel_paths.contains(&name) {
                    continue;
                }
                let path = ent.path();
                if let Ok(meta) = std::fs::symlink_metadata(&path) {
                    if meta.is_file() {
                        candidates.push((
                            path,
                            meta.len(),
                            meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                        ));
                    }
                }
            }
            candidates.sort_by_key(|c| c.2);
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
        pub(super) originals: OverlayOriginalsStore,
        admission: SharedAdmissionController,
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
                custom_font_bytes: None,
                preview_cache: Arc::new(Mutex::new(LruCache::new(PREVIEW_CACHE_CAP))),
            }
        }

        pub fn with_font_bytes(mut self, font_bytes: Vec<u8>) -> Self {
            self.custom_font_bytes = Some(Arc::new(font_bytes));
            self
        }

        pub fn verified_original(&self, st: &KometaOverlayStateRow) -> Result<Vec<u8>> {
            let bytes = self.originals.read(&st.original_rel_path)?;
            let ct = validate_image_magic(&bytes)
                .ok_or_else(|| MonarrError::Storage("Invalid backup image".into()))?;
            if OverlayOriginalsStore::sanitized_rel_path(&st.plex_item_rating_key, ct)
                != st.original_rel_path
                || sha256_hex(&bytes) != st.original_sha256
            {
                return Err(MonarrError::Storage(
                    "Original poster identity or checksum changed".into(),
                ));
            }
            Ok(bytes)
        }

        pub fn originals_store(&self) -> &OverlayOriginalsStore {
            &self.originals
        }

        /// Decode and composite in one medium slot. Taking another slot for
        /// decode would deadlock a single-CPU or memory-constrained controller.
        pub async fn render_poster(
            &self,
            source_bytes: Vec<u8>,
            signals: OverlaySignals,
            style: OverlayStyleConfig,
        ) -> Result<Vec<u8>> {
            let permit = self.admission.acquire(AdmissionKind::OverlayRender).await?;

            let font_bytes = match self.custom_font_bytes.clone() {
                Some(b) => Some(b),
                None => {
                    if style
                        .font_path
                        .as_deref()
                        .is_some_and(|p| !p.trim().is_empty())
                    {
                        return Err(MonarrError::Policy(
                            "custom overlay font_path is not permitted via API or rule JSON".into(),
                        ));
                    }
                    None
                }
            };

            // On memory-constrained 256 MiB hosts, offload image decode/composite to a short-lived
            // `monarr worker-render-overlay` subprocess so the kernel reclaims 100% of burst arenas on exit.
            // Fail closed on subprocess error rather than risking an in-process OOM kill.
            let use_subprocess = self.admission.memory_budget().constrained_256m
                && std::env::var("MONARR_OVERLAY_SUBPROCESS").ok().as_deref() != Some("0");
            if use_subprocess {
                let req = OverlayWorkerRequest::from_parts(
                    &source_bytes,
                    signals.clone(),
                    style.clone(),
                    font_bytes.as_deref().map(Vec::as_slice),
                );
                let _permit = permit;
                return render_overlay_in_subprocess(&req).await;
            }

            tokio::task::spawn_blocking(move || {
                // A cancelled caller cannot interrupt a blocking render.
                let _permit = permit;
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

        async fn fetch_and_prepare_original(
            &self,
            db: &Database,
            transport: &dyn PlexCollectionTransport,
            plex_item: &PlexItemRow,
            max_w: u32,
            max_h: u32,
            dry_run: bool,
        ) -> Result<(String, String, Option<Vec<u8>>)> {
            let thumb = plex_item
                .thumb_path
                .as_deref()
                .ok_or_else(|| MonarrError::NotFound("plex item missing thumb_path".into()))?;
            let (bytes, ct) =
                fetch_overlay_poster_with_retry(transport, thumb, max_w, max_h).await?;
            let rel = OverlayOriginalsStore::sanitized_rel_path(&plex_item.rating_key, &ct);
            let (sha, bytes) = if dry_run {
                validate_image_magic(&bytes).ok_or_else(|| {
                    MonarrError::Parse("refusing to backup invalid poster bytes".into())
                })?;
                let _ = self.originals.resolve_path(&rel)?;
                (sha256_hex(&bytes), bytes)
            } else if let Some(claim) = transport.job_claim() {
                let originals = self.originals.clone();
                let rel_c = rel.clone();
                super::claim::guarded_write(db, Some(claim), move |_tx| {
                    let sha = originals.write_atomic(&rel_c, &bytes)?;
                    Ok((sha, bytes))
                })
                .await?
            } else {
                let sha = self.originals.write_atomic(&rel, &bytes)?;
                (sha, bytes)
            };
            Ok((rel, sha, Some(bytes)))
        }

        /// Idempotent, non-destructive overlay apply for one Plex item:
        /// - Hash-skips (`0` decodes, `0` Plex HTTP calls) when unchanged
        /// - Backs up clean original before first composite
        /// - Preserves and holds remote poster edits after apply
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
            self.apply_reviewed_overlay(
                db,
                transport,
                plex_item,
                catalog_item,
                details,
                style,
                dry_run,
                None,
            )
            .await
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn apply_reviewed_overlay(
            &self,
            db: &Database,
            transport: &dyn PlexCollectionTransport,
            plex_item: &PlexItemRow,
            catalog_item: &CatalogItem,
            details: Option<&MediaInfoDetailsRecord>,
            style: &OverlayStyleConfig,
            dry_run: bool,
            expected_hash: Option<&str>,
        ) -> Result<OverlayApplyResult> {
            if catalog_item.kind.is_restricted() {
                return Err(MonarrError::NotFound(format!(
                    "catalog item '{}' not found",
                    catalog_item.id
                )));
            }
            if !dry_run {
                if let Some(reason) = transport.should_defer_maintenance() {
                    return Err(MonarrError::Policy(format!(
                        "plex maintenance deferred during active playback: {reason}"
                    )));
                }
            }
            if super::db::is_catalog_artwork_pinned(db, &catalog_item.id).await? {
                return Err(MonarrError::Policy(
                    "held_pinned_artwork: catalog artwork is pinned; refusing to apply overlay"
                        .into(),
                ));
            }

            let signals = OverlaySignals::from_item_and_mediainfo(catalog_item, details);
            let mi_fp = details.and_then(|d| d.mediainfo_fingerprint.as_deref());
            let active_badge_texts: Vec<String> = signals
                .active_badges(style)
                .into_iter()
                .map(|b| b.text)
                .collect();

            if active_badge_texts.is_empty() {
                return Err(MonarrError::Policy(
                    "The chosen badges have no matching metadata for this poster.".into(),
                ));
            }
            let receipt_key = format!(
                "kometa.overlay.receipt.{}",
                hex::encode(Sha256::digest(plex_item.rating_key.as_bytes()))
            );
            let mut existing_state = get_kometa_overlay_state(db, &plex_item.rating_key).await?;

            if let Some(st) = &existing_state {
                if st.catalog_item_id.as_deref() != Some(catalog_item.id.as_str())
                    || st.plex_section_key != plex_item.section_key
                {
                    return Err(MonarrError::Policy(
                        "Poster backup belongs to a different library item.".into(),
                    ));
                }
            }
            // Detect whether Plex poster changed externally or needs initial clean backup.
            let max_w = style.canvas_width.clamp(400, 1200);
            let max_h = style.canvas_height.clamp(600, 1800);
            let receipt = db.get_kv(&receipt_key).await?;
            if let Some(st) = &mut existing_state {
                // The path carries a timestamp, so it changes with every metadata refresh. Only
                // another picture is an edit.
                if let (Some(_), Some(applied), Some(listed)) = (
                    &st.applied_hash,
                    &st.applied_plex_thumb_path,
                    &plex_item.thumb_path,
                ) {
                    if (applied != listed || is_held(st))
                        && shows_applied_poster(transport, listed, receipt.as_ref()).await?
                    {
                        st.applied_plex_thumb_path = Some(listed.clone());
                        st.last_error = None;
                        if !dry_run {
                            upsert_kometa_overlay_state_claimed(db, transport.job_claim(), st)
                                .await?;
                        }
                    }
                }
            }
            let mut original_thumb = existing_state
                .as_ref()
                .and_then(|s| s.original_plex_thumb_path.clone())
                .or_else(|| plex_item.thumb_path.clone());
            let (rel_path, original_sha256, original_bytes_opt) = match existing_state.as_ref() {
                Some(st) if is_held(st) => {
                    return Err(MonarrError::Policy(
                        st.last_error
                            .clone()
                            .unwrap_or_else(|| "held_remote_poster_edit".to_string()),
                    ));
                }
                Some(st)
                    if st.applied_hash.is_some()
                        && st.applied_plex_thumb_path.is_some()
                        && plex_item.thumb_path.is_some()
                        && st.applied_plex_thumb_path != plex_item.thumb_path =>
                {
                    // Remote poster edit detected after apply -> preserve remote edit and hold.
                    let msg = "held_remote_poster_edit: remote poster changed after apply; preserving remote edit";
                    if !dry_run {
                        let mut err_row = st.clone();
                        err_row.last_error = Some(msg.to_string());
                        err_row.updated_at = Utc::now();
                        let _ = upsert_kometa_overlay_state_claimed(
                            db,
                            transport.job_claim(),
                            &err_row,
                        )
                        .await;
                    }
                    return Err(MonarrError::Policy(msg.into()));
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
                    // Recover interrupted apply if a pending receipt matches the remote poster digest.
                    if st.applied_hash.is_none() {
                        if let Some(receipt) = &receipt {
                            if receipt.get("status").and_then(Value::as_str) == Some("pending") {
                                if let (Some(pending_sha), Some(pending_hash), Some(thumb)) = (
                                    receipt.get("pending_poster_sha256").and_then(Value::as_str),
                                    receipt.get("pending_applied_hash").and_then(Value::as_str),
                                    plex_item.thumb_path.as_deref(),
                                ) {
                                    if let Ok((remote_bytes, _)) = fetch_overlay_poster_with_retry(
                                        transport, thumb, max_w, max_h,
                                    )
                                    .await
                                    {
                                        let remote_sha = sha256_hex(&remote_bytes);
                                        let thumb_changed = st
                                            .original_plex_thumb_path
                                            .as_deref()
                                            .is_some_and(|orig| orig != thumb);
                                        let matches_pending = remote_sha == pending_sha
                                            || receipt
                                                .get("pending_transcoded_sha256")
                                                .and_then(Value::as_str)
                                                == Some(remote_sha.as_str())
                                            || (thumb_changed
                                                && receipt
                                                    .get("pending_plex_thumb_path")
                                                    .and_then(Value::as_str)
                                                    == Some(thumb))
                                            || (thumb_changed
                                                && receipt
                                                    .get("pending_visual_sig")
                                                    .and_then(Value::as_str)
                                                    .is_some_and(|sig| {
                                                        visual_sig_matches_reencoded(
                                                            sig,
                                                            &remote_bytes,
                                                        )
                                                    }));
                                        if matches_pending {
                                            let now = Utc::now();
                                            let finalized_badges: Vec<String> = receipt
                                                .get("applied_badges")
                                                .and_then(|v| {
                                                    serde_json::from_value(v.clone()).ok()
                                                })
                                                .unwrap_or_else(|| active_badge_texts.clone());
                                            if !dry_run {
                                                let mut fin = st.clone();
                                                fin.applied_hash = Some(pending_hash.to_string());
                                                fin.applied_badges = finalized_badges.clone();
                                                fin.applied_plex_thumb_path =
                                                    plex_item.thumb_path.clone();
                                                fin.applied_at = Some(now);
                                                fin.last_error = None;
                                                fin.updated_at = now;
                                                let applied_receipt = json!({
                                                    "status": "applied",
                                                    "original_sha256": st.original_sha256,
                                                    "applied_hash": pending_hash,
                                                    "applied_poster_sha256": pending_sha,
                                                    "applied_transcoded_sha256": remote_sha,
                                                    "applied_plex_thumb_path": plex_item.thumb_path,
                                                    "applied_badges": finalized_badges,
                                                    "updated_at": now.to_rfc3339(),
                                                });
                                                upsert_overlay_state_and_receipt_claimed(
                                                    db,
                                                    transport.job_claim(),
                                                    &fin,
                                                    Some((&receipt_key, &applied_receipt)),
                                                )
                                                .await?;
                                            }
                                            if pending_hash == computed {
                                                return Ok(OverlayApplyResult {
                                                    rating_key: plex_item.rating_key.clone(),
                                                    skipped_unchanged: true,
                                                    uploaded: false,
                                                    applied_hash: computed,
                                                    badges: active_badge_texts,
                                                    new_thumb_path: plex_item.thumb_path.clone(),
                                                });
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Safety invariant: if applied_hash is set and clean original file is missing,
                    // refuse to composite onto an already-badged Plex poster!
                    match self.originals.read(&st.original_rel_path) {
                        Ok(bytes) if sha256_hex(&bytes) != st.original_sha256 => {
                            return Err(MonarrError::Storage(
                                "Original poster checksum changed.".into(),
                            ))
                        }
                        Ok(bytes)
                            if replaced_since_restore(
                                transport,
                                st,
                                plex_item.thumb_path.as_deref(),
                                receipt.as_ref(),
                                &bytes,
                                (max_w, max_h),
                            )
                            .await? =>
                        {
                            original_thumb = plex_item.thumb_path.clone();
                            self.fetch_and_prepare_original(
                                db, transport, plex_item, max_w, max_h, dry_run,
                            )
                            .await?
                        }
                        Ok(bytes) => (
                            st.original_rel_path.clone(),
                            st.original_sha256.clone(),
                            Some(bytes),
                        ),
                        Err(_) if st.applied_hash.is_some() => {
                            if !dry_run {
                                let mut err_row = st.clone();
                                err_row.last_error = Some(
                                    "needs_original_refresh: clean original missing; refusing to stack overlay"
                                        .to_string(),
                                );
                                err_row.updated_at = Utc::now();
                                let _ = upsert_kometa_overlay_state_claimed(
                                    db,
                                    transport.job_claim(),
                                    &err_row,
                                )
                                .await;
                            }
                            return Err(MonarrError::Policy(
                                "needs_original_refresh: clean original backup missing; refusing to stack overlay"
                                    .into(),
                            ));
                        }
                        Err(_) => {
                            self.fetch_and_prepare_original(
                                db, transport, plex_item, max_w, max_h, dry_run,
                            )
                            .await?
                        }
                    }
                }
                None => {
                    self.fetch_and_prepare_original(db, transport, plex_item, max_w, max_h, dry_run)
                        .await?
                }
            };

            let applied_hash =
                compute_applied_overlay_hash(&original_sha256, &signals, style, mi_fp);
            if expected_hash.is_some_and(|expected| expected != applied_hash) {
                return Err(MonarrError::Policy(
                    "Poster or badge data changed. Preview again.".into(),
                ));
            }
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
            let rendered_sha256 = sha256_hex(&rendered_jpeg);
            let pending_visual_sig = compute_poster_visual_sig(&rendered_jpeg);
            let pending_at = Utc::now();
            let pending_receipt = json!({
                "status": "pending",
                "original_sha256": original_sha256,
                "original_plex_thumb_path": original_thumb,
                "pending_applied_hash": applied_hash,
                "pending_poster_sha256": rendered_sha256,
                "pending_visual_sig": pending_visual_sig,
                "applied_badges": active_badge_texts,
                "updated_at": pending_at.to_rfc3339(),
            });
            upsert_overlay_state_and_receipt_claimed(
                db,
                transport.job_claim(),
                &KometaOverlayStateRow {
                    plex_item_rating_key: plex_item.rating_key.clone(),
                    plex_section_key: plex_item.section_key.clone(),
                    catalog_item_id: Some(catalog_item.id.clone()),
                    original_rel_path: rel_path.clone(),
                    original_sha256: original_sha256.clone(),
                    original_plex_thumb_path: original_thumb.clone(),
                    applied_hash: existing_state.as_ref().and_then(|s| s.applied_hash.clone()),
                    applied_badges: existing_state
                        .as_ref()
                        .map(|s| s.applied_badges.clone())
                        .unwrap_or_default(),
                    applied_plex_thumb_path: existing_state
                        .as_ref()
                        .and_then(|s| s.applied_plex_thumb_path.clone()),
                    applied_at: existing_state.as_ref().and_then(|s| s.applied_at),
                    last_error: None,
                    updated_at: pending_at,
                },
                Some((&receipt_key, &pending_receipt)),
            )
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

            // Capture Plex's post-upload /photo/:/transcode digest so subsequent rollbacks
            // verify against the transcoded bytes Plex actually serves rather than failing
            // on deterministic JPEG re-encoding differences.
            let applied_transcoded_sha256 = if let Some(ref uploaded_thumb) = new_thumb {
                match fetch_overlay_poster_with_retry(transport, uploaded_thumb, 1200, 1800).await {
                    Ok((readback_bytes, _)) => Some(sha256_hex(&readback_bytes)),
                    Err(e) => {
                        debug!(
                            rating_key = %plex_item.rating_key,
                            error = %e,
                            "post-upload poster readback unavailable; falling back to local digest"
                        );
                        None
                    }
                }
            } else {
                None
            };

            let now = Utc::now();
            let final_thumb = new_thumb.clone().or_else(|| plex_item.thumb_path.clone());
            let applied_receipt = json!({
                "status": "applied",
                "original_sha256": original_sha256,
                "applied_hash": applied_hash,
                "applied_poster_sha256": rendered_sha256,
                "applied_transcoded_sha256": applied_transcoded_sha256,
                "applied_plex_thumb_path": final_thumb,
                "applied_badges": active_badge_texts,
                "updated_at": now.to_rfc3339(),
            });
            upsert_overlay_state_and_receipt_claimed(
                db,
                transport.job_claim(),
                &KometaOverlayStateRow {
                    plex_item_rating_key: plex_item.rating_key.clone(),
                    plex_section_key: plex_item.section_key.clone(),
                    catalog_item_id: Some(catalog_item.id.clone()),
                    original_rel_path: rel_path,
                    original_sha256: original_sha256.clone(),
                    original_plex_thumb_path: original_thumb,
                    applied_hash: Some(applied_hash.clone()),
                    applied_badges: active_badge_texts.clone(),
                    applied_plex_thumb_path: final_thumb.clone(),
                    applied_at: Some(now),
                    last_error: None,
                    updated_at: now,
                },
                Some((&receipt_key, &applied_receipt)),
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
        /// Refuses rollback if the remote poster was edited after overlay apply.
        pub async fn revert_overlay_for_item(
            &self,
            db: &Database,
            transport: &dyn PlexCollectionTransport,
            rating_key: &str,
            dry_run: bool,
        ) -> Result<bool> {
            if !dry_run {
                if let Some(reason) = transport.should_defer_maintenance() {
                    return Err(MonarrError::Policy(format!(
                        "plex maintenance deferred during active playback: {reason}"
                    )));
                }
            }
            let Some(st) = get_kometa_overlay_state(db, rating_key).await? else {
                return Ok(false);
            };
            if st.applied_hash.is_none() {
                return Ok(false);
            }
            let listed_thumb = db
                .get_plex_item_by_rating_key(rating_key)
                .await?
                .and_then(|item| item.thumb_path);
            let receipt_key = format!(
                "kometa.overlay.receipt.{}",
                hex::encode(Sha256::digest(rating_key.as_bytes()))
            );
            let receipt = db.get_kv(&receipt_key).await?;
            if let Some(applied_thumb) = &st.applied_plex_thumb_path {
                let thumb = listed_thumb.as_ref().unwrap_or(applied_thumb);
                // Without a checksum only an unchanged path shows that it is still our poster.
                let unmoved = thumb == applied_thumb && !is_held(&st);
                let ours = if unmoved && !has_applied_digest(receipt.as_ref()) {
                    true
                } else {
                    match shows_applied_poster(transport, thumb, receipt.as_ref()).await {
                        Err(MonarrError::NotFound(_)) => unmoved,
                        shown => shown?,
                    }
                };
                if !ours {
                    let msg = "held_remote_poster_edit: remote poster changed after apply; refusing rollback";
                    if !dry_run {
                        let mut err_row = st.clone();
                        err_row.last_error = Some(msg.to_string());
                        err_row.updated_at = Utc::now();
                        let _ = upsert_kometa_overlay_state_claimed(
                            db,
                            transport.job_claim(),
                            &err_row,
                        )
                        .await;
                    }
                    return Err(MonarrError::Policy(msg.into()));
                }
            }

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
            let restored_thumb = super::sync::retry_transient_transport(
                "revert_upload_poster",
                Duration::from_secs(30),
                || transport.upload_poster(rating_key, clean_bytes.clone(), ct),
            )
            .await?;
            let reverted_receipt = json!({
                "status": "reverted",
                "original_sha256": st.original_sha256,
                "reverted_at": Utc::now().to_rfc3339(),
            });
            clear_overlay_applied_and_receipt_claimed(
                db,
                transport.job_claim(),
                rating_key,
                restored_thumb,
                Some((&receipt_key, &reverted_receipt)),
            )
            .await?;
            Ok(true)
        }
    }

    /// Whether the poster was found to be changed by someone else.
    fn is_held(st: &KometaOverlayStateRow) -> bool {
        st.last_error
            .as_deref()
            .is_some_and(|e| e.starts_with("held_remote_poster_edit"))
    }

    /// The checksums of the poster that was applied, as uploaded and as Plex serves it.
    fn applied_digests(receipt: Option<&Value>) -> impl Iterator<Item = &str> {
        ["applied_poster_sha256", "applied_transcoded_sha256"]
            .into_iter()
            .filter_map(move |key| receipt?.get(key)?.as_str())
    }

    fn has_applied_digest(receipt: Option<&Value>) -> bool {
        applied_digests(receipt).next().is_some()
    }

    /// Whether Plex still shows the poster that was applied, whatever its path is now.
    async fn shows_applied_poster(
        transport: &dyn PlexCollectionTransport,
        thumb: &str,
        receipt: Option<&Value>,
    ) -> Result<bool> {
        if !has_applied_digest(receipt) {
            return Ok(false);
        }
        let (bytes, _) = fetch_overlay_poster_with_retry(transport, thumb, 1200, 1800).await?;
        let sha = sha256_hex(&bytes);
        let same = applied_digests(receipt).any(|digest| digest == sha);
        Ok(same)
    }

    /// Whether someone chose another poster after the saved original was put back.
    async fn replaced_since_restore(
        transport: &dyn PlexCollectionTransport,
        st: &KometaOverlayStateRow,
        thumb: Option<&str>,
        receipt: Option<&Value>,
        original: &[u8],
        (max_w, max_h): (u32, u32),
    ) -> Result<bool> {
        let restored = receipt.and_then(|r| r.get("status")?.as_str()) == Some("reverted");
        let Some(thumb) = thumb.filter(|t| st.original_plex_thumb_path.as_deref() != Some(t))
        else {
            return Ok(false);
        };
        if st.applied_hash.is_some() || !restored {
            return Ok(false);
        }
        let (bytes, _) = fetch_overlay_poster_with_retry(transport, thumb, max_w, max_h).await?;
        Ok(!compute_poster_visual_sig(original)
            .is_some_and(|sig| visual_sig_matches_reencoded(&sig, &bytes)))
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
        std::io::stdin()
            .take((MAX_OVERLAY_WORKER_STDIN_BYTES as u64) + 1)
            .read_to_string(&mut input)?;
        let resp = if input.len() > MAX_OVERLAY_WORKER_STDIN_BYTES {
            OverlayWorkerResponse {
                ok: false,
                jpeg_b64: None,
                error: Some(format!(
                    "overlay worker stdin exceeded {MAX_OVERLAY_WORKER_STDIN_BYTES} byte cap"
                )),
            }
        } else {
            match serde_json::from_str::<OverlayWorkerRequest>(&input)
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
            }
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
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let payload = serde_json::to_vec(req)
            .map_err(|e| MonarrError::Internal(format!("overlay req serialize failed: {e}")))?;
        if payload.len() > MAX_OVERLAY_WORKER_STDIN_BYTES {
            return Err(MonarrError::Policy(format!(
                "overlay worker payload ({} bytes) exceeds {MAX_OVERLAY_WORKER_STDIN_BYTES} byte cap",
                payload.len()
            )));
        }
        let exe = std::env::current_exe()?;
        let mut child = tokio::process::Command::new(exe)
            .arg("worker-render-overlay")
            .kill_on_drop(true)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take();
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let result = tokio::time::timeout(OVERLAY_WORKER_TIMEOUT, async move {
            if let Some(mut si) = stdin.take() {
                si.write_all(&payload).await?;
                si.shutdown().await?;
                drop(si);
            }
            let mut out_bytes = Vec::new();
            let mut err_bytes = Vec::new();
            let read_out = async {
                if let Some(so) = stdout.take() {
                    so.take((MAX_OVERLAY_WORKER_STDOUT_BYTES as u64) + 1)
                        .read_to_end(&mut out_bytes)
                        .await?;
                }
                Ok::<_, std::io::Error>(out_bytes)
            };
            let read_err = async {
                if let Some(se) = stderr.take() {
                    se.take(64 * 1024).read_to_end(&mut err_bytes).await?;
                }
                Ok::<_, std::io::Error>(err_bytes)
            };
            let (out_res, err_res, status_res) = tokio::join!(read_out, read_err, child.wait());
            Ok::<_, std::io::Error>((out_res?, err_res?, status_res?))
        })
        .await
        .map_err(|_| {
            MonarrError::Network(format!(
                "worker-render-overlay timed out after {}s",
                OVERLAY_WORKER_TIMEOUT.as_secs()
            ))
        })??;
        let (out_bytes, _err_bytes, status) = result;
        if out_bytes.len() > MAX_OVERLAY_WORKER_STDOUT_BYTES {
            return Err(MonarrError::Policy(format!(
                "worker-render-overlay stdout exceeded {MAX_OVERLAY_WORKER_STDOUT_BYTES} byte cap"
            )));
        }
        if !status.success() {
            return Err(MonarrError::Internal(format!(
                "worker-render-overlay exited with status {status}"
            )));
        }
        let parsed: OverlayWorkerResponse = serde_json::from_slice(&out_bytes).map_err(|e| {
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
        Self::new_with_admission(cfg, db, SharedAdmissionController::detect())
    }

    pub fn new_with_admission(
        cfg: CollectionsModuleConfig,
        db: Database,
        admission: SharedAdmissionController,
    ) -> Self {
        let http_pool = HttpClientPool::default();
        let http = http_pool.public_no_redirect().clone();
        let originals_dir = std::env::temp_dir().join("monarr-kometa-originals");
        let originals =
            overlays::OverlayOriginalsStore::new_lazy(originals_dir, cfg.originals_max_mb);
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
        self.http = pool.public_no_redirect().clone();
        self.has_custom_http = false;
        self.http_pool = pool;
        self
    }

    fn plex_http_client_for_url(&self, base_url: &str) -> &reqwest::Client {
        if self.has_custom_http {
            &self.http
        } else if monarr_kernel::http::validate_http_url_with_policy(
            base_url,
            monarr_kernel::http::IpScopePolicy::PublicOnly,
        )
        .is_err()
        {
            self.http_pool.no_redirect_lan_safe()
        } else {
            self.http_pool.public_no_redirect()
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
                    let redacted = monarr_kernel::http::redact_error(&e);
                    if is_transient_err && attempt == 0 {
                        attempt += 1;
                        debug!(
                            op = op_label,
                            url = %safe_url,
                            error = %redacted,
                            "retrying transient plex HTTP transport error"
                        );
                        tokio::time::sleep(PLEX_HTTP_RETRY_BACKOFF).await;
                        continue;
                    }
                    return Err(MonarrError::Network(format!(
                        "{op_label} '{safe_url}' failed: {redacted}"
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
        self.compositor.originals = originals;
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
            let quality = rule.query_filter.strip_prefix("quality:");
            let quality = quality.map(str::to_ascii_lowercase);
            // Look the files up once, not once for every title.
            let with_quality: HashSet<&str> = files
                .iter()
                .filter(|f| {
                    quality.as_deref().is_some_and(|ql| {
                        f.quality_label.to_ascii_lowercase().contains(ql)
                            || (ql == "uhd" && f.quality_label.contains("2160"))
                    })
                })
                .map(|f| f.catalog_item_id.as_str())
                .collect();
            for item in items.iter().filter(|i| i.kind == rule.media_kind) {
                let matches = if let Some(yr_s) = rule.query_filter.strip_prefix("year>=") {
                    yr_s.parse::<u16>()
                        .is_ok_and(|min_y| item.year.is_some_and(|y| y >= min_y))
                } else if let Some(st) = rule.query_filter.strip_prefix("status:") {
                    item.status.eq_ignore_ascii_case(st)
                } else if let Some(ql) = quality.as_deref() {
                    item.quality_profile.to_ascii_lowercase().contains(ql)
                        || with_quality.contains(item.id.as_str())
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
        let _ = cfg;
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

        if !effective_dry_run {
            monarr_kernel::http::validate_http_url_with_policy(
                &base_url,
                monarr_kernel::http::IpScopePolicy::AllowPrivateButBlockMetadata,
            )?;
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

        const MAX_PLEX_SECTION_BYTES: usize = 4 * 1024 * 1024;
        let payload: serde_json::Value =
            monarr_kernel::http::read_bounded_json(resp, MAX_PLEX_SECTION_BYTES).await?;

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
            let expr_opt = rules::checked_filter(&rule.builder_config_json)?;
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
        } else if rule.builder_type == "awards" {
            let spec = rule
                .builder_config_json
                .get("spec")
                .unwrap_or(&rule.builder_config_json);
            let spec_tokens: Vec<String> = match spec {
                Value::String(s) => s
                    .split(',')
                    .map(|t| t.trim().to_ascii_lowercase())
                    .filter(|t| !t.is_empty())
                    .collect(),
                Value::Array(arr) => arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|t| t.trim().to_ascii_lowercase())
                    .filter(|t| !t.is_empty())
                    .collect(),
                Value::Object(map) => map
                    .get("event")
                    .or_else(|| map.get("award"))
                    .and_then(Value::as_str)
                    .map(|s| vec![s.trim().to_ascii_lowercase()])
                    .unwrap_or_default(),
                Value::Bool(true) => vec!["oscar".to_string()],
                _ => Vec::new(),
            };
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
                let matched_award =
                    item.metadata_json.get("awards").is_some_and(|aw| match aw {
                        Value::Bool(b) => *b,
                        Value::String(s) => {
                            let sl = s.to_ascii_lowercase();
                            spec_tokens.is_empty() || spec_tokens.iter().any(|tok| sl.contains(tok))
                        }
                        Value::Array(arr) => {
                            !arr.is_empty()
                                && (spec_tokens.is_empty()
                                    || arr.iter().any(|v| {
                                        v.as_str().is_some_and(|s| {
                                            let sl = s.to_ascii_lowercase();
                                            spec_tokens.iter().any(|tok| sl.contains(tok))
                                        })
                                    }))
                        }
                        Value::Object(m) => {
                            let won = m.get("wins").and_then(Value::as_u64).unwrap_or(0) > 0
                                || m.get("oscar_wins").and_then(Value::as_u64).unwrap_or(0) > 0
                                || m.get("won").and_then(Value::as_bool) == Some(true);
                            if !won {
                                false
                            } else if spec_tokens.is_empty() {
                                true
                            } else {
                                let blob = aw.to_string().to_ascii_lowercase();
                                spec_tokens.iter().any(|tok| blob.contains(tok))
                            }
                        }
                        _ => false,
                    }) || (item.metadata_json.get("oscars").and_then(Value::as_bool) == Some(true)
                        && (spec_tokens.is_empty()
                            || spec_tokens.iter().any(|tok| tok.contains("oscar"))));
                if matched_award {
                    desired_items.push(item.clone());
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
        let all_rules =
            db::list_kometa_rules(&self.db, Some("collection"), rule_ids.is_none()).await?;
        let rules: Vec<db::KometaRuleRow> = match rule_ids {
            Some(ids) => all_rules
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
            rules::validate_rule(rule)?;
            let target_kind = MediaKind::parse(&rule.media_kind)
                .ok_or_else(|| MonarrError::Parse("Unsupported library kind".into()))?;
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

        let all_rules = db::list_kometa_rules(
            &self.db,
            Some("collection"),
            !effective_dry_run || rule_ids.is_none(),
        )
        .await?;
        let rules: Vec<db::KometaRuleRow> = match rule_ids {
            Some(ids) => all_rules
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
        let mut first_error = None;

        for rule in &rules {
            let checked = rules::validate_rule(rule).and_then(|()| {
                MediaKind::parse(&rule.media_kind)
                    .ok_or_else(|| MonarrError::Parse("Unsupported library kind".into()))
            });
            let target_kind = match checked {
                Ok(kind) => kind,
                Err(err) => {
                    warn!(rule_id = %rule.id, error = %err, "collection rule skipped");
                    first_error.get_or_insert(err);
                    continue;
                }
            };
            let matched_map = sync::match_catalog_items_to_plex(
                &items,
                &plex_items,
                &ext_ids,
                target_kind,
                rule.include_channel_feeds,
            );

            // One list that cannot be loaded must not hold back the other collections.
            let groups = match self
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
                .await
            {
                Ok(groups) => groups,
                Err(err) => {
                    warn!(rule_id = %rule.id, error = %err, "collection rule skipped");
                    first_error.get_or_insert(err);
                    continue;
                }
            };

            let target_sec_type =
                if target_kind == MediaKind::Tv || target_kind == MediaKind::ChannelFeed {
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
                    report.items_added += diff.to_add.len();
                    report.items_removed += diff.to_remove.len();
                    if !effective_dry_run
                        && (!diff.to_add.is_empty()
                            || !diff.to_remove.is_empty()
                            || diff.created
                            || diff.deleted)
                    {
                        report.collections_synced += 1;
                    }
                    report.diffs.push(diff);
                }
            }
        }

        if !report.missing_candidates.is_empty() {
            if let Some(ref adder) = self.missing_adder {
                let mut seen_grab_keys = HashSet::new();
                let mut movies = Vec::new();
                let mut movie_receipts = Vec::new();
                let mut shows = Vec::new();
                let mut show_receipts = Vec::new();
                for cand in &report.missing_candidates {
                    let kind_label = match cand.kind {
                        MediaKind::Movie => "movie",
                        MediaKind::Tv => "tv",
                        _ => continue,
                    };
                    let grab_key = format!(
                        "kometa.missing_grab.{kind_label}.{}",
                        hex::encode(Sha256::digest(
                            format!(
                                "{}:{}",
                                cand.scheme.to_ascii_lowercase(),
                                cand.external_id.to_ascii_lowercase()
                            )
                            .as_bytes()
                        ))
                    );
                    if !seen_grab_keys.insert(grab_key.clone()) {
                        continue;
                    }
                    if !effective_dry_run && self.db.get_kv(&grab_key).await?.is_some() {
                        continue;
                    }
                    if cand.kind == MediaKind::Movie {
                        movies.push(cand.clone());
                        movie_receipts.push((grab_key, cand.clone()));
                    } else if cand.kind == MediaKind::Tv {
                        shows.push(cand.clone());
                        show_receipts.push((grab_key, cand.clone()));
                    }
                }
                if !movies.is_empty() {
                    match adder
                        .add_missing_candidates(MediaKind::Movie, &movies, effective_dry_run)
                        .await
                    {
                        Ok(_) if !effective_dry_run => {
                            let now_iso = Utc::now().to_rfc3339();
                            for (grab_key, cand) in movie_receipts {
                                claim::set_kv(
                                    &self.db,
                                    transport.job_claim(),
                                    &grab_key,
                                    &json!({
                                        "scheme": cand.scheme,
                                        "external_id": cand.external_id,
                                        "kind": "movie",
                                        "recorded_at": now_iso,
                                    }),
                                )
                                .await?;
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            warn!(error = %e, count = movies.len(), "kometa add_missing_candidates failed for movies");
                            return Err(e);
                        }
                    }
                }
                if !shows.is_empty() {
                    match adder
                        .add_missing_candidates(MediaKind::Tv, &shows, effective_dry_run)
                        .await
                    {
                        Ok(_) if !effective_dry_run => {
                            let now_iso = Utc::now().to_rfc3339();
                            for (grab_key, cand) in show_receipts {
                                claim::set_kv(
                                    &self.db,
                                    transport.job_claim(),
                                    &grab_key,
                                    &json!({
                                        "scheme": cand.scheme,
                                        "external_id": cand.external_id,
                                        "kind": "tv",
                                        "recorded_at": now_iso,
                                    }),
                                )
                                .await?;
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            warn!(error = %e, count = shows.len(), "kometa add_missing_candidates failed for tv");
                            return Err(e);
                        }
                    }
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

        first_error.map_or(Ok(report), Err)
    }

    fn scheduled_rule_due(rule: &db::KometaRuleRow, now: DateTime<Utc>) -> bool {
        rule.enabled
            && rules::KometaSchedule::parse(rule.schedule_cron.as_deref().unwrap_or("all"))
                .is_ok_and(|schedule| schedule.is_due_at(now))
    }

    fn overlay_rule_matches(rule: &db::KometaRuleRow, ctx: &rules::FilterEvalContext<'_>) -> bool {
        if rule.rule_kind != "overlay"
            || !rule.enabled
            || ctx.item.kind.is_restricted()
            || ctx.item.kind == MediaKind::ChannelFeed
            || MediaKind::parse(&rule.media_kind) != Some(ctx.item.kind)
            || (!rule.plex_section_keys.is_empty()
                && !ctx
                    .plex
                    .is_some_and(|p| rule.plex_section_keys.contains(&p.section_key)))
            || rules::validate_rule(rule).is_err()
        {
            return false;
        }
        rules::checked_filter(&rule.builder_config_json)
            .is_ok_and(|expr| expr.is_none_or(|filter| rules::evaluate_smart_filter(&filter, ctx)))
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
        let dry_run = dry_run || self.current_cfg().dry_run;
        match job_kind {
            "kometa_collection_sync" => {
                let sec = detail.get("section_key").and_then(Value::as_str);
                let mut ids = Vec::new();
                let mut waiting = Vec::new();
                for rule in db::list_kometa_rules(&self.db, Some("collection"), true).await? {
                    // The job may start long after the minute that made the rule due.
                    let key = Self::rule_waiting_kv_key(&rule.id);
                    let slot = self.db.get_kv(&key).await?.filter(|v| v.is_string());
                    let paused = rule.schedule_cron.as_deref() == Some("never");
                    if (slot.is_some() && !paused) || Self::scheduled_rule_due(&rule, Utc::now()) {
                        ids.push(rule.id);
                    }
                    waiting.extend(slot.map(|slot| (key, slot)));
                }
                let rep = self
                    .reconcile_rules_with_plex(tx, Some(&ids), sec, Some(dry_run), false)
                    .await?;
                for (key, slot) in waiting {
                    // Keep a slot that became due while this job ran.
                    if self.db.get_kv(&key).await? == Some(slot) {
                        self.db.set_kv(&key, &Value::Null).await?;
                    }
                }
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
                if cat_item.kind.is_restricted() {
                    return Err(MonarrError::NotFound(format!(
                        "catalog item '{cid}' not found"
                    )));
                }
                if cat_item.kind == MediaKind::ChannelFeed {
                    return Ok(json!({ "skipped": true, "reason": "channel_feed_excluded" }));
                }
                let mi_map = db::load_item_mediainfo_map(&self.db).await?;
                if !self.current_cfg().apply_overlays
                    || detail.get("catalog_item_id").and_then(Value::as_str) != Some(cid)
                {
                    return Err(MonarrError::Policy(
                        "Poster automation disabled or library link changed.".into(),
                    ));
                }
                let rule_id = detail
                    .get("rule_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| MonarrError::Parse("Missing poster rule".into()))?;
                let rule = db::get_kometa_rule(&self.db, rule_id)
                    .await?
                    .ok_or_else(|| MonarrError::NotFound("Poster rule no longer exists".into()))?;
                let tags = db::load_catalog_tags_map(&self.db).await?;
                let ctx = rules::FilterEvalContext {
                    item: &cat_item,
                    mediainfo: mi_map.get(cid),
                    tags: tags.get(cid).map(Vec::as_slice).unwrap_or(&[]),
                    plex: Some(&pitem),
                    now: Utc::now(),
                };
                if !Self::overlay_rule_matches(&rule, &ctx)
                    || detail.get("rule_updated_at") != Some(&json!(rule.updated_at))
                {
                    return Err(MonarrError::Policy(
                        "Poster rule changed or no longer applies.".into(),
                    ));
                }
                let style = overlays::selected_style(&rule.overlay_style_json)?;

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
                if !dry_run {
                    if let Err(e) = self.prune_unreferenced_originals().await {
                        warn!(error = %e, "kometa originals prune failed after overlay apply");
                    }
                }
                serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
            }
            "kometa_overlay_reset" => {
                let rk = detail
                    .get("rating_key")
                    .and_then(Value::as_str)
                    .ok_or_else(|| MonarrError::Parse("Choose one poster to restore.".into()))?;
                let state = db::get_public_kometa_overlay_state(&self.db, rk)
                    .await?
                    .ok_or_else(|| MonarrError::NotFound("Verified original unavailable".into()))?;
                if state.catalog_item_id.as_deref()
                    != detail.get("catalog_item_id").and_then(Value::as_str)
                {
                    return Err(MonarrError::Policy("Poster identity changed".into()));
                }
                let reverted = usize::from(
                    self.compositor
                        .revert_overlay_for_item(&self.db, tx, rk, dry_run)
                        .await?,
                );
                if !dry_run && reverted > 0 {
                    if let Err(e) = self.prune_unreferenced_originals().await {
                        warn!(error = %e, "kometa originals prune failed after overlay reset");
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
        let minute_of = |at: DateTime<Utc>| at.timestamp().div_euclid(60);
        let mut last_minute = minute_of(Utc::now());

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
                                    Utc::now(),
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
                                match self.evaluate_collections(None).await {
                                    Ok(cols) if !cfg.dry_run => {
                                        if let Ok(val) = serde_json::to_value(&cols) {
                                            let _ = self.db.set_kv("kometa_collections", &val).await;
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(e) => {
                                        warn!(error = %e, "kometa debounce collection evaluation failed");
                                    }
                                }
                            }
                        }
                    }
                    let now = Utc::now();
                    // A late tick must not skip the one minute a cron schedule names.
                    let missed = (last_minute + 1).max(minute_of(now) - 10)..minute_of(now);
                    last_minute = minute_of(now);
                    let missed = missed.filter_map(|m| DateTime::from_timestamp(m * 60, 0));
                    for at in missed.chain([now]) {
                        if let Err(e) = self.tick_schedule_at(at).await {
                            warn!(error = %e, "kometa scheduled tick failed");
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl CollectionsEngine {
    pub async fn prune_unreferenced_originals(&self) -> Result<usize> {
        let states = db::list_kometa_overlay_states(&self.db, None).await?;
        let active: HashSet<String> = states
            .into_iter()
            .map(|s| s.original_rel_path)
            .filter(|p| !p.trim().is_empty())
            .collect();
        let store = self.compositor.originals_store().clone();
        tokio::task::spawn_blocking(move || store.prune_unreferenced(&active))
            .await
            .map_err(|e| MonarrError::Internal(format!("originals prune task panicked: {e}")))?
    }

    fn rule_slot_kv_key(rule_id: &str) -> String {
        format!(
            "kometa.schedule.last_slot.rule.{}",
            hex::encode(Sha256::digest(rule_id.as_bytes()))
        )
    }

    fn rule_waiting_kv_key(rule_id: &str) -> String {
        Self::rule_slot_kv_key(rule_id).replace(".last_slot.", ".waiting.")
    }

    /// Evaluates the engine schedule and per-rule schedules at `now`, persisting
    /// `last_scheduled_slot` in `kv_settings` so `All`/`Daily`/`Weekly`/`Monthly`/`Cron`
    /// windows fire at most once per slot across repeated 60s ticker runs.
    pub async fn tick_schedule_at(&self, now: DateTime<Utc>) -> Result<bool> {
        let cfg = self.current_cfg();
        let engine_slot_opt = rules::KometaSchedule::parse(&cfg.schedule_cron)
            .ok()
            .and_then(|s| s.slot_key_at(now));
        let engine_kv_key = "kometa.schedule.last_slot.engine";
        let prev_engine_slot = self
            .db
            .get_kv(engine_kv_key)
            .await?
            .and_then(|v| v.as_str().map(ToOwned::to_owned));
        let engine_due = engine_slot_opt
            .as_deref()
            .is_some_and(|slot| prev_engine_slot.as_deref() != Some(slot));

        let enabled_rules = db::list_kometa_rules(&self.db, None, true).await?;
        let mut newly_due_rules: Vec<(&str, String, String)> = Vec::new();
        for rule in &enabled_rules {
            let sched_expr = rule.schedule_cron.as_deref().unwrap_or(&cfg.schedule_cron);
            let Some(slot) = rules::KometaSchedule::parse(sched_expr)
                .ok()
                .and_then(|s| s.slot_key_at(now))
            else {
                continue;
            };
            let rk = Self::rule_slot_kv_key(&rule.id);
            let prev = self
                .db
                .get_kv(&rk)
                .await?
                .and_then(|v| v.as_str().map(ToOwned::to_owned));
            if prev.as_deref() != Some(slot.as_str()) {
                newly_due_rules.push((&rule.id, rk, slot));
            }
        }

        if !engine_due && newly_due_rules.is_empty() {
            return Ok(false);
        }

        for (rule_id, _, slot) in newly_due_rules.iter().filter(|_| !cfg.dry_run) {
            self.db
                .set_kv(&Self::rule_waiting_kv_key(rule_id), &json!(slot))
                .await?;
        }
        self.enqueue_postprocess_sync_jobs(
            now,
            cfg.dry_run,
            "cron_schedule",
            cfg.apply_overlays,
            &[],
        )
        .await?;

        if let Some(slot) = engine_slot_opt {
            if engine_due {
                self.db.set_kv(engine_kv_key, &json!(slot)).await?;
            }
        }
        for (_, rk, slot) in newly_due_rules {
            self.db.set_kv(&rk, &json!(slot)).await?;
        }

        match self.evaluate_collections(None).await {
            Ok(cols) if !cfg.dry_run => {
                if let Ok(val) = serde_json::to_value(&cols) {
                    let _ = self.db.set_kv("kometa_collections", &val).await;
                }
            }
            Ok(_) => {}
            Err(e) => {
                warn!(error = %e, "kometa scheduled collection evaluation failed");
            }
        }
        Ok(true)
    }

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
        _rule: &db::KometaRuleRow,
    ) -> connectors::ExternalBuilderConfig {
        self.current_external_builder_config()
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
        now: DateTime<Utc>,
        dry_run: bool,
        trigger: &str,
        overlays_enabled: bool,
        item_ids: &[String],
    ) -> Result<()> {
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
            let enabled = db::list_kometa_rules(&self.db, Some("overlay"), true).await?;
            if !enabled.is_empty() {
                let items: HashMap<_, _> = self
                    .db
                    .list_catalog_items(None)
                    .await?
                    .into_iter()
                    .map(|it| (it.id.clone(), it))
                    .collect();
                let mi = db::load_item_mediainfo_map(&self.db).await?;
                let tags = db::load_catalog_tags_map(&self.db).await?;
                for p in self.db.list_plex_items(None).await? {
                    let Some(cid) = p.catalog_item_id.as_deref() else {
                        continue;
                    };
                    if !item_ids.is_empty() && !item_ids.iter().any(|id| id == cid) {
                        continue;
                    }
                    let Some(item) = items.get(cid) else { continue };
                    let ctx = rules::FilterEvalContext {
                        item,
                        mediainfo: mi.get(cid),
                        tags: tags.get(cid).map(Vec::as_slice).unwrap_or(&[]),
                        plex: Some(&p),
                        now,
                    };
                    let Some(rule) = enabled
                        .iter()
                        .filter(|rule| Self::scheduled_rule_due(rule, now))
                        .find(|rule| Self::overlay_rule_matches(rule, &ctx))
                    else {
                        continue;
                    };
                    jobs.push(monarr_db::PostprocessJobV2Row {
                        id:format!("kometa:overlay_render:{}",p.rating_key),
                        catalog_item_id:Some(cid.to_owned()),
                        job_kind:"kometa_overlay_render".into(),
                        priority:30,
                        detail_json:json!({"trigger":trigger,"rating_key":p.rating_key,"catalog_item_id":cid,
                            "rule_id":rule.id,"rule_updated_at":rule.updated_at}),
                        ..jobs[0].clone()
                    });
                }
            }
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
    fn refuses_missing_criteria_and_default_badges() {
        assert!(checked_filter(&json!({})).is_err());
        assert!(checked_filter(&json!({"smart_filter":{"op":"all","args":[]}})).is_err());
        assert!(checked_filter(&json!({"smart_filter":{"op":"predicate","args":{"field":"title_contains","value":" "}}})).is_err());
        assert!(checked_filter(&json!({"all_items":true}))
            .unwrap()
            .is_none());
        assert!(parse_kometa_yaml("collections:\n  Incomplete:\n    smart_filter: {}").is_err());
        assert!(selected_style(&json!({})).is_err());
        let selected = selected_style(&json!({"show_resolution":true})).unwrap();
        assert!(selected.show_resolution && !selected.show_audio && !selected.show_status);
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

    #[test]
    fn overlay_language_badges_accept_non_ascii_tags_from_media_files() {
        let item = make_item("m-1", MediaKind::Movie, "Ran", Some(1985), json!({}));
        let details = MediaInfoDetailsRecord {
            catalog_item_id: "m-1".into(),
            media_file_id: "mf-1".into(),
            quality_label: "Bluray-1080p".into(),
            edition: None,
            mediainfo: Some(MediaInfoSummary {
                audio_languages: vec!["日本語".into(), "jpn".into(), "nld".into()],
                ..Default::default()
            }),
            mediainfo_fingerprint: None,
        };
        let sig = OverlaySignals::from_item_and_mediainfo(&item, Some(&details));
        assert_eq!(sig.audio_languages, ["JA", "NL"]);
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

        // An existing Plex item without a matching ownership record must
        // survive both preview and live reconciliation.
        let initial = engine
            .reconcile_rules_with_plex(&transport, None, Some("1"), Some(true), false)
            .await
            .unwrap();
        assert!(initial.diffs[0].to_remove.is_empty());
        let rule = get_kometa_rule(&db, "rule-modern").await.unwrap().unwrap();
        let policy = CollectionPresentationConfig {
            sync_mode: "sync".into(),
            delete_if_empty: true,
            ..Default::default()
        };
        let manual = reconcile_collection_with_plex(
            &db,
            &transport,
            &rule,
            "Modern Dune",
            "1",
            1,
            &[],
            &[],
            &policy,
            false,
        )
        .await
        .unwrap();
        assert!(!manual.deleted && manual.to_remove.is_empty());
        assert_eq!(transport.write_calls.load(Ordering::SeqCst), 0);

        // Reproduce an actual prior add for 1984. An incomplete later
        // snapshot must retain both this member and the ownership receipt.
        transport
            .members
            .lock()
            .unwrap()
            .get_mut("col-1")
            .unwrap()
            .clear();
        let prior = PlexMatchedItem {
            rating_key: "rk-1984".into(),
            section_key: "1".into(),
            item_type: "movie".into(),
            catalog_item_id: "cat-dune-1984".into(),
            thumb_path: None,
            match_source: "exact_guid".into(),
        };
        let added = reconcile_collection_with_plex(
            &db,
            &transport,
            &rule,
            &rule.name,
            "1",
            1,
            &[prior],
            &[],
            &policy,
            false,
        )
        .await
        .unwrap();
        assert_eq!(added.to_add, vec!["rk-1984"]);
        transport.write_calls.store(0, Ordering::SeqCst);
        // An item added by the rule still belongs to a manually created collection.
        let manual = reconcile_collection_with_plex(
            &db,
            &transport,
            &rule,
            &rule.name,
            "1",
            1,
            &[],
            &[],
            &policy,
            false,
        )
        .await
        .unwrap();
        assert!(!manual.deleted && manual.to_remove.is_empty());

        let truncated = reconcile_collection_with_plex(
            &db,
            &transport,
            &rule,
            &rule.name,
            "1",
            1,
            &[],
            &["unmatched".into()],
            &policy,
            false,
        )
        .await
        .unwrap();
        assert!(!truncated.deleted && truncated.to_remove.is_empty());

        // 1. Dry-run produces exact diff with ZERO Plex writes.
        let dry_rep = engine
            .reconcile_rules_with_plex(&transport, None, Some("1"), Some(true), false)
            .await
            .unwrap();
        assert!(dry_rep.dry_run);
        assert_eq!((dry_rep.items_added, dry_rep.items_removed), (1, 1));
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
        )
        .with_test_private_public_apis();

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
        let mut budget = monarr_kernel::ContainerMemoryBudget::from_cgroup_limit(Some(
            1024 * monarr_kernel::MIB,
        ));
        budget.medium_slot_permits = 1;
        let compositor = OverlayCompositor::new(originals, SharedAdmissionController::new(&budget));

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
        let r1 = tokio::time::timeout(
            Duration::from_secs(10),
            compositor.apply_overlay_for_item(
                &db,
                &transport,
                &pitem,
                &item,
                Some(&details),
                &style,
                false,
            ),
        )
        .await
        .expect("poster rendering must complete with a single medium slot")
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
            builder_config_json: json!({"all_items":true}),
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

    #[tokio::test]
    async fn overlay_preserves_remote_poster_edit_holds_rollback_and_recovers_interruption() {
        struct RemotePosterTransport {
            source_posters: Mutex<HashMap<String, Vec<u8>>>,
            uploaded_posters: Mutex<HashMap<String, Vec<u8>>>,
            write_calls: AtomicUsize,
            fetch_calls: AtomicUsize,
        }

        #[async_trait]
        impl PlexCollectionTransport for RemotePosterTransport {
            async fn machine_id(&self) -> Result<String> {
                Ok("mid-ov".into())
            }
            async fn list_sections(&self) -> Result<Vec<TransportSectionInfo>> {
                Ok(vec![])
            }
            async fn list_collections(
                &self,
                _section_key: &str,
            ) -> Result<Vec<TransportCollectionInfo>> {
                Ok(vec![])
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
                _rating_keys: &[String],
            ) -> Result<usize> {
                unreachable!()
            }
            async fn remove_item_from_collection(
                &self,
                _collection_rating_key: &str,
                _item_rating_key: &str,
            ) -> Result<()> {
                unreachable!()
            }
            async fn delete_collection(&self, _collection_rating_key: &str) -> Result<()> {
                unreachable!()
            }
            async fn update_collection_metadata(
                &self,
                _collection_rating_key: &str,
                _summary: Option<&str>,
                _sort_title: Option<&str>,
                _collection_mode: Option<i32>,
                _collection_sort: Option<i32>,
            ) -> Result<()> {
                unreachable!()
            }
            async fn sync_collection_labels(
                &self,
                _section_key: &str,
                _collection_rating_key: &str,
                _labels: &[String],
            ) -> Result<()> {
                unreachable!()
            }
            async fn fetch_overlay_source_poster(
                &self,
                thumb_path: &str,
                _max_w: u32,
                _max_h: u32,
            ) -> Result<(Vec<u8>, String)> {
                self.fetch_calls.fetch_add(1, Ordering::SeqCst);
                let bytes = self
                    .source_posters
                    .lock()
                    .unwrap()
                    .get(thumb_path)
                    .cloned()
                    .ok_or_else(|| MonarrError::NotFound("poster missing".into()))?;
                Ok((bytes, "image/png".into()))
            }
            async fn upload_poster(
                &self,
                rating_key: &str,
                bytes: Vec<u8>,
                _content_type: &str,
            ) -> Result<Option<String>> {
                self.write_calls.fetch_add(1, Ordering::SeqCst);
                let new_thumb = format!("/library/metadata/{rating_key}/thumb/applied");
                self.source_posters
                    .lock()
                    .unwrap()
                    .insert(new_thumb.clone(), bytes.clone());
                self.uploaded_posters
                    .lock()
                    .unwrap()
                    .insert(rating_key.to_string(), bytes);
                Ok(Some(new_thumb))
            }
            fn should_defer_maintenance(&self) -> Option<String> {
                None
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_ov_p16b.db")).unwrap();
        let originals = OverlayOriginalsStore::new(dir.path().join("originals"), 64).unwrap();
        let mut budget = monarr_kernel::ContainerMemoryBudget::from_cgroup_limit(Some(
            1024 * monarr_kernel::MIB,
        ));
        budget.medium_slot_permits = 1;
        let compositor = OverlayCompositor::new(originals, SharedAdmissionController::new(&budget));
        let style = OverlayStyleConfig {
            canvas_width: 400,
            canvas_height: 600,
            ..Default::default()
        };

        let clean_png = make_test_png(400, 600);
        let edited_png = make_test_png(401, 601);
        let item_201 = make_item(
            "cat-201",
            MediaKind::Movie,
            "Arrival",
            Some(2016),
            json!({"imdb_rating":8.2}),
        );
        let p_201 = make_plex_item(
            "201",
            "1",
            "movie",
            "Arrival",
            Some("cat-201"),
            vec!["tmdb://329865".into()],
            Some("/library/metadata/201/thumb/orig"),
        );
        let item_202 = make_item(
            "cat-202",
            MediaKind::Movie,
            "Dune",
            Some(2021),
            json!({"imdb_rating":8.2}),
        );
        let p_202 = make_plex_item(
            "202",
            "1",
            "movie",
            "Dune",
            Some("cat-202"),
            vec!["tmdb://438631".into()],
            Some("/library/metadata/202/thumb/orig"),
        );
        let item_203 = make_item(
            "cat-203",
            MediaKind::Movie,
            "Matrix",
            Some(1999),
            json!({"imdb_rating":8.2}),
        );
        let p_203 = make_plex_item(
            "203",
            "1",
            "movie",
            "Matrix",
            Some("cat-203"),
            vec!["tmdb://603".into()],
            Some("/library/metadata/203/thumb/orig"),
        );
        db.upsert_catalog_item(&item_201).await.unwrap();
        db.upsert_catalog_item(&item_202).await.unwrap();
        db.upsert_catalog_item(&item_203).await.unwrap();
        db.upsert_plex_items_batch(&[p_201.clone(), p_202.clone(), p_203.clone()])
            .await
            .unwrap();

        let tx = RemotePosterTransport {
            source_posters: Mutex::new(HashMap::from([
                ("/library/metadata/201/thumb/orig".into(), clean_png.clone()),
                ("/library/metadata/202/thumb/orig".into(), clean_png.clone()),
                ("/library/metadata/203/thumb/orig".into(), clean_png.clone()),
            ])),
            uploaded_posters: Mutex::new(HashMap::new()),
            write_calls: AtomicUsize::new(0),
            fetch_calls: AtomicUsize::new(0),
        };

        // Empty badge data and stale reviews never upload or affect the second poster.
        let mut no_badge = item_201.clone();
        no_badge.metadata_json = json!({});
        assert!(compositor
            .apply_overlay_for_item(&db, &tx, &p_201, &no_badge, None, &style, false)
            .await
            .is_err());
        assert!(compositor
            .apply_reviewed_overlay(
                &db,
                &tx,
                &p_201,
                &item_201,
                None,
                &style,
                false,
                Some("stale")
            )
            .await
            .is_err());
        assert_eq!(tx.write_calls.load(Ordering::SeqCst), 0);

        // 1. Apply overlay to 201, then simulate remote poster edit (new thumb_path).
        let res_201 = compositor
            .apply_overlay_for_item(&db, &tx, &p_201, &item_201, None, &style, false)
            .await
            .unwrap();
        assert!(res_201.uploaded);
        assert_eq!(tx.uploaded_posters.lock().unwrap().len(), 1);
        assert!(!tx.uploaded_posters.lock().unwrap().contains_key("202"));
        let original = get_kometa_overlay_state(&db, "201").await.unwrap().unwrap();
        assert_eq!(compositor.verified_original(&original).unwrap(), clean_png);
        let mut wrong = original.clone();
        wrong.plex_item_rating_key = "202".to_string();
        assert!(compositor.verified_original(&wrong).is_err());
        let writes_after_apply = tx.write_calls.load(Ordering::SeqCst);

        let mut p_201_edited = p_201.clone();
        p_201_edited.thumb_path = Some("/library/metadata/201/thumb/user_custom".into());
        tx.source_posters.lock().unwrap().insert(
            "/library/metadata/201/thumb/user_custom".into(),
            edited_png.clone(),
        );
        db.upsert_plex_items_batch(std::slice::from_ref(&p_201_edited))
            .await
            .unwrap();
        let err_apply = compositor
            .apply_overlay_for_item(&db, &tx, &p_201_edited, &item_201, None, &style, false)
            .await
            .unwrap_err();
        assert!(matches!(err_apply, MonarrError::Policy(_)));
        assert_eq!(tx.write_calls.load(Ordering::SeqCst), writes_after_apply);
        let st_201 = get_kometa_overlay_state(&db, "201").await.unwrap().unwrap();
        assert!(st_201
            .last_error
            .as_deref()
            .is_some_and(|e| e.starts_with("held_remote_poster_edit")));

        // Rollback on held item 201 must also be refused without overwriting remote poster.
        let err_revert_201 = compositor
            .revert_overlay_for_item(&db, &tx, "201", false)
            .await
            .unwrap_err();
        assert!(matches!(err_revert_201, MonarrError::Policy(_)));
        assert_eq!(tx.write_calls.load(Ordering::SeqCst), writes_after_apply);

        // 2. Apply overlay to 202, then replace remote bytes at applied thumb_path without changing path.
        let res_202 = compositor
            .apply_overlay_for_item(&db, &tx, &p_202, &item_202, None, &style, false)
            .await
            .unwrap();
        let mut p_202_after = p_202.clone();
        p_202_after.thumb_path = res_202.new_thumb_path.clone();
        db.upsert_plex_items_batch(&[p_202_after]).await.unwrap();
        tx.source_posters
            .lock()
            .unwrap()
            .insert(res_202.new_thumb_path.unwrap(), edited_png.clone());
        let writes_before_202_revert = tx.write_calls.load(Ordering::SeqCst);
        let err_revert_202 = compositor
            .revert_overlay_for_item(&db, &tx, "202", false)
            .await
            .unwrap_err();
        assert!(matches!(err_revert_202, MonarrError::Policy(_)));
        assert_eq!(
            tx.write_calls.load(Ordering::SeqCst),
            writes_before_202_revert
        );

        // 3. Interrupted apply recovery on 203: simulate pending receipt + already-uploaded remote poster.
        let signals_203 = OverlaySignals::from_item_and_mediainfo(&item_203, None);
        let rendered_203 = compositor
            .render_poster(clean_png.clone(), signals_203.clone(), style.clone())
            .await
            .unwrap();
        let rel_203 = OverlayOriginalsStore::sanitized_rel_path("203", "image/png");
        let orig_sha_203 = compositor
            .originals_store()
            .write_atomic(&rel_203, &clean_png)
            .unwrap();
        let applied_hash_203 =
            compute_applied_overlay_hash(&orig_sha_203, &signals_203, &style, None);
        let rendered_sha_203 = sha256_hex(&rendered_203);
        let now = Utc::now();
        upsert_kometa_overlay_state(
            &db,
            &KometaOverlayStateRow {
                plex_item_rating_key: "203".into(),
                plex_section_key: "1".into(),
                catalog_item_id: Some("cat-203".into()),
                original_rel_path: rel_203,
                original_sha256: orig_sha_203.clone(),
                original_plex_thumb_path: Some("/library/metadata/203/thumb/orig".into()),
                applied_hash: None,
                applied_badges: vec![],
                applied_plex_thumb_path: None,
                applied_at: None,
                last_error: None,
                updated_at: now,
            },
        )
        .await
        .unwrap();
        let rk_203_receipt = format!(
            "kometa.overlay.receipt.{}",
            hex::encode(Sha256::digest(b"203"))
        );
        db.set_kv(
            &rk_203_receipt,
            &json!({
                "status": "pending",
                "original_sha256": orig_sha_203,
                "pending_applied_hash": applied_hash_203,
                "pending_poster_sha256": rendered_sha_203,
                "applied_badges": [],
            }),
        )
        .await
        .unwrap();
        let mut p_203_interrupted = p_203.clone();
        p_203_interrupted.thumb_path = Some("/library/metadata/203/thumb/applied".into());
        tx.source_posters
            .lock()
            .unwrap()
            .insert("/library/metadata/203/thumb/applied".into(), rendered_203);
        let writes_before_recover = tx.write_calls.load(Ordering::SeqCst);
        let rec_res = compositor
            .apply_overlay_for_item(&db, &tx, &p_203_interrupted, &item_203, None, &style, false)
            .await
            .unwrap();
        assert!(rec_res.skipped_unchanged);
        assert!(!rec_res.uploaded);
        assert_eq!(tx.write_calls.load(Ordering::SeqCst), writes_before_recover);

        // Rollback 203 once, then replay rollback -> idempotent Ok(false) with 0 uploads.
        db.upsert_plex_items_batch(&[p_203_interrupted])
            .await
            .unwrap();
        assert!(compositor
            .revert_overlay_for_item(&db, &tx, "203", false)
            .await
            .unwrap());
        let writes_after_revert = tx.write_calls.load(Ordering::SeqCst);
        assert!(!compositor
            .revert_overlay_for_item(&db, &tx, "203", false)
            .await
            .unwrap());
        assert_eq!(tx.write_calls.load(Ordering::SeqCst), writes_after_revert);
    }

    #[tokio::test]
    async fn collection_reconcile_handles_interruption_manual_edits_incomplete_list_and_duplicate_grabs(
    ) {
        struct InterruptibleCollectionTransport {
            collections: Mutex<Vec<TransportCollectionInfo>>,
            members: Mutex<HashMap<String, Vec<String>>>,
            fail_first_meta: std::sync::atomic::AtomicBool,
            write_calls: AtomicUsize,
        }

        #[async_trait]
        impl PlexCollectionTransport for InterruptibleCollectionTransport {
            async fn machine_id(&self) -> Result<String> {
                Ok("mid-p16b".into())
            }
            async fn list_sections(&self) -> Result<Vec<TransportSectionInfo>> {
                Ok(vec![TransportSectionInfo {
                    key: "1".into(),
                    title: "Movies".into(),
                    section_type: "movie".into(),
                }])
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
                let info = TransportCollectionInfo {
                    rating_key: "col-int-1".into(),
                    title: title.to_string(),
                    section_key: section_key.to_string(),
                    child_count: initial_rating_keys.len() as u64,
                    smart: false,
                };
                self.collections.lock().unwrap().push(info.clone());
                self.members
                    .lock()
                    .unwrap()
                    .insert("col-int-1".into(), initial_rating_keys.to_vec());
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
            async fn delete_collection(&self, _collection_rating_key: &str) -> Result<()> {
                self.write_calls.fetch_add(1, Ordering::SeqCst);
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
                if self.fail_first_meta.swap(false, Ordering::SeqCst) {
                    return Err(MonarrError::Policy("simulated interruption".into()));
                }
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

        struct CountingMissingAdder {
            calls: AtomicUsize,
            candidates_seen: AtomicUsize,
        }

        #[async_trait]
        impl connectors::MissingMediaAdder for CountingMissingAdder {
            async fn add_missing_candidates(
                &self,
                _kind: MediaKind,
                candidates: &[ExternalMediaCandidate],
                dry_run: bool,
            ) -> Result<usize> {
                if !dry_run {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    self.candidates_seen
                        .fetch_add(candidates.len(), Ordering::SeqCst);
                }
                Ok(candidates.len())
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_col_p16b.db")).unwrap();
        let now = Utc::now();
        let rule = KometaRuleRow {
            id: "rule-p16b".into(),
            name: "P16B Collection".into(),
            rule_kind: "collection".into(),
            media_kind: "movie".into(),
            enabled: true,
            priority: 50,
            plex_section_keys: vec!["1".into()],
            include_channel_feeds: false,
            builder_type: "smart_filter".into(),
            builder_config_json: json!({}),
            presentation_json: json!({ "sync_mode": "sync", "delete_if_empty": true, "summary": "Curated" }),
            overlay_style_json: json!({}),
            schedule_cron: None,
            source_yaml_hash: None,
            created_at: now,
            updated_at: now,
        };
        upsert_kometa_rule(&db, &rule).await.unwrap();

        let desired = vec![PlexMatchedItem {
            rating_key: "rk-1".into(),
            section_key: "1".into(),
            item_type: "movie".into(),
            catalog_item_id: "cat-1".into(),
            thumb_path: None,
            match_source: "exact_guid".into(),
        }];
        let pres = CollectionPresentationConfig {
            sync_mode: "sync".into(),
            delete_if_empty: true,
            summary: Some("Curated".into()),
            ..Default::default()
        };
        let tx = InterruptibleCollectionTransport {
            collections: Mutex::new(vec![]),
            members: Mutex::new(HashMap::new()),
            fail_first_meta: std::sync::atomic::AtomicBool::new(true),
            write_calls: AtomicUsize::new(0),
        };

        // 1. Interruption after create_collection: receipt + member ownership already saved.
        let err = reconcile_collection_with_plex(
            &db,
            &tx,
            &rule,
            &rule.name,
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
        assert_eq!(
            list_kometa_collection_members(&db, &rule.id, Some(&rule.name))
                .await
                .unwrap()
                .len(),
            1
        );

        // Replay finishes metadata without re-creating or re-adding; 3rd run does 0 writes.
        let replay = reconcile_collection_with_plex(
            &db,
            &tx,
            &rule,
            &rule.name,
            "1",
            1,
            &desired,
            &[],
            &pres,
            false,
        )
        .await
        .unwrap();
        assert!(!replay.created && replay.to_add.is_empty());
        let writes_before_dup = tx.write_calls.load(Ordering::SeqCst);
        let dup = reconcile_collection_with_plex(
            &db,
            &tx,
            &rule,
            &rule.name,
            "1",
            1,
            &desired,
            &[],
            &pres,
            false,
        )
        .await
        .unwrap();
        assert!(dup.to_add.is_empty() && dup.to_remove.is_empty());
        assert_eq!(tx.write_calls.load(Ordering::SeqCst), writes_before_dup);

        // 2. Manual member edit + incomplete source: neither manual member nor owned member is removed/deleted.
        tx.members
            .lock()
            .unwrap()
            .get_mut("col-int-1")
            .unwrap()
            .push("rk-manual".into());
        tx.collections.lock().unwrap()[0].child_count = 2;
        let incomplete = reconcile_collection_with_plex(
            &db,
            &tx,
            &rule,
            &rule.name,
            "1",
            1,
            &[],
            &["unmatched-1".into()],
            &pres,
            false,
        )
        .await
        .unwrap();
        assert!(!incomplete.deleted && incomplete.to_remove.is_empty());
        assert_eq!(
            tx.members.lock().unwrap().get("col-int-1").unwrap(),
            &vec!["rk-1".to_string(), "rk-manual".to_string()]
        );

        // 3. Repeated refresh with missing_adder triggers zero duplicate grabs.
        seed_import_list_item(
            &db,
            "list-p16b",
            "tmdb",
            "999999",
            "movie",
            "Missing Movie",
            Some(2025),
            Some(1),
            "2025-01-01T00:00:00Z",
        )
        .await;
        let ext_rule = KometaRuleRow {
            id: "rule-ext-grab".into(),
            name: "Ext Grab".into(),
            rule_kind: "collection".into(),
            media_kind: "movie".into(),
            enabled: true,
            priority: 40,
            plex_section_keys: vec!["1".into()],
            include_channel_feeds: false,
            builder_type: "import_list".into(),
            builder_config_json: json!({ "list_id": "list-p16b" }),
            presentation_json: json!({ "sync_mode": "append", "radarr_add_missing": true }),
            overlay_style_json: json!({}),
            schedule_cron: None,
            source_yaml_hash: None,
            created_at: now,
            updated_at: now,
        };
        upsert_kometa_rule(&db, &ext_rule).await.unwrap();
        let adder = Arc::new(CountingMissingAdder {
            calls: AtomicUsize::new(0),
            candidates_seen: AtomicUsize::new(0),
        });
        let engine = CollectionsEngine::new(CollectionsModuleConfig::default(), db.clone())
            .with_missing_adder(adder.clone());
        let rule_filter = vec!["rule-ext-grab".to_string()];
        engine
            .reconcile_rules_with_plex(&tx, Some(&rule_filter), Some("1"), Some(false), false)
            .await
            .unwrap();
        engine
            .reconcile_rules_with_plex(&tx, Some(&rule_filter), Some("1"), Some(false), false)
            .await
            .unwrap();
        assert_eq!(adder.calls.load(Ordering::SeqCst), 1);
        assert_eq!(adder.candidates_seen.load(Ordering::SeqCst), 1);
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_import_list_item(
        db: &Database,
        list_id: &str,
        scheme: &str,
        external_id: &str,
        kind: &str,
        title: &str,
        year: Option<i64>,
        rank: Option<i64>,
        fetched_at: &str,
    ) {
        let list_id = list_id.to_string();
        let scheme = scheme.to_string();
        let external_id = external_id.to_string();
        let kind = kind.to_string();
        let title = title.to_string();
        let fetched_at = fetched_at.to_string();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO import_lists (id, name, kind, provider, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                    kind = excluded.kind,
                    provider = excluded.provider,
                    updated_at = excluded.updated_at",
                monarr_db::rusqlite::params![list_id, list_id, kind, scheme, fetched_at],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO import_list_items (list_id, scheme, external_id, kind, title, year, rank, fetched_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(list_id, scheme, external_id) DO UPDATE SET
                    kind = excluded.kind,
                    title = excluded.title,
                    year = excluded.year,
                    rank = excluded.rank,
                    fetched_at = excluded.fetched_at",
                monarr_db::rusqlite::params![
                    list_id,
                    scheme,
                    external_id,
                    kind,
                    title,
                    year,
                    rank,
                    fetched_at,
                ],
            )
            .map(|_| ())
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn import_list_items_upsert_is_idempotent_with_required_timestamps() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_import_list_seed.db")).unwrap();

        seed_import_list_item(
            &db,
            "list-reg",
            "tmdb",
            "1001",
            "movie",
            "First Title",
            Some(2024),
            Some(2),
            "2025-01-01T00:00:00Z",
        )
        .await;
        // Replay same primary key with updated rank and deterministic timestamp -> 1 row, updated fields.
        seed_import_list_item(
            &db,
            "list-reg",
            "tmdb",
            "1001",
            "movie",
            "First Title",
            Some(2024),
            Some(1),
            "2025-01-01T01:00:00Z",
        )
        .await;
        seed_import_list_item(
            &db,
            "list-reg",
            "tmdb",
            "1002",
            "movie",
            "Second Title",
            Some(2025),
            Some(3),
            "2025-01-01T01:00:00Z",
        )
        .await;

        let items = load_import_list_items(&db, "list-reg").await.unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].external_id, "1001");
        assert_eq!(items[0].rank, Some(1));
        assert_eq!(items[1].external_id, "1002");
        assert_eq!(items[1].rank, Some(3));
    }

    #[tokio::test]
    async fn overlay_apply_dry_run_performs_no_originals_or_db_writes() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_overlay_dry_run.db")).unwrap();
        let originals_dir = dir.path().join("originals_lazy");
        let originals = OverlayOriginalsStore::new_lazy(originals_dir.clone(), 64);
        let mut budget = monarr_kernel::ContainerMemoryBudget::from_cgroup_limit(Some(
            1024 * monarr_kernel::MIB,
        ));
        budget.medium_slot_permits = 1;
        let compositor = OverlayCompositor::new(originals, SharedAdmissionController::new(&budget));

        let clean_png = make_test_png(400, 600);
        let thumb_path = "/library/metadata/301/thumb/orig";
        let item = make_item(
            "cat-301",
            MediaKind::Movie,
            "Dune: Part Two",
            Some(2024),
            json!({ "imdb_rating": 8.6 }),
        );
        let pitem = make_plex_item(
            "301",
            "1",
            "movie",
            "Dune: Part Two",
            Some("cat-301"),
            vec!["tmdb://693134".into()],
            Some(thumb_path),
        );
        let details = MediaInfoDetailsRecord {
            catalog_item_id: "cat-301".into(),
            media_file_id: "mf-301".into(),
            quality_label: "Bluray-2160p".into(),
            edition: None,
            mediainfo: Some(MediaInfoSummary {
                video_height: Some(2160),
                audio_atmos: true,
                audio_languages: vec!["eng".into()],
                ..Default::default()
            }),
            mediainfo_fingerprint: Some("fp-301".into()),
        };
        let transport = MockPlexTransport {
            sections: vec![],
            collections: Mutex::new(vec![]),
            members: Mutex::new(HashMap::new()),
            posters: Mutex::new(HashMap::new()),
            source_posters: HashMap::from([(thumb_path.to_string(), clean_png)]),
            write_calls: AtomicUsize::new(0),
            source_fetch_calls: AtomicUsize::new(0),
        };
        let style = OverlayStyleConfig {
            canvas_width: 600,
            canvas_height: 900,
            ..Default::default()
        };

        let res = compositor
            .apply_overlay_for_item(&db, &transport, &pitem, &item, Some(&details), &style, true)
            .await
            .unwrap();
        assert!(!res.skipped_unchanged);
        assert!(!res.uploaded);
        assert!(!res.applied_hash.is_empty());
        assert!(res.badges.iter().any(|b| b.contains("4K")));
        assert_eq!(res.new_thumb_path, pitem.thumb_path);
        assert!(!originals_dir.exists());
        assert_eq!(transport.write_calls.load(Ordering::SeqCst), 0);
        assert!(transport.posters.lock().unwrap().is_empty());
        assert!(get_kometa_overlay_state(&db, "301")
            .await
            .unwrap()
            .is_none());
        let receipt_key = format!(
            "kometa.overlay.receipt.{}",
            hex::encode(Sha256::digest(b"301"))
        );
        assert!(db.get_kv(&receipt_key).await.unwrap().is_none());

        // Missing original with applied_hash set also avoids DB writes on dry_run.
        let now = Utc::now();
        upsert_kometa_overlay_state(
            &db,
            &KometaOverlayStateRow {
                plex_item_rating_key: "301".into(),
                plex_section_key: "1".into(),
                catalog_item_id: Some("cat-301".into()),
                original_rel_path: "301.png".into(),
                original_sha256: "deadbeef".into(),
                original_plex_thumb_path: Some(thumb_path.into()),
                applied_hash: Some("prev-hash".into()),
                applied_badges: vec!["4K".into()],
                applied_plex_thumb_path: Some(thumb_path.into()),
                applied_at: Some(now),
                last_error: None,
                updated_at: now,
            },
        )
        .await
        .unwrap();
        let err = compositor
            .apply_overlay_for_item(&db, &transport, &pitem, &item, Some(&details), &style, true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("needs_original_refresh"));
        let st = get_kometa_overlay_state(&db, "301").await.unwrap().unwrap();
        assert_eq!(st.last_error, None);
    }

    #[tokio::test]
    async fn unguarded_direct_and_claim_helpers_preserve_default_transport_behavior() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_claim_none.db")).unwrap();
        let transport = MockPlexTransport {
            sections: vec![],
            collections: Mutex::new(vec![]),
            members: Mutex::new(HashMap::new()),
            posters: Mutex::new(HashMap::new()),
            source_posters: HashMap::new(),
            write_calls: AtomicUsize::new(0),
            source_fetch_calls: AtomicUsize::new(0),
        };
        assert!(transport.job_claim().is_none());

        claim::set_kv(&db, None, "kometa.test.none_claim", &json!({ "ok": true }))
            .await
            .unwrap();
        assert_eq!(
            db.get_kv("kometa.test.none_claim").await.unwrap(),
            Some(json!({ "ok": true }))
        );

        let now = Utc::now();
        upsert_kometa_overlay_state_claimed(
            &db,
            None,
            &KometaOverlayStateRow {
                plex_item_rating_key: "rk-none-claim".into(),
                plex_section_key: "1".into(),
                catalog_item_id: Some("cat-none".into()),
                original_rel_path: "rk-none-claim.jpg".into(),
                original_sha256: "sha-none".into(),
                original_plex_thumb_path: None,
                applied_hash: Some("hash-none".into()),
                applied_badges: vec!["4K".into()],
                applied_plex_thumb_path: None,
                applied_at: Some(now),
                last_error: None,
                updated_at: now,
            },
        )
        .await
        .unwrap();
        clear_kometa_overlay_applied_claimed(&db, None, "rk-none-claim")
            .await
            .unwrap();
        let cleared = get_kometa_overlay_state(&db, "rk-none-claim")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cleared.applied_hash, None);
        assert!(cleared.applied_badges.is_empty());
    }

    #[tokio::test]
    async fn public_overlay_states_and_attributed_bytes_exclude_reclassified_restricted_and_foreign_data(
    ) {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_public_overlay_filter.db")).unwrap();
        let originals = OverlayOriginalsStore::new(dir.path().join("originals"), 64).unwrap();
        let png = make_test_png(32, 48);
        let now = Utc::now();

        let movie = make_item(
            "cat-pub-movie",
            MediaKind::Movie,
            "Public Movie",
            Some(2025),
            json!({}),
        );
        let reclass = make_item(
            "cat-reclass",
            MediaKind::Movie,
            "Soon Restricted",
            Some(2025),
            json!({}),
        );
        db.upsert_catalog_item(&movie).await.unwrap();
        db.upsert_catalog_item(&reclass).await.unwrap();

        let root_str = dir.path().to_string_lossy().into_owned();
        let now_str = now.to_rfc3339();
        db.with_conn(move |conn| {
            for (id, kind, title) in [
                ("cat-xxx-alias", " XXX ", "Alias Restricted"),
                ("cat-unknown-kind", "legacy_unknown", "Unknown Kind"),
            ] {
                conn.execute(
                    "INSERT INTO catalog_items
                     (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 2025, 1, 'default', ?4, 'available', '{}', ?5, ?5)",
                    monarr_db::rusqlite::params![id, kind, title, root_str, now_str],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await
        .unwrap();

        for (rk, cid, rel) in [
            ("rk-pub-movie", Some("cat-pub-movie"), "rk_pub_movie.png"),
            ("rk-reclass", Some("cat-reclass"), "rk_reclass.png"),
            ("rk-xxx-alias", Some("cat-xxx-alias"), "rk_xxx_alias.png"),
            (
                "rk-unknown-kind",
                Some("cat-unknown-kind"),
                "rk_unknown_kind.png",
            ),
            ("rk-dangling", Some("cat-missing"), "rk_dangling.png"),
            ("rk-unlinked", None, "rk_unlinked.png"),
        ] {
            let sha = originals.write_atomic(rel, &png).unwrap();
            upsert_kometa_overlay_state(
                &db,
                &KometaOverlayStateRow {
                    plex_item_rating_key: rk.to_string(),
                    plex_section_key: "1".to_string(),
                    catalog_item_id: cid.map(ToOwned::to_owned),
                    original_rel_path: rel.to_string(),
                    original_sha256: sha,
                    original_plex_thumb_path: None,
                    applied_hash: Some(format!("hash-{rk}")),
                    applied_badges: vec!["4K".to_string()],
                    applied_plex_thumb_path: None,
                    applied_at: Some(now),
                    last_error: None,
                    updated_at: now,
                },
            )
            .await
            .unwrap();
        }
        std::fs::write(originals.dir().join("foreign-extra.bin"), vec![7u8; 2048]).unwrap();

        // Reclassify previously visible movie to 'adult'.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'adult' WHERE id = 'cat-reclass'",
                [],
            )
            .map(|_| ())
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let public_states = list_public_kometa_overlay_states(&db, None).await.unwrap();
        assert_eq!(public_states.len(), 1);
        assert_eq!(public_states[0].plex_item_rating_key, "rk-pub-movie");
        assert!(get_public_kometa_overlay_state(&db, "rk-pub-movie")
            .await
            .unwrap()
            .is_some());
        assert!(get_public_kometa_overlay_state(&db, "rk-reclass")
            .await
            .unwrap()
            .is_none());
        assert!(get_public_kometa_overlay_state(&db, "rk-xxx-alias")
            .await
            .unwrap()
            .is_none());
        assert!(get_public_kometa_overlay_state(&db, "rk-unknown-kind")
            .await
            .unwrap()
            .is_none());
        assert!(get_public_kometa_overlay_state(&db, "rk-dangling")
            .await
            .unwrap()
            .is_none());
        assert!(get_public_kometa_overlay_state(&db, "rk-unlinked")
            .await
            .unwrap()
            .is_none());

        // Internal reader still sees all rows for cleanup/reset.
        let internal_states = list_kometa_overlay_states(&db, None).await.unwrap();
        assert_eq!(internal_states.len(), 6);

        // Attributed bytes count only the visible state's original file, excluding hidden/foreign files.
        let attributed =
            originals.attributed_bytes(public_states.iter().map(|s| s.original_rel_path.as_str()));
        assert_eq!(attributed, png.len() as u64);
        assert!(originals.total_bytes() > attributed);
    }

    #[tokio::test]
    async fn overlay_apply_and_revert_defer_during_active_plex_streams_and_block_restricted_items()
    {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DeferringTransport {
            defer: Arc<AtomicBool>,
            clean_png: Vec<u8>,
            uploads: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
        }

        #[async_trait]
        impl PlexCollectionTransport for DeferringTransport {
            async fn machine_id(&self) -> Result<String> {
                Ok("mach-defer".into())
            }
            async fn list_sections(&self) -> Result<Vec<TransportSectionInfo>> {
                Ok(vec![])
            }
            async fn list_collections(
                &self,
                _section_key: &str,
            ) -> Result<Vec<TransportCollectionInfo>> {
                Ok(vec![])
            }
            async fn collection_items(&self, _collection_rating_key: &str) -> Result<Vec<String>> {
                Ok(vec![])
            }
            async fn create_collection(
                &self,
                _machine_id: &str,
                section_key: &str,
                _plex_type: u8,
                title: &str,
                _initial_rating_keys: &[String],
            ) -> Result<TransportCollectionInfo> {
                Ok(TransportCollectionInfo {
                    rating_key: "col-1".into(),
                    title: title.into(),
                    section_key: section_key.into(),
                    child_count: 0,
                    smart: false,
                })
            }
            async fn add_items_to_collection(
                &self,
                _machine_id: &str,
                _collection_rating_key: &str,
                rating_keys: &[String],
            ) -> Result<usize> {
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
                Ok(())
            }
            async fn sync_collection_labels(
                &self,
                _section_key: &str,
                _collection_rating_key: &str,
                _labels: &[String],
            ) -> Result<()> {
                Ok(())
            }
            async fn fetch_overlay_source_poster(
                &self,
                thumb_path: &str,
                _max_w: u32,
                _max_h: u32,
            ) -> Result<(Vec<u8>, String)> {
                if thumb_path.ends_with("/thumb/uploaded") {
                    if let Some(last) = self.uploads.lock().unwrap().last() {
                        return Ok((last.clone(), "image/jpeg".into()));
                    }
                }
                Ok((self.clean_png.clone(), "image/png".into()))
            }
            async fn upload_poster(
                &self,
                rating_key: &str,
                bytes: Vec<u8>,
                _content_type: &str,
            ) -> Result<Option<String>> {
                self.uploads.lock().unwrap().push(bytes);
                Ok(Some(format!(
                    "/library/metadata/{rating_key}/thumb/uploaded"
                )))
            }
            fn should_defer_maintenance(&self) -> Option<String> {
                self.defer
                    .load(Ordering::SeqCst)
                    .then(|| "1 active Plex stream".to_string())
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_defer.db")).unwrap();
        let originals = OverlayOriginalsStore::new(dir.path().join("originals"), 64).unwrap();
        let budget = monarr_kernel::ContainerMemoryBudget::from_cgroup_limit(Some(
            1024 * monarr_kernel::MIB,
        ));
        let compositor = OverlayCompositor::new(originals, SharedAdmissionController::new(&budget));
        let clean_png = make_test_png(400, 600);
        let defer_flag = Arc::new(AtomicBool::new(true));
        let uploads = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tx = DeferringTransport {
            defer: Arc::clone(&defer_flag),
            clean_png: clean_png.clone(),
            uploads: Arc::clone(&uploads),
        };

        let style = OverlayStyleConfig::default();
        let movie = make_item(
            "cat-defer-1",
            MediaKind::Movie,
            "Arrival",
            Some(2016),
            json!({ "imdb_rating": 8.1 }),
        );
        let pitem = make_plex_item(
            "rk-defer-1",
            "1",
            "movie",
            "Arrival",
            Some("cat-defer-1"),
            vec![],
            Some("/library/metadata/rk-defer-1/thumb/1"),
        );

        // Active Plex stream defers live overlay apply (zero uploads).
        let err = compositor
            .apply_overlay_for_item(&db, &tx, &pitem, &movie, None, &style, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("deferred during active playback"));
        assert!(uploads.lock().unwrap().is_empty());

        // Restricted item fails closed identically to missing even when idle.
        defer_flag.store(false, Ordering::SeqCst);
        let restricted = make_item(
            "cat-restricted-1",
            MediaKind::Adult,
            "Restricted Title",
            Some(2025),
            json!({}),
        );
        let prestricted = make_plex_item(
            "rk-restricted-1",
            "1",
            "movie",
            "Restricted Title",
            Some("cat-restricted-1"),
            vec![],
            Some("/library/metadata/rk-restricted-1/thumb/1"),
        );
        let r_err = compositor
            .apply_overlay_for_item(&db, &tx, &prestricted, &restricted, None, &style, false)
            .await
            .unwrap_err();
        assert!(matches!(r_err, MonarrError::NotFound(_)));
        assert!(uploads.lock().unwrap().is_empty());

        // Idle apply succeeds and backs up clean original; active stream then defers revert.
        let applied = compositor
            .apply_overlay_for_item(&db, &tx, &pitem, &movie, None, &style, false)
            .await
            .unwrap();
        assert!(applied.uploaded);
        assert_eq!(uploads.lock().unwrap().len(), 1);

        defer_flag.store(true, Ordering::SeqCst);
        let rev_err = compositor
            .revert_overlay_for_item(&db, &tx, "rk-defer-1", false)
            .await
            .unwrap_err();
        assert!(rev_err
            .to_string()
            .contains("deferred during active playback"));
        assert_eq!(uploads.lock().unwrap().len(), 1);

        // Once stream finishes, reversible restore uploads exact original bytes.
        defer_flag.store(false, Ordering::SeqCst);
        assert!(compositor
            .revert_overlay_for_item(&db, &tx, "rk-defer-1", false)
            .await
            .unwrap());
        assert_eq!(uploads.lock().unwrap().len(), 2);
        assert_eq!(uploads.lock().unwrap()[1], clean_png);
    }

    #[tokio::test]
    async fn as17_as18_kometa_blocks_rule_ssrf_overrides_redacts_keys_and_rejects_font_path() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let mut bad_rule = db::KometaRuleRow {
            id: "r-evil".into(),
            name: "Evil Rule".into(),
            rule_kind: "collection".into(),
            media_kind: "movie".into(),
            enabled: true,
            priority: 1,
            plex_section_keys: vec![],
            include_channel_feeds: false,
            builder_type: "import_list".into(),
            builder_config_json: json!({
                "provider": "mdblist_list",
                "allow_private_urls": true,
                "mdblist_api_key": "MDB_SECRET"
            }),
            presentation_json: json!({}),
            overlay_style_json: json!({}),
            schedule_cron: None,
            source_yaml_hash: None,
            created_at: now,
            updated_at: now,
        };
        assert!(matches!(
            rules::validate_rule(&bad_rule),
            Err(MonarrError::Policy(_))
        ));

        // Even if a pre-existing DB row holds a plaintext key, listing redacts it.
        db::save_rules(&db, &[bad_rule.clone()], false)
            .await
            .unwrap();
        let listed = db::list_kometa_rules(&db, None, false).await.unwrap();
        let listed_json = serde_json::to_string(&listed).unwrap();
        assert!(!listed_json.contains("MDB_SECRET"));

        // MDBList rejects non-MDBList URLs before making any outbound call.
        let client = connectors::ExternalBuilderClient::new(
            HttpClientPool::shared().clone(),
            connectors::ExternalBuilderConfig {
                mdblist_api_key: Some("MDB_SECRET".into()),
                ..Default::default()
            },
        );
        assert!(matches!(
            client.fetch_mdblist("https://attacker.example/list").await,
            Err(MonarrError::Policy(_))
        ));

        // Effective builder config ignores per-rule allow_private_urls/base_url/api_key overrides.
        let engine = CollectionsEngine::new(CollectionsModuleConfig::default(), db.clone());
        let eff = engine.effective_external_builder_config(&bad_rule);
        assert!(!eff.allow_private_urls);
        assert!(eff.mdblist_api_key.is_none());

        // AS-18: font_path rejected both in selected_style and render_poster without reading disk.
        bad_rule.rule_kind = "overlay".into();
        bad_rule.builder_config_json = json!({});
        bad_rule.overlay_style_json = json!({
            "show_resolution": true,
            "font_path": "/dev/zero"
        });
        assert!(matches!(
            overlays::selected_style(&bad_rule.overlay_style_json),
            Err(MonarrError::Policy(_))
        ));
        let dir = tempfile::tempdir().unwrap();
        let originals = overlays::OverlayOriginalsStore::new(dir.path().join("orig"), 16).unwrap();
        let comp = overlays::OverlayCompositor::new(originals, SharedAdmissionController::shared());
        let style = overlays::OverlayStyleConfig {
            font_path: Some("/dev/zero".into()),
            ..Default::default()
        };
        assert!(matches!(
            comp.render_poster(Vec::new(), overlays::OverlaySignals::default(), style)
                .await,
            Err(MonarrError::Policy(_))
        ));
    }

    #[test]
    fn as90_yaml_safety_blocks_flow_alias_bomb_fast_and_allows_quoted_rb_and_comments() {
        let mut bomb = String::from("a: &a [\"x\",\"x\"]\n");
        for lvl in 1..=10 {
            let prev = if lvl == 1 {
                "a".to_string()
            } else {
                format!("l{}", lvl - 1)
            };
            bomb.push_str(&format!(
                "l{lvl}: &l{lvl} [*{prev},*{prev},*{prev},*{prev},*{prev}]\n"
            ));
        }
        let start = Instant::now();
        let res = parse_kometa_yaml(&bomb);
        let elapsed = start.elapsed();
        assert!(matches!(res, Err(MonarrError::Policy(_))));
        assert!(
            elapsed < Duration::from_millis(10),
            "flow alias bomb took {elapsed:?}, expected <10ms"
        );

        // Quoted "&", plain scalar "R&B", block scalar text, and "# ***" comments must succeed.
        let safe_yaml = r#"
# *** header comment with &anchor and *alias ***
collections:
  "R&B Classics":
    summary: "Best of R&B and 'Tom & Jerry' *specials*"
    sort_title: R&B
    smart_filter:
      genre: "R&B"
"#;
        let parsed = parse_kometa_yaml(safe_yaml).unwrap();
        assert_eq!(parsed.rules.len(), 1);
        assert_eq!(parsed.rules[0].name, "R&B Classics");
    }

    #[tokio::test]
    async fn as91_daily_schedule_slot_fires_once_across_three_consecutive_ticks() {
        let db = Database::open_in_memory().unwrap();
        let cfg = CollectionsModuleConfig {
            schedule_cron: "daily".into(),
            dry_run: true,
            ..Default::default()
        };
        let engine = CollectionsEngine::new(cfg, db.clone());
        let now = Utc::now();
        let rule = KometaRuleRow {
            id: "rule-daily-once".into(),
            name: "Daily Once".into(),
            rule_kind: "collection".into(),
            media_kind: "movie".into(),
            enabled: true,
            priority: 10,
            plex_section_keys: vec![],
            include_channel_feeds: false,
            builder_type: "smart_filter".into(),
            builder_config_json: json!({ "all_items": true }),
            presentation_json: json!({}),
            overlay_style_json: json!({}),
            schedule_cron: Some("daily".into()),
            source_yaml_hash: None,
            created_at: now,
            updated_at: now,
        };
        upsert_kometa_rule(&db, &rule).await.unwrap();

        let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-20T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = t0 + chrono::Duration::seconds(60);
        let t2 = t0 + chrono::Duration::seconds(120);
        let next_day = t0 + chrono::Duration::days(1);

        assert!(engine.tick_schedule_at(t0).await.unwrap());
        assert!(!engine.tick_schedule_at(t1).await.unwrap());
        assert!(!engine.tick_schedule_at(t2).await.unwrap());
        assert!(engine.tick_schedule_at(next_day).await.unwrap());
    }

    #[tokio::test]
    async fn a_due_collection_still_runs_when_its_job_starts_late() {
        let db = Database::open_in_memory().unwrap();
        let cfg = CollectionsModuleConfig {
            schedule_cron: "never".into(),
            dry_run: false,
            ..Default::default()
        };
        let engine = CollectionsEngine::new(cfg, db.clone());
        // A day that is over, so the rule is due only because of the slot below.
        let slot = Utc::now() - chrono::Duration::days(3);
        let rule = |id: &str, builder: &str, schedule: String| KometaRuleRow {
            id: id.into(),
            name: id.into(),
            rule_kind: "collection".into(),
            media_kind: "movie".into(),
            enabled: true,
            priority: 10,
            plex_section_keys: vec![],
            include_channel_feeds: false,
            builder_type: builder.into(),
            builder_config_json: json!({ "all_items": true }),
            presentation_json: json!({}),
            overlay_style_json: json!({}),
            schedule_cron: Some(schedule),
            source_yaml_hash: None,
            created_at: slot,
            updated_at: slot,
        };
        let monthly = rule(
            "monthly",
            "smart_filter",
            format!("monthly({})", slot.day()),
        );
        upsert_kometa_rule(&db, &monthly).await.unwrap();
        let transport = MockPlexTransport {
            sections: vec![TransportSectionInfo {
                key: "1".into(),
                title: "Movies".into(),
                section_type: "movie".into(),
            }],
            collections: Mutex::new(vec![]),
            members: Mutex::new(HashMap::new()),
            posters: Mutex::new(HashMap::new()),
            source_posters: HashMap::new(),
            write_calls: AtomicUsize::new(0),
            source_fetch_calls: AtomicUsize::new(0),
        };
        let detail = json!({});
        let run = || {
            engine.handle_postprocess_job(
                "kometa_collection_sync",
                &detail,
                false,
                Some(&transport),
            )
        };
        assert_eq!(run().await.unwrap()["collections_evaluated"], 0);
        assert!(engine.tick_schedule_at(slot).await.unwrap());
        assert_eq!(run().await.unwrap()["collections_evaluated"], 1);
        assert_eq!(run().await.unwrap()["collections_evaluated"], 0);

        // A list that cannot be loaded fails the job but not the other collection.
        let mut broken = rule("broken", "import_list", "all".into());
        broken.priority = 99;
        broken.builder_config_json = json!({ "provider": "trakt_trending", "spec": 10 });
        upsert_kometa_rule(&db, &broken).await.unwrap();
        let shelf = rule("shelf", "smart_filter", "all".into());
        upsert_kometa_rule(&db, &shelf).await.unwrap();
        let film = make_item("film", MediaKind::Movie, "Film", Some(2020), json!({}));
        db.upsert_catalog_item(&film).await.unwrap();
        let plex = make_plex_item("rk-film", "1", "movie", "Film", Some("film"), vec![], None);
        db.upsert_plex_items_batch(&[plex]).await.unwrap();
        assert!(run().await.is_err());
        assert_eq!(transport.collections.lock().unwrap()[0].title, "shelf");
    }

    #[test]
    fn cron_day_fields_match_either_day_when_both_are_limited() {
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        // 2026-12-14 is a Monday, 2026-12-15 a Tuesday.
        let both = CronSchedule::parse("0 4 15 * 1").unwrap();
        assert!(both.matches(at("2026-12-14T04:00:00Z")));
        assert!(both.matches(at("2026-12-15T04:00:00Z")));
        assert!(!both.matches(at("2026-12-16T04:00:00Z")));
        let monday = CronSchedule::parse("0 4 * * 1").unwrap();
        assert!(!monday.matches(at("2026-12-15T04:00:00Z")));
    }

    #[tokio::test]
    async fn as92_channel_feed_maps_to_show_tautulli_scoped_and_awards_tmdb_collection_wired() {
        let feed_item = make_item(
            "cf-1",
            MediaKind::ChannelFeed,
            "Tech Channel",
            Some(2025),
            json!({ "tmdb_id": 555001 }),
        );
        let plex_show = make_plex_item(
            "rk-cf-1",
            "2",
            "show",
            "Tech Channel",
            Some("cf-1"),
            vec!["tmdb://555001".into()],
            None,
        );
        // Excluded when neither opted in nor targeting ChannelFeed.
        assert!(match_catalog_items_to_plex(
            std::slice::from_ref(&feed_item),
            std::slice::from_ref(&plex_show),
            &[],
            MediaKind::Tv,
            false,
        )
        .is_empty());
        // Matched as "show" when targeting ChannelFeed or opted in.
        let m = match_catalog_items_to_plex(
            std::slice::from_ref(&feed_item),
            std::slice::from_ref(&plex_show),
            &[],
            MediaKind::ChannelFeed,
            false,
        );
        assert_eq!(
            m.get("cf-1").map(|x| x.rating_key.as_str()),
            Some("rk-cf-1")
        );
        let m_opt =
            match_catalog_items_to_plex(&[feed_item], &[plex_show], &[], MediaKind::Tv, true);
        assert_eq!(
            m_opt.get("cf-1").map(|x| x.rating_key.as_str()),
            Some("rk-cf-1")
        );

        // tmdb_collection_id filter in materialize_dynamic_collections.
        let m1 = make_item(
            "m-col-1",
            MediaKind::Movie,
            "Dune",
            Some(2021),
            json!({ "collection_tmdb_id": 726871, "collection_title": "Dune Collection", "awards": ["Oscars Best Sound"] }),
        );
        let m2 = make_item(
            "m-col-2",
            MediaKind::Movie,
            "Other",
            Some(2021),
            json!({ "collection_tmdb_id": 999 }),
        );
        let now = Utc::now();
        let col_rule = KometaRuleRow {
            id: "r-tmdb-col".into(),
            name: "Dune Franchise".into(),
            rule_kind: "collection".into(),
            media_kind: "movie".into(),
            enabled: true,
            priority: 10,
            plex_section_keys: vec![],
            include_channel_feeds: false,
            builder_type: "tmdb_franchise".into(),
            builder_config_json: json!({ "tmdb_collection_id": 726871 }),
            presentation_json: json!({}),
            overlay_style_json: json!({}),
            schedule_cron: None,
            source_yaml_hash: None,
            created_at: now,
            updated_at: now,
        };
        let groups = materialize_dynamic_collections(&col_rule, &[m1.clone(), m2.clone()], &[]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].items.len(), 1);
        assert_eq!(groups[0].items[0].id, "m-col-1");

        // awards builder wired in dry_run_local_preview.
        let db = Database::open_in_memory().unwrap();
        db.upsert_catalog_item(&m1).await.unwrap();
        db.upsert_catalog_item(&m2).await.unwrap();
        let awards_rule = KometaRuleRow {
            id: "r-awards".into(),
            name: "Oscar Winners".into(),
            builder_type: "awards".into(),
            builder_config_json: json!({ "spec": "oscars" }),
            ..col_rule
        };
        upsert_kometa_rule(&db, &awards_rule).await.unwrap();
        let engine = CollectionsEngine::new(CollectionsModuleConfig::default(), db.clone());
        let preview = engine
            .dry_run_local_preview(Some(&["r-awards".into()]))
            .await
            .unwrap();
        assert_eq!(preview.diffs.len(), 1);
        assert_eq!(preview.diffs[0].to_add, vec!["m-col-1".to_string()]);
    }

    #[tokio::test]
    async fn as92_tautulli_stats_do_not_mix_movies_and_tv() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = json!({
                    "response": {
                        "data": [
                            { "stat_id": "popular_movies", "rows": [{ "title": "Movie A", "year": 2024, "guid": "tmdb://11" }] },
                            { "stat_id": "popular_tv", "rows": [{ "title": "Show B", "year": 2024, "guid": "tmdb://22" }] }
                        ]
                    }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let client = ExternalBuilderClient::new(
            HttpClientPool::shared().clone(),
            ExternalBuilderConfig {
                tautulli_url: Some(format!("http://{addr}")),
                tautulli_api_key: Some("k".into()),
                allow_private_urls: true,
                ..Default::default()
            },
        );
        let tv = client
            .fetch_tautulli_most_watched(None, MediaKind::Tv, 30, 10)
            .await
            .unwrap();
        assert_eq!(tv.len(), 1);
        assert_eq!(tv[0].external_id, "22");
        let movies = client
            .fetch_tautulli_most_watched(None, MediaKind::Movie, 30, 10)
            .await
            .unwrap();
        assert_eq!(movies.len(), 1);
        assert_eq!(movies[0].external_id, "11");
        server.abort();
    }

    #[tokio::test]
    async fn as94_url_segment_traversal_rejected_public_api_pinned_and_subprocess_fails_closed() {
        let client = ExternalBuilderClient::new(
            HttpClientPool::shared().clone(),
            ExternalBuilderConfig {
                tmdb_api_key: Some("k".into()),
                tmdb_base_url: Some("http://127.0.0.1:9".into()),
                trakt_client_id: Some("k".into()),
                trakt_base_url: Some("http://127.0.0.1:9".into()),
                mdblist_base_url: Some("https://mdblist.com".into()),
                imdb_base_url: Some("https://www.imdb.com".into()),
                allow_private_urls: true,
                ..Default::default()
            },
        );
        // Path traversal rejected before any HTTP call.
        assert!(matches!(
            client.fetch_tmdb_list("../account").await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            client
                .fetch_trakt_user_list("../admin", Some("list"), MediaKind::Movie)
                .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            client
                .fetch_trakt_user_list("alice", Some("../secret"), MediaKind::Movie)
                .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            client
                .fetch_imdb_chart_or_list("ls123/../../etc", MediaKind::Movie)
                .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            client.fetch_mdblist("alice/../admin").await,
            Err(MonarrError::Parse(_))
        ));
        // Public metadata APIs enforce PublicOnly even when allow_private_urls is true.
        assert!(matches!(
            client.fetch_tmdb_list("123").await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            client
                .fetch_trakt_chart(MediaKind::Movie, "trending", 5)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Constrained 256 MiB host must fail closed on subprocess error (no in-process fallback).
        let dir = tempdir().unwrap();
        let originals = OverlayOriginalsStore::new(dir.path().join("orig"), 16).unwrap();
        let budget =
            monarr_kernel::ContainerMemoryBudget::from_cgroup_limit(Some(256 * monarr_kernel::MIB));
        assert!(budget.constrained_256m);
        let comp = OverlayCompositor::new(originals, SharedAdmissionController::new(&budget));
        let res = comp
            .render_poster(
                make_test_png(400, 600),
                OverlaySignals::default(),
                OverlayStyleConfig::default(),
            )
            .await;
        assert!(res.is_err(), "expected subprocess failure to fail closed");

        // Duplicate rating_key in replace_owned_members does not fail with PK error.
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let rule = KometaRuleRow {
            id: "r-dedup".into(),
            name: "Dedup".into(),
            rule_kind: "collection".into(),
            media_kind: "movie".into(),
            enabled: true,
            priority: 1,
            plex_section_keys: vec!["1".into()],
            include_channel_feeds: false,
            builder_type: "smart_filter".into(),
            builder_config_json: json!({ "all_items": true }),
            presentation_json: json!({}),
            overlay_style_json: json!({}),
            schedule_cron: None,
            source_yaml_hash: None,
            created_at: now,
            updated_at: now,
        };
        upsert_kometa_rule(&db, &rule).await.unwrap();
        let dup_row = KometaCollectionMemberRow {
            rule_id: "r-dedup".into(),
            collection_name: "Dedup".into(),
            plex_section_key: "1".into(),
            plex_collection_rating_key: Some("c1".into()),
            plex_item_rating_key: "rk-dup".into(),
            catalog_item_id: Some("cat-1".into()),
            match_source: "exact_guid".into(),
            synced_at: now,
        };
        replace_owned_members(
            &db,
            "r-dedup",
            "Dedup",
            "1",
            &[dup_row.clone(), dup_row],
            None,
            None,
        )
        .await
        .unwrap();
        let saved = list_kometa_collection_members(&db, "r-dedup", Some("Dedup"))
            .await
            .unwrap();
        assert_eq!(saved.len(), 1);
    }

    #[tokio::test]
    async fn as82_overlay_rollback_and_recovery_succeed_with_reencoding_plex_mock() {
        struct ReencodingPlexTransport {
            posters: Mutex<HashMap<String, Vec<u8>>>,
            raw_uploaded: Mutex<HashMap<String, Vec<u8>>>,
            seq: AtomicUsize,
        }

        fn reencode_jpeg(bytes: &[u8]) -> Vec<u8> {
            let img = image::load_from_memory(bytes).unwrap();
            let mut out = std::io::Cursor::new(Vec::new());
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 78);
            enc.encode_image(&img).unwrap();
            out.into_inner()
        }

        #[async_trait]
        impl PlexCollectionTransport for ReencodingPlexTransport {
            async fn machine_id(&self) -> Result<String> {
                Ok("mid-reenc".into())
            }
            async fn list_sections(&self) -> Result<Vec<TransportSectionInfo>> {
                Ok(vec![])
            }
            async fn list_collections(&self, _: &str) -> Result<Vec<TransportCollectionInfo>> {
                Ok(vec![])
            }
            async fn collection_items(&self, _: &str) -> Result<Vec<String>> {
                Ok(vec![])
            }
            async fn create_collection(
                &self,
                _: &str,
                _: &str,
                _: u8,
                _: &str,
                _: &[String],
            ) -> Result<TransportCollectionInfo> {
                Err(MonarrError::Internal("unused".into()))
            }
            async fn add_items_to_collection(
                &self,
                _: &str,
                _: &str,
                _: &[String],
            ) -> Result<usize> {
                Ok(0)
            }
            async fn remove_item_from_collection(&self, _: &str, _: &str) -> Result<()> {
                Ok(())
            }
            async fn delete_collection(&self, _: &str) -> Result<()> {
                Ok(())
            }
            async fn update_collection_metadata(
                &self,
                _: &str,
                _: Option<&str>,
                _: Option<&str>,
                _: Option<i32>,
                _: Option<i32>,
            ) -> Result<()> {
                Ok(())
            }
            async fn sync_collection_labels(&self, _: &str, _: &str, _: &[String]) -> Result<()> {
                Ok(())
            }
            async fn fetch_overlay_source_poster(
                &self,
                thumb_path: &str,
                _: u32,
                _: u32,
            ) -> Result<(Vec<u8>, String)> {
                let bytes = self
                    .posters
                    .lock()
                    .unwrap()
                    .get(thumb_path)
                    .cloned()
                    .ok_or_else(|| MonarrError::NotFound("poster missing".into()))?;
                Ok((bytes, "image/jpeg".into()))
            }
            async fn upload_poster(
                &self,
                rating_key: &str,
                bytes: Vec<u8>,
                _: &str,
            ) -> Result<Option<String>> {
                let n = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
                let path = format!("/library/metadata/{rating_key}/thumb/reenc-{n}");
                // Simulate Plex /photo/:/transcode re-encoding bytes to a different SHA-256.
                let transcoded = reencode_jpeg(&bytes);
                assert_ne!(sha256_hex(&transcoded), sha256_hex(&bytes));
                self.posters
                    .lock()
                    .unwrap()
                    .insert(path.clone(), transcoded);
                self.raw_uploaded
                    .lock()
                    .unwrap()
                    .insert(rating_key.to_string(), bytes);
                Ok(Some(path))
            }
            fn should_defer_maintenance(&self) -> Option<String> {
                None
            }
        }

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("kometa_as82.db")).unwrap();
        let originals = OverlayOriginalsStore::new(dir.path().join("orig"), 16).unwrap();
        let budget = monarr_kernel::ContainerMemoryBudget::from_cgroup_limit(Some(
            1024 * monarr_kernel::MIB,
        ));
        let compositor = OverlayCompositor::new(originals, SharedAdmissionController::new(&budget));
        let clean_png = make_test_png(400, 600);
        let item = make_item(
            "cat-reenc",
            MediaKind::Movie,
            "Reencode Test",
            Some(2024),
            json!({ "imdb_rating": 8.5 }),
        );
        let pitem = make_plex_item(
            "rk-reenc",
            "1",
            "movie",
            "Reencode Test",
            Some("cat-reenc"),
            vec!["tmdb://777".into()],
            Some("/library/metadata/rk-reenc/thumb/orig"),
        );
        db.upsert_catalog_item(&item).await.unwrap();
        db.upsert_plex_items_batch(std::slice::from_ref(&pitem))
            .await
            .unwrap();
        let tx = ReencodingPlexTransport {
            posters: Mutex::new(HashMap::from([(
                "/library/metadata/rk-reenc/thumb/orig".into(),
                clean_png.clone(),
            )])),
            raw_uploaded: Mutex::new(HashMap::new()),
            seq: AtomicUsize::new(0),
        };
        let style = OverlayStyleConfig {
            canvas_width: 400,
            canvas_height: 600,
            ..Default::default()
        };

        let applied = compositor
            .apply_overlay_for_item(&db, &tx, &pitem, &item, None, &style, false)
            .await
            .unwrap();
        assert!(applied.uploaded);
        // The upload is known before the next library sync.
        let listed = || async {
            let item = db.get_plex_item_by_rating_key("rk-reenc").await.unwrap();
            item.unwrap()
        };
        assert_eq!(listed().await.thumb_path, applied.new_thumb_path);
        // Plex lists `thumb` with this picture from now on.
        let show = |thumb: &str, bytes: Vec<u8>| {
            let path = format!("/library/metadata/rk-reenc/thumb/{thumb}");
            tx.posters.lock().unwrap().insert(path.clone(), bytes);
            let mut item = pitem.clone();
            item.thumb_path = Some(path);
            item
        };
        // A metadata refresh changes the path but not the picture.
        let ours = tx.posters.lock().unwrap()[applied.new_thumb_path.as_ref().unwrap()].clone();
        let refreshed = show("refreshed", ours);
        db.upsert_plex_items_batch(std::slice::from_ref(&refreshed))
            .await
            .unwrap();
        let again = compositor
            .apply_overlay_for_item(&db, &tx, &refreshed, &item, None, &style, false)
            .await
            .unwrap();
        assert!(again.skipped_unchanged);
        // Revert must succeed even though /photo/:/transcode returns different SHA-256 bytes.
        assert!(compositor
            .revert_overlay_for_item(&db, &tx, "rk-reenc", false)
            .await
            .unwrap());
        assert_eq!(
            tx.raw_uploaded.lock().unwrap().get("rk-reenc").unwrap(),
            &clean_png
        );

        // A poster chosen after that is the one that gets the badges, and comes back.
        let mut chosen = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(400, 600, image::Rgb([200, 30, 90]))
            .write_to(&mut chosen, image::ImageFormat::Png)
            .unwrap();
        let chosen = chosen.into_inner();
        let picked = show("picked", chosen.clone());
        db.upsert_plex_items_batch(std::slice::from_ref(&picked))
            .await
            .unwrap();
        compositor
            .apply_overlay_for_item(&db, &tx, &picked, &item, None, &style, false)
            .await
            .unwrap();
        assert!(compositor
            .revert_overlay_for_item(&db, &tx, "rk-reenc", false)
            .await
            .unwrap());
        assert_eq!(tx.raw_uploaded.lock().unwrap()["rk-reenc"], chosen);

        // Interrupted-apply recovery with transcoded bytes and changed thumb_path also succeeds.
        let signals = OverlaySignals::from_item_and_mediainfo(&item, None);
        let rendered = compositor
            .render_poster(clean_png.clone(), signals.clone(), style.clone())
            .await
            .unwrap();
        let transcoded = reencode_jpeg(&rendered);
        let visual_sig = compute_poster_visual_sig(&rendered).unwrap();
        let orig_rel = OverlayOriginalsStore::sanitized_rel_path("rk-reenc", "image/png");
        let orig_sha = sha256_hex(&clean_png);
        let applied_hash = compute_applied_overlay_hash(&orig_sha, &signals, &style, None);
        let rk_key = format!(
            "kometa.overlay.receipt.{}",
            hex::encode(Sha256::digest(b"rk-reenc"))
        );
        upsert_overlay_state_and_receipt_claimed(
            &db,
            None,
            &KometaOverlayStateRow {
                plex_item_rating_key: "rk-reenc".into(),
                plex_section_key: "1".into(),
                catalog_item_id: Some("cat-reenc".into()),
                original_rel_path: orig_rel,
                original_sha256: orig_sha.clone(),
                original_plex_thumb_path: Some("/library/metadata/rk-reenc/thumb/orig".into()),
                applied_hash: None,
                applied_badges: vec![],
                applied_plex_thumb_path: None,
                applied_at: None,
                last_error: None,
                updated_at: Utc::now(),
            },
            Some((
                &rk_key,
                &json!({
                    "status": "pending",
                    "original_sha256": orig_sha,
                    "pending_applied_hash": applied_hash,
                    "pending_poster_sha256": sha256_hex(&rendered),
                    "pending_visual_sig": visual_sig,
                    "applied_badges": ["IMDb 8.5"],
                }),
            )),
        )
        .await
        .unwrap();
        let mut pitem_post = pitem.clone();
        pitem_post.thumb_path = Some("/library/metadata/rk-reenc/thumb/after-crash".into());
        tx.posters.lock().unwrap().insert(
            "/library/metadata/rk-reenc/thumb/after-crash".into(),
            transcoded,
        );
        let recovered = compositor
            .apply_overlay_for_item(&db, &tx, &pitem_post, &item, None, &style, false)
            .await
            .unwrap();
        assert!(recovered.skipped_unchanged);
        assert!(!recovered.uploaded);
    }

    #[tokio::test]
    async fn as120_as121_cron_sunday_7_originals_hardening_watch_filter_and_readonly_get() {
        // 1. CronSchedule accepts Sunday 7 and range 5-7.
        let sun = CronSchedule::parse("0 3 * * 7").unwrap();
        assert_eq!(sun.days_of_week, vec![0]);
        let sun_dt = chrono::DateTime::parse_from_rfc3339("2026-12-20T03:00:00Z")
            .unwrap()
            .with_timezone(&Utc); // Sunday
        assert!(sun.matches(sun_dt));
        let range = CronSchedule::parse("0 3 * * 5-7").unwrap();
        assert_eq!(range.days_of_week, vec![0, 5, 6]);

        // 2. OverlayOriginalsStore collision safety, path validation, symlink rejection, stale tmp cleanup.
        let dir = tempdir().unwrap();
        let store = OverlayOriginalsStore::new(dir.path().join("orig"), 16).unwrap();
        assert_ne!(
            OverlayOriginalsStore::sanitized_rel_path("a/b", "image/jpeg"),
            OverlayOriginalsStore::sanitized_rel_path("a_b", "image/jpeg")
        );
        assert!(store.resolve_path("..").is_err());
        assert!(store.resolve_path(".").is_err());
        assert!(store.resolve_path("a\0b.png").is_err());

        #[cfg(unix)]
        {
            let secret = dir.path().join("secret.txt");
            std::fs::write(&secret, b"secret").unwrap();
            let link = store.dir().join("sym.png");
            std::os::unix::fs::symlink(&secret, &link).unwrap();
            assert!(store.read("sym.png").is_err());
        }

        // 3. load_local_watch_stats filters out restricted kinds.
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let pub_m = make_item("m-pub", MediaKind::Movie, "Public", Some(2024), json!({}));
        db.upsert_catalog_item(&pub_m).await.unwrap();
        db.insert_watch_event(&monarr_core::WatchTelemetryEvent {
            id: "w-pub".into(),
            catalog_item_id: "m-pub".into(),
            media_file_id: "mf".into(),
            profile_name: "u".into(),
            position_secs: 10.0,
            duration_secs: 100.0,
            completed: true,
            watched_at: now,
        })
        .await
        .unwrap();
        let now_str = now.to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (
                    id, kind, title, year, external_id, monitored, quality_profile,
                    root_path, status, metadata_json, created_at, updated_at
                 ) VALUES ('m-adult', 'adult', 'Restricted', 2024, NULL, 1, 'default', '/tmp', 'available', '{}', ?1, ?1)",
                monarr_db::rusqlite::params![now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO watch_events (
                    id, catalog_item_id, media_file_id, profile_name,
                    position_secs, duration_secs, completed, watched_at
                 ) VALUES ('w-adult', 'm-adult', 'mf', 'u', 10.0, 100.0, 1, ?1)",
                monarr_db::rusqlite::params![now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        let stats = load_local_watch_stats(&db, Some(30), 10).await.unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].catalog_item_id, "m-pub");

        // 4. evaluate_collections is strictly read-only (zero KV writes even when dry_run = false).
        let cfg = CollectionsModuleConfig {
            dry_run: false,
            ..Default::default()
        };
        let engine = CollectionsEngine::new(cfg, db.clone());
        let _ = engine.evaluate_collections(None).await.unwrap();
        assert!(db.get_kv("kometa_collections").await.unwrap().is_none());

        // 5. plex_http_client_for_url never returns no_proxy(); LAN -> no_redirect_lan_safe(), public -> public_no_redirect().
        assert!(std::ptr::eq(
            engine.plex_http_client_for_url("http://192.168.1.50:32400"),
            engine.http_pool().no_redirect_lan_safe()
        ));
        assert!(std::ptr::eq(
            engine.plex_http_client_for_url("https://plex.example.com:32400"),
            engine.http_pool().public_no_redirect()
        ));
    }

    #[tokio::test]
    async fn as121_delete_below_minimum_deletes_owned_collection_under_min_items() {
        struct DeleteSpyTransport {
            collections: Mutex<Vec<TransportCollectionInfo>>,
            members: Mutex<HashMap<String, Vec<String>>>,
            deleted: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl PlexCollectionTransport for DeleteSpyTransport {
            async fn machine_id(&self) -> Result<String> {
                Ok("mid-del".into())
            }
            async fn list_sections(&self) -> Result<Vec<TransportSectionInfo>> {
                Ok(vec![])
            }
            async fn list_collections(&self, _: &str) -> Result<Vec<TransportCollectionInfo>> {
                Ok(self.collections.lock().unwrap().clone())
            }
            async fn collection_items(&self, _: &str) -> Result<Vec<String>> {
                Ok(self
                    .members
                    .lock()
                    .unwrap()
                    .get("col-min")
                    .cloned()
                    .unwrap_or_default())
            }
            async fn create_collection(
                &self,
                _: &str,
                _: &str,
                _: u8,
                _: &str,
                _: &[String],
            ) -> Result<TransportCollectionInfo> {
                Err(MonarrError::Internal("unused".into()))
            }
            async fn add_items_to_collection(
                &self,
                _: &str,
                _: &str,
                _: &[String],
            ) -> Result<usize> {
                Ok(0)
            }
            async fn remove_item_from_collection(&self, _: &str, _: &str) -> Result<()> {
                Ok(())
            }
            async fn delete_collection(&self, col_rk: &str) -> Result<()> {
                self.deleted.lock().unwrap().push(col_rk.to_string());
                Ok(())
            }
            async fn update_collection_metadata(
                &self,
                _: &str,
                _: Option<&str>,
                _: Option<&str>,
                _: Option<i32>,
                _: Option<i32>,
            ) -> Result<()> {
                Ok(())
            }
            async fn sync_collection_labels(&self, _: &str, _: &str, _: &[String]) -> Result<()> {
                Ok(())
            }
            async fn fetch_overlay_source_poster(
                &self,
                _: &str,
                _: u32,
                _: u32,
            ) -> Result<(Vec<u8>, String)> {
                Err(MonarrError::NotFound("unused".into()))
            }
            async fn upload_poster(&self, _: &str, _: Vec<u8>, _: &str) -> Result<Option<String>> {
                Ok(None)
            }
            fn should_defer_maintenance(&self) -> Option<String> {
                None
            }
        }

        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let rule = KometaRuleRow {
            id: "r-min".into(),
            name: "Min 3".into(),
            rule_kind: "collection".into(),
            media_kind: "movie".into(),
            enabled: true,
            priority: 1,
            plex_section_keys: vec!["1".into()],
            include_channel_feeds: false,
            builder_type: "smart_filter".into(),
            builder_config_json: json!({ "all_items": true }),
            presentation_json: json!({ "sync_mode": "sync", "minimum_items": 3, "delete_if_empty": true }),
            overlay_style_json: json!({}),
            schedule_cron: None,
            source_yaml_hash: None,
            created_at: now,
            updated_at: now,
        };
        upsert_kometa_rule(&db, &rule).await.unwrap();
        let scope = json!(["mid-del", "1", "col-min", "r-min", "Min 3"]);
        let key = format!(
            "kometa.ownership.{}",
            hex::encode(Sha256::digest(scope.to_string()))
        );
        replace_owned_members(
            &db,
            "r-min",
            "Min 3",
            "1",
            &[
                KometaCollectionMemberRow {
                    rule_id: "r-min".into(),
                    collection_name: "Min 3".into(),
                    plex_section_key: "1".into(),
                    plex_collection_rating_key: Some("col-min".into()),
                    plex_item_rating_key: "rk-a".into(),
                    catalog_item_id: Some("c-a".into()),
                    match_source: "exact_guid".into(),
                    synced_at: now,
                },
                KometaCollectionMemberRow {
                    rule_id: "r-min".into(),
                    collection_name: "Min 3".into(),
                    plex_section_key: "1".into(),
                    plex_collection_rating_key: Some("col-min".into()),
                    plex_item_rating_key: "rk-b".into(),
                    catalog_item_id: Some("c-b".into()),
                    match_source: "exact_guid".into(),
                    synced_at: now,
                },
            ],
            Some((key, json!({ "created": true, "members": ["rk-a", "rk-b"] }))),
            None,
        )
        .await
        .unwrap();

        let tx = DeleteSpyTransport {
            collections: Mutex::new(vec![TransportCollectionInfo {
                rating_key: "col-min".into(),
                title: "Min 3".into(),
                section_key: "1".into(),
                child_count: 2,
                smart: false,
            }]),
            members: Mutex::new(HashMap::from([(
                "col-min".into(),
                vec!["rk-a".into(), "rk-b".into()],
            )])),
            deleted: Mutex::new(vec![]),
        };
        let pres = CollectionPresentationConfig {
            sync_mode: "sync".into(),
            minimum_items: 3,
            delete_if_empty: true,
            ..Default::default()
        };
        // Only 1 desired item (< minimum_items 3) -> deletes owned collection cleanly.
        let diff = reconcile_collection_with_plex(
            &db,
            &tx,
            &rule,
            "Min 3",
            "1",
            1,
            &[PlexMatchedItem {
                rating_key: "rk-a".into(),
                section_key: "1".into(),
                item_type: "movie".into(),
                catalog_item_id: "c-a".into(),
                thumb_path: None,
                match_source: "exact_guid".into(),
            }],
            &[],
            &pres,
            false,
        )
        .await
        .unwrap();
        assert!(diff.deleted);
        assert!(diff.to_add.is_empty());
        assert!(diff.to_remove.is_empty());
        assert_eq!(*tx.deleted.lock().unwrap(), vec!["col-min".to_string()]);
    }
}
