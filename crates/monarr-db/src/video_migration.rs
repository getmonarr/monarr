//! Durable P07-A digest-bound detached library migration plans and owned-only reversal.

use crate::{
    BlocklistEntryRow, CustomFormatRow, Database, DelayProfileRow, ImportExclusionRow,
    MediaFileDetailsRow, MediaFileEntry, MediaRevision, MovieCollectionRow, QualityDefinitionRow,
    QualityProfileRow, ReleaseProfileRow, SceneMappingRow,
};
use chrono::Utc;
use monarr_core::{CatalogItem, CatalogNode, ExternalIdRef, MediaKind, MonarrError, Result};
use ring::digest::{Context, SHA256};
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;

const IDENTITY_HOLD: i64 = 2;

/// Compute a lowercase 64-character SHA-256 hex digest.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&SHA256, bytes);
    digest
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut hex, b| {
            let _ = write!(hex, "{b:02x}");
            hex
        })
}

/// Map `MediaKind` (`Tv` / `Movie`) to migration plan kind (`"sonarr"` / `"radarr"`).
pub fn video_migration_kind_str(kind: MediaKind) -> Result<&'static str> {
    match kind {
        MediaKind::Tv => Ok("sonarr"),
        MediaKind::Movie => Ok("radarr"),
        _ => Err(MonarrError::Policy(
            "video migration only supports tv (sonarr) and movie (radarr)".into(),
        )),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedTag {
    pub id: String,
    pub label: String,
    pub arr_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedCustomFormat {
    pub row: CustomFormatRow,
    pub trash_id: Option<String>,
    pub default_score: Option<i64>,
    pub trash_scores_json: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedQualityProfile {
    pub row: QualityProfileRow,
    pub arr_id: Option<u64>,
    pub trash_id: Option<String>,
    pub score_set: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedNamingConfig {
    pub kind: MediaKind,
    pub config_json: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedMovieCollection {
    pub row: MovieCollectionRow,
    pub arr_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedImportExclusion {
    pub row: ImportExclusionRow,
    pub arr_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedCatalogItem {
    pub item: CatalogItem,
    pub arr_id: u64,
    pub preexisting_id: Option<String>,
    pub tag_labels: Vec<String>,
    pub external_ids: Vec<ExternalIdRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedCatalogNode {
    pub node: CatalogNode,
    pub arr_id: Option<u64>,
    pub preexisting_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedMediaFile {
    pub file: MediaFileEntry,
    pub details: MediaFileDetailsRow,
    pub sha256_hex: String,
    pub arr_id: Option<u64>,
    pub preexisting_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VideoMigrationPlanSpec {
    pub tags: Vec<PlannedTag>,
    pub quality_definitions: Vec<QualityDefinitionRow>,
    pub custom_formats: Vec<PlannedCustomFormat>,
    pub quality_profiles: Vec<PlannedQualityProfile>,
    pub delay_profiles: Vec<DelayProfileRow>,
    pub release_profiles: Vec<ReleaseProfileRow>,
    pub naming_config: Option<PlannedNamingConfig>,
    pub scene_mappings: Vec<SceneMappingRow>,
    pub movie_collections: Vec<PlannedMovieCollection>,
    pub import_exclusions: Vec<PlannedImportExclusion>,
    pub blocklist_entries: Vec<BlocklistEntryRow>,
    pub items: Vec<PlannedCatalogItem>,
    pub nodes: Vec<PlannedCatalogNode>,
    pub files: Vec<PlannedMediaFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoMigrationPlanRecord {
    pub plan_id: String,
    pub kind: MediaKind,
    pub source_digest: String,
    pub canonical_root: String,
    pub local_revision_before: String,
    pub local_revision_after: Option<String>,
    pub plan_json: Value,
    pub state: String,
    pub reviewed_at: String,
    pub applied_at: Option<String>,
    pub reversed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoMigrationOwnershipRow {
    pub plan_id: String,
    pub entity_kind: String,
    pub entity_key: String,
    pub action: String,
    pub applied_digest: String,
    pub prior_state_json: Option<String>,
}

pub struct VideoMigrationCommitInput {
    pub plan_id: String,
    pub kind: MediaKind,
    pub source_digest: String,
    pub canonical_root: String,
    pub file_revisions: Vec<(String, MediaRevision)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoMigrationCommitResult {
    pub plan_id: String,
    pub kind: MediaKind,
    pub state: String,
    pub source_digest: String,
    pub canonical_root: String,
    pub local_revision_before: String,
    pub local_revision_after: String,
    pub idempotent_replay: bool,
    pub created_rules: usize,
    pub skipped_rules: usize,
    pub created_items: usize,
    pub skipped_items: usize,
    pub created_nodes: usize,
    pub skipped_nodes: usize,
    pub created_files: usize,
    pub skipped_files: usize,
    pub created_compat_ids: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoMigrationReverseResult {
    pub plan_id: String,
    pub kind: MediaKind,
    pub state: String,
    pub already_reversed: bool,
    pub reversed_count: usize,
    pub preserved_modified: usize,
    pub preserved_in_use: usize,
    pub local_revision_after: String,
}

fn db_err(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn parse_plan_kind(raw: &str) -> Result<MediaKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "sonarr" => Ok(MediaKind::Tv),
        "radarr" => Ok(MediaKind::Movie),
        other => Err(MonarrError::Database(format!(
            "unknown migration plan kind '{other}'"
        ))),
    }
}

fn hash_bytes_len(ctx: &mut Context, tag: u8, bytes: &[u8]) {
    ctx.update(&[tag]);
    ctx.update(&(bytes.len() as u64).to_le_bytes());
    ctx.update(bytes);
}

fn hash_value_ref(ctx: &mut Context, val: ValueRef<'_>) {
    match val {
        ValueRef::Null => ctx.update(&[0]),
        ValueRef::Integer(i) => {
            ctx.update(&[1]);
            ctx.update(&i.to_le_bytes());
        }
        ValueRef::Real(f) => {
            ctx.update(&[2]);
            ctx.update(&f.to_bits().to_le_bytes());
        }
        ValueRef::Text(bytes) => hash_bytes_len(ctx, 3, bytes),
        ValueRef::Blob(bytes) => hash_bytes_len(ctx, 4, bytes),
    }
}

fn hash_query_rows(
    conn: &Connection,
    table_tag: &str,
    sql: &str,
    params: impl rusqlite::Params,
    ctx: &mut Context,
) -> Result<()> {
    hash_bytes_len(ctx, 0xAA, table_tag.as_bytes());
    let mut stmt = conn.prepare_cached(sql).map_err(db_err)?;
    let cols = stmt.column_count();
    let mut rows = stmt.query(params).map_err(db_err)?;
    while let Some(row) = rows.next().map_err(db_err)? {
        ctx.update(&[0x55]);
        for idx in 0..cols {
            let v = row.get_ref(idx).map_err(db_err)?;
            hash_value_ref(ctx, v);
        }
    }
    Ok(())
}

fn finalize_hex(ctx: Context) -> String {
    let digest = ctx.finish();
    digest
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut hex, b| {
            let _ = write!(hex, "{b:02x}");
            hex
        })
}

/// Compute a deterministic SHA-256 hex digest over all sorted canonical rows
/// for `kind` across the 19 video-migration tables.
pub fn compute_video_migration_local_revision_conn(
    conn: &Connection,
    kind: MediaKind,
) -> Result<String> {
    let arr_kind = video_migration_kind_str(kind)?;
    let media_kind = kind.as_str();
    let mut ctx = Context::new(&SHA256);
    hash_bytes_len(&mut ctx, 0x01, media_kind.as_bytes());

    hash_query_rows(
        conn,
        "catalog_items",
        "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path,
                status, metadata_json, bucket_id, created_at, updated_at
         FROM catalog_items
         WHERE kind = ?1
         ORDER BY id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "catalog_nodes",
        "SELECT n.id, n.catalog_item_id, n.parent_node_id, n.node_kind, n.index_number,
                n.secondary_index, n.title, n.monitored, n.air_or_release_at, n.status,
                n.cutoff_met, n.domain_meta_json, n.created_at, n.updated_at
         FROM catalog_nodes n
         INNER JOIN catalog_items c ON c.id = n.catalog_item_id
         WHERE c.kind = ?1
         ORDER BY n.id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "media_files",
        "SELECT mf.id, mf.catalog_item_id, mf.path, mf.size_bytes, mf.dev, mf.ino,
                mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at, mf.superseded
         FROM media_files mf
         INNER JOIN catalog_items c ON c.id = mf.catalog_item_id
         WHERE c.kind = ?1
         ORDER BY mf.id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "media_file_details",
        "SELECT d.media_file_id, d.node_ids_json, d.quality_json, d.custom_formats_json,
                d.release_group, d.scene_name, d.edition, d.languages_json,
                d.original_file_path, d.mediainfo_json, d.mediainfo_probed_at,
                d.mediainfo_fingerprint, d.updated_at
         FROM media_file_details d
         INNER JOIN media_files mf ON mf.id = d.media_file_id
         INNER JOIN catalog_items c ON c.id = mf.catalog_item_id
         WHERE c.kind = ?1
         ORDER BY d.media_file_id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "media_file_revisions",
        "SELECT r.media_file_id, lower(hex(r.sha256)), r.stat_token
         FROM media_file_revisions r
         INNER JOIN media_files mf ON mf.id = r.media_file_id
         INNER JOIN catalog_items c ON c.id = mf.catalog_item_id
         WHERE c.kind = ?1
         ORDER BY r.media_file_id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "external_ids",
        "SELECT e.id, e.catalog_item_id, e.scheme, e.value
         FROM external_ids e
         INNER JOIN catalog_items c ON c.id = e.catalog_item_id
         WHERE c.kind = ?1
         ORDER BY e.id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "catalog_tags",
        "SELECT ct.catalog_item_id, ct.tag_id
         FROM catalog_tags ct
         INNER JOIN catalog_items c ON c.id = ct.catalog_item_id
         WHERE c.kind = ?1
         ORDER BY ct.catalog_item_id ASC, ct.tag_id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "tags",
        "SELECT id, label FROM tags ORDER BY id ASC",
        [],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "quality_profiles",
        "SELECT id, name, kind, source_app, profile_json, trash_id, score_set, managed_by, updated_at
         FROM quality_profiles
         WHERE kind = ?1
         ORDER BY id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "quality_definitions",
        "SELECT kind, quality_id, title, min_size, max_size, preferred_size, updated_at
         FROM quality_definitions
         WHERE kind = ?1
         ORDER BY quality_id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "custom_formats",
        "SELECT id, name, kind, include_when_renaming, specs_json, trash_id, default_score,
                managed_by, trash_scores_json, updated_at
         FROM custom_formats
         WHERE kind = ?1
         ORDER BY id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "delay_profiles",
        "SELECT id, name, kind, order_index, profile_json, updated_at
         FROM delay_profiles
         WHERE kind = ?1
         ORDER BY id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "release_profiles",
        "SELECT id, name, kind, enabled, profile_json, updated_at
         FROM release_profiles
         WHERE kind = ?1
         ORDER BY id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "naming_configs",
        "SELECT kind, config_json, updated_at
         FROM naming_configs
         WHERE kind = ?1
         ORDER BY kind ASC",
        params![media_kind],
        &mut ctx,
    )?;

    if kind == MediaKind::Tv {
        hash_query_rows(
            conn,
            "scene_mappings",
            "SELECT id, tvdb_id, title, parse_term, search_term, season_number,
                    scene_season_number, scene_origin, updated_at
             FROM scene_mappings
             ORDER BY id ASC",
            [],
            &mut ctx,
        )?;
    }

    if kind == MediaKind::Movie {
        hash_query_rows(
            conn,
            "movie_collections",
            "SELECT id, tmdb_id, title, monitored, quality_profile, root_path, overview, updated_at
             FROM movie_collections
             ORDER BY id ASC",
            [],
            &mut ctx,
        )?;
    }

    hash_query_rows(
        conn,
        "import_exclusions",
        "SELECT id, kind, external_id, title, year, created_at
         FROM import_exclusions
         WHERE kind = ?1
         ORDER BY id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "blocklist_entries",
        "SELECT b.id, b.catalog_item_id, b.node_ids_json, b.source_title, b.info_hash,
                b.protocol, b.indexer, b.quality_json, b.languages_json, b.message, b.created_at
         FROM blocklist_entries b
         LEFT JOIN catalog_items c ON c.id = b.catalog_item_id
         WHERE b.catalog_item_id IS NULL OR c.kind = ?1
         ORDER BY b.id ASC",
        params![media_kind],
        &mut ctx,
    )?;

    hash_query_rows(
        conn,
        "compat_id_map",
        "SELECT compat_id, domain, entity_kind, internal_id
         FROM compat_id_map
         WHERE domain = ?1
         ORDER BY entity_kind ASC, internal_id ASC",
        params![arr_kind],
        &mut ctx,
    )?;

    Ok(finalize_hex(ctx))
}

fn hash_single_row(
    conn: &Connection,
    entity_kind: &str,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Option<String>> {
    let mut stmt = conn.prepare_cached(sql).map_err(db_err)?;
    let cols = stmt.column_count();
    let mut rows = stmt.query(params).map_err(db_err)?;
    let Some(row) = rows.next().map_err(db_err)? else {
        return Ok(None);
    };
    let mut ctx = Context::new(&SHA256);
    hash_bytes_len(&mut ctx, 0xAA, entity_kind.as_bytes());
    for idx in 0..cols {
        let v = row.get_ref(idx).map_err(db_err)?;
        hash_value_ref(&mut ctx, v);
    }
    Ok(Some(finalize_hex(ctx)))
}

fn encode_composite_key<T: Serialize>(parts: &T) -> Result<String> {
    serde_json::to_string(parts).map_err(|e| MonarrError::Database(e.to_string()))
}

fn compute_entity_digest(
    conn: &Connection,
    entity_kind: &str,
    entity_key: &str,
) -> Result<Option<String>> {
    match entity_kind {
        "tag" => hash_single_row(
            conn,
            "tag",
            "SELECT id, label FROM tags WHERE id = ?1",
            params![entity_key],
        ),
        "quality_definition" => {
            let (kind_s, qid): (String, i64) = serde_json::from_str(entity_key)
                .map_err(|e| MonarrError::Database(format!("bad quality_definition key: {e}")))?;
            hash_single_row(
                conn,
                "quality_definition",
                "SELECT kind, quality_id, title, min_size, max_size, preferred_size, updated_at
                 FROM quality_definitions WHERE kind = ?1 AND quality_id = ?2",
                params![kind_s, qid],
            )
        }
        "custom_format" => hash_single_row(
            conn,
            "custom_format",
            "SELECT id, name, kind, include_when_renaming, specs_json, trash_id, default_score,
                    managed_by, trash_scores_json, updated_at
             FROM custom_formats WHERE id = ?1",
            params![entity_key],
        ),
        "quality_profile" => hash_single_row(
            conn,
            "quality_profile",
            "SELECT id, name, kind, source_app, profile_json, trash_id, score_set, managed_by, updated_at
             FROM quality_profiles WHERE id = ?1",
            params![entity_key],
        ),
        "delay_profile" => hash_single_row(
            conn,
            "delay_profile",
            "SELECT id, name, kind, order_index, profile_json, updated_at
             FROM delay_profiles WHERE id = ?1",
            params![entity_key],
        ),
        "release_profile" => hash_single_row(
            conn,
            "release_profile",
            "SELECT id, name, kind, enabled, profile_json, updated_at
             FROM release_profiles WHERE id = ?1",
            params![entity_key],
        ),
        "naming_config" => hash_single_row(
            conn,
            "naming_config",
            "SELECT kind, config_json, updated_at FROM naming_configs WHERE kind = ?1",
            params![entity_key],
        ),
        "scene_mapping" => hash_single_row(
            conn,
            "scene_mapping",
            "SELECT id, tvdb_id, title, parse_term, search_term, season_number,
                    scene_season_number, scene_origin, updated_at
             FROM scene_mappings WHERE id = ?1",
            params![entity_key],
        ),
        "movie_collection" => hash_single_row(
            conn,
            "movie_collection",
            "SELECT id, tmdb_id, title, monitored, quality_profile, root_path, overview, updated_at
             FROM movie_collections WHERE id = ?1",
            params![entity_key],
        ),
        "import_exclusion" => hash_single_row(
            conn,
            "import_exclusion",
            "SELECT id, kind, external_id, title, year, created_at
             FROM import_exclusions WHERE id = ?1",
            params![entity_key],
        ),
        "blocklist_entry" => hash_single_row(
            conn,
            "blocklist_entry",
            "SELECT id, catalog_item_id, node_ids_json, source_title, info_hash, protocol,
                    indexer, quality_json, languages_json, message, created_at
             FROM blocklist_entries WHERE id = ?1",
            params![entity_key],
        ),
        "catalog_item" => hash_single_row(
            conn,
            "catalog_item",
            "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path,
                    status, metadata_json, bucket_id, created_at, updated_at
             FROM catalog_items WHERE id = ?1",
            params![entity_key],
        ),
        "external_id" => hash_single_row(
            conn,
            "external_id",
            "SELECT id, catalog_item_id, scheme, value FROM external_ids WHERE id = ?1",
            params![entity_key],
        ),
        "catalog_tag" => {
            let (item_id, tag_id): (String, String) = serde_json::from_str(entity_key)
                .map_err(|e| MonarrError::Database(format!("bad catalog_tag key: {e}")))?;
            hash_single_row(
                conn,
                "catalog_tag",
                "SELECT catalog_item_id, tag_id FROM catalog_tags
                 WHERE catalog_item_id = ?1 AND tag_id = ?2",
                params![item_id, tag_id],
            )
        }
        "catalog_node" => hash_single_row(
            conn,
            "catalog_node",
            "SELECT id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index,
                    title, monitored, air_or_release_at, status, cutoff_met, domain_meta_json,
                    created_at, updated_at
             FROM catalog_nodes WHERE id = ?1",
            params![entity_key],
        ),
        "media_file" => hash_single_row(
            conn,
            "media_file",
            "SELECT id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score,
                    source_info_hash, imported_at, superseded
             FROM media_files WHERE id = ?1",
            params![entity_key],
        ),
        "media_file_detail" => hash_single_row(
            conn,
            "media_file_detail",
            "SELECT media_file_id, node_ids_json, quality_json, custom_formats_json,
                    release_group, scene_name, edition, languages_json, original_file_path,
                    mediainfo_json, mediainfo_probed_at, mediainfo_fingerprint, updated_at
             FROM media_file_details WHERE media_file_id = ?1",
            params![entity_key],
        ),
        "media_file_revision" => hash_single_row(
            conn,
            "media_file_revision",
            "SELECT media_file_id, lower(hex(sha256)), stat_token
             FROM media_file_revisions WHERE media_file_id = ?1",
            params![entity_key],
        ),
        "compat_id" => {
            let (domain, ek, internal_id): (String, String, String) =
                serde_json::from_str(entity_key)
                    .map_err(|e| MonarrError::Database(format!("bad compat_id key: {e}")))?;
            hash_single_row(
                conn,
                "compat_id",
                "SELECT compat_id, domain, entity_kind, internal_id
                 FROM compat_id_map
                 WHERE domain = ?1 AND entity_kind = ?2 AND internal_id = ?3",
                params![domain, ek, internal_id],
            )
        }
        other => Err(MonarrError::Database(format!(
            "unknown ownership entity_kind '{other}'"
        ))),
    }
}

fn record_ownership(
    tx: &Transaction<'_>,
    plan_id: &str,
    entity_kind: &str,
    entity_key: &str,
    action: &str,
) -> Result<()> {
    let applied_digest = compute_entity_digest(tx, entity_kind, entity_key)?
        .unwrap_or_else(|| sha256_hex(format!("{entity_kind}:{entity_key}").as_bytes()));
    tx.execute(
        "INSERT INTO library_migration_ownership
            (plan_id, entity_kind, entity_key, action, applied_digest, prior_state_json)
         VALUES (?1, ?2, ?3, ?4, ?5, NULL)
         ON CONFLICT(plan_id, entity_kind, entity_key) DO NOTHING",
        params![plan_id, entity_kind, entity_key, action, applied_digest],
    )
    .map_err(db_err)?;
    Ok(())
}

fn publication_paths_tx(conn: &Connection) -> Result<HashSet<PathBuf>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT p FROM (
                 SELECT CASE
                            WHEN json_valid(value_json) = 1
                                 AND (json_extract(value_json,'$.committed') IS NOT 1
                                      OR json_extract(value_json,'$.retire') IS 1)
                            THEN CASE WHEN json_extract(value_json,'$.committed') IS 1
                                      THEN COALESCE(json_extract(value_json,'$.video.source'),
                                                    json_extract(value_json,'$.prepared.source'),
                                                    json_extract(value_json,'$.source'))
                                      ELSE COALESCE(json_extract(value_json,'$.video.destination'),
                                                    json_extract(value_json,'$.prepared.destination'),
                                                    json_extract(value_json,'$.destination')) END
                        END AS p
                 FROM kv_settings
                 WHERE (key GLOB 'publication.import.v1.*'
                        OR key GLOB 'publication.rename.v1.*'
                        OR key GLOB 'publication.youtube.v1.*')
             )
             WHERE typeof(p) = 'text' AND p <> ''",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))
        .map_err(db_err)?;
    let mut out = HashSet::new();
    for r in rows {
        out.insert(r.map_err(db_err)?);
    }
    Ok(out)
}

fn ensure_compat_id_tx(
    tx: &Transaction<'_>,
    plan_id: &str,
    domain: &str,
    entity_kind: &str,
    internal_id: &str,
    preferred_id: Option<u64>,
) -> Result<bool> {
    let key = encode_composite_key(&(domain, entity_kind, internal_id))?;
    let existing: Option<i64> = tx
        .query_row(
            "SELECT compat_id FROM compat_id_map
             WHERE domain = ?1 AND entity_kind = ?2 AND internal_id = ?3",
            params![domain, entity_kind, internal_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    if existing.is_some() {
        record_ownership(tx, plan_id, "compat_id", &key, "skipped_existing")?;
        return Ok(false);
    }

    let chosen: i64 = if let Some(pref) = preferred_id.filter(|&p| p > 0) {
        let p_i64 = i64::try_from(pref).unwrap_or(i64::MAX);
        let taken: Option<String> = tx
            .query_row(
                "SELECT internal_id FROM compat_id_map
                 WHERE domain = ?1 AND entity_kind = ?2 AND compat_id = ?3",
                params![domain, entity_kind, p_i64],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if taken.is_none() {
            p_i64
        } else {
            tx.query_row(
                "SELECT COALESCE(MAX(compat_id), 0) + 1 FROM compat_id_map
                 WHERE domain = ?1 AND entity_kind = ?2",
                params![domain, entity_kind],
                |r| r.get(0),
            )
            .map_err(db_err)?
        }
    } else {
        tx.query_row(
            "SELECT COALESCE(MAX(compat_id), 0) + 1 FROM compat_id_map
             WHERE domain = ?1 AND entity_kind = ?2",
            params![domain, entity_kind],
            |r| r.get(0),
        )
        .map_err(db_err)?
    };

    tx.execute(
        "INSERT INTO compat_id_map (compat_id, domain, entity_kind, internal_id)
         VALUES (?1, ?2, ?3, ?4)",
        params![chosen.max(1), domain, entity_kind, internal_id],
    )
    .map_err(db_err)?;
    record_ownership(tx, plan_id, "compat_id", &key, "created")?;
    Ok(true)
}

fn load_plan_row(conn: &Connection, plan_id: &str) -> Result<Option<VideoMigrationPlanRecord>> {
    let row = conn
        .query_row(
            "SELECT plan_id, kind, source_digest, canonical_root, local_revision_before,
                    local_revision_after, plan_json, state, reviewed_at, applied_at, reversed_at
             FROM library_migration_plans
             WHERE plan_id = ?1",
            params![plan_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                ))
            },
        )
        .optional()
        .map_err(db_err)?;

    let Some(r) = row else {
        return Ok(None);
    };
    let kind = parse_plan_kind(&r.1)?;
    let plan_json: Value = serde_json::from_str(&r.6)
        .map_err(|e| MonarrError::Database(format!("corrupt plan_json: {e}")))?;
    Ok(Some(VideoMigrationPlanRecord {
        plan_id: r.0,
        kind,
        source_digest: r.2,
        canonical_root: r.3,
        local_revision_before: r.4,
        local_revision_after: r.5,
        plan_json,
        state: r.7,
        reviewed_at: r.8,
        applied_at: r.9,
        reversed_at: r.10,
    }))
}

fn load_plan_by_binding(
    conn: &Connection,
    arr_kind: &str,
    source_digest: &str,
    canonical_root: &str,
    local_revision_before: &str,
) -> Result<Option<VideoMigrationPlanRecord>> {
    let plan_id: Option<String> = conn
        .query_row(
            "SELECT plan_id FROM library_migration_plans
             WHERE kind = ?1 AND source_digest = ?2 AND canonical_root = ?3
               AND local_revision_before = ?4",
            params![
                arr_kind,
                source_digest,
                canonical_root,
                local_revision_before
            ],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    match plan_id {
        Some(id) => load_plan_row(conn, &id),
        None => Ok(None),
    }
}

fn reverse_dependency_rank(entity_kind: &str) -> usize {
    match entity_kind {
        "media_file_revision" => 0,
        "media_file_detail" => 1,
        "media_file" => 2,
        "catalog_node" => 3,
        "catalog_tag" => 4,
        "external_id" => 5,
        "compat_id" => 6,
        "catalog_item" => 7,
        "blocklist_entry" => 8,
        "import_exclusion" => 9,
        "movie_collection" => 10,
        "scene_mapping" => 11,
        "naming_config" => 12,
        "release_profile" => 13,
        "delay_profile" => 14,
        "quality_profile" => 15,
        "custom_format" => 16,
        "quality_definition" => 17,
        "tag" => 18,
        _ => 99,
    }
}

impl Database {
    /// Compute the deterministic local revision digest for `kind` (`Tv` or `Movie`).
    pub async fn compute_video_migration_local_revision(&self, kind: MediaKind) -> Result<String> {
        self.with_conn(move |conn| compute_video_migration_local_revision_conn(conn, kind))
            .await
    }

    /// Persist a reviewed migration plan bound to `(kind, source_digest, canonical_root, local_revision_before)`.
    pub async fn save_video_migration_plan(
        &self,
        record: &VideoMigrationPlanRecord,
    ) -> Result<VideoMigrationPlanRecord> {
        let rec = record.clone();
        let arr_kind = video_migration_kind_str(rec.kind)?;
        let plan_json_str = serde_json::to_string(&rec.plan_json)
            .map_err(|e| MonarrError::Database(format!("serialize plan_json: {e}")))?;
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let current_rev = compute_video_migration_local_revision_conn(&tx, rec.kind)?;
            if current_rev != rec.local_revision_before {
                return Err(MonarrError::Policy(
                    "library state changed during review; re-run migrate-video review".into(),
                ));
            }
            if let Some(existing) = load_plan_by_binding(
                &tx,
                arr_kind,
                &rec.source_digest,
                &rec.canonical_root,
                &rec.local_revision_before,
            )? {
                if existing.state == "reviewed" || existing.state == "applied" {
                    return Ok(existing);
                }
                // Replace a previously reversed plan sharing the same 4-tuple binding.
                tx.execute(
                    "DELETE FROM library_migration_plans WHERE plan_id = ?1",
                    params![existing.plan_id],
                )
                .map_err(db_err)?;
            }

            tx.execute(
                "INSERT INTO library_migration_plans (
                    plan_id, kind, source_digest, canonical_root, local_revision_before,
                    local_revision_after, plan_json, state, reviewed_at, applied_at, reversed_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, 'reviewed', ?7, NULL, NULL)",
                params![
                    rec.plan_id,
                    arr_kind,
                    rec.source_digest,
                    rec.canonical_root,
                    rec.local_revision_before,
                    plan_json_str,
                    rec.reviewed_at,
                ],
            )
            .map_err(db_err)?;
            let saved = load_plan_row(&tx, &rec.plan_id)?
                .ok_or_else(|| MonarrError::Database("failed loading saved plan".into()))?;
            tx.commit().map_err(db_err)?;
            Ok(saved)
        })
        .await
    }

    pub async fn get_video_migration_plan(
        &self,
        plan_id: &str,
    ) -> Result<Option<VideoMigrationPlanRecord>> {
        let pid = plan_id.to_string();
        self.with_conn(move |conn| load_plan_row(conn, &pid)).await
    }

    pub async fn list_video_migration_ownership(
        &self,
        plan_id: &str,
    ) -> Result<Vec<VideoMigrationOwnershipRow>> {
        let pid = plan_id.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT plan_id, entity_kind, entity_key, action, applied_digest, prior_state_json
                     FROM library_migration_ownership
                     WHERE plan_id = ?1
                     ORDER BY entity_kind ASC, entity_key ASC",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![pid], |r| {
                    Ok(VideoMigrationOwnershipRow {
                        plan_id: r.get(0)?,
                        entity_kind: r.get(1)?,
                        entity_key: r.get(2)?,
                        action: r.get(3)?,
                        applied_digest: r.get(4)?,
                        prior_state_json: r.get(5)?,
                    })
                })
                .map_err(db_err)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(db_err)?);
            }
            Ok(out)
        })
        .await
    }

    /// Apply a previously reviewed migration plan inside an `Immediate` transaction,
    /// enforcing digest/root/revision binding, idempotent replay, and zero clobbering of
    /// pre-existing items, rules, special numbering, edition slots, or operator edits.
    pub async fn apply_video_migration_plan(
        &self,
        input: VideoMigrationCommitInput,
    ) -> Result<VideoMigrationCommitResult> {
        let arr_kind = video_migration_kind_str(input.kind)?;
        let media_kind_str = input.kind.as_str().to_string();
        let managed_by_label = format!("arr-migrate:{arr_kind}");
        let revisions_by_id: HashMap<String, MediaRevision> =
            input.file_revisions.into_iter().collect();

        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;

            let plan = load_plan_row(&tx, &input.plan_id)?
                .ok_or_else(|| MonarrError::NotFound(format!("migration plan '{}'", input.plan_id)))?;
            if plan.kind != input.kind {
                return Err(MonarrError::Policy(
                    "migration plan kind mismatch".into(),
                ));
            }
            if plan.source_digest != input.source_digest {
                return Err(MonarrError::Policy(
                    "snapshot digest mismatch against reviewed plan".into(),
                ));
            }
            if plan.canonical_root != input.canonical_root {
                return Err(MonarrError::Policy(
                    "canonical root mismatch against reviewed plan".into(),
                ));
            }

            let current_rev = compute_video_migration_local_revision_conn(&tx, input.kind)?;
            if plan.state == "applied" {
                if plan.local_revision_after.as_deref() == Some(current_rev.as_str()) {
                    return Ok(VideoMigrationCommitResult {
                        plan_id: plan.plan_id,
                        kind: plan.kind,
                        state: "applied".into(),
                        source_digest: plan.source_digest,
                        canonical_root: plan.canonical_root,
                        local_revision_before: plan.local_revision_before,
                        local_revision_after: current_rev,
                        idempotent_replay: true,
                        created_rules: 0,
                        skipped_rules: 0,
                        created_items: 0,
                        skipped_items: 0,
                        created_nodes: 0,
                        skipped_nodes: 0,
                        created_files: 0,
                        skipped_files: 0,
                        created_compat_ids: 0,
                    });
                }
                return Err(MonarrError::Policy(
                    "migration plan already applied and library state has diverged".into(),
                ));
            }
            if plan.state != "reviewed" {
                return Err(MonarrError::Policy(format!(
                    "migration plan '{}' is in state '{}' and cannot be applied",
                    plan.plan_id, plan.state
                )));
            }
            if current_rev != plan.local_revision_before {
                return Err(MonarrError::Policy(
                    "library state changed between review and apply; re-run migrate-video review"
                        .into(),
                ));
            }

            let spec: VideoMigrationPlanSpec = serde_json::from_value(plan.plan_json.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid migration plan_json: {e}")))?;

            let mut created_rules = 0usize;
            let mut skipped_rules = 0usize;
            let mut created_items = 0usize;
            let mut skipped_items = 0usize;
            let mut created_nodes = 0usize;
            let mut skipped_nodes = 0usize;
            let mut created_files = 0usize;
            let mut skipped_files = 0usize;
            let mut created_compat_ids = 0usize;

            // 1. Tags
            let mut resolved_tag_ids: HashMap<String, String> = HashMap::new();
            for tag in &spec.tags {
                let existing_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM tags WHERE id = ?1 OR lower(label) = lower(?2) LIMIT 1",
                        params![tag.id, tag.label],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                let actual_id = if let Some(eid) = existing_id {
                    skipped_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "tag", &eid, "skipped_existing")?;
                    eid
                } else {
                    tx.execute(
                        "INSERT INTO tags (id, label) VALUES (?1, ?2)",
                        params![tag.id, tag.label],
                    )
                    .map_err(db_err)?;
                    created_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "tag", &tag.id, "created")?;
                    tag.id.clone()
                };
                resolved_tag_ids.insert(tag.label.to_ascii_lowercase(), actual_id.clone());
                if ensure_compat_id_tx(&tx, &plan.plan_id, arr_kind, "tag", &actual_id, tag.arr_id)? {
                    created_compat_ids += 1;
                }
            }

            // 2. Quality Definitions
            for qd in &spec.quality_definitions {
                let qid_i64 = i64::from(qd.quality_id);
                let key = encode_composite_key(&(qd.kind.as_str(), qid_i64))?;
                let exists: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM quality_definitions WHERE kind = ?1 AND quality_id = ?2)",
                        params![qd.kind.as_str(), qid_i64],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                if exists {
                    skipped_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "quality_definition", &key, "skipped_existing")?;
                } else {
                    tx.execute(
                        "INSERT INTO quality_definitions
                            (kind, quality_id, title, min_size, max_size, preferred_size, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            qd.kind.as_str(),
                            qid_i64,
                            qd.title,
                            qd.min_size,
                            qd.max_size,
                            qd.preferred_size,
                            qd.updated_at.to_rfc3339(),
                        ],
                    )
                    .map_err(db_err)?;
                    created_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "quality_definition", &key, "created")?;
                }
            }

            // 3. Custom Formats (never overwrite user/manual/trash or pre-existing)
            for cf in &spec.custom_formats {
                let existing_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM custom_formats
                         WHERE id = ?1
                            OR (kind = ?2 AND lower(name) = lower(?3))
                            OR (?4 IS NOT NULL AND kind = ?2 AND trash_id = ?4)
                         LIMIT 1",
                        params![cf.row.id, cf.row.kind.as_str(), cf.row.name, cf.trash_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                if let Some(eid) = existing_id {
                    skipped_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "custom_format", &eid, "skipped_existing")?;
                } else {
                    let specs_s = serde_json::to_string(&cf.row.specs_json)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let trash_scores_s = serde_json::to_string(&cf.trash_scores_json)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "INSERT INTO custom_formats (
                            id, name, kind, include_when_renaming, specs_json,
                            trash_id, default_score, managed_by, trash_scores_json, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                        params![
                            cf.row.id,
                            cf.row.name,
                            cf.row.kind.as_str(),
                            i64::from(cf.row.include_when_renaming),
                            specs_s,
                            cf.trash_id,
                            cf.default_score,
                            managed_by_label,
                            trash_scores_s,
                            cf.row.updated_at.to_rfc3339(),
                        ],
                    )
                    .map_err(db_err)?;
                    created_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "custom_format", &cf.row.id, "created")?;
                }
            }

            // 4. Quality Profiles (never overwrite user/manual/trash or pre-existing)
            for qp in &spec.quality_profiles {
                let existing_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM quality_profiles
                         WHERE id = ?1
                            OR (kind = ?2 AND lower(name) = lower(?3))
                            OR (?4 IS NOT NULL AND kind = ?2 AND trash_id = ?4)
                         LIMIT 1",
                        params![qp.row.id, qp.row.kind.as_str(), qp.row.name, qp.trash_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                let actual_id = if let Some(eid) = existing_id {
                    skipped_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "quality_profile", &eid, "skipped_existing")?;
                    eid
                } else {
                    let pj = serde_json::to_string(&qp.row.profile_json)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "INSERT INTO quality_profiles (
                            id, name, kind, source_app, profile_json,
                            trash_id, score_set, managed_by, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        params![
                            qp.row.id,
                            qp.row.name,
                            qp.row.kind.as_str(),
                            qp.row.source_app,
                            pj,
                            qp.trash_id,
                            qp.score_set,
                            managed_by_label,
                            qp.row.updated_at.to_rfc3339(),
                        ],
                    )
                    .map_err(db_err)?;
                    created_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "quality_profile", &qp.row.id, "created")?;
                    qp.row.id.clone()
                };
                if ensure_compat_id_tx(&tx, &plan.plan_id, arr_kind, "profile", &actual_id, qp.arr_id)? {
                    created_compat_ids += 1;
                }
            }

            // 5. Delay Profiles
            for dp in &spec.delay_profiles {
                let existing_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM delay_profiles
                         WHERE id = ?1 OR (kind = ?2 AND lower(name) = lower(?3))
                         LIMIT 1",
                        params![dp.id, dp.kind.as_str(), dp.name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                if let Some(eid) = existing_id {
                    skipped_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "delay_profile", &eid, "skipped_existing")?;
                } else {
                    let pj = serde_json::to_string(&dp.profile_json)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "INSERT INTO delay_profiles (id, name, kind, order_index, profile_json, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            dp.id,
                            dp.name,
                            dp.kind.as_str(),
                            i64::from(dp.order_index),
                            pj,
                            dp.updated_at.to_rfc3339(),
                        ],
                    )
                    .map_err(db_err)?;
                    created_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "delay_profile", &dp.id, "created")?;
                }
            }

            // 6. Release Profiles
            for rp in &spec.release_profiles {
                let existing_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM release_profiles
                         WHERE id = ?1 OR (kind = ?2 AND lower(name) = lower(?3))
                         LIMIT 1",
                        params![rp.id, rp.kind.as_str(), rp.name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                if let Some(eid) = existing_id {
                    skipped_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "release_profile", &eid, "skipped_existing")?;
                } else {
                    let pj = serde_json::to_string(&rp.profile_json)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "INSERT INTO release_profiles (id, name, kind, enabled, profile_json, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            rp.id,
                            rp.name,
                            rp.kind.as_str(),
                            i64::from(rp.enabled),
                            pj,
                            rp.updated_at.to_rfc3339(),
                        ],
                    )
                    .map_err(db_err)?;
                    created_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "release_profile", &rp.id, "created")?;
                }
            }

            // 7. Naming Config (insert only if none exists for kind)
            if let Some(nc) = &spec.naming_config {
                let kind_s = nc.kind.as_str();
                let exists: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM naming_configs WHERE kind = ?1)",
                        params![kind_s],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                if exists {
                    skipped_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "naming_config", kind_s, "skipped_existing")?;
                } else {
                    let cj = serde_json::to_string(&nc.config_json)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "INSERT INTO naming_configs (kind, config_json, updated_at) VALUES (?1, ?2, ?3)",
                        params![kind_s, cj, Utc::now().to_rfc3339()],
                    )
                    .map_err(db_err)?;
                    created_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "naming_config", kind_s, "created")?;
                }
            }

            // 8. Scene Mappings
            for sm in &spec.scene_mappings {
                let existing_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM scene_mappings
                         WHERE id = ?1
                            OR (tvdb_id = ?2 AND lower(parse_term) = lower(?3)
                                AND season_number IS ?4 AND scene_season_number IS ?5)
                         LIMIT 1",
                        params![
                            sm.id,
                            i64::try_from(sm.tvdb_id).unwrap_or(0),
                            sm.parse_term,
                            sm.season_number.map(i64::from),
                            sm.scene_season_number.map(i64::from),
                        ],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                if let Some(eid) = existing_id {
                    skipped_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "scene_mapping", &eid, "skipped_existing")?;
                } else {
                    tx.execute(
                        "INSERT INTO scene_mappings (
                            id, tvdb_id, title, parse_term, search_term,
                            season_number, scene_season_number, scene_origin, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        params![
                            sm.id,
                            i64::try_from(sm.tvdb_id).unwrap_or(0),
                            sm.title,
                            sm.parse_term,
                            sm.search_term,
                            sm.season_number.map(i64::from),
                            sm.scene_season_number.map(i64::from),
                            sm.scene_origin,
                            sm.updated_at.to_rfc3339(),
                        ],
                    )
                    .map_err(db_err)?;
                    created_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "scene_mapping", &sm.id, "created")?;
                }
            }

            // 9. Movie Collections
            for col in &spec.movie_collections {
                let tmdb_i64 = i64::try_from(col.row.tmdb_id).unwrap_or(0);
                let existing_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM movie_collections WHERE id = ?1 OR tmdb_id = ?2 LIMIT 1",
                        params![col.row.id, tmdb_i64],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                let actual_id = if let Some(eid) = existing_id {
                    skipped_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "movie_collection", &eid, "skipped_existing")?;
                    eid
                } else {
                    tx.execute(
                        "INSERT INTO movie_collections (
                            id, tmdb_id, title, monitored, quality_profile, root_path, overview, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            col.row.id,
                            tmdb_i64,
                            col.row.title,
                            i64::from(col.row.monitored),
                            col.row.quality_profile,
                            col.row.root_path,
                            col.row.overview,
                            col.row.updated_at.to_rfc3339(),
                        ],
                    )
                    .map_err(db_err)?;
                    created_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "movie_collection", &col.row.id, "created")?;
                    col.row.id.clone()
                };
                if ensure_compat_id_tx(&tx, &plan.plan_id, arr_kind, "collection", &actual_id, col.arr_id)? {
                    created_compat_ids += 1;
                }
            }

            // 10. Import Exclusions
            for ex in &spec.import_exclusions {
                let existing_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM import_exclusions
                         WHERE id = ?1 OR (kind = ?2 AND external_id = ?3)
                         LIMIT 1",
                        params![ex.row.id, ex.row.kind.as_str(), ex.row.external_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                let actual_id = if let Some(eid) = existing_id {
                    skipped_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "import_exclusion", &eid, "skipped_existing")?;
                    eid
                } else {
                    tx.execute(
                        "INSERT INTO import_exclusions (id, kind, external_id, title, year, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            ex.row.id,
                            ex.row.kind.as_str(),
                            ex.row.external_id,
                            ex.row.title,
                            ex.row.year.map(i64::from),
                            ex.row.created_at.to_rfc3339(),
                        ],
                    )
                    .map_err(db_err)?;
                    created_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "import_exclusion", &ex.row.id, "created")?;
                    ex.row.id.clone()
                };
                if ensure_compat_id_tx(&tx, &plan.plan_id, arr_kind, "exclusion", &actual_id, ex.arr_id)? {
                    created_compat_ids += 1;
                }
            }

            // 11. Blocklist Entries
            for bl in &spec.blocklist_entries {
                let exists: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM blocklist_entries WHERE id = ?1)",
                        params![bl.id],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                if exists {
                    skipped_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "blocklist_entry", &bl.id, "skipped_existing")?;
                } else {
                    let nj = serde_json::to_string(&bl.node_ids)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let qj = serde_json::to_string(&bl.quality_json)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let lj = serde_json::to_string(&bl.languages_json)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "INSERT INTO blocklist_entries (
                            id, catalog_item_id, node_ids_json, source_title, info_hash,
                            protocol, indexer, quality_json, languages_json, message, created_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                        params![
                            bl.id,
                            bl.catalog_item_id,
                            nj,
                            bl.source_title,
                            bl.info_hash.as_ref().map(|h| h.to_ascii_lowercase()),
                            bl.protocol,
                            bl.indexer,
                            qj,
                            lj,
                            bl.message,
                            bl.created_at.to_rfc3339(),
                        ],
                    )
                    .map_err(db_err)?;
                    created_rules += 1;
                    record_ownership(&tx, &plan.plan_id, "blocklist_entry", &bl.id, "created")?;
                }
            }

            // 12. Catalog Items + External IDs + Catalog Tags (only on newly created items)
            for p_item in &spec.items {
                p_item.item.kind.ensure_public_catalog()?;
                let existing_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM catalog_items WHERE id = ?1 LIMIT 1",
                        params![p_item.item.id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;

                let is_new_item = match (&p_item.preexisting_id, existing_id) {
                    (Some(pre_id), Some(db_id)) if pre_id == &db_id => false,
                    (None, None) => true,
                    (None, Some(_)) => {
                        return Err(MonarrError::Policy(format!(
                            "catalog item '{}' appeared unexpectedly between review and apply",
                            p_item.item.id
                        )));
                    }
                    (Some(pre_id), _) => {
                        return Err(MonarrError::Policy(format!(
                            "pre-existing catalog item '{pre_id}' missing or changed between review and apply"
                        )));
                    }
                };

                if !is_new_item {
                    skipped_items += 1;
                    record_ownership(&tx, &plan.plan_id, "catalog_item", &p_item.item.id, "skipped_existing")?;
                } else {
                    let meta_str = serde_json::to_string(&p_item.item.metadata_json)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "INSERT INTO catalog_items (
                            id, kind, title, year, external_id, monitored, quality_profile,
                            root_path, status, metadata_json, created_at, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                        params![
                            p_item.item.id,
                            media_kind_str,
                            p_item.item.title,
                            p_item.item.year.map(i64::from),
                            p_item.item.external_id,
                            i64::from(p_item.item.monitored),
                            p_item.item.quality_profile,
                            p_item.item.root_path.to_string_lossy().into_owned(),
                            p_item.item.status,
                            meta_str,
                            p_item.item.created_at.to_rfc3339(),
                            p_item.item.updated_at.to_rfc3339(),
                        ],
                    )
                    .map_err(db_err)?;
                    created_items += 1;
                    record_ownership(&tx, &plan.plan_id, "catalog_item", &p_item.item.id, "created")?;
                }

                // Additive external_ids
                for ext in &p_item.external_ids {
                    let existing_ext: Option<String> = tx
                        .query_row(
                            "SELECT id FROM external_ids
                             WHERE catalog_item_id = ?1 AND scheme = ?2 AND value = ?3
                             LIMIT 1",
                            params![ext.catalog_item_id, ext.scheme.as_str(), ext.value],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(db_err)?;
                    if let Some(eid) = existing_ext {
                        record_ownership(&tx, &plan.plan_id, "external_id", &eid, "skipped_existing")?;
                    } else {
                        let new_ext_id = format!(
                            "ext:{}",
                            &sha256_hex(
                                format!(
                                    "{}\x1f{}\x1f{}",
                                    ext.catalog_item_id,
                                    ext.scheme.as_str(),
                                    ext.value
                                )
                                .as_bytes()
                            )[..24]
                        );
                        tx.execute(
                            "INSERT INTO external_ids (id, catalog_item_id, scheme, value)
                             VALUES (?1, ?2, ?3, ?4)",
                            params![
                                new_ext_id,
                                ext.catalog_item_id,
                                ext.scheme.as_str(),
                                ext.value,
                            ],
                        )
                        .map_err(db_err)?;
                        record_ownership(&tx, &plan.plan_id, "external_id", &new_ext_id, "created")?;
                    }
                }

                // Additive catalog_tags only on newly created items
                if is_new_item {
                    for label in &p_item.tag_labels {
                        let Some(tag_id) = resolved_tag_ids.get(&label.to_ascii_lowercase()) else {
                            continue;
                        };
                        let ct_key = encode_composite_key(&(&p_item.item.id, tag_id))?;
                        let exists_ct: bool = tx
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM catalog_tags WHERE catalog_item_id = ?1 AND tag_id = ?2)",
                                params![p_item.item.id, tag_id],
                                |r| r.get(0),
                            )
                            .map_err(db_err)?;
                        if exists_ct {
                            record_ownership(&tx, &plan.plan_id, "catalog_tag", &ct_key, "skipped_existing")?;
                        } else {
                            tx.execute(
                                "INSERT INTO catalog_tags (catalog_item_id, tag_id) VALUES (?1, ?2)",
                                params![p_item.item.id, tag_id],
                            )
                            .map_err(db_err)?;
                            record_ownership(&tx, &plan.plan_id, "catalog_tag", &ct_key, "created")?;
                        }
                    }
                }

                if ensure_compat_id_tx(
                    &tx,
                    &plan.plan_id,
                    arr_kind,
                    "item",
                    &p_item.item.id,
                    Some(p_item.arr_id),
                )? {
                    created_compat_ids += 1;
                }
            }

            // 13. Catalog Nodes (preserving pre-existing episode/special/edition nodes)
            for p_node in &spec.nodes {
                let existing_owner: Option<String> = tx
                    .query_row(
                        "SELECT catalog_item_id FROM catalog_nodes WHERE id = ?1",
                        params![p_node.node.id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;

                let is_new_node = match (&p_node.preexisting_id, existing_owner) {
                    (Some(pre_id), Some(owner))
                        if pre_id == &p_node.node.id && owner == p_node.node.catalog_item_id =>
                    {
                        false
                    }
                    (None, None) => true,
                    (None, Some(owner)) => {
                        return Err(MonarrError::Policy(format!(
                            "catalog node '{}' collided with owner '{owner}'",
                            p_node.node.id
                        )));
                    }
                    (Some(pre_id), _) => {
                        return Err(MonarrError::Policy(format!(
                            "pre-existing catalog node '{pre_id}' changed between review and apply"
                        )));
                    }
                };

                if !is_new_node {
                    skipped_nodes += 1;
                    record_ownership(&tx, &plan.plan_id, "catalog_node", &p_node.node.id, "skipped_existing")?;
                } else {
                    let meta_s = serde_json::to_string(&p_node.node.domain_meta)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "INSERT INTO catalog_nodes (
                            id, catalog_item_id, parent_node_id, node_kind, index_number,
                            secondary_index, title, monitored, air_or_release_at, status,
                            cutoff_met, domain_meta_json, created_at, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                        params![
                            p_node.node.id,
                            p_node.node.catalog_item_id,
                            p_node.node.parent_node_id,
                            p_node.node.node_kind.as_str(),
                            p_node.node.index_number.map(i64::from),
                            p_node.node.secondary_index.map(i64::from),
                            p_node.node.title,
                            i64::from(p_node.node.monitored),
                            p_node.node.air_or_release_at.map(|d| d.to_rfc3339()),
                            p_node.node.status.as_str(),
                            i64::from(p_node.node.cutoff_met),
                            meta_s,
                            p_node.node.created_at.to_rfc3339(),
                            p_node.node.updated_at.to_rfc3339(),
                        ],
                    )
                    .map_err(db_err)?;
                    created_nodes += 1;
                    record_ownership(&tx, &plan.plan_id, "catalog_node", &p_node.node.id, "created")?;
                }

                if let Some(arr_node_id) = p_node.arr_id.filter(|&v| v > 0) {
                    if ensure_compat_id_tx(
                        &tx,
                        &plan.plan_id,
                        arr_kind,
                        "node",
                        &p_node.node.id,
                        Some(arr_node_id),
                    )? {
                        created_compat_ids += 1;
                    }
                }
            }

            // 14. Verified Media Files + Details + Revisions
            let reserved_pub = publication_paths_tx(&tx)?;
            for pf in &spec.files {
                if reserved_pub.contains(&pf.file.path) {
                    return Err(MonarrError::Policy(
                        "media file path has active publication reservation".into(),
                    ));
                }
                let Some(rev) = revisions_by_id.get(&pf.file.id) else {
                    return Err(MonarrError::Policy(
                        "missing precomputed media revision for planned file".into(),
                    ));
                };
                if rev.sha256() != pf.sha256_hex {
                    return Err(MonarrError::Policy(
                        "media file digest mismatch between review and apply".into(),
                    ));
                }

                let path_s = pf.file.path.to_string_lossy().into_owned();
                let dev_i64 = pf.file.dev as i64;
                let ino_i64 = pf.file.ino as i64;
                let size_i64 = pf.file.size_bytes as i64;

                // Check cross-item inode collision or IDENTITY_HOLD on (dev, ino)
                if pf.file.dev != 0 && pf.file.ino != 0 {
                    let mut ino_stmt = tx
                        .prepare_cached(
                            "SELECT id, catalog_item_id, superseded
                             FROM media_files
                             WHERE dev = ?1 AND ino = ?2",
                        )
                        .map_err(db_err)?;
                    let mut ino_rows = ino_stmt
                        .query(params![dev_i64, ino_i64])
                        .map_err(db_err)?;
                    while let Some(r) = ino_rows.next().map_err(db_err)? {
                        let owner_item: String = r.get(1).map_err(db_err)?;
                        let sup: i64 = r.get(2).map_err(db_err)?;
                        if sup == IDENTITY_HOLD || (sup != 0 && sup != 1) {
                            return Err(MonarrError::Policy(
                                "media file inode is under identity hold".into(),
                            ));
                        }
                        if owner_item != pf.file.catalog_item_id {
                            return Err(MonarrError::Policy(
                                "media file inode belongs to a different catalog item".into(),
                            ));
                        }
                    }
                }

                let existing_by_path: Option<(String, String, i64, i64, i64, i64)> = tx
                    .query_row(
                        "SELECT id, catalog_item_id, size_bytes, dev, ino, superseded
                         FROM media_files WHERE path = ?1",
                        params![path_s],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(db_err)?;

                if let Some((eid, owner_item, esize, edev, eino, sup)) = existing_by_path {
                    if sup == IDENTITY_HOLD || (sup != 0 && sup != 1) {
                        return Err(MonarrError::Policy(
                            "media file path is under identity hold".into(),
                        ));
                    }
                    if owner_item != pf.file.catalog_item_id {
                        return Err(MonarrError::Policy(
                            "media file path belongs to a different catalog item".into(),
                        ));
                    }
                    if (esize, edev, eino) != (size_i64, dev_i64, ino_i64) {
                        return Err(MonarrError::Policy(
                            "existing media file stat mismatch at target path".into(),
                        ));
                    }
                    let existing_sha: Option<String> = tx
                        .query_row(
                            "SELECT lower(hex(sha256)) FROM media_file_revisions WHERE media_file_id = ?1",
                            params![eid],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(db_err)?;
                    if let Some(sha) = existing_sha {
                        if sha != pf.sha256_hex {
                            return Err(MonarrError::Policy(
                                "conflicting media_file_revisions digest on existing file".into(),
                            ));
                        }
                    }
                    skipped_files += 1;
                    record_ownership(&tx, &plan.plan_id, "media_file", &eid, "skipped_existing")?;
                    if let Some(arr_file_id) = pf.arr_id.filter(|&v| v > 0) {
                        if ensure_compat_id_tx(
                            &tx,
                            &plan.plan_id,
                            arr_kind,
                            "file",
                            &eid,
                            Some(arr_file_id),
                        )? {
                            created_compat_ids += 1;
                        }
                    }
                    continue;
                }

                // Verify id is not already taken at another path
                let id_taken: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM media_files WHERE id = ?1)",
                        params![pf.file.id],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                if id_taken {
                    return Err(MonarrError::Policy(format!(
                        "media file id '{}' already exists at a different path",
                        pf.file.id
                    )));
                }

                tx.execute(
                    "INSERT INTO media_files (
                        id, catalog_item_id, path, size_bytes, dev, ino,
                        quality_label, score, source_info_hash, imported_at, superseded
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0)",
                    params![
                        pf.file.id,
                        pf.file.catalog_item_id,
                        path_s,
                        size_i64,
                        dev_i64,
                        ino_i64,
                        pf.file.quality_label,
                        pf.file.score,
                        pf.file.source_info_hash,
                        pf.file.imported_at.to_rfc3339(),
                    ],
                )
                .map_err(db_err)?;
                created_files += 1;
                record_ownership(&tx, &plan.plan_id, "media_file", &pf.file.id, "created")?;

                rev.record(&tx, &pf.file.id)?;
                record_ownership(
                    &tx,
                    &plan.plan_id,
                    "media_file_revision",
                    &pf.file.id,
                    "created",
                )?;

                let nj = serde_json::to_string(&pf.details.node_ids)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let qj = serde_json::to_string(&pf.details.quality_json)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let cfj = serde_json::to_string(&pf.details.custom_formats_json)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let lj = serde_json::to_string(&pf.details.languages_json)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "INSERT INTO media_file_details (
                        media_file_id, node_ids_json, quality_json, custom_formats_json,
                        release_group, scene_name, edition, languages_json,
                        original_file_path, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        pf.details.media_file_id,
                        nj,
                        qj,
                        cfj,
                        pf.details.release_group,
                        pf.details.scene_name,
                        pf.details.edition,
                        lj,
                        pf.details.original_file_path,
                        pf.details.updated_at.to_rfc3339(),
                    ],
                )
                .map_err(db_err)?;
                record_ownership(
                    &tx,
                    &plan.plan_id,
                    "media_file_detail",
                    &pf.details.media_file_id,
                    "created",
                )?;

                if let Some(arr_file_id) = pf.arr_id.filter(|&v| v > 0) {
                    if ensure_compat_id_tx(
                        &tx,
                        &plan.plan_id,
                        arr_kind,
                        "file",
                        &pf.file.id,
                        Some(arr_file_id),
                    )? {
                        created_compat_ids += 1;
                    }
                }
            }

            let local_revision_after = compute_video_migration_local_revision_conn(&tx, input.kind)?;
            let applied_at = Utc::now().to_rfc3339();
            tx.execute(
                "UPDATE library_migration_plans
                 SET state = 'applied', local_revision_after = ?2, applied_at = ?3
                 WHERE plan_id = ?1",
                params![plan.plan_id, local_revision_after, applied_at],
            )
            .map_err(db_err)?;

            tx.commit().map_err(db_err)?;
            Ok(VideoMigrationCommitResult {
                plan_id: plan.plan_id,
                kind: plan.kind,
                state: "applied".into(),
                source_digest: plan.source_digest,
                canonical_root: plan.canonical_root,
                local_revision_before: plan.local_revision_before,
                local_revision_after,
                idempotent_replay: false,
                created_rules,
                skipped_rules,
                created_items,
                skipped_items,
                created_nodes,
                skipped_nodes,
                created_files,
                skipped_files,
                created_compat_ids,
            })
        })
        .await
    }

    /// Reverse ONLY unmodified migration-created rows owned by `plan_id`.
    /// Pre-existing rows, operator-modified rows, and in-use dependencies survive intact.
    pub async fn reverse_video_migration_plan(
        &self,
        plan_id: &str,
    ) -> Result<VideoMigrationReverseResult> {
        let pid = plan_id.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let plan = load_plan_row(&tx, &pid)?
                .ok_or_else(|| MonarrError::NotFound(format!("migration plan '{pid}'")))?;
            if plan.state == "reversed" {
                let rev = compute_video_migration_local_revision_conn(&tx, plan.kind)?;
                return Ok(VideoMigrationReverseResult {
                    plan_id: plan.plan_id,
                    kind: plan.kind,
                    state: "reversed".into(),
                    already_reversed: true,
                    reversed_count: 0,
                    preserved_modified: 0,
                    preserved_in_use: 0,
                    local_revision_after: rev,
                });
            }
            if plan.state != "applied" {
                return Err(MonarrError::Policy(format!(
                    "migration plan '{}' is in state '{}' and cannot be reversed",
                    plan.plan_id, plan.state
                )));
            }

            let mut stmt = tx
                .prepare_cached(
                    "SELECT plan_id, entity_kind, entity_key, action, applied_digest, prior_state_json
                     FROM library_migration_ownership
                     WHERE plan_id = ?1",
                )
                .map_err(db_err)?;
            let ownership_rows: Vec<VideoMigrationOwnershipRow> = stmt
                .query_map(params![pid], |r| {
                    Ok(VideoMigrationOwnershipRow {
                        plan_id: r.get(0)?,
                        entity_kind: r.get(1)?,
                        entity_key: r.get(2)?,
                        action: r.get(3)?,
                        applied_digest: r.get(4)?,
                        prior_state_json: r.get(5)?,
                    })
                })
                .map_err(db_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_err)?;
            drop(stmt);

            let mut created_rows: Vec<VideoMigrationOwnershipRow> = ownership_rows
                .iter()
                .filter(|r| r.action == "created")
                .cloned()
                .collect();
            let mut node_depths: HashMap<String, usize> = HashMap::new();
            for row in &created_rows {
                if row.entity_kind == "catalog_node" {
                    let mut depth = 0usize;
                    let mut cur = Some(row.entity_key.clone());
                    let mut seen = HashSet::new();
                    while let Some(nid) = cur {
                        if !seen.insert(nid.clone()) {
                            break;
                        }
                        let parent: Option<String> = tx
                            .query_row(
                                "SELECT parent_node_id FROM catalog_nodes WHERE id = ?1",
                                params![nid],
                                |r| r.get::<_, Option<String>>(0),
                            )
                            .optional()
                            .map_err(db_err)?
                            .flatten();
                        if parent.is_some() {
                            depth += 1;
                        }
                        cur = parent;
                    }
                    node_depths.insert(row.entity_key.clone(), depth);
                }
            }
            created_rows.sort_by(|a, b| {
                reverse_dependency_rank(&a.entity_kind)
                    .cmp(&reverse_dependency_rank(&b.entity_kind))
                    .then_with(|| {
                        let da = node_depths.get(&a.entity_key).copied().unwrap_or(0);
                        let db = node_depths.get(&b.entity_key).copied().unwrap_or(0);
                        db.cmp(&da)
                    })
                    .then_with(|| a.entity_key.cmp(&b.entity_key))
            });

            // Identify created items/nodes that were modified by the operator or are pinned by
            // holds/active work, so their supporting child rows (files, revisions, compat IDs)
            // also remain intact.
            let mut modified_items: HashSet<String> = HashSet::new();
            let mut modified_nodes: HashSet<String> = HashSet::new();
            let mut modified_files: HashSet<String> = HashSet::new();
            for row in &created_rows {
                if let Some(cur) = compute_entity_digest(&tx, &row.entity_kind, &row.entity_key)? {
                    if cur != row.applied_digest {
                        match row.entity_kind.as_str() {
                            "catalog_item" => {
                                modified_items.insert(row.entity_key.clone());
                            }
                            "catalog_node" => {
                                modified_nodes.insert(row.entity_key.clone());
                            }
                            "media_file" | "media_file_detail" | "media_file_revision" => {
                                modified_files.insert(row.entity_key.clone());
                            }
                            _ => {}
                        }
                    }
                }
            }

            let mut pinned_items: HashSet<String> = modified_items.clone();
            let mut pinned_nodes: HashSet<String> = modified_nodes.clone();
            for node_id in &modified_nodes {
                if let Some((item_id, parent_id)) = tx
                    .query_row(
                        "SELECT catalog_item_id, parent_node_id FROM catalog_nodes WHERE id = ?1",
                        params![node_id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                    )
                    .optional()
                    .map_err(db_err)?
                {
                    pinned_items.insert(item_id);
                    if let Some(pid_node) = parent_id {
                        pinned_nodes.insert(pid_node);
                    }
                }
            }

            let mut reversed_count = 0usize;
            let mut preserved_modified = 0usize;
            let mut preserved_in_use = 0usize;
            let mut surviving_files: HashSet<String> = HashSet::new();
            let mut surviving_nodes: HashSet<String> = pinned_nodes.clone();
            let mut surviving_items: HashSet<String> = pinned_items.clone();

            for row in &created_rows {
                let current_digest = compute_entity_digest(&tx, &row.entity_kind, &row.entity_key)?;
                let Some(cur_digest) = current_digest else {
                    continue;
                };
                if cur_digest != row.applied_digest {
                    preserved_modified += 1;
                    match row.entity_kind.as_str() {
                        "media_file" | "media_file_detail" | "media_file_revision" => {
                            surviving_files.insert(row.entity_key.clone());
                        }
                        "catalog_node" => {
                            surviving_nodes.insert(row.entity_key.clone());
                        }
                        "catalog_item" => {
                            surviving_items.insert(row.entity_key.clone());
                        }
                        _ => {}
                    }
                    continue;
                }

                let in_use = match row.entity_kind.as_str() {
                    "media_file_revision" | "media_file_detail" => {
                        let mf_id = &row.entity_key;
                        if modified_files.contains(mf_id) || surviving_files.contains(mf_id) {
                            true
                        } else {
                            let mf_meta: Option<(String, i64)> = tx
                                .query_row(
                                    "SELECT catalog_item_id, superseded FROM media_files WHERE id = ?1",
                                    params![mf_id],
                                    |r| Ok((r.get(0)?, r.get(1)?)),
                                )
                                .optional()
                                .map_err(db_err)?;
                            let node_ids_s: Option<String> = tx
                                .query_row(
                                    "SELECT node_ids_json FROM media_file_details WHERE media_file_id = ?1",
                                    params![mf_id],
                                    |r| r.get(0),
                                )
                                .optional()
                                .map_err(db_err)?;
                            let mut linked_to_pinned_node = node_ids_s
                                .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
                                .is_some_and(|nids| {
                                    nids.iter().any(|nid| surviving_nodes.contains(nid))
                                });
                            if !linked_to_pinned_node {
                                for nid in &surviving_nodes {
                                    let linked: bool = tx
                                        .query_row(
                                            "SELECT EXISTS(
                                                SELECT 1 FROM catalog_nodes
                                                WHERE id = ?1 AND json_valid(domain_meta_json)
                                                  AND (json_extract(domain_meta_json, '$.episode_file_id') = ?2
                                                       OR json_extract(domain_meta_json, '$.movie_file_id') = ?2)
                                             )",
                                            params![nid, mf_id],
                                            |r| r.get(0),
                                        )
                                        .map_err(db_err)?;
                                    if linked {
                                        linked_to_pinned_node = true;
                                        break;
                                    }
                                }
                            }
                            let has_active_jobs: bool = tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM postprocess_jobs
                                     WHERE media_file_id = ?1 AND status IN ('planned','queued','retry_wait','running'))",
                                    params![mf_id],
                                    |r| r.get(0),
                                )
                                .map_err(db_err)?;
                            let has_watch: bool = tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM watch_progress WHERE media_file_id = ?1)
                                         OR EXISTS(SELECT 1 FROM watch_events WHERE media_file_id = ?1)
                                         OR EXISTS(SELECT 1 FROM import_effects WHERE media_file_id = ?1)",
                                    params![mf_id],
                                    |r| r.get(0),
                                )
                                .map_err(db_err)?;
                            has_active_jobs
                                || has_watch
                                || linked_to_pinned_node
                                || mf_meta.is_some_and(|(cid, sup)| {
                                    sup == IDENTITY_HOLD
                                        || (sup != 0 && sup != 1)
                                        || surviving_items.contains(&cid)
                                })
                        }
                    }
                    "media_file" => {
                        let mf_id = &row.entity_key;
                        if modified_files.contains(mf_id) || surviving_files.contains(mf_id) {
                            true
                        } else {
                            let mf_meta: Option<(String, i64)> = tx
                                .query_row(
                                    "SELECT catalog_item_id, superseded FROM media_files WHERE id = ?1",
                                    params![mf_id],
                                    |r| Ok((r.get(0)?, r.get(1)?)),
                                )
                                .optional()
                                .map_err(db_err)?;
                            let has_active_jobs: bool = tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM postprocess_jobs
                                     WHERE media_file_id = ?1 AND status IN ('planned','queued','retry_wait','running'))",
                                    params![mf_id],
                                    |r| r.get(0),
                                )
                                .map_err(db_err)?;
                            let has_children: bool = tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM media_file_revisions WHERE media_file_id = ?1)
                                         OR EXISTS(SELECT 1 FROM media_file_details WHERE media_file_id = ?1)
                                         OR EXISTS(SELECT 1 FROM watch_progress WHERE media_file_id = ?1)
                                         OR EXISTS(SELECT 1 FROM watch_events WHERE media_file_id = ?1)
                                         OR EXISTS(SELECT 1 FROM import_effects WHERE media_file_id = ?1)",
                                    params![mf_id],
                                    |r| r.get(0),
                                )
                                .map_err(db_err)?;
                            has_active_jobs
                                || has_children
                                || mf_meta.is_some_and(|(cid, sup)| {
                                    sup == IDENTITY_HOLD
                                        || (sup != 0 && sup != 1)
                                        || surviving_items.contains(&cid)
                                })
                        }
                    }
                    "catalog_node" => {
                        let nid = &row.entity_key;
                        if surviving_nodes.contains(nid) {
                            true
                        } else {
                            let item_id: Option<String> = tx
                                .query_row(
                                    "SELECT catalog_item_id FROM catalog_nodes WHERE id = ?1",
                                    params![nid],
                                    |r| r.get(0),
                                )
                                .optional()
                                .map_err(db_err)?;
                            let has_child_nodes: bool = tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM catalog_nodes WHERE parent_node_id = ?1)",
                                    params![nid],
                                    |r| r.get(0),
                                )
                                .map_err(db_err)?;
                            let has_file_ref: bool = tx
                                .query_row(
                                    "SELECT EXISTS(
                                        SELECT 1 FROM media_file_details d,
                                            json_each(CASE WHEN json_valid(d.node_ids_json) THEN d.node_ids_json ELSE '[]' END) j
                                        WHERE j.value = ?1
                                     )",
                                    params![nid],
                                    |r| r.get(0),
                                )
                                .map_err(db_err)?;
                            let has_bindings: bool = tx
                                .query_row(
                                    "SELECT EXISTS(
                                        SELECT 1 FROM transfer_bindings b,
                                            json_each(CASE WHEN json_valid(b.node_ids_json) THEN b.node_ids_json ELSE '[]' END) j
                                        WHERE j.value = ?1
                                     )
                                     OR EXISTS(SELECT 1 FROM grab_history WHERE node_id = ?1)",
                                    params![nid],
                                    |r| r.get(0),
                                )
                                .map_err(db_err)?;
                            has_child_nodes
                                || has_file_ref
                                || has_bindings
                                || item_id.is_some_and(|cid| surviving_items.contains(&cid))
                        }
                    }
                    "catalog_tag" => {
                        let (item_id, _): (String, String) = serde_json::from_str(&row.entity_key)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        surviving_items.contains(&item_id)
                    }
                    "external_id" => {
                        let item_id: Option<String> = tx
                            .query_row(
                                "SELECT catalog_item_id FROM external_ids WHERE id = ?1",
                                params![row.entity_key],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(db_err)?;
                        item_id.is_some_and(|cid| surviving_items.contains(&cid))
                    }
                    "compat_id" => {
                        let (_domain, ek, internal_id): (String, String, String) =
                            serde_json::from_str(&row.entity_key)
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                        match ek.as_str() {
                            "item" => surviving_items.contains(&internal_id),
                            "node" => surviving_nodes.contains(&internal_id),
                            "file" => surviving_files.contains(&internal_id),
                            _ => false,
                        }
                    }
                    "catalog_item" => {
                        let cid = &row.entity_key;
                        if surviving_items.contains(cid) {
                            true
                        } else {
                            let has_refs: bool = tx
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM media_files WHERE catalog_item_id = ?1)
                                         OR EXISTS(SELECT 1 FROM catalog_nodes WHERE catalog_item_id = ?1)
                                         OR EXISTS(SELECT 1 FROM external_ids WHERE catalog_item_id = ?1)
                                         OR EXISTS(SELECT 1 FROM catalog_tags WHERE catalog_item_id = ?1)
                                         OR EXISTS(SELECT 1 FROM transfer_bindings WHERE catalog_item_id = ?1)
                                         OR EXISTS(SELECT 1 FROM media_requests WHERE catalog_item_id = ?1)
                                         OR EXISTS(SELECT 1 FROM postprocess_jobs WHERE catalog_item_id = ?1)
                                         OR EXISTS(SELECT 1 FROM watch_events WHERE catalog_item_id = ?1)
                                         OR EXISTS(SELECT 1 FROM retention_queue WHERE catalog_item_id = ?1)",
                                    params![cid],
                                    |r| r.get(0),
                                )
                                .map_err(db_err)?;
                            has_refs
                        }
                    }
                    "blocklist_entry" => {
                        let item_id: Option<Option<String>> = tx
                            .query_row(
                                "SELECT catalog_item_id FROM blocklist_entries WHERE id = ?1",
                                params![row.entity_key],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(db_err)?;
                        item_id
                            .flatten()
                            .is_some_and(|cid| surviving_items.contains(&cid))
                    }
                    "quality_profile" => {
                        let prof: Option<(String, String, String)> = tx
                            .query_row(
                                "SELECT id, name, kind FROM quality_profiles WHERE id = ?1",
                                params![row.entity_key],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                            )
                            .optional()
                            .map_err(db_err)?;
                        if let Some((qid, qname, qkind)) = prof {
                            tx.query_row(
                                "SELECT EXISTS(
                                    SELECT 1 FROM catalog_items
                                    WHERE kind = ?3 AND (lower(quality_profile) = lower(?1) OR lower(quality_profile) = lower(?2))
                                 ) OR EXISTS(
                                    SELECT 1 FROM movie_collections
                                    WHERE ?3 = 'movie' AND (lower(quality_profile) = lower(?1) OR lower(quality_profile) = lower(?2))
                                 )",
                                params![qid, qname, qkind],
                                |r| r.get(0),
                            )
                            .map_err(db_err)?
                        } else {
                            false
                        }
                    }
                    "custom_format" => {
                        let cf: Option<(String, String, String)> = tx
                            .query_row(
                                "SELECT id, name, kind FROM custom_formats WHERE id = ?1",
                                params![row.entity_key],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                            )
                            .optional()
                            .map_err(db_err)?;
                        if let Some((cf_id, cf_name, cf_kind)) = cf {
                            let mut qp_stmt = tx
                                .prepare_cached(
                                    "SELECT profile_json FROM quality_profiles WHERE kind = ?1",
                                )
                                .map_err(db_err)?;
                            let mut qp_rows = qp_stmt.query(params![cf_kind]).map_err(db_err)?;
                            let mut used_in_qp = false;
                            while let Some(r) = qp_rows.next().map_err(db_err)? {
                                let raw: String = r.get(0).map_err(db_err)?;
                                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                                    let check_arr = |arr_opt: Option<&Vec<Value>>| {
                                        arr_opt.is_some_and(|arr| {
                                            arr.iter().any(|item| {
                                                item.get("name")
                                                    .or_else(|| item.get("format_name"))
                                                    .and_then(Value::as_str)
                                                    .is_some_and(|s| s.eq_ignore_ascii_case(&cf_name))
                                                    || item
                                                        .get("id")
                                                        .and_then(Value::as_str)
                                                        .is_some_and(|s| s == cf_id)
                                            })
                                        })
                                    };
                                    if check_arr(val.get("format_items").and_then(Value::as_array))
                                        || check_arr(val.get("formatItems").and_then(Value::as_array))
                                    {
                                        used_in_qp = true;
                                        break;
                                    }
                                }
                            }
                            used_in_qp
                        } else {
                            false
                        }
                    }
                    "scene_mapping" => {
                        let tvdb: Option<i64> = tx
                            .query_row(
                                "SELECT tvdb_id FROM scene_mappings WHERE id = ?1",
                                params![row.entity_key],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(db_err)?;
                        match tvdb {
                            Some(tid) => tx
                                .query_row(
                                    "SELECT EXISTS(
                                        SELECT 1 FROM catalog_items
                                        WHERE kind = 'tv' AND json_valid(metadata_json)
                                          AND CAST(json_extract(metadata_json, '$.tvdb_id') AS INTEGER) = ?1
                                     )",
                                    params![tid],
                                    |r| r.get::<_, bool>(0),
                                )
                                .map_err(db_err)?,
                            None => false,
                        }
                    }
                    "movie_collection" => {
                        let tmdb: Option<i64> = tx
                            .query_row(
                                "SELECT tmdb_id FROM movie_collections WHERE id = ?1",
                                params![row.entity_key],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(db_err)?;
                        match tmdb {
                            Some(tid) => tx
                                .query_row(
                                    "SELECT EXISTS(
                                        SELECT 1 FROM catalog_items
                                        WHERE kind = 'movie' AND json_valid(metadata_json)
                                          AND CAST(json_extract(metadata_json, '$.collection_tmdb_id') AS INTEGER) = ?1
                                     )",
                                    params![tid],
                                    |r| r.get::<_, bool>(0),
                                )
                                .map_err(db_err)?,
                            None => false,
                        }
                    }
                    "tag" => tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM catalog_tags WHERE tag_id = ?1)",
                            params![row.entity_key],
                            |r| r.get(0),
                        )
                        .map_err(db_err)?,
                    _ => false,
                };

                if in_use {
                    preserved_in_use += 1;
                    match row.entity_kind.as_str() {
                        "media_file" | "media_file_detail" | "media_file_revision" => {
                            surviving_files.insert(row.entity_key.clone());
                        }
                        "catalog_node" => {
                            surviving_nodes.insert(row.entity_key.clone());
                        }
                        "catalog_item" => {
                            surviving_items.insert(row.entity_key.clone());
                        }
                        _ => {}
                    }
                    continue;
                }

                let deleted = match row.entity_kind.as_str() {
                    "media_file_revision" => tx
                        .execute(
                            "DELETE FROM media_file_revisions WHERE media_file_id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "media_file_detail" => tx
                        .execute(
                            "DELETE FROM media_file_details WHERE media_file_id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "media_file" => tx
                        .execute(
                            "DELETE FROM media_files WHERE id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "catalog_node" => tx
                        .execute(
                            "DELETE FROM catalog_nodes WHERE id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "catalog_tag" => {
                        let (item_id, tag_id): (String, String) =
                            serde_json::from_str(&row.entity_key)
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                        tx.execute(
                            "DELETE FROM catalog_tags WHERE catalog_item_id = ?1 AND tag_id = ?2",
                            params![item_id, tag_id],
                        )
                        .map_err(db_err)?
                    }
                    "external_id" => tx
                        .execute(
                            "DELETE FROM external_ids WHERE id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "compat_id" => {
                        let (domain, ek, internal_id): (String, String, String) =
                            serde_json::from_str(&row.entity_key)
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                        tx.execute(
                            "DELETE FROM compat_id_map
                             WHERE domain = ?1 AND entity_kind = ?2 AND internal_id = ?3",
                            params![domain, ek, internal_id],
                        )
                        .map_err(db_err)?
                    }
                    "catalog_item" => tx
                        .execute(
                            "DELETE FROM catalog_items WHERE id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "blocklist_entry" => tx
                        .execute(
                            "DELETE FROM blocklist_entries WHERE id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "import_exclusion" => tx
                        .execute(
                            "DELETE FROM import_exclusions WHERE id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "movie_collection" => tx
                        .execute(
                            "DELETE FROM movie_collections WHERE id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "scene_mapping" => tx
                        .execute(
                            "DELETE FROM scene_mappings WHERE id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "naming_config" => tx
                        .execute(
                            "DELETE FROM naming_configs WHERE kind = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "release_profile" => tx
                        .execute(
                            "DELETE FROM release_profiles WHERE id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "delay_profile" => tx
                        .execute(
                            "DELETE FROM delay_profiles WHERE id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "quality_profile" => tx
                        .execute(
                            "DELETE FROM quality_profiles WHERE id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "custom_format" => tx
                        .execute(
                            "DELETE FROM custom_formats WHERE id = ?1",
                            params![row.entity_key],
                        )
                        .map_err(db_err)?,
                    "quality_definition" => {
                        let (kind_s, qid): (String, i64) = serde_json::from_str(&row.entity_key)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        tx.execute(
                            "DELETE FROM quality_definitions WHERE kind = ?1 AND quality_id = ?2",
                            params![kind_s, qid],
                        )
                        .map_err(db_err)?
                    }
                    "tag" => tx
                        .execute("DELETE FROM tags WHERE id = ?1", params![row.entity_key])
                        .map_err(db_err)?,
                    _ => 0,
                };
                if deleted > 0 {
                    reversed_count += deleted;
                }
            }

            let reversed_at = Utc::now().to_rfc3339();
            tx.execute(
                "UPDATE library_migration_plans
                 SET state = 'reversed', reversed_at = ?2
                 WHERE plan_id = ?1",
                params![plan.plan_id, reversed_at],
            )
            .map_err(db_err)?;

            let local_revision_after =
                compute_video_migration_local_revision_conn(&tx, plan.kind)?;
            tx.commit().map_err(db_err)?;

            Ok(VideoMigrationReverseResult {
                plan_id: plan.plan_id,
                kind: plan.kind,
                state: "reversed".into(),
                already_reversed: false,
                reversed_count,
                preserved_modified,
                preserved_in_use,
                local_revision_after,
            })
        })
        .await
    }
}
