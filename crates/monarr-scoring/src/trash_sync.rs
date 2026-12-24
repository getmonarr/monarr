use crate::custom_formats::{CanonicalCustomFormat, CustomFormat, CustomFormatSpecification};
use crate::decision::{
    evaluate_download_decision, score_explanation_from_decision,
    score_explanation_from_decision_with_profile, DecisionEvaluationInput, DomainDecisionContext,
    DownloadDecision, DownloadRejection, DownloadRejectionReason, RejectionType,
    UpgradableSpecification,
};
use crate::parser::{parse_episode_title, parse_movie_title};
use crate::profiles::{ArrQualityProfile, DelayProfile, ReleaseProfile};
use crate::quality::{
    ArrQuality, IndexerFlags, Language, ProperDownloadTypes, QualityDefinition, QualityModel,
};
use crate::ScoreExplanation;
use chrono::{DateTime, Utc};
use monarr_core::{
    CatalogItem, CatalogNode, MediaKind, MonarrError, PolicyBundleSpec, ReleaseCandidate, Result,
};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use monarr_db::{
    CatalogCoverage, Database, DelayProfileRow, MediaFileDetailsRow, MediaFileEntry,
    QualityDefinitionRow, ReleaseProfileRow,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// Canonical `0019` SQLite row for `quality_profiles`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalQualityProfileRow {
    pub id: String,
    pub name: String,
    pub kind: MediaKind,
    pub source_app: Option<String>,
    pub profile: ArrQualityProfile,
    pub trash_id: Option<String>,
    pub score_set: Option<String>,
    pub managed_by: String,
    pub updated_at: DateTime<Utc>,
}

/// Canonical `0019` SQLite row for `custom_formats`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalCustomFormatRow {
    pub id: String,
    pub name: String,
    pub kind: MediaKind,
    pub include_when_renaming: bool,
    pub specifications: Vec<CustomFormatSpecification>,
    pub trash_id: Option<String>,
    pub default_score: Option<i32>,
    pub managed_by: String,
    pub trash_scores: BTreeMap<String, i32>,
    pub updated_at: DateTime<Utc>,
}

impl CanonicalCustomFormatRow {
    pub fn to_custom_format(&self) -> CustomFormat {
        CustomFormat {
            id: self.id.clone(),
            name: self.name.clone(),
            include_when_renaming: self.include_when_renaming,
            specifications: self.specifications.clone(),
            default_score: self
                .default_score
                .or_else(|| self.trash_scores.get("default").copied()),
        }
    }

    pub fn to_canonical_custom_format(&self) -> CanonicalCustomFormat {
        CanonicalCustomFormat {
            format: self.to_custom_format(),
            trash_id: self.trash_id.clone(),
            trash_scores: self.trash_scores.clone(),
            managed_by: self.managed_by.clone(),
        }
    }
}

/// Canonical `0019` SQLite row for `policy_sync_configs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicySyncConfigRow {
    pub id: String,
    pub name: String,
    pub kind: MediaKind,
    pub enabled: bool,
    pub source_repo: String,
    pub source_branch: String,
    pub delete_old_custom_formats: bool,
    pub replace_existing_custom_formats: bool,
    pub quality_definition_type: Option<String>,
    pub naming_preset_json: Value,
    pub quality_profiles_json: Value,
    pub custom_formats_json: Value,
    // A legacy column can contain API keys. Never echo it in a projection.
    #[serde(skip)]
    pub raw_yaml: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// Canonical `0019` SQLite row for `policy_sync_state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalPolicySyncStateRow {
    pub bundle_id: String,
    pub etag: Option<String>,
    pub upstream_sha: Option<String>,
    pub tree_sha: Option<String>,
    #[serde(default)]
    pub file_shas: BTreeMap<String, String>,
    pub last_checked_at: DateTime<Utc>,
    pub last_applied_at: Option<DateTime<Utc>>,
    pub last_diff_json: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct QualityProfileUsage {
    pub in_use_items: usize,
    pub in_use_collections: usize,
}

impl QualityProfileUsage {
    pub fn total(&self) -> usize {
        self.in_use_items + self.in_use_collections
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QualityProfileDeleteResult {
    pub deleted_id: String,
    pub deleted_name: String,
    pub reassigned_to: Option<String>,
    pub reassigned_items: usize,
    pub reassigned_collections: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustomFormatDeleteResult {
    pub deleted_id: String,
    pub deleted_name: String,
    pub scrubbed_profiles: usize,
}

/// Atomic batch applied inside one SQLite transaction for a live TRaSH / Recyclarr sync.
#[derive(Debug, Clone, Default)]
pub struct PolicySyncApplyBatch {
    pub guard: Option<PolicyRevision>,
    pub upsert_custom_formats: Vec<CanonicalCustomFormatRow>,
    pub prune_custom_format_ids: Vec<(String, MediaKind)>,
    pub upsert_quality_profiles: Vec<CanonicalQualityProfileRow>,
    pub upsert_quality_definitions: Vec<QualityDefinitionRow>,
    pub upsert_naming_config: Option<(MediaKind, Value)>,
    pub upsert_sync_state: Option<CanonicalPolicySyncStateRow>,
    pub upsert_delay_profiles: Vec<DelayProfileRow>,
    pub upsert_release_profiles: Vec<ReleaseProfileRow>,
    pub upsert_policy_bundle: Option<(PolicyBundleSpec, Value)>,
    pub upsert_kv_entries: Vec<(String, Value)>,
    pub upsert_pin: Option<Value>,
    /// `(scope_key, kind, source, prior_digest, superseded_by_revision)` retained before mutation.
    pub history_record: Option<(String, MediaKind, String, String, String)>,
    /// Optimistic revision guard checked in-tx against `revisions::snapshot(tx, kind)`.
    pub expected_kind_revision: Option<(MediaKind, String)>,
    /// Unapplied pin guard checked in-tx against `policy_sync_pins[scope_key]`:
    /// `(scope_key, expected_review_id, expected_content_digest, expected_local_preview_revision)`.
    pub expected_unapplied_pin: Option<(String, String, String, String)>,
}

pub fn table_exists(conn: &Connection, table_name: &str) -> Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
            params![table_name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(found.is_some())
}

pub fn load_item_tags_conn(conn: &Connection, item_id: &str) -> Result<Vec<String>> {
    if !(table_exists(conn, "tags")? && table_exists(conn, "catalog_tags")?) {
        return Ok(Vec::new());
    }
    Database::list_item_tags_conn(conn, item_id)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PolicySyncApplyStats {
    pub upserted_custom_formats: usize,
    pub pruned_custom_formats: usize,
    pub scrubbed_profiles: usize,
    pub upserted_quality_profiles: usize,
    pub upserted_quality_definitions: usize,
    pub updated_naming_config: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScoringRepairReport {
    pub repaired_profiles: usize,
    pub repaired_custom_formats: usize,
    pub pruned_legacy_kv: usize,
    pub skipped: bool,
}

/// First id of the range used for rows without a numeric suffix. Imported numeric ids stay far
/// below it, and the range ends at `i32::MAX` because Sonarr and Radarr clients store int32.
const HASHED_COMPAT_ID_BASE: u64 = 1_000_000_000;

/// Sonarr/Radarr v3 compat id of a stored row (custom format, delay profile, import list, ...).
///
/// The numeric suffix of `source:7` is kept. Any other id is hashed, so it never depends on the
/// position of the row or on other rows. Two rows can still share an id (`a:7` and `b:7`): code
/// that reads an id back must refuse that case instead of picking one.
pub fn compat_row_id(row_id: &str) -> u64 {
    if let Some(suffix) = row_id
        .rsplit(':')
        .next()
        .and_then(|s| s.parse::<u64>().ok())
    {
        return suffix;
    }
    HASHED_COMPAT_ID_BASE + fnv1a_64(row_id) % (i32::MAX as u64 - HASHED_COMPAT_ID_BASE + 1)
}

fn fnv1a_64(raw: &str) -> u64 {
    raw.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn parse_rfc3339_or_now(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn map_quality_profile_row(
    row: &Row<'_>,
) -> monarr_db::rusqlite::Result<CanonicalQualityProfileRow> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let kind_s: String = row.get(2)?;
    let source_app: Option<String> = row.get(3)?;
    let profile_s: String = row.get(4)?;
    let updated_s: String = row.get(5)?;
    let trash_id: Option<String> = row.get(6)?;
    let score_set: Option<String> = row.get(7)?;
    let managed_by_raw: Option<String> = row.get(8)?;

    let kind = MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie);
    let pj: Value = serde_json::from_str(&profile_s).unwrap_or_else(|_| json!({}));
    let profile = ArrQualityProfile::from_canonical_or_legacy_json(&pj, &id, &name, kind)
        .unwrap_or_else(|_| ArrQualityProfile::preset(&name, kind));
    let managed_by = managed_by_raw
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "user".to_string());

    Ok(CanonicalQualityProfileRow {
        id,
        name,
        kind,
        source_app,
        profile,
        trash_id,
        score_set,
        managed_by,
        updated_at: parse_rfc3339_or_now(&updated_s),
    })
}

fn map_custom_format_row(row: &Row<'_>) -> monarr_db::rusqlite::Result<CanonicalCustomFormatRow> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let kind_s: String = row.get(2)?;
    let include_when_renaming: bool = row.get::<_, i64>(3)? != 0;
    let specs_s: String = row.get(4)?;
    let updated_s: String = row.get(5)?;
    let trash_id: Option<String> = row.get(6)?;
    let default_score: Option<i32> = row
        .get::<_, Option<i64>>(7)?
        .and_then(|n| i32::try_from(n).ok());
    let managed_by_raw: Option<String> = row.get(8)?;
    let trash_scores_s: Option<String> = row.get(9)?;

    let kind = MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie);
    let sj: Value = serde_json::from_str(&specs_s).unwrap_or_else(|_| json!([]));
    let specifications =
        CustomFormat::parse_specifications_canonical_or_arr(&sj, kind).unwrap_or_default();
    let trash_scores: BTreeMap<String, i32> = trash_scores_s
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let managed_by = managed_by_raw
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "user".to_string());

    Ok(CanonicalCustomFormatRow {
        id,
        name,
        kind,
        include_when_renaming,
        specifications,
        trash_id,
        default_score,
        managed_by,
        trash_scores,
        updated_at: parse_rfc3339_or_now(&updated_s),
    })
}

fn map_policy_sync_config_row(row: &Row<'_>) -> monarr_db::rusqlite::Result<PolicySyncConfigRow> {
    let kind_s: String = row.get(2)?;
    let naming_s: String = row.get(9)?;
    let qp_s: String = row.get(10)?;
    let cf_s: String = row.get(11)?;
    let updated_s: String = row.get(13)?;

    Ok(PolicySyncConfigRow {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie),
        enabled: row.get::<_, i64>(3)? != 0,
        source_repo: row.get(4)?,
        source_branch: row.get(5)?,
        delete_old_custom_formats: row.get::<_, i64>(6)? != 0,
        replace_existing_custom_formats: row.get::<_, i64>(7)? != 0,
        quality_definition_type: row.get(8)?,
        naming_preset_json: serde_json::from_str(&naming_s).unwrap_or_else(|_| json!({})),
        quality_profiles_json: serde_json::from_str(&qp_s).unwrap_or_else(|_| json!([])),
        custom_formats_json: serde_json::from_str(&cf_s).unwrap_or_else(|_| json!([])),
        raw_yaml: row.get(12)?,
        updated_at: parse_rfc3339_or_now(&updated_s),
    })
}

fn map_policy_sync_state_row(
    row: &Row<'_>,
) -> monarr_db::rusqlite::Result<CanonicalPolicySyncStateRow> {
    let last_checked_s: String = row.get(3)?;
    let last_applied_s: Option<String> = row.get(4)?;
    let diff_s: String = row.get(5)?;
    let tree_sha: Option<String> = row.get(6)?;
    let file_shas_s: Option<String> = row.get(7)?;

    Ok(CanonicalPolicySyncStateRow {
        bundle_id: row.get(0)?,
        etag: row.get(1)?,
        upstream_sha: row.get(2)?,
        tree_sha,
        file_shas: file_shas_s
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default(),
        last_checked_at: parse_rfc3339_or_now(&last_checked_s),
        last_applied_at: last_applied_s.as_deref().map(parse_rfc3339_or_now),
        last_diff_json: serde_json::from_str(&diff_s).unwrap_or_else(|_| json!({})),
    })
}

enum TvCutoffScope<'a> {
    Series(&'a str),
    Profile(&'a str),
}

/// Searches and the cutoff-unmet list filter on a verdict stored with each episode.
/// Judge it again after the profile behind it changed. Returns the corrected episodes.
fn refresh_tv_cutoffs_conn(conn: &Connection, scope: TvCutoffScope<'_>) -> Result<usize> {
    let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
    if !(table_exists(conn, "catalog_items")? && table_exists(conn, "media_file_details")?) {
        return Ok(0);
    }
    let (series_id, profile_id) = match scope {
        TvCutoffScope::Series(id) => (Some(id), None),
        TvCutoffScope::Profile(id) => (None, Some(id)),
    };
    let rows = query_quality_profiles_conn(conn, Some(MediaKind::Tv))?;
    let mut series_by_profile: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut stmt = conn
        .prepare_cached(
            "SELECT quality_profile, id FROM catalog_items
             WHERE kind = 'tv' AND (?1 IS NULL OR id = ?1)",
        )
        .map_err(db_err)?;
    let series = stmt
        .query_map(params![series_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(db_err)?;
    for row in series {
        let (name, id): (String, String) = row.map_err(db_err)?;
        series_by_profile.entry(name).or_default().push(id);
    }

    let mut files = conn
        .prepare_cached(
            "SELECT n.id, n.cutoff_met, d.quality_json
             FROM media_files f
             JOIN media_file_details d ON d.media_file_id = f.id
             JOIN json_each(CASE WHEN json_valid(d.node_ids_json)
                                 THEN d.node_ids_json ELSE '[]' END) j
             JOIN catalog_nodes n ON n.id = j.value AND n.catalog_item_id = f.catalog_item_id
             WHERE f.catalog_item_id = ?1 AND f.superseded = 0
               AND n.node_kind = 'episode' AND n.status = 'available'",
        )
        .map_err(db_err)?;
    let mut update = conn
        .prepare_cached("UPDATE catalog_nodes SET cutoff_met = ?2, updated_at = ?3 WHERE id = ?1")
        .map_err(db_err)?;
    let now = Utc::now().to_rfc3339();
    let mut corrected = 0;
    for (name, ids) in series_by_profile {
        let row = resolve_profile_in_slice(conn, &rows, MediaKind::Tv, &name)?;
        if profile_id.is_some_and(|id| row.is_none_or(|r| r.id != id)) {
            continue;
        }
        let profile = row.map_or_else(
            || ArrQualityProfile::preset(&name, MediaKind::Tv),
            |r| r.profile.clone(),
        );
        let mut met_by_quality: HashMap<String, Option<bool>> = HashMap::new();
        for id in ids {
            // The best file decides. An unreadable quality is no evidence, so an episode
            // with such a file keeps the verdict its importer stored.
            let mut verdicts: BTreeMap<String, (bool, Option<bool>)> = BTreeMap::new();
            let linked = files
                .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(db_err)?;
            for row in linked {
                let (node_id, stored, quality): (String, bool, String) = row.map_err(db_err)?;
                let met = *met_by_quality.entry(quality).or_insert_with_key(|raw| {
                    serde_json::from_str::<QualityModel>(raw).ok().map(|q| {
                        !UpgradableSpecification::quality_cutoff_not_met(&profile, &q, None)
                    })
                });
                verdicts
                    .entry(node_id)
                    .and_modify(|v| v.1 = v.1.zip(met).map(|(a, b)| a || b))
                    .or_insert((stored, met));
            }
            for (node_id, (stored, met)) in verdicts {
                if let Some(met) = met.filter(|&met| met != stored) {
                    corrected += update.execute(params![node_id, met, now]).map_err(db_err)?;
                }
            }
        }
    }
    Ok(corrected)
}

/// Judge one series again after it was assigned another quality profile.
pub fn refresh_tv_series_cutoffs_conn(conn: &Connection, series_id: &str) -> Result<usize> {
    refresh_tv_cutoffs_conn(conn, TvCutoffScope::Series(series_id))
}

/// [`refresh_tv_series_cutoffs_conn`] in its own transaction.
pub async fn refresh_tv_series_cutoffs(db: &Database, series_id: &str) -> Result<usize> {
    let id = series_id.to_owned();
    db.with_conn(move |conn| {
        let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let corrected = refresh_tv_series_cutoffs_conn(&tx, &id)?;
        tx.commit().map_err(db_err)?;
        Ok(corrected)
    })
    .await
}

/// Every profile writer comes through here, so a changed definition also corrects the
/// stored cutoff verdicts of the series that use it, in the caller's transaction.
fn exec_upsert_quality_profile(conn: &Connection, r: &CanonicalQualityProfileRow) -> Result<()> {
    let pj = serde_json::to_string(&r.profile).map_err(|e| MonarrError::Database(e.to_string()))?;
    let before: Option<String> = conn
        .query_row(
            "SELECT profile_json FROM quality_profiles WHERE id = ?1",
            params![r.id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    conn.execute(
        "INSERT INTO quality_profiles (id, name, kind, source_app, profile_json, updated_at, trash_id, score_set, managed_by)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET
           name = excluded.name,
           kind = excluded.kind,
           source_app = excluded.source_app,
           profile_json = excluded.profile_json,
           updated_at = excluded.updated_at,
           trash_id = COALESCE(excluded.trash_id, quality_profiles.trash_id),
           score_set = COALESCE(excluded.score_set, quality_profiles.score_set),
           managed_by = excluded.managed_by",
        params![
            r.id,
            r.name,
            r.kind.as_str(),
            r.source_app,
            pj,
            r.updated_at.to_rfc3339(),
            r.trash_id,
            r.score_set,
            r.managed_by,
        ],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    if r.kind == MediaKind::Tv && before.as_deref() != Some(pj.as_str()) {
        refresh_tv_cutoffs_conn(conn, TvCutoffScope::Profile(&r.id))?;
    }
    Ok(())
}

fn exec_upsert_custom_format(conn: &Connection, r: &CanonicalCustomFormatRow) -> Result<()> {
    let sj = serde_json::to_string(&r.specifications)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let tsj =
        serde_json::to_string(&r.trash_scores).map_err(|e| MonarrError::Database(e.to_string()))?;
    conn.execute(
        "INSERT INTO custom_formats (id, name, kind, include_when_renaming, specs_json, updated_at, trash_id, default_score, managed_by, trash_scores_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(id) DO UPDATE SET
           name = excluded.name,
           kind = excluded.kind,
           include_when_renaming = excluded.include_when_renaming,
           specs_json = excluded.specs_json,
           updated_at = excluded.updated_at,
           trash_id = COALESCE(excluded.trash_id, custom_formats.trash_id),
           default_score = excluded.default_score,
           managed_by = excluded.managed_by,
           trash_scores_json = excluded.trash_scores_json",
        params![
            r.id,
            r.name,
            r.kind.as_str(),
            i64::from(r.include_when_renaming),
            sj,
            r.updated_at.to_rfc3339(),
            r.trash_id,
            r.default_score.map(i64::from),
            r.managed_by,
            tsj,
        ],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    invalidate_custom_formats_cache_conn(conn);
    Ok(())
}

fn exec_upsert_policy_sync_state(conn: &Connection, r: &CanonicalPolicySyncStateRow) -> Result<()> {
    let diff_s = serde_json::to_string(&r.last_diff_json)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let file_shas_s =
        serde_json::to_string(&r.file_shas).map_err(|e| MonarrError::Database(e.to_string()))?;
    conn.execute(
        "INSERT INTO policy_sync_state (
            bundle_id, etag, upstream_sha, last_checked_at, last_applied_at, last_diff_json, tree_sha, file_shas_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(bundle_id) DO UPDATE SET
           etag = excluded.etag,
           upstream_sha = excluded.upstream_sha,
           last_checked_at = excluded.last_checked_at,
           last_applied_at = COALESCE(excluded.last_applied_at, policy_sync_state.last_applied_at),
           last_diff_json = excluded.last_diff_json,
           tree_sha = COALESCE(excluded.tree_sha, policy_sync_state.tree_sha),
           file_shas_json = excluded.file_shas_json",
        params![
            r.bundle_id,
            r.etag,
            r.upstream_sha,
            r.last_checked_at.to_rfc3339(),
            r.last_applied_at.map(|d| d.to_rfc3339()),
            diff_s,
            r.tree_sha,
            file_shas_s,
        ],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

fn query_quality_profiles_conn(
    conn: &Connection,
    kind: Option<MediaKind>,
) -> Result<Vec<CanonicalQualityProfileRow>> {
    query_profile_rows(conn, kind, map_quality_profile_row)
}

fn query_profile_rows<T>(
    conn: &Connection,
    kind: Option<MediaKind>,
    map: fn(&Row<'_>) -> monarr_db::rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let sql = if kind.is_some() {
        "SELECT id, name, kind, source_app, profile_json, updated_at, trash_id, score_set, managed_by
         FROM quality_profiles WHERE kind = ?1 ORDER BY name ASC"
    } else {
        "SELECT id, name, kind, source_app, profile_json, updated_at, trash_id, score_set, managed_by
         FROM quality_profiles ORDER BY kind ASC, name ASC"
    };
    let mut stmt = conn
        .prepare_cached(sql)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut out = Vec::new();
    if let Some(k) = kind {
        let rows = stmt
            .query_map(params![k.as_str()], map)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
    } else {
        let rows = stmt
            .query_map([], map)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
    }
    Ok(out)
}

fn resolve_profile_in_slice<'a>(
    conn: &Connection,
    rows: &'a [CanonicalQualityProfileRow],
    kind: MediaKind,
    id_or_name_or_compat_id: &str,
) -> Result<Option<&'a CanonicalQualityProfileRow>> {
    let needle = id_or_name_or_compat_id.trim();
    if needle.is_empty() {
        return Ok(None);
    }
    let needle_l = needle.to_ascii_lowercase();
    if let Some(found) = rows.iter().find(|r| r.id == needle) {
        return Ok(Some(found));
    }
    if let Some(found) = rows.iter().find(|r| r.id.to_ascii_lowercase() == needle_l) {
        return Ok(Some(found));
    }
    if let Some(found) = rows.iter().find(|r| {
        r.trash_id
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case(needle))
    }) {
        return Ok(Some(found));
    }
    if let Ok(compat_id) = needle.parse::<u64>() {
        let numbers = Database::quality_profile_numbers(conn, kind)?;
        if let Some(found) = rows.iter().find(|r| numbers.get(&r.id) == Some(&compat_id)) {
            return Ok(Some(found));
        }
    }
    Ok(rows
        .iter()
        .find(|r| r.name.to_ascii_lowercase() == needle_l))
}

fn check_usage_conn(
    conn: &Connection,
    row: &CanonicalQualityProfileRow,
) -> Result<QualityProfileUsage> {
    let id_l = row.id.to_ascii_lowercase();
    let name_l = row.name.to_ascii_lowercase();
    let trash_l = row
        .trash_id
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let in_use_items: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM catalog_items
             WHERE kind = ?1
               AND (LOWER(quality_profile) = ?2 OR LOWER(quality_profile) = ?3 OR (?4 != '' AND LOWER(quality_profile) = ?4))",
            params![row.kind.as_str(), id_l, name_l, trash_l],
            |r| r.get(0),
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

    let in_use_collections: i64 = if row.kind == MediaKind::Movie {
        conn.query_row(
            "SELECT COUNT(*) FROM movie_collections
             WHERE LOWER(quality_profile) = ?1 OR LOWER(quality_profile) = ?2 OR (?3 != '' AND LOWER(quality_profile) = ?3)",
            params![id_l, name_l, trash_l],
            |r| r.get(0),
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?
    } else {
        0
    };

    Ok(QualityProfileUsage {
        in_use_items: in_use_items.max(0) as usize,
        in_use_collections: in_use_collections.max(0) as usize,
    })
}

fn scrub_custom_format_from_profiles(
    conn: &Connection,
    kind: MediaKind,
    keys: &[String],
) -> Result<usize> {
    if keys.is_empty() {
        return Ok(0);
    }
    let key_set: HashSet<String> = keys
        .iter()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .collect();
    if key_set.is_empty() {
        return Ok(0);
    }
    let profiles = query_quality_profiles_conn(conn, Some(kind))?;
    let mut scrubbed = 0usize;
    for mut row in profiles {
        let before = row.profile.format_scores.len();
        row.profile.format_scores.retain(|k, _| {
            !key_set.contains(k) && !key_set.iter().any(|del| del.eq_ignore_ascii_case(k))
        });
        if row.profile.format_scores.len() != before {
            row.updated_at = Utc::now();
            exec_upsert_quality_profile(conn, &row)?;
            scrubbed += 1;
        }
    }
    Ok(scrubbed)
}

/// Resolve a Quality Profile by exact `id`, `trash_id`, numeric Sonarr/Radarr compat ID, or case-insensitive `name`.
pub async fn resolve_quality_profile_identifier(
    db: &Database,
    kind: MediaKind,
    id_or_name_or_compat_id: &str,
) -> Result<Option<CanonicalQualityProfileRow>> {
    let needle = id_or_name_or_compat_id.to_string();
    db.with_conn(move |conn| {
        let rows = query_quality_profiles_conn(conn, Some(kind))?;
        Ok(resolve_profile_in_slice(conn, &rows, kind, &needle)?.cloned())
    })
    .await
}

pub async fn list_canonical_quality_profiles(
    db: &Database,
    kind: Option<MediaKind>,
) -> Result<Vec<CanonicalQualityProfileRow>> {
    db.with_conn(move |conn| query_quality_profiles_conn(conn, kind))
        .await
}

// Editors need the original JSON, including fields from older imports. The
// scoring reader intentionally normalizes that JSON and can substitute presets.
fn map_editable_profile(row: &Row<'_>) -> monarr_db::rusqlite::Result<Value> {
    let profile_json: Value = serde_json::from_str(&row.get::<_, String>(4)?).unwrap_or_default();
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "name": row.get::<_, String>(1)?,
        "kind": row.get::<_, String>(2)?,
        "source_app": row.get::<_, Option<String>>(3)?,
        "profile_json": profile_json,
        "updated_at": row.get::<_, String>(5)?,
        "trash_id": row.get::<_, Option<String>>(6)?,
        "score_set": row.get::<_, Option<String>>(7)?,
        "managed_by": row.get::<_, Option<String>>(8)?.filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "user".into()),
    }))
}

pub async fn list_editable_quality_profiles(
    db: &Database,
    kind: Option<MediaKind>,
) -> Result<Value> {
    db.with_conn(move |conn| {
        let mut rows = query_profile_rows(conn, kind, map_editable_profile)?;
        let mut numbers = HashMap::new();
        for row in &mut rows {
            let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or_default();
            let id = text("id").to_string();
            if let Some(kind) = MediaKind::parse(text("kind")) {
                if !numbers.contains_key(&id) {
                    numbers.extend(Database::quality_profile_numbers(conn, kind)?);
                }
            }
            row["compat_id"] = json!(numbers.get(&id));
        }
        Ok(Value::Array(rows))
    })
    .await
}

pub const QUALITY_PROFILE_CONFLICT: &str =
    "A quality profile with this name or identifier already exists. Choose a different name.";

/// A draft must never update an existing profile. Reserve the write lock
/// before checking names, which are not covered by a unique SQLite index.
fn save_editor_profile_conn(
    conn: &mut Connection,
    mut row: CanonicalQualityProfileRow,
    create_only: bool,
) -> Result<CanonicalQualityProfileRow> {
    let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    if create_only {
        let id = row.id.trim().to_lowercase();
        let name = row.name.trim().to_lowercase();
        let mut stmt = tx
            .prepare("SELECT id, name, kind, trash_id FROM quality_profiles")
            .map_err(db_err)?;
        let mut existing = stmt.query([]).map_err(db_err)?;
        while let Some(other) = existing.next().map_err(db_err)? {
            let other_id = other.get::<_, String>(0).map_err(db_err)?;
            let other_name = other.get::<_, String>(1).map_err(db_err)?;
            let same_kind = other.get::<_, String>(2).map_err(db_err)? == row.kind.as_str();
            let trash_id = other.get::<_, Option<String>>(3).map_err(db_err)?;
            let same_name = other_name.trim().to_lowercase() == name;
            let same_trash_id = row.trash_id.is_some() && row.trash_id == trash_id;
            if other_id.trim().to_lowercase() == id || (same_kind && (same_name || same_trash_id)) {
                return Err(MonarrError::Policy(QUALITY_PROFILE_CONFLICT.into()));
            }
        }
    } else if let Some((source, trash_id, score_set, owner)) = tx
        .query_row(
            "SELECT source_app, trash_id, score_set, managed_by FROM quality_profiles WHERE id=?1",
            [&row.id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()
        .map_err(db_err)?
    {
        // Omitted provenance fields are not a request to take over management.
        row.source_app = row.source_app.or(source);
        row.trash_id = row.trash_id.or(trash_id);
        row.score_set = row.score_set.or(score_set);
        if row.managed_by.is_empty() {
            row.managed_by = owner.unwrap_or_default();
        }
    }
    if row.managed_by.trim().is_empty() {
        row.managed_by = if row.trash_id.is_some() {
            "trash"
        } else {
            "user"
        }
        .into();
    }
    if row.profile.source_app.is_none() {
        row.profile.source_app.clone_from(&row.source_app);
    }
    exec_upsert_quality_profile(&tx, &row)?;
    tx.commit().map_err(db_err)?;
    Ok(row)
}

pub async fn save_editor_quality_profile(
    db: &Database,
    row: CanonicalQualityProfileRow,
    create_only: bool,
) -> Result<CanonicalQualityProfileRow> {
    db.with_conn(move |conn| save_editor_profile_conn(conn, row, create_only))
        .await
}

pub async fn upsert_canonical_quality_profile(
    db: &Database,
    row: &CanonicalQualityProfileRow,
) -> Result<()> {
    let r = row.clone();
    db.with_conn(move |conn| {
        let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        exec_upsert_quality_profile(&tx, &r)?;
        tx.commit().map_err(db_err)
    })
    .await
}

pub async fn find_quality_profile_by_trash_id(
    db: &Database,
    kind: MediaKind,
    trash_id: &str,
) -> Result<Option<CanonicalQualityProfileRow>> {
    let tid = trash_id.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT id, name, kind, source_app, profile_json, updated_at, trash_id, score_set, managed_by
             FROM quality_profiles WHERE kind = ?1 AND trash_id = ?2",
            params![kind.as_str(), tid],
            map_quality_profile_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

/// Check if a quality profile (identified by `id`, `name`, `trash_id`, or numeric compat ID)
/// is referenced by `catalog_items.quality_profile` or `movie_collections.quality_profile`.
pub async fn check_quality_profile_in_use(
    db: &Database,
    id_or_name: &str,
    kind: MediaKind,
) -> Result<QualityProfileUsage> {
    let ident = id_or_name.to_string();
    db.with_conn(move |conn| {
        let rows = query_quality_profiles_conn(conn, Some(kind))?;
        if let Some(target) = resolve_profile_in_slice(conn, &rows, kind, &ident)? {
            check_usage_conn(conn, target)
        } else {
            let synthetic = CanonicalQualityProfileRow {
                id: ident.clone(),
                name: ident,
                kind,
                source_app: None,
                profile: ArrQualityProfile::preset("default", kind),
                trash_id: None,
                score_set: None,
                managed_by: "user".to_string(),
                updated_at: Utc::now(),
            };
            check_usage_conn(conn, &synthetic)
        }
    })
    .await
}

/// Atomically delete a Quality Profile, refusing with `MonarrError::Conflict` if referenced unless
/// `reassign_to` resolves to another profile of the same `MediaKind`.
pub async fn delete_quality_profile_tx(
    db: &Database,
    id: &str,
    reassign_to: Option<&str>,
) -> Result<QualityProfileDeleteResult> {
    let id_owned = id.to_string();
    let reassign_owned = reassign_to.map(ToOwned::to_owned);
    db.with_conn(move |conn| {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let all_rows = query_quality_profiles_conn(&tx, None)?;
        let target = all_rows
            .iter()
            .find(|r| r.id == id_owned || r.id.eq_ignore_ascii_case(&id_owned))
            .cloned()
            .ok_or_else(|| {
                MonarrError::NotFound(format!("quality profile '{id_owned}' not found"))
            })?;

        let usage = check_usage_conn(&tx, &target)?;
        let mut reassigned_items = 0usize;
        let mut reassigned_collections = 0usize;
        let mut reassigned_target_name = None;

        if usage.total() > 0 {
            let Some(ref dest_ident) = reassign_owned else {
                return Err(MonarrError::Policy(format!(
                    "conflict: quality profile '{}' is in use by {} catalog_items and {} movie_collections; pass reassign_to to rebind before deleting",
                    target.name, usage.in_use_items, usage.in_use_collections
                )));
            };
            let same_kind_rows: Vec<CanonicalQualityProfileRow> = all_rows
                .into_iter()
                .filter(|r| r.kind == target.kind)
                .collect();
            let dest = resolve_profile_in_slice(&tx, &same_kind_rows, target.kind, dest_ident)?
                .ok_or_else(|| {
                    MonarrError::NotFound(format!(
                        "reassignment target profile '{dest_ident}' not found for kind {}",
                        target.kind.as_str()
                    ))
                })?;
            if dest.id == target.id {
                return Err(MonarrError::Policy(
                    "reassignment target profile cannot be the profile being deleted".into(),
                ));
            }
            let id_l = target.id.to_ascii_lowercase();
            let name_l = target.name.to_ascii_lowercase();
            let trash_l = target
                .trash_id
                .as_deref()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();

            reassigned_items = tx
                .execute(
                    "UPDATE catalog_items SET quality_profile = ?1, updated_at = ?2
                     WHERE kind = ?3
                       AND (LOWER(quality_profile) = ?4 OR LOWER(quality_profile) = ?5 OR (?6 != '' AND LOWER(quality_profile) = ?6))",
                    params![
                        dest.name,
                        Utc::now().to_rfc3339(),
                        target.kind.as_str(),
                        id_l,
                        name_l,
                        trash_l,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            if target.kind == MediaKind::Movie {
                reassigned_collections = tx
                    .execute(
                        "UPDATE movie_collections SET quality_profile = ?1, updated_at = ?2
                         WHERE LOWER(quality_profile) = ?3 OR LOWER(quality_profile) = ?4 OR (?5 != '' AND LOWER(quality_profile) = ?5)",
                        params![
                            dest.name,
                            Utc::now().to_rfc3339(),
                            id_l,
                            name_l,
                            trash_l,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            if target.kind == MediaKind::Tv {
                refresh_tv_cutoffs_conn(&tx, TvCutoffScope::Profile(&dest.id))?;
            }
            reassigned_target_name = Some(dest.name.clone());
        }

        tx.execute(
            "DELETE FROM quality_profiles WHERE id = ?1",
            params![target.id],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        Ok(QualityProfileDeleteResult {
            deleted_id: target.id,
            deleted_name: target.name,
            reassigned_to: reassigned_target_name,
            reassigned_items,
            reassigned_collections,
        })
    })
    .await
}

const MAX_CF_CACHE_CONNECTIONS: usize = 64;
static NEXT_CF_CACHE_CONN_ID: AtomicU64 = AtomicU64::new(1);
static CF_CACHE_TOUCH_CLOCK: AtomicU64 = AtomicU64::new(1);

type KindCustomFormatEntry = (Arc<Vec<CanonicalCustomFormatRow>>, Arc<Vec<CustomFormat>>);

#[derive(Clone)]
struct CachedCustomFormatsSnapshot {
    gen: i64,
    data_version: i64,
    all_rows: Arc<Vec<CanonicalCustomFormatRow>>,
    by_raw_kind: HashMap<String, KindCustomFormatEntry>,
    last_touch: u64,
}

static CF_SNAPSHOT_CACHE: OnceLock<RwLock<HashMap<u64, CachedCustomFormatsSnapshot>>> =
    OnceLock::new();

fn cf_snapshot_cache() -> &'static RwLock<HashMap<u64, CachedCustomFormatsSnapshot>> {
    CF_SNAPSHOT_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn invalidate_custom_formats_cache_conn(conn: &Connection) {
    if let Ok(mut stmt) =
        conn.prepare_cached("SELECT conn_id FROM temp._monarr_cf_cache_state LIMIT 1")
    {
        if let Ok(raw_id) = stmt.query_row([], |r| r.get::<_, i64>(0)) {
            if let Ok(conn_id) = u64::try_from(raw_id) {
                let mut guard = cf_snapshot_cache()
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                guard.remove(&conn_id);
            }
        }
    }
}

fn probe_cf_cache_state(conn: &Connection) -> Option<(u64, i64, i64)> {
    let (conn_id, gen): (i64, i64) = match conn
        .prepare_cached("SELECT conn_id, gen FROM temp._monarr_cf_cache_state LIMIT 1")
        .and_then(|mut s| s.query_row([], |r| Ok((r.get(0)?, r.get(1)?))))
    {
        Ok(pair) => pair,
        Err(_) => {
            if !conn.is_autocommit()
                || conn
                    .is_readonly(monarr_db::rusqlite::DatabaseName::Main)
                    .unwrap_or(true)
            {
                return None;
            }
            let assigned = NEXT_CF_CACHE_CONN_ID.fetch_add(1, Ordering::Relaxed) as i64;
            conn.execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS _monarr_cf_cache_state (
                     conn_id INTEGER NOT NULL,
                     gen INTEGER NOT NULL
                 );
                 CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_cf_cache_ins
                 AFTER INSERT ON custom_formats
                 BEGIN
                     UPDATE _monarr_cf_cache_state SET gen = gen + 1;
                 END;
                 CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_cf_cache_upd
                 AFTER UPDATE ON custom_formats
                 BEGIN
                     UPDATE _monarr_cf_cache_state SET gen = gen + 1;
                 END;
                 CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_cf_cache_del
                 AFTER DELETE ON custom_formats
                 BEGIN
                     UPDATE _monarr_cf_cache_state SET gen = gen + 1;
                 END;",
            )
            .ok()?;
            let existing: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT conn_id, gen FROM temp._monarr_cf_cache_state LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .ok()?;
            match existing {
                Some(pair) => pair,
                None => {
                    conn.execute(
                        "INSERT INTO temp._monarr_cf_cache_state (conn_id, gen) VALUES (?1, 1)",
                        params![assigned],
                    )
                    .ok()?;
                    (assigned, 1)
                }
            }
        }
    };
    let data_version: i64 = conn
        .prepare_cached("PRAGMA data_version;")
        .and_then(|mut s| s.query_row([], |r| r.get(0)))
        .ok()?;
    u64::try_from(conn_id)
        .ok()
        .map(|id| (id, gen, data_version))
}

fn load_custom_formats_snapshot_uncached(
    conn: &Connection,
    gen: i64,
    data_version: i64,
) -> Result<CachedCustomFormatsSnapshot> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, name, kind, include_when_renaming, specs_json, updated_at, trash_id, default_score, managed_by, trash_scores_json
             FROM custom_formats ORDER BY kind ASC, name ASC",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let rows = stmt
        .query_map([], |row| {
            let raw_kind: String = row.get(2)?;
            let parsed = map_custom_format_row(row)?;
            Ok((raw_kind, parsed))
        })
        .map_err(|e| MonarrError::Database(e.to_string()))?;

    let mut all = Vec::new();
    let mut grouped_rows: HashMap<String, Vec<CanonicalCustomFormatRow>> = HashMap::new();
    let mut grouped_models: HashMap<String, Vec<CustomFormat>> = HashMap::new();
    for r in rows {
        let (raw_kind, parsed) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
        let model = parsed.to_custom_format();
        grouped_rows
            .entry(raw_kind.clone())
            .or_default()
            .push(parsed.clone());
        grouped_models.entry(raw_kind).or_default().push(model);
        all.push(parsed);
    }

    let mut by_raw_kind = HashMap::with_capacity(grouped_rows.len());
    for (k, k_rows) in grouped_rows {
        let k_models = grouped_models.remove(&k).unwrap_or_default();
        by_raw_kind.insert(k, (Arc::new(k_rows), Arc::new(k_models)));
    }

    Ok(CachedCustomFormatsSnapshot {
        gen,
        data_version,
        all_rows: Arc::new(all),
        by_raw_kind,
        last_touch: CF_CACHE_TOUCH_CLOCK.fetch_add(1, Ordering::Relaxed),
    })
}

fn empty_cf_rows_arc() -> Arc<Vec<CanonicalCustomFormatRow>> {
    static EMPTY: OnceLock<Arc<Vec<CanonicalCustomFormatRow>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Vec::new())))
}

fn empty_cf_models_arc() -> Arc<Vec<CustomFormat>> {
    static EMPTY: OnceLock<Arc<Vec<CustomFormat>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Vec::new())))
}

fn get_or_load_cf_snapshot(conn: &Connection) -> Result<Option<CachedCustomFormatsSnapshot>> {
    let Some((conn_id, gen, data_version)) = probe_cf_cache_state(conn) else {
        return Ok(None);
    };
    {
        let guard = cf_snapshot_cache()
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = guard.get(&conn_id) {
            if hit.gen == gen && hit.data_version == data_version {
                return Ok(Some(hit.clone()));
            }
        }
    }
    if !conn.is_autocommit() {
        return Ok(None);
    }
    let snapshot = load_custom_formats_snapshot_uncached(conn, gen, data_version)?;
    let mut guard = cf_snapshot_cache()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if guard.len() >= MAX_CF_CACHE_CONNECTIONS && !guard.contains_key(&conn_id) {
        if let Some(oldest_id) = guard
            .iter()
            .min_by_key(|(_, v)| v.last_touch)
            .map(|(k, _)| *k)
        {
            guard.remove(&oldest_id);
        }
    }
    guard.insert(conn_id, snapshot.clone());
    Ok(Some(snapshot))
}

pub async fn list_canonical_custom_formats_arc(
    db: &Database,
    kind: Option<MediaKind>,
) -> Result<Arc<Vec<CanonicalCustomFormatRow>>> {
    db.with_conn(move |conn| query_custom_formats_arc_conn(conn, kind))
        .await
}

pub async fn list_canonical_custom_formats(
    db: &Database,
    kind: Option<MediaKind>,
) -> Result<Vec<CanonicalCustomFormatRow>> {
    let rows = list_canonical_custom_formats_arc(db, kind).await?;
    Ok((*rows).clone())
}

pub(crate) fn query_custom_formats_conn(
    conn: &Connection,
    kind: Option<MediaKind>,
) -> Result<Vec<CanonicalCustomFormatRow>> {
    let rows = query_custom_formats_arc_conn(conn, kind)?;
    Ok((*rows).clone())
}

fn query_custom_formats_arc_conn(
    conn: &Connection,
    kind: Option<MediaKind>,
) -> Result<Arc<Vec<CanonicalCustomFormatRow>>> {
    if let Some(snapshot) = get_or_load_cf_snapshot(conn)? {
        return Ok(match kind {
            Some(k) => snapshot
                .by_raw_kind
                .get(k.as_str())
                .map(|(rows, _)| Arc::clone(rows))
                .unwrap_or_else(empty_cf_rows_arc),
            None => snapshot.all_rows,
        });
    }
    query_custom_formats_uncached_conn(conn, kind).map(Arc::new)
}

fn query_custom_formats_models_arc_conn(
    conn: &Connection,
    kind: MediaKind,
) -> Result<Arc<Vec<CustomFormat>>> {
    if let Some(snapshot) = get_or_load_cf_snapshot(conn)? {
        return Ok(snapshot
            .by_raw_kind
            .get(kind.as_str())
            .map(|(_, models)| Arc::clone(models))
            .unwrap_or_else(empty_cf_models_arc));
    }
    let rows = query_custom_formats_uncached_conn(conn, Some(kind))?;
    Ok(Arc::new(
        rows.into_iter()
            .map(|r| r.to_custom_format())
            .collect::<Vec<_>>(),
    ))
}

fn query_custom_formats_uncached_conn(
    conn: &Connection,
    kind: Option<MediaKind>,
) -> Result<Vec<CanonicalCustomFormatRow>> {
    let sql = if kind.is_some() {
        "SELECT id, name, kind, include_when_renaming, specs_json, updated_at, trash_id, default_score, managed_by, trash_scores_json
         FROM custom_formats WHERE kind = ?1 ORDER BY name ASC"
    } else {
        "SELECT id, name, kind, include_when_renaming, specs_json, updated_at, trash_id, default_score, managed_by, trash_scores_json
         FROM custom_formats ORDER BY kind ASC, name ASC"
    };
    let mut stmt = conn
        .prepare_cached(sql)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut out = Vec::new();
    if let Some(k) = kind {
        let rows = stmt
            .query_map(params![k.as_str()], map_custom_format_row)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
    } else {
        let rows = stmt
            .query_map([], map_custom_format_row)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
    }
    Ok(out)
}

pub async fn upsert_canonical_custom_format(
    db: &Database,
    row: &CanonicalCustomFormatRow,
) -> Result<()> {
    let r = row.clone();
    db.with_conn(move |conn| exec_upsert_custom_format(conn, &r))
        .await
}

pub async fn find_custom_format_by_trash_id(
    db: &Database,
    kind: MediaKind,
    trash_id: &str,
) -> Result<Option<CanonicalCustomFormatRow>> {
    let tid = trash_id.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT id, name, kind, include_when_renaming, specs_json, updated_at, trash_id, default_score, managed_by, trash_scores_json
             FROM custom_formats WHERE kind = ?1 AND trash_id = ?2",
            params![kind.as_str(), tid],
            map_custom_format_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

/// Atomically delete a Custom Format and scrub its `id`, `trash_id`, and `name` keys from
/// `format_scores` across all `quality_profiles` rows of the same `MediaKind`.
pub async fn delete_custom_format_tx(db: &Database, id: &str) -> Result<CustomFormatDeleteResult> {
    let id_owned = id.to_string();
    db.with_conn(move |conn| {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let row: CanonicalCustomFormatRow = tx
            .query_row(
                "SELECT id, name, kind, include_when_renaming, specs_json, updated_at, trash_id, default_score, managed_by, trash_scores_json
                 FROM custom_formats WHERE id = ?1",
                params![id_owned],
                map_custom_format_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .ok_or_else(|| MonarrError::NotFound(format!("custom format '{id_owned}' not found")))?;

        tx.execute("DELETE FROM custom_formats WHERE id = ?1", params![row.id])
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let mut keys = vec![row.id.clone(), row.name.clone()];
        if let Some(ref tid) = row.trash_id {
            keys.push(tid.clone());
            keys.push(format!("trash:{}:{tid}", row.kind.as_str()));
        }
        let scrubbed_profiles = scrub_custom_format_from_profiles(&tx, row.kind, &keys)?;

        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        invalidate_custom_formats_cache_conn(conn);

        Ok(CustomFormatDeleteResult {
            deleted_id: row.id,
            deleted_name: row.name,
            scrubbed_profiles,
        })
    })
    .await
}

pub async fn list_policy_sync_configs(
    db: &Database,
    kind: Option<MediaKind>,
) -> Result<Vec<PolicySyncConfigRow>> {
    db.with_conn(move |conn| {
        let sql = if kind.is_some() {
            "SELECT id, name, kind, enabled, source_repo, source_branch,
                    delete_old_custom_formats, replace_existing_custom_formats,
                    quality_definition_type, naming_preset_json, quality_profiles_json,
                    custom_formats_json, raw_yaml, updated_at
             FROM policy_sync_configs WHERE kind = ?1 ORDER BY name ASC"
        } else {
            "SELECT id, name, kind, enabled, source_repo, source_branch,
                    delete_old_custom_formats, replace_existing_custom_formats,
                    quality_definition_type, naming_preset_json, quality_profiles_json,
                    custom_formats_json, raw_yaml, updated_at
             FROM policy_sync_configs ORDER BY kind ASC, name ASC"
        };
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        if let Some(k) = kind {
            let rows = stmt
                .query_map(params![k.as_str()], map_policy_sync_config_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
        } else {
            let rows = stmt
                .query_map([], map_policy_sync_config_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
        }
        Ok(out)
    })
    .await
}

pub async fn get_policy_sync_config(
    db: &Database,
    id: &str,
) -> Result<Option<PolicySyncConfigRow>> {
    let id_owned = id.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT id, name, kind, enabled, source_repo, source_branch,
                    delete_old_custom_formats, replace_existing_custom_formats,
                    quality_definition_type, naming_preset_json, quality_profiles_json,
                    custom_formats_json, raw_yaml, updated_at
             FROM policy_sync_configs WHERE id = ?1",
            params![id_owned],
            map_policy_sync_config_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

fn write_config(conn: &Connection, r: &PolicySyncConfigRow) -> Result<()> {
    let naming_s = serde_json::to_string(&r.naming_preset_json)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let qp_s = serde_json::to_string(&r.quality_profiles_json)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let cf_s = serde_json::to_string(&r.custom_formats_json)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    conn.execute(
        "INSERT INTO policy_sync_configs (
                id, name, kind, enabled, source_repo, source_branch,
                delete_old_custom_formats, replace_existing_custom_formats,
                quality_definition_type, naming_preset_json, quality_profiles_json,
                custom_formats_json, raw_yaml, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               kind = excluded.kind,
               enabled = excluded.enabled,
               source_repo = excluded.source_repo,
               source_branch = excluded.source_branch,
               delete_old_custom_formats = excluded.delete_old_custom_formats,
               replace_existing_custom_formats = excluded.replace_existing_custom_formats,
               quality_definition_type = excluded.quality_definition_type,
               naming_preset_json = excluded.naming_preset_json,
               quality_profiles_json = excluded.quality_profiles_json,
               custom_formats_json = excluded.custom_formats_json,
               raw_yaml = excluded.raw_yaml,
               updated_at = excluded.updated_at",
        params![
            r.id,
            r.name,
            r.kind.as_str(),
            i64::from(r.enabled),
            r.source_repo,
            r.source_branch,
            i64::from(r.delete_old_custom_formats),
            i64::from(r.replace_existing_custom_formats),
            r.quality_definition_type,
            naming_s,
            qp_s,
            cf_s,
            Option::<String>::None,
            r.updated_at.to_rfc3339(),
        ],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

pub async fn upsert_policy_sync_config(db: &Database, row: &PolicySyncConfigRow) -> Result<()> {
    let r = row.clone();
    db.with_conn(move |conn| write_config(conn, &r)).await
}

#[path = "policy_revisions.rs"]
mod revisions;
pub use revisions::{
    apply_profile_bundle, apply_profile_bundle_extended, import_policy_configs, is_hex64,
    kind_policy_revision_snapshot, next_policy_review_id, policy_revision,
    policy_revision_for_kind, rollback_policy_revision, BundleExtendedApply, BundleFormat,
    BundleProfile, CanonicalPolicySnapshot, PolicyRevision, UnrepresentableField,
};

pub async fn delete_policy_sync_config(db: &Database, id: &str) -> Result<bool> {
    let id_owned = id.to_string();
    db.with_conn(move |conn| {
        let count = conn
            .execute(
                "DELETE FROM policy_sync_configs WHERE id = ?1",
                params![id_owned],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(count > 0)
    })
    .await
}

pub async fn get_canonical_policy_sync_state(
    db: &Database,
    bundle_id: &str,
) -> Result<Option<CanonicalPolicySyncStateRow>> {
    let id = bundle_id.to_string();
    db.with_conn(move |conn| {
        conn.query_row(
            "SELECT bundle_id, etag, upstream_sha, last_checked_at, last_applied_at, last_diff_json, tree_sha, file_shas_json
             FROM policy_sync_state WHERE bundle_id = ?1",
            params![id],
            map_policy_sync_state_row,
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

pub async fn list_canonical_policy_sync_states(
    db: &Database,
) -> Result<Vec<CanonicalPolicySyncStateRow>> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT bundle_id, etag, upstream_sha, last_checked_at, last_applied_at, last_diff_json, tree_sha, file_shas_json
                 FROM policy_sync_state ORDER BY bundle_id ASC",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], map_policy_sync_state_row)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
        Ok(out)
    })
    .await
}

pub async fn upsert_canonical_policy_sync_state(
    db: &Database,
    row: &CanonicalPolicySyncStateRow,
) -> Result<()> {
    let r = row.clone();
    db.with_conn(move |conn| exec_upsert_policy_sync_state(conn, &r))
        .await
}

struct ManagedOverwriteTarget<'a> {
    table: &'a str,
    id: &'a str,
    name: &'a str,
    kind: MediaKind,
    trash_id: Option<&'a str>,
    incoming_managed_by: &'a str,
    label: &'a str,
}

fn check_managed_overwrite_allowed(
    conn: &Connection,
    target: &ManagedOverwriteTarget<'_>,
) -> Result<()> {
    if target.incoming_managed_by == "user" {
        return Ok(());
    }
    let owner_by_id: Option<String> = conn
        .query_row(
            &format!(
                "SELECT managed_by FROM {} WHERE id = ?1 LIMIT 1",
                target.table
            ),
            params![target.id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    if owner_by_id.as_deref() == Some("user") {
        return Err(MonarrError::Policy(format!(
            "cannot overwrite user-owned {} '{}'",
            target.label, target.id
        )));
    }
    let owner_by_name: Option<String> = conn
        .query_row(
            &format!(
                "SELECT managed_by FROM {} WHERE kind = ?1 AND LOWER(name) = LOWER(?2) AND managed_by = 'user' LIMIT 1",
                target.table
            ),
            params![target.kind.as_str(), target.name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    if owner_by_name.as_deref() == Some("user") {
        return Err(MonarrError::Policy(format!(
            "cannot overwrite user-owned {} '{}'",
            target.label, target.name
        )));
    }
    if let Some(tid) = target.trash_id {
        let owner_by_tid: Option<String> = conn
            .query_row(
                &format!(
                    "SELECT managed_by FROM {} WHERE kind = ?1 AND trash_id = ?2 LIMIT 1",
                    target.table
                ),
                params![target.kind.as_str(), tid],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if owner_by_tid.as_deref() == Some("user") {
            return Err(MonarrError::Policy(format!(
                "cannot overwrite user-owned {} '{tid}'",
                target.label
            )));
        }
    }
    Ok(())
}

fn apply_policy_sync_conn(
    conn: &mut Connection,
    b: &PolicySyncApplyBatch,
) -> Result<PolicySyncApplyStats> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| MonarrError::Database(e.to_string()))?;

    if let Some(guard) = &b.guard {
        guard.check(&tx, &b.upsert_quality_profiles)?;
    }
    if let Some((expected_kind, ref expected_rev)) = b.expected_kind_revision {
        let current_rev = revisions::snapshot(&tx, expected_kind)?;
        if current_rev != *expected_rev {
            return Err(MonarrError::Policy("policy changed during sync".into()));
        }
    }
    if let Some((ref pin_scope, ref exp_review_id, ref exp_digest, ref exp_preview)) =
        b.expected_unapplied_pin
    {
        if !table_exists(&tx, "policy_sync_pins")? {
            return Err(MonarrError::Policy(
                "policy sync pins unavailable; re-run preview before applying".into(),
            ));
        }
        let pin = Database::get_policy_sync_pin_conn(&tx, pin_scope)?.ok_or_else(|| {
            MonarrError::Policy(
                "missing unapplied policy preview pin; re-run preview before applying".into(),
            )
        })?;
        if !pin["applied_revision"].is_null() {
            return Err(MonarrError::Policy(
                "policy preview already applied or stale; re-run preview before applying".into(),
            ));
        }
        let matches_pin = pin["content_digest"].as_str() == Some(exp_digest.as_str())
            && pin["local_preview_revision"].as_str() == Some(exp_preview.as_str())
            && pin["snapshot_json"]["review_id"].as_str() == Some(exp_review_id.as_str());
        if !matches_pin {
            return Err(MonarrError::Policy(
                "policy preview was replaced or stale; re-run preview before applying".into(),
            ));
        }
    }

    if let Some((ref scope_key, hist_kind, ref source, ref prior_digest, ref sup_rev)) =
        b.history_record
    {
        revisions::record_prior_revision_snapshot_conn(
            &tx,
            scope_key,
            hist_kind,
            source,
            prior_digest,
            sup_rev,
        )?;
    }

    let mut stats = PolicySyncApplyStats::default();

    for cf in &b.upsert_custom_formats {
        check_managed_overwrite_allowed(
            &tx,
            &ManagedOverwriteTarget {
                table: "custom_formats",
                id: &cf.id,
                name: &cf.name,
                kind: cf.kind,
                trash_id: cf.trash_id.as_deref(),
                incoming_managed_by: &cf.managed_by,
                label: "custom format",
            },
        )?;
        exec_upsert_custom_format(&tx, cf)?;
        stats.upserted_custom_formats += 1;
    }

    let mut keys_by_kind: HashMap<MediaKind, Vec<String>> = HashMap::new();
    for (prune_id, prune_kind) in &b.prune_custom_format_ids {
        let row: Option<CanonicalCustomFormatRow> = tx
            .query_row(
                "SELECT id, name, kind, include_when_renaming, specs_json, updated_at, trash_id, default_score, managed_by, trash_scores_json
                 FROM custom_formats WHERE id = ?1 AND managed_by = 'trash'",
                params![prune_id],
                map_custom_format_row,
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if let Some(cf) = row {
            tx.execute(
                "DELETE FROM custom_formats WHERE id = ?1 AND managed_by = 'trash'",
                params![cf.id],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            stats.pruned_custom_formats += 1;
            let entry = keys_by_kind.entry(*prune_kind).or_default();
            entry.push(cf.id);
            entry.push(cf.name);
            if let Some(tid) = cf.trash_id {
                entry.push(tid.clone());
                entry.push(format!("trash:{}:{tid}", prune_kind.as_str()));
            }
        }
    }

    for qp in &b.upsert_quality_profiles {
        check_managed_overwrite_allowed(
            &tx,
            &ManagedOverwriteTarget {
                table: "quality_profiles",
                id: &qp.id,
                name: &qp.name,
                kind: qp.kind,
                trash_id: qp.trash_id.as_deref(),
                incoming_managed_by: &qp.managed_by,
                label: "quality profile",
            },
        )?;
        exec_upsert_quality_profile(&tx, qp)?;
        stats.upserted_quality_profiles += 1;
    }

    for (kind, keys) in &keys_by_kind {
        stats.scrubbed_profiles += scrub_custom_format_from_profiles(&tx, *kind, keys)?;
    }

    for qd in &b.upsert_quality_definitions {
        tx.execute(
            "INSERT INTO quality_definitions (kind, quality_id, title, min_size, max_size, preferred_size, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(kind, quality_id) DO UPDATE SET
               title = excluded.title,
               min_size = excluded.min_size,
               max_size = excluded.max_size,
               preferred_size = excluded.preferred_size,
               updated_at = excluded.updated_at",
            params![
                qd.kind.as_str(),
                i64::from(qd.quality_id),
                qd.title,
                qd.min_size,
                qd.max_size,
                qd.preferred_size,
                qd.updated_at.to_rfc3339(),
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        stats.upserted_quality_definitions += 1;
    }

    if let Some((kind, ref cfg_val)) = b.upsert_naming_config {
        let cj =
            serde_json::to_string(cfg_val).map_err(|e| MonarrError::Database(e.to_string()))?;
        tx.execute(
            "INSERT INTO naming_configs (kind, config_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(kind) DO UPDATE SET
               config_json = excluded.config_json,
               updated_at = excluded.updated_at",
            params![kind.as_str(), cj, Utc::now().to_rfc3339()],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        stats.updated_naming_config = true;
    }

    for dp in &b.upsert_delay_profiles {
        Database::upsert_delay_profile_tx(&tx, dp)?;
    }
    for rp in &b.upsert_release_profiles {
        Database::upsert_release_profile_tx(&tx, rp)?;
    }
    if let Some((ref spec, ref bundle_json)) = b.upsert_policy_bundle {
        Database::upsert_policy_bundle_tx(&tx, spec, bundle_json)?;
    }
    for (k, v) in &b.upsert_kv_entries {
        Database::set_kv_tx(&tx, k, v)?;
    }
    if let Some(ref state) = b.upsert_sync_state {
        exec_upsert_policy_sync_state(&tx, state)?;
    }
    if let Some(ref pin) = b.upsert_pin {
        if table_exists(&tx, "policy_sync_pins")? {
            Database::upsert_policy_sync_pin_tx(&tx, pin)?;
        }
    }

    if let Some(guard) = &b.guard {
        guard.commit(&tx, &b.upsert_quality_profiles)?;
    }

    tx.commit()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    invalidate_custom_formats_cache_conn(conn);
    Ok(stats)
}

/// Apply an entire TRaSH / Recyclarr sync batch atomically inside a single SQLite transaction.
pub async fn apply_policy_sync_tx(
    db: &Database,
    batch: &PolicySyncApplyBatch,
) -> Result<PolicySyncApplyStats> {
    let b = batch.clone();
    db.with_conn(move |conn| apply_policy_sync_conn(conn, &b))
        .await
}

const SCORING_REPAIR_KV_KEY: &str = "migration:0019:scoring_repaired_v1";

/// One-time idempotent startup repair pass normalizing legacy/UI-created `quality_profiles.profile_json`
/// and `custom_formats.specs_json` rows and pruning obsolete `kv_settings["policy_profile:*"]` mirrors.
pub async fn repair_canonical_scoring_rows(db: &Database) -> Result<ScoringRepairReport> {
    db.with_conn(|conn| {
        let already: Option<String> = conn
            .query_row(
                "SELECT value_json FROM kv_settings WHERE key = ?1",
                params![SCORING_REPAIR_KV_KEY],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if already.is_some() {
            return Ok(ScoringRepairReport {
                skipped: true,
                ..Default::default()
            });
        }

        let tx = conn
            .unchecked_transaction()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let mut report = ScoringRepairReport::default();

        // 1. Repair quality_profiles rows whose profile_json is not strict canonical ArrQualityProfile.
        let qp_raw: Vec<(String, String, String, String)> = {
            let mut stmt = tx
                .prepare("SELECT id, name, kind, profile_json FROM quality_profiles")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut acc = Vec::new();
            for r in rows {
                acc.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            acc
        };
        for (id, name, kind_s, profile_s) in qp_raw {
            let kind = MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie);
            let parsed_val: Value = serde_json::from_str(&profile_s).unwrap_or_else(|_| json!({}));
            let is_strict = serde_json::from_value::<ArrQualityProfile>(parsed_val.clone())
                .is_ok_and(|qp| !qp.items.is_empty());
            if !is_strict {
                let normalized =
                    ArrQualityProfile::from_canonical_or_legacy_json(&parsed_val, &id, &name, kind)
                        .unwrap_or_else(|_| ArrQualityProfile::preset(&name, kind));
                let pj = serde_json::to_string(&normalized)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "UPDATE quality_profiles SET profile_json = ?1, updated_at = ?2 WHERE id = ?3",
                    params![pj, Utc::now().to_rfc3339(), id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                report.repaired_profiles += 1;
            }
        }

        // 2. Repair custom_formats rows whose specs_json is not canonical Vec<CustomFormatSpecification>.
        let cf_raw: Vec<(String, String, String)> = {
            let mut stmt = tx
                .prepare("SELECT id, kind, specs_json FROM custom_formats")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut acc = Vec::new();
            for r in rows {
                acc.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            acc
        };
        for (id, kind_s, specs_s) in cf_raw {
            let kind = MediaKind::parse(&kind_s).unwrap_or(MediaKind::Movie);
            let parsed_val: Value = serde_json::from_str(&specs_s).unwrap_or_else(|_| json!([]));
            let is_strict =
                serde_json::from_value::<Vec<CustomFormatSpecification>>(parsed_val.clone()).is_ok();
            if !is_strict {
                if let Ok(specs) =
                    CustomFormat::parse_specifications_canonical_or_arr(&parsed_val, kind)
                {
                    let sj = serde_json::to_string(&specs)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "UPDATE custom_formats SET specs_json = ?1, updated_at = ?2 WHERE id = ?3",
                        params![sj, Utc::now().to_rfc3339(), id],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    report.repaired_custom_formats += 1;
                }
            }
        }

        // 3. Remove redundant kv_settings["policy_profile:*"] rows when quality_profiles holds them.
        let kv_keys: Vec<String> = {
            let mut stmt = tx
                .prepare("SELECT key FROM kv_settings WHERE key LIKE 'policy_profile:%'")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut acc = Vec::new();
            for r in rows {
                acc.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            acc
        };
        for k in kv_keys {
            if let Some(pname) = k.strip_prefix("policy_profile:") {
                let exists: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM quality_profiles WHERE LOWER(name) = LOWER(?1)",
                        params![pname],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if exists > 0 {
                    tx.execute("DELETE FROM kv_settings WHERE key = ?1", params![k])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    report.pruned_legacy_kv += 1;
                }
            }
        }

        let marker = json!({
            "repaired_profiles": report.repaired_profiles,
            "repaired_custom_formats": report.repaired_custom_formats,
            "pruned_legacy_kv": report.pruned_legacy_kv,
            "repaired_at": Utc::now().to_rfc3339(),
        });
        tx.execute(
            "INSERT INTO kv_settings (key, value_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![SCORING_REPAIR_KV_KEY, marker.to_string(), Utc::now().to_rfc3339()],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        invalidate_custom_formats_cache_conn(conn);
        Ok(report)
    })
    .await
}

struct CanonicalScoringPolicy {
    profile: ArrQualityProfile,
    custom_formats: Arc<Vec<CustomFormat>>,
    delay_profile: DelayProfile,
    release_profiles: Vec<ReleaseProfile>,
}

fn native_catalog_quality_profile(kind: MediaKind, name: &str) -> ArrQualityProfile {
    ArrQualityProfile {
        id: format!("native:{}:{name}", kind.as_str()),
        name: name.to_string(),
        kind,
        upgrade_allowed: true,
        cutoff_id: 0,
        items: Vec::new(),
        min_format_score: 0,
        cutoff_format_score: 0,
        min_upgrade_format_score: 1,
        format_scores: BTreeMap::new(),
        language: None,
        source_app: None,
        quality_definitions: Vec::new(),
    }
}

fn default_catalog_quality_profile(kind: MediaKind) -> ArrQualityProfile {
    native_catalog_quality_profile(kind, "default")
}

fn resolve_builtin_catalog_quality_profile(
    kind: MediaKind,
    profile_ident: &str,
) -> Option<ArrQualityProfile> {
    if !CatalogCoverage::supports(kind) {
        return None;
    }
    let ident = profile_ident.trim();
    if ident.is_empty() || ident.eq_ignore_ascii_case("default") {
        return Some(default_catalog_quality_profile(kind));
    }
    if kind == MediaKind::Music {
        if ident.eq_ignore_ascii_case("lossless-flac") {
            return Some(native_catalog_quality_profile(kind, "lossless-flac"));
        }
        if ident.eq_ignore_ascii_case("lossless") {
            return Some(native_catalog_quality_profile(kind, "lossless"));
        }
    }
    if kind == MediaKind::Audiobook {
        if ident.eq_ignore_ascii_case("audiobook-mp3") {
            return Some(native_catalog_quality_profile(kind, "audiobook-mp3"));
        }
        if ident.eq_ignore_ascii_case("audiobook-m4b") {
            return Some(native_catalog_quality_profile(kind, "audiobook-m4b"));
        }
    }
    None
}

#[cfg(test)]
fn load_canonical_scoring_policy_conn(
    conn: &Connection,
    kind: MediaKind,
    profile_ident: &str,
    fail_closed_unknown: bool,
) -> Result<CanonicalScoringPolicy> {
    load_canonical_scoring_policy_for_tags_conn(conn, kind, profile_ident, &[], fail_closed_unknown)
}

fn load_canonical_scoring_policy_for_tags_conn(
    conn: &Connection,
    kind: MediaKind,
    profile_ident: &str,
    item_tags: &[String],
    fail_closed_unknown: bool,
) -> Result<CanonicalScoringPolicy> {
    let profiles = query_quality_profiles_conn(conn, Some(kind))?;
    let mut profile = match resolve_profile_in_slice(conn, &profiles, kind, profile_ident)? {
        Some(row) => row.profile.clone(),
        None if !fail_closed_unknown => ArrQualityProfile::preset(profile_ident, kind),
        None => match resolve_builtin_catalog_quality_profile(kind, profile_ident) {
            Some(native) => native,
            None if profile_ident.trim().is_empty()
                || profile_ident.trim().eq_ignore_ascii_case("default") =>
            {
                ArrQualityProfile::preset("default", kind)
            }
            None => {
                return Err(MonarrError::Policy(format!(
                    "unknown quality profile '{}' for {}",
                    profile_ident,
                    kind.as_str()
                )));
            }
        },
    };

    let mut qd_stmt = conn
        .prepare_cached(
            "SELECT quality_id, title, min_size, max_size, preferred_size
             FROM quality_definitions WHERE kind = ?1 ORDER BY quality_id ASC",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let qd_rows = qd_stmt
        .query_map(params![kind.as_str()], |r| {
            let qid = r.get::<_, i64>(0)?.max(0) as u32;
            let title: String = r.get(1)?;
            let min_s: f64 = r.get(2)?;
            let max_s: f64 = r.get(3)?;
            let pref_s: f64 = r.get(4)?;
            let q = if kind == MediaKind::Movie {
                ArrQuality::from_radarr_id(qid)
            } else {
                ArrQuality::from_sonarr_id(qid)
            };
            Ok(QualityDefinition {
                quality: q,
                title,
                weight: qid,
                min_size: Some(min_s),
                max_size: if max_s > 0.0 { Some(max_s) } else { None },
                preferred_size: Some(pref_s),
                group_name: None,
            })
        })
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut defs = Vec::new();
    for d in qd_rows {
        defs.push(d.map_err(|e| MonarrError::Database(e.to_string()))?);
    }
    if !defs.is_empty() {
        profile.apply_quality_definitions(&defs);
    }

    let custom_formats = query_custom_formats_models_arc_conn(conn, kind)?;

    let all_delay_profiles = load_delay_profiles_conn(conn, kind, fail_closed_unknown)?;
    let delay_profile = DelayProfile::best_for_tags(&all_delay_profiles, item_tags).clone();
    let release_profiles = load_release_profiles_conn(conn, kind, fail_closed_unknown)?;

    Ok(CanonicalScoringPolicy {
        profile,
        custom_formats,
        delay_profile,
        release_profiles,
    })
}

/// Labels by the numeric tag id Sonarr/Radarr clients use for this media kind.
fn tag_labels_by_compat_id_conn(
    conn: &Connection,
    kind: MediaKind,
) -> Result<HashMap<u64, String>> {
    if !table_exists(conn, "tags")? {
        return Ok(HashMap::new());
    }
    let (prefix, other_prefix) = if kind == MediaKind::Movie {
        ("radarr:", "sonarr:")
    } else {
        ("sonarr:", "radarr:")
    };
    let mut stmt = conn
        .prepare_cached("SELECT id, label FROM tags")
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut labels = HashMap::new();
    for row in rows {
        let (id, label) = row.map_err(|e| MonarrError::Database(e.to_string()))?;
        if id.starts_with(other_prefix) {
            continue;
        }
        let compat_id = id
            .strip_prefix(prefix)
            .and_then(|s| s.parse::<u64>().ok())
            // Same id as the tag listing gives (`tag_compat_id` in monarr-media).
            .unwrap_or_else(|| fnv1a_64(&id) % 1_000_000_000 + 100);
        labels.insert(compat_id, label);
    }
    Ok(labels)
}

/// Columns of a stored delay or release profile. `rank` is `order_index` or `enabled`.
struct StoredProfile {
    id: String,
    name: Option<String>,
    rank: i64,
    json: String,
}

/// Parses each stored profile with `parse`. One that cannot be read is an error when `fail_closed`,
/// and is logged and left out otherwise.
fn load_stored_profiles_conn<T>(
    conn: &Connection,
    kind: MediaKind,
    fail_closed: bool,
    what: &str,
    sql: &str,
    rank_column: &str,
    parse: impl Fn(&Value, &StoredProfile, &HashMap<u64, String>) -> std::result::Result<T, String>,
) -> Result<Vec<T>> {
    let mut stmt = conn
        .prepare_cached(sql)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let rows = stmt
        .query_map(params![kind.as_str()], |r| {
            Ok(StoredProfile {
                id: r.get("id")?,
                name: r.get("name").ok(),
                rank: r.get(rank_column)?,
                json: r.get("profile_json")?,
            })
        })
        .map_err(|e| MonarrError::Database(e.to_string()))?
        .collect::<monarr_db::rusqlite::Result<Vec<_>>>()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let labels = tag_labels_by_compat_id_conn(conn, kind)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let parsed = serde_json::from_str::<Value>(&row.json)
            .map_err(|e| e.to_string())
            .and_then(|json| parse(&json, row, &labels));
        match parsed {
            Ok(profile) => out.push(profile),
            Err(e) if fail_closed => {
                return Err(MonarrError::Policy(format!(
                    "invalid {what} JSON for {}: {e}",
                    kind.as_str()
                )));
            }
            Err(e) => {
                // This runs for every candidate, so report each broken row once.
                static REPORTED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
                let first = REPORTED
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(format!("{what}:{}:{e}", row.id));
                if first {
                    tracing::warn!(id = %row.id, kind = kind.as_str(), error = %e, "stored {what} cannot be read and is not applied");
                }
            }
        }
    }
    Ok(out)
}

fn stored_name<'a>(row: &'a StoredProfile, json: &'a Value, fallback: &'a str) -> &'a str {
    row.name
        .as_deref()
        .or_else(|| json.get("name").and_then(Value::as_str))
        .unwrap_or(fallback)
}

/// Delay profiles of one media kind in the order the engine tries them.
pub fn load_delay_profiles_conn(
    conn: &Connection,
    kind: MediaKind,
    fail_closed: bool,
) -> Result<Vec<DelayProfile>> {
    load_stored_profiles_conn(
        conn,
        kind,
        fail_closed,
        "delay profile",
        "SELECT * FROM delay_profiles WHERE kind = ?1 ORDER BY order_index ASC",
        "order_index",
        |json, row, labels| {
            DelayProfile::from_row_json(
                json,
                &row.id,
                stored_name(row, json, "Delay Profile"),
                kind,
                i32::try_from(row.rank).unwrap_or(i32::MAX),
                labels,
            )
        },
    )
}

/// Enabled release profiles of one media kind.
pub fn load_release_profiles_conn(
    conn: &Connection,
    kind: MediaKind,
    fail_closed: bool,
) -> Result<Vec<ReleaseProfile>> {
    load_stored_profiles_conn(
        conn,
        kind,
        fail_closed,
        "release profile",
        "SELECT * FROM release_profiles WHERE kind = ?1 AND enabled = 1",
        "enabled",
        |json, row, labels| {
            ReleaseProfile::from_row_json(
                json,
                &row.id,
                stored_name(row, json, "Release Profile"),
                kind,
                true,
                labels,
            )
        },
    )
}

fn held_unbound_catalog_decision(
    kind: MediaKind,
    release_title: &str,
) -> (DownloadDecision, ScoreExplanation) {
    let decision = DownloadDecision {
        policy_revision: None,
        release_title: release_title.to_string(),
        approved: false,
        temporarily_rejected: true,
        quality: QualityModel::default(),
        custom_format_score: 0,
        matched_custom_formats: Vec::new(),
        indexer_flags: 0,
        rejections: vec![DownloadRejection::temporary(
            DownloadRejectionReason::Availability,
            format!(
                "Catalog target missing for unbound {} evaluation",
                kind.as_str()
            ),
        )],
    };
    let explanation = score_explanation_from_decision(&decision, release_title);
    (decision, explanation)
}

fn is_candidate_blocklisted_conn(
    conn: &Connection,
    catalog_item_id: &str,
    candidate: &ReleaseCandidate,
) -> Result<bool> {
    if let Some(hash) = candidate
        .info_hash
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM blocklist_entries
                 WHERE LOWER(info_hash) = LOWER(?1)
                   AND (catalog_item_id IS NULL OR catalog_item_id = ?2)
                 LIMIT 1",
                params![hash, catalog_item_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if found.is_some() {
            return Ok(true);
        }
    }

    let found_title: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM blocklist_entries
             WHERE (catalog_item_id IS NULL OR catalog_item_id = ?1)
               AND LOWER(source_title) = LOWER(?2)
               AND (indexer IS NULL OR indexer = '' OR LOWER(indexer) = LOWER(?3) OR LOWER(indexer) = LOWER(?4))
             LIMIT 1",
            params![
                catalog_item_id,
                candidate.title.trim(),
                candidate.indexer_id.trim(),
                candidate.indexer_name.trim(),
            ],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(found_title.is_some())
}

fn load_indexer_eval_hints_conn(
    conn: &Connection,
    indexer_id: &str,
    protocol: &str,
) -> Result<(i32, u32)> {
    let default_min_seeders = if protocol.eq_ignore_ascii_case("torrent") {
        1
    } else {
        0
    };
    if indexer_id.trim().is_empty() {
        return Ok((25, default_min_seeders));
    }
    let row: Option<(i32, String)> = conn
        .query_row(
            "SELECT priority, extra_json FROM native_indexers WHERE id = ?1 LIMIT 1",
            params![indexer_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let Some((priority, extra_s)) = row else {
        return Ok((25, default_min_seeders));
    };
    let min_seeders = serde_json::from_str::<Value>(&extra_s)
        .ok()
        .and_then(|v| v.get("min_seeders").and_then(Value::as_u64))
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(default_min_seeders);
    Ok((priority, min_seeders))
}

fn known_catalog_format_score(kind: MediaKind, format: &str) -> Option<i32> {
    let f = format.trim().to_ascii_lowercase();
    if f.is_empty() || f == "unknown" {
        return None;
    }
    match kind {
        MediaKind::Music => {
            if (f.contains("flac")
                && (f.contains("24") || f.contains("hi-res") || f.contains("hires")))
                || f.contains("dsd")
                || f.contains("dsf")
            {
                Some(1200)
            } else if f.contains("flac")
                || f.contains("alac")
                || f.contains("wav")
                || f.contains("aiff")
                || f.contains("ape")
                || f.contains("lossless")
            {
                Some(1000)
            } else if f.contains("320")
                || f.contains("v0")
                || f.contains("opus")
                || f.contains("aac")
            {
                Some(400)
            } else if f.contains("mp3")
                || f.contains("ogg")
                || f.contains("m4a")
                || f.contains("wma")
            {
                Some(300)
            } else {
                None
            }
        }
        MediaKind::Audiobook => {
            if f.contains("m4b") {
                Some(1000)
            } else if f.contains("flac") || f.contains("alac") || f.contains("lossless") {
                Some(900)
            } else if f.contains("m4a") || f.contains("opus") || f.contains("aac") {
                Some(600)
            } else if f.contains("mp3") || f.contains("ogg") {
                Some(500)
            } else {
                None
            }
        }
        MediaKind::Book => {
            if f.contains("epub") {
                Some(1000)
            } else if f.contains("azw3") || f.contains("mobi") {
                Some(700)
            } else if f.contains("pdf") {
                Some(500)
            } else if f.contains("djvu") || f.contains("fb2") {
                Some(400)
            } else {
                None
            }
        }
        MediaKind::Comic | MediaKind::Manga => {
            if f.contains("cbz") {
                Some(1000)
            } else if f.contains("cbr") {
                Some(800)
            } else if f.contains("pdf") {
                Some(500)
            } else if f.contains("epub") {
                Some(400)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn catalog_format_base_score(kind: MediaKind, format: &str) -> i32 {
    let f = format.trim();
    if f.is_empty() || f.eq_ignore_ascii_case("unknown") {
        return 0;
    }
    known_catalog_format_score(kind, f).unwrap_or_else(|| {
        if CatalogCoverage::supports(kind) {
            100
        } else {
            0
        }
    })
}

fn is_unset_catalog_quality_label(label: &str) -> bool {
    let trimmed = label.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("unknown")
        || trimmed.eq_ignore_ascii_case("unknown-unknown")
}

fn existing_catalog_format_score(
    kind: MediaKind,
    file: &MediaFileEntry,
    detail: &MediaFileDetailsRow,
) -> Option<i32> {
    let label = file.quality_label.trim();
    if !is_unset_catalog_quality_label(label) {
        return known_catalog_format_score(kind, label);
    }

    let json_label = detail
        .quality_json
        .as_str()
        .or_else(|| detail.quality_json.get("format").and_then(Value::as_str))
        .or_else(|| detail.quality_json.get("quality").and_then(Value::as_str))
        .or_else(|| {
            detail
                .quality_json
                .get("quality")
                .and_then(|q| q.get("name"))
                .and_then(Value::as_str)
        })
        .or_else(|| detail.quality_json.get("name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !is_unset_catalog_quality_label(s));
    if let Some(q) = json_label {
        return known_catalog_format_score(kind, q);
    }

    if let Some(ext) = file.path.extension().and_then(|s| s.to_str()) {
        if let Some(score) = known_catalog_format_score(kind, ext) {
            return Some(score);
        }
    }

    detail
        .original_file_path
        .as_deref()
        .and_then(|p| std::path::Path::new(p).extension())
        .and_then(|s| s.to_str())
        .and_then(|ext| known_catalog_format_score(kind, ext))
}

fn evaluate_existing_catalog_file_upgrade(
    kind: MediaKind,
    profile: &ArrQualityProfile,
    existing_file: &MediaFileEntry,
    detail: &MediaFileDetailsRow,
    candidate_format: &str,
    candidate_cf_score: i32,
) -> Option<DownloadRejection> {
    if !profile.upgrade_allowed {
        return Some(DownloadRejection::permanent(
            DownloadRejectionReason::UpgradesNotAllowed,
            format!("Profile '{}' does not allow upgrades", profile.name),
        ));
    }

    let Some(cand_fmt_score) = known_catalog_format_score(kind, candidate_format) else {
        return Some(DownloadRejection::temporary(
            DownloadRejectionReason::Availability,
            "Candidate catalog format cannot be compared for upgrade",
        ));
    };

    let Some(existing_fmt_score) = existing_catalog_format_score(kind, existing_file, detail)
    else {
        return Some(DownloadRejection::temporary(
            DownloadRejectionReason::Availability,
            "Existing catalog file format is unknown; holding potential upgrade",
        ));
    };

    if cand_fmt_score < existing_fmt_score {
        return Some(DownloadRejection::permanent(
            DownloadRejectionReason::BetterQualityExists,
            format!(
                "Existing catalog format score ({existing_fmt_score}) beats candidate ({cand_fmt_score})"
            ),
        ));
    }
    if cand_fmt_score > existing_fmt_score {
        return None;
    }

    // `existing_file.score` persists `base_quality_score + custom_format_score`,
    // so subtract `existing_fmt_score` unconditionally to recover negative CF scores too.
    // Unscored legacy/sentinel rows (`score == 0` with empty or `Unknown-Unknown` label) default to 0.
    let label_trim = existing_file.quality_label.trim();
    let existing_cf_score = if existing_file.score == 0
        && (label_trim.is_empty() || label_trim.eq_ignore_ascii_case("Unknown-Unknown"))
    {
        0
    } else {
        existing_file.score.saturating_sub(existing_fmt_score)
    };
    if candidate_cf_score <= existing_cf_score {
        return Some(DownloadRejection::permanent(
            DownloadRejectionReason::CustomFormatScoreNotImproved,
            format!(
                "Candidate Custom Format score ({candidate_cf_score}) does not improve on existing ({existing_cf_score})"
            ),
        ));
    }
    if existing_cf_score >= profile.cutoff_format_score {
        return Some(DownloadRejection::permanent(
            DownloadRejectionReason::CustomFormatCutoffMet,
            format!(
                "Existing Custom Format score ({existing_cf_score}) already meets cutoff ({})",
                profile.cutoff_format_score
            ),
        ));
    }
    let gain = i64::from(candidate_cf_score) - i64::from(existing_cf_score);
    if gain < i64::from(profile.min_upgrade_format_score) {
        return Some(DownloadRejection::permanent(
            DownloadRejectionReason::MinCustomFormatUpgradeNotMet,
            format!(
                "Custom Format gain ({gain}) below min_upgrade_format_score ({})",
                profile.min_upgrade_format_score
            ),
        ));
    }
    None
}

fn check_catalog_existing_disk_coverage(
    kind: MediaKind,
    profile: &ArrQualityProfile,
    target_ids: &[String],
    active_files: &[MediaFileEntry],
    existing_details: &[MediaFileDetailsRow],
    candidate_format: &str,
    candidate_cf_score: i32,
) -> Vec<DownloadRejection> {
    let target_set: HashSet<&str> = target_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if target_set.is_empty() || active_files.is_empty() {
        return Vec::new();
    }

    let active_by_id: HashMap<&str, &MediaFileEntry> =
        active_files.iter().map(|f| (f.id.as_str(), f)).collect();
    let mut rejections = Vec::new();

    for detail in existing_details {
        let Some(existing_file) = active_by_id.get(detail.media_file_id.as_str()).copied() else {
            continue;
        };
        let detail_set: HashSet<&str> = detail
            .node_ids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if detail_set.is_empty() || detail_set.is_disjoint(&target_set) {
            continue;
        }
        if detail_set != target_set {
            let allow_music_singleton_upgrade = kind == MediaKind::Music
                && detail_set.len() == 1
                && detail_set.is_subset(&target_set);
            if !allow_music_singleton_upgrade {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::AlreadyImported,
                    "Cannot partially overwrite existing multi-occurrence file",
                ));
                continue;
            }
        }
        if let Some(rej) = evaluate_existing_catalog_file_upgrade(
            kind,
            profile,
            existing_file,
            detail,
            candidate_format,
            candidate_cf_score,
        ) {
            rejections.push(rej);
        }
    }

    rejections
}

fn push_catalog_rejection(decision: &mut DownloadDecision, rejection: DownloadRejection) {
    decision.rejections.push(rejection);
    decision.approved = false;
    decision.temporarily_rejected = decision
        .rejections
        .iter()
        .all(|r| r.rejection_type == RejectionType::Temporary);
}

/// Evaluate a catalog release candidate bound to specific `CatalogNode` targets and IDs.
pub async fn evaluate_catalog_candidate(
    db: &Database,
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
    candidate: &ReleaseCandidate,
) -> Result<(DownloadDecision, ScoreExplanation)> {
    evaluate_catalog_candidate_with_invocation(db, item, nodes, ids, candidate, true).await
}

/// Evaluate a catalog release candidate bound to specific `CatalogNode` targets and IDs,
/// preserving whether the search was user-invoked or automated.
pub async fn evaluate_catalog_candidate_with_invocation(
    db: &Database,
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
    candidate: &ReleaseCandidate,
    user_invoked_search: bool,
) -> Result<(DownloadDecision, ScoreExplanation)> {
    let assessment = crate::catalog::assess_with_invocation_and_extra(
        item,
        nodes,
        ids,
        &candidate.title,
        user_invoked_search,
        &candidate.extra,
    )?;
    let kind = item.kind;
    let profile_ident = item.quality_profile.clone();
    let item_id = item.id.clone();
    let node_ids_owned = ids.to_vec();
    let candidate_owned = candidate.clone();

    let (policy, item_tags, blocklisted, indexer_priority, mut min_seeders, pending_overlap) = db
        .with_conn(move |conn| {
            let item_tags = load_item_tags_conn(conn, &item_id)?;
            let policy = load_canonical_scoring_policy_for_tags_conn(
                conn,
                kind,
                &profile_ident,
                &item_tags,
                true,
            )?;
            let blocklisted = is_candidate_blocklisted_conn(conn, &item_id, &candidate_owned)?;
            let (indexer_priority, min_seeders) = load_indexer_eval_hints_conn(
                conn,
                &candidate_owned.indexer_id,
                &candidate_owned.protocol,
            )?;
            let pending_overlap =
                CatalogCoverage::pending_overlap(conn, &item_id, &node_ids_owned)?;
            Ok((
                policy,
                item_tags,
                blocklisted,
                indexer_priority,
                min_seeders,
                pending_overlap,
            ))
        })
        .await?;

    let active_files = db.list_media_files(Some(item.id.clone())).await?;
    let existing_details = if active_files.is_empty() {
        Vec::new()
    } else {
        db.list_media_file_details_for_item(&item.id).await?
    };

    if let Some(override_min) = item
        .metadata_json
        .get("min_seeders")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
    {
        min_seeders = override_min;
    }

    let age_minutes = candidate
        .published_at
        .map(|p| ((Utc::now() - p).num_seconds().max(0) as f64) / 60.0)
        .unwrap_or(9999.0);
    let mut indexer_flags = IndexerFlags::default();
    if candidate.is_freeleech {
        indexer_flags = indexer_flags.with_flag(IndexerFlags::G_FREELEECH);
    }

    let mut decision = evaluate_download_decision(&DecisionEvaluationInput {
        release_title: candidate.title.clone(),
        protocol: candidate.protocol.clone(),
        size_bytes: candidate.size_bytes,
        seeders: candidate.seeders,
        peers: candidate.leechers,
        min_seeders,
        age_minutes,
        indexer_id: candidate.indexer_id.clone(),
        indexer_priority,
        indexer_flags,
        blocklisted,
        user_invoked_search,
        proper_preference: ProperDownloadTypes::PreferAndUpgrade,
        rules: crate::DecisionRules::new(
            &policy.profile,
            &policy.custom_formats,
            &policy.delay_profile,
            &policy.release_profiles,
        ),
        item_tags: &item_tags,
        existing_disk: Vec::new(),
        existing_queue: Vec::new(),
        domain: DomainDecisionContext::Catalog {
            kind: item.kind,
            target_revision: &assessment.target_revision,
            format: &assessment.format,
            format_allowed: assessment.format_allowed,
            title_matched: assessment.title_matched,
            original_language: assessment.language,
        },
    });

    let known_protocol = matches!(
        candidate.protocol.trim().to_ascii_lowercase().as_str(),
        "torrent" | "usenet" | "nzb"
    );
    if !known_protocol {
        push_catalog_rejection(
            &mut decision,
            DownloadRejection::permanent(
                DownloadRejectionReason::ProtocolDisabled,
                format!("Unknown protocol '{}'", candidate.protocol),
            ),
        );
    }

    if pending_overlap {
        push_catalog_rejection(
            &mut decision,
            DownloadRejection::permanent(
                DownloadRejectionReason::AlreadyInQueue,
                "Conflicting catalog occurrence is already pending in queue or transfer",
            ),
        );
    }

    for rej in check_catalog_existing_disk_coverage(
        item.kind,
        &policy.profile,
        ids,
        &active_files,
        &existing_details,
        &assessment.format,
        decision.custom_format_score,
    ) {
        push_catalog_rejection(&mut decision, rej);
    }

    let mut explanation =
        score_explanation_from_decision_with_profile(&decision, &policy.profile, &candidate.title);
    let base_quality_score = catalog_format_base_score(item.kind, &assessment.format);
    explanation.parsed.quality_label = assessment.format.clone();
    explanation.base_quality_score = base_quality_score;
    explanation.total_score = base_quality_score + decision.custom_format_score;
    explanation.meets_cutoff = decision.approved
        && !UpgradableSpecification::custom_format_cutoff_not_met(
            &policy.profile,
            decision.custom_format_score,
        );

    Ok((decision, explanation))
}

/// Canonical release candidate evaluation bridging `quality_profiles`, `custom_formats`,
/// `quality_definitions`, `delay_profiles`, `release_profiles` -> `(DownloadDecision, ScoreExplanation)`.
pub async fn evaluate_candidate_canonical(
    db: &Database,
    item: &CatalogItem,
    release_title: &str,
    size_bytes: u64,
) -> Result<(DownloadDecision, ScoreExplanation)> {
    let kind = item.kind;
    if CatalogCoverage::supports(kind) {
        return Ok(held_unbound_catalog_decision(kind, release_title));
    }

    let item_id_owned = item.id.clone();
    let qp_ident = item.quality_profile.clone();
    let (
        CanonicalScoringPolicy {
            mut profile,
            custom_formats,
            delay_profile,
            release_profiles,
        },
        item_tags,
    ) = db
        .with_conn(move |conn| {
            let item_tags = load_item_tags_conn(conn, &item_id_owned)?;
            let policy = load_canonical_scoring_policy_for_tags_conn(
                conn, kind, &qp_ident, &item_tags, false,
            )?;
            Ok((policy, item_tags))
        })
        .await?;
    let original_language = item
        .metadata_json
        .get("original_language")
        .and_then(Value::as_str)
        .map(Language::from_name);
    let runtime_mins = item
        .metadata_json
        .get("runtime_mins")
        .or_else(|| item.metadata_json.get("runtime"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;

    let decision = if kind == MediaKind::Movie {
        let parsed = parse_movie_title(release_title);
        evaluate_download_decision(&DecisionEvaluationInput {
            release_title: release_title.to_string(),
            protocol: "torrent".to_string(),
            size_bytes,
            seeders: None,
            peers: None,
            min_seeders: 0,
            age_minutes: 9999.0,
            indexer_id: String::new(),
            indexer_priority: 25,
            indexer_flags: IndexerFlags::default(),
            blocklisted: false,
            user_invoked_search: true,
            proper_preference: ProperDownloadTypes::PreferAndUpgrade,
            rules: crate::DecisionRules::new(
                &profile,
                &custom_formats,
                &delay_profile,
                &release_profiles,
            ),
            item_tags: &item_tags,
            existing_disk: Vec::new(),
            existing_queue: Vec::new(),
            domain: DomainDecisionContext::Movie {
                parsed: &parsed,
                runtime_mins,
                movie_is_available: true,
                availability_label: "released",
                allow_hardcoded_subs: true,
                whitelisted_hardcoded_subs: Vec::new(),
                original_language,
            },
        })
    } else {
        let parsed = parse_episode_title(release_title);
        let ep_runtimes = if runtime_mins > 0 {
            vec![runtime_mins]
        } else {
            Vec::new()
        };
        evaluate_download_decision(&DecisionEvaluationInput {
            release_title: release_title.to_string(),
            protocol: "torrent".to_string(),
            size_bytes,
            seeders: None,
            peers: None,
            min_seeders: 0,
            age_minutes: 9999.0,
            indexer_id: String::new(),
            indexer_priority: 25,
            indexer_flags: IndexerFlags::default(),
            blocklisted: false,
            user_invoked_search: true,
            proper_preference: ProperDownloadTypes::PreferAndUpgrade,
            rules: crate::DecisionRules::new(
                &profile,
                &custom_formats,
                &delay_profile,
                &release_profiles,
            ),
            item_tags: &item_tags,
            existing_disk: Vec::new(),
            existing_queue: Vec::new(),
            domain: DomainDecisionContext::Tv {
                parsed: &parsed,
                is_anime: item
                    .metadata_json
                    .get("series_type")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("anime")),
                episode_runtimes_mins: ep_runtimes,
                episode_air_dates: Vec::new(),
                allow_multi_season: true,
                allow_split_episode: false,
                season_pack_only: false,
                original_language,
            },
        })
    };

    // Ensure profile has defaults if no definitions were applied
    if profile.quality_definitions.is_empty() {
        profile.quality_definitions = match kind {
            MediaKind::Movie => QualityDefinition::default_radarr_definitions(),
            _ => QualityDefinition::default_sonarr_definitions(),
        };
    }

    let explanation =
        score_explanation_from_decision_with_profile(&decision, &profile, release_title);
    Ok((decision, explanation))
}

/// Parse TRaSH Guides `docs/json/{radarr,sonarr}/quality-size/*.json` (MB/min sliders).
/// Maps `null`/unlimited `max` to `None` in `QualityDefinition` (persisted as `0.0` in SQLite)
/// and applies optional Recyclarr `preferred_ratio` formula: `min + (max - min) * ratio`.
pub fn parse_trash_quality_sizes_json(
    val: &Value,
    kind: MediaKind,
    preferred_ratio: Option<f64>,
) -> std::result::Result<Vec<QualityDefinition>, String> {
    let items = val
        .get("qualities")
        .and_then(Value::as_array)
        .or_else(|| val.as_array())
        .ok_or_else(|| "TRaSH quality size JSON missing 'qualities' array".to_string())?;

    let defaults = match kind {
        MediaKind::Movie => QualityDefinition::default_radarr_definitions(),
        _ => QualityDefinition::default_sonarr_definitions(),
    };
    let mut parsed = Vec::new();
    for entry in items {
        let Some(q_name) = entry.get("quality").and_then(Value::as_str) else {
            continue;
        };
        let q = ArrQuality::from_name(q_name);
        if q == ArrQuality::Unknown && !q_name.eq_ignore_ascii_case("unknown") {
            continue;
        }
        let min_size = entry.get("min").and_then(Value::as_f64).unwrap_or(0.0);
        let max_size = entry
            .get("max")
            .and_then(Value::as_f64)
            .filter(|&v| v > 0.0 && v < 1999.0);
        let mut preferred_size = entry
            .get("preferred")
            .and_then(Value::as_f64)
            .unwrap_or_else(|| max_size.unwrap_or(1999.0));
        if let Some(ratio) = preferred_ratio {
            let clamped = ratio.clamp(0.0, 1.0);
            let effective_max = max_size.unwrap_or(1999.0);
            preferred_size = min_size + (effective_max - min_size) * clamped;
        }
        let weight = defaults
            .iter()
            .find(|d| d.quality == q)
            .map(|d| d.weight)
            .unwrap_or(1);
        parsed.push(QualityDefinition {
            quality: q,
            title: q.title().to_string(),
            weight,
            min_size: Some(min_size),
            max_size,
            preferred_size: Some(preferred_size),
            group_name: None,
        });
    }
    if parsed.is_empty() {
        return Err("TRaSH quality size JSON produced 0 recognized qualities".to_string());
    }
    Ok(QualityDefinition::merge_overrides(defaults, &parsed))
}

/// Built-in offline TRaSH Guides Quality Size Definitions when remote fetch is unavailable.
pub fn builtin_trash_quality_definitions(
    kind: MediaKind,
    def_type: &str,
    preferred_ratio: Option<f64>,
) -> Vec<QualityDefinition> {
    let mut base = match (kind, def_type.trim().to_ascii_lowercase().as_str()) {
        (MediaKind::Movie, "sqp-uhd" | "sqp-streaming") => {
            let mut defs = QualityDefinition::default_radarr_definitions();
            for d in &mut defs {
                if matches!(d.quality, ArrQuality::Webdl2160p | ArrQuality::Webrip2160p) {
                    d.min_size = Some(10.0);
                    d.max_size = Some(199.9);
                    d.preferred_size = Some(195.0);
                }
            }
            defs
        }
        (MediaKind::Movie, _) => QualityDefinition::default_radarr_definitions(),
        (_, "anime") => {
            let mut defs = QualityDefinition::default_sonarr_definitions();
            for d in &mut defs {
                if matches!(d.quality, ArrQuality::Webdl1080p | ArrQuality::Bluray1080p) {
                    d.min_size = Some(4.0);
                    d.max_size = Some(155.0);
                    d.preferred_size = Some(140.0);
                }
            }
            defs
        }
        _ => QualityDefinition::default_sonarr_definitions(),
    };
    if let Some(ratio) = preferred_ratio {
        let clamped = ratio.clamp(0.0, 1.0);
        for d in &mut base {
            let min_s = d.min_size.unwrap_or(0.0);
            let max_s = d.max_size.unwrap_or(199.9);
            d.preferred_size = Some(min_s + (max_s - min_s) * clamped);
        }
    }
    base
}

/// Built-in offline TRaSH Guides naming scheme JSON matching `docs/json/{radarr,sonarr}/naming/*.json`.
pub fn builtin_trash_naming_json(kind: MediaKind) -> Value {
    if kind == MediaKind::Movie {
        json!({
            "folder": {
                "default": "{Movie CleanTitle} ({Release Year})",
                "plex-imdb": "{Movie CleanTitle} ({Release Year}) {imdb-{ImdbId}}",
                "plex-tmdb": "{Movie CleanTitle} ({Release Year}) {tmdb-{TmdbId}}",
                "jellyfin-imdb": "{Movie CleanTitle} ({Release Year}) [imdbid-{ImdbId}]",
                "jellyfin-tmdb": "{Movie CleanTitle} ({Release Year}) [tmdbid-{TmdbId}]",
                "emby-imdb": "{Movie CleanTitle} ({Release Year}) [imdbid-{ImdbId}]",
                "emby-tmdb": "{Movie CleanTitle} ({Release Year}) [tmdbid-{TmdbId}]"
            },
            "file": {
                "standard": "{Movie CleanTitle} {(Release Year)} {edition-{Edition Tags}} {[Custom Formats]}{[Quality Full]}{[MediaInfo 3D]}{[MediaInfo VideoDynamicRangeType]}{[Mediainfo AudioCodec}{ Mediainfo AudioChannels]}{[Mediainfo VideoCodec]}{-Release Group}",
                "plex-imdb": "{Movie CleanTitle} ({Release Year}) {imdb-{ImdbId}} {edition-{Edition Tags}} {[Custom Formats]}{[Quality Full]}{[MediaInfo VideoDynamicRangeType]}{[Mediainfo AudioCodec}{ Mediainfo AudioChannels]}{[Mediainfo VideoCodec]}{-Release Group}",
                "plex-tmdb": "{Movie CleanTitle} ({Release Year}) {tmdb-{TmdbId}} {edition-{Edition Tags}} {[Custom Formats]}{[Quality Full]}{[MediaInfo VideoDynamicRangeType]}{[Mediainfo AudioCodec}{ Mediainfo AudioChannels]}{[Mediainfo VideoCodec]}{-Release Group}",
                "jellyfin-imdb": "{Movie CleanTitle} ({Release Year}) [imdbid-{ImdbId}] {edition-{Edition Tags}} {[Custom Formats]}{[Quality Full]}{[MediaInfo VideoDynamicRangeType]}{[Mediainfo AudioCodec}{ Mediainfo AudioChannels]}{[Mediainfo VideoCodec]}{-Release Group}",
                "jellyfin-tmdb": "{Movie CleanTitle} ({Release Year}) [tmdbid-{TmdbId}] {edition-{Edition Tags}} {[Custom Formats]}{[Quality Full]}{[MediaInfo VideoDynamicRangeType]}{[Mediainfo AudioCodec}{ Mediainfo AudioChannels]}{[Mediainfo VideoCodec]}{-Release Group}"
            }
        })
    } else {
        json!({
            "series": {
                "default": "{Series TitleYear}",
                "plex-imdb": "{Series TitleYear} {imdb-{ImdbId}}",
                "plex-tvdb": "{Series TitleYear} {tvdb-{TvdbId}}",
                "plex-tmdb": "{Series TitleYear} {tmdb-{TmdbId}}",
                "jellyfin-tvdb": "{Series TitleYear} [tvdbid-{TvdbId}]",
                "emby-tvdb": "{Series TitleYear} [tvdbid-{TvdbId}]"
            },
            "season": {
                "default": "Season {season:00}"
            },
            "episodes": {
                "standard": {
                    "default": "{Series TitleYear} - S{season:00}E{episode:00} - {Episode CleanTitle} {[Custom Formats]}{[Quality Full]}{[Mediainfo VideoDynamicRangeType]}{[Mediainfo AudioCodec}{ Mediainfo AudioChannels]}{[Mediainfo VideoCodec]}{-Release Group}",
                    "original": "{Original Filename}"
                },
                "daily": {
                    "default": "{Series TitleYear} - {Air-Date} - {Episode CleanTitle} {[Custom Formats]}{[Quality Full]}{[Mediainfo VideoDynamicRangeType]}{[Mediainfo AudioCodec}{ Mediainfo AudioChannels]}{[Mediainfo VideoCodec]}{-Release Group}",
                    "original": "{Original Filename}"
                },
                "anime": {
                    "default": "{Series TitleYear} - S{season:00}E{episode:00} - {absolute:000} - {Episode CleanTitle} {[Custom Formats]}{[Quality Full]}{[Mediainfo VideoDynamicRangeType]}{[MediaInfo VideoBitDepth]bit}{[Mediainfo VideoCodec]}{[Mediainfo AudioCodec}{ Mediainfo AudioChannels]}{-Release Group}",
                    "original": "{Original Filename}"
                }
            }
        })
    }
}

/// Built-in TRaSH Guides core Custom Formats for offline preset evaluation & fallback.
pub fn builtin_trash_custom_formats(kind: MediaKind) -> Vec<CanonicalCustomFormat> {
    let raw_list = if kind == MediaKind::Movie {
        vec![
            json!({
                "trash_id": "496f355514737f7d83bf7aa4d24f8169",
                "name": "TrueHD ATMOS",
                "includeCustomFormatWhenRenaming": false,
                "trash_scores": { "default": 500, "sqp-1-2160p": 5000 },
                "specifications": [{
                    "name": "TrueHD ATMOS",
                    "implementation": "ReleaseTitleSpecification",
                    "negate": false,
                    "required": true,
                    "fields": { "value": "\\bTrueHD\\b.*\\bAtmos\\b" }
                }]
            }),
            json!({
                "trash_id": "9b27ab6498ec0f31a3353992e19434ca",
                "name": "DV (WEBDL)",
                "includeCustomFormatWhenRenaming": true,
                "trash_scores": { "default": 1500 },
                "specifications": [
                    {
                        "name": "Dolby Vision",
                        "implementation": "ReleaseTitleSpecification",
                        "negate": false,
                        "required": true,
                        "fields": { "value": "\\b(dv|dovi|dolby[ .]?vision)\\b" }
                    },
                    {
                        "name": "Not HDR",
                        "implementation": "ReleaseTitleSpecification",
                        "negate": true,
                        "required": true,
                        "fields": { "value": "\\bhdr(10\\+?)?\\b" }
                    },
                    {
                        "name": "WEBDL",
                        "implementation": "SourceSpecification",
                        "negate": false,
                        "required": true,
                        "fields": { "value": 7 }
                    }
                ]
            }),
            json!({
                "trash_id": "ed38b889b31be83fda192888e2286d83",
                "name": "BR-DISK",
                "includeCustomFormatWhenRenaming": false,
                "trash_scores": { "default": -10000 },
                "specifications": [{
                    "name": "BR-DISK",
                    "implementation": "QualityModifierSpecification",
                    "negate": false,
                    "required": true,
                    "fields": { "value": 4 }
                }]
            }),
            json!({
                "trash_id": "90a6f9a284dff5103f6346090e6280c8",
                "name": "LQ",
                "includeCustomFormatWhenRenaming": false,
                "trash_scores": { "default": -10000 },
                "specifications": [{
                    "name": "CAM/TS",
                    "implementation": "ReleaseTitleSpecification",
                    "negate": false,
                    "required": false,
                    "fields": { "value": "\\b(cam|hdcam|telesync|hdts)\\b" }
                }]
            }),
        ]
    } else {
        vec![
            json!({
                "trash_id": "85c61753df5da1fb2aab6f2a47426b09",
                "name": "BR-DISK",
                "includeCustomFormatWhenRenaming": false,
                "trash_scores": { "default": -10000 },
                "specifications": [{
                    "name": "BR-DISK",
                    "implementation": "QualityModifierSpecification",
                    "negate": false,
                    "required": true,
                    "fields": { "value": 4 }
                }]
            }),
            json!({
                "trash_id": "32b367365729d530ca1c124a0b180c64",
                "name": "Bad Dual Groups",
                "includeCustomFormatWhenRenaming": false,
                "trash_scores": { "default": -10000 },
                "specifications": [{
                    "name": "MeGusta",
                    "implementation": "ReleaseGroupSpecification",
                    "negate": false,
                    "required": false,
                    "fields": { "value": "^(MeGusta|x0r)$" }
                }]
            }),
            json!({
                "trash_id": "d660701077794679fd59e8bdf4ce3a29",
                "name": "AMZN",
                "includeCustomFormatWhenRenaming": true,
                "trash_scores": { "default": 75 },
                "specifications": [
                    {
                        "name": "AMZN",
                        "implementation": "ReleaseTitleSpecification",
                        "negate": false,
                        "required": true,
                        "fields": { "value": "\\b(amzn|amazon)\\b" }
                    },
                    {
                        "name": "WEBDL",
                        "implementation": "SourceSpecification",
                        "negate": false,
                        "required": false,
                        "fields": { "value": 3 }
                    }
                ]
            }),
        ]
    };
    raw_list
        .into_iter()
        .filter_map(|v| CustomFormat::from_canonical_or_arr_json(&v, kind).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decision::{
        score_explanation_from_decision, DownloadRejection, DownloadRejectionReason, RejectionType,
    };
    use crate::quality::QualityModel;

    #[test]
    fn editor_create_rejects_collisions_and_upsert_keeps_ownership() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE quality_profiles (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, kind TEXT NOT NULL,
                source_app TEXT, profile_json TEXT NOT NULL, updated_at TEXT NOT NULL,
                trash_id TEXT, score_set TEXT, managed_by TEXT NOT NULL,
                UNIQUE(kind, trash_id)
            )",
        )
        .unwrap();
        let draft = |id: &str, name: &str, kind| {
            let mut profile = ArrQualityProfile::preset("hd-bluray-web", kind);
            profile.id = id.into();
            profile.name = name.into();
            CanonicalQualityProfileRow {
                id: id.into(),
                name: name.into(),
                kind,
                source_app: None,
                profile,
                trash_id: None,
                score_set: None,
                managed_by: String::new(),
                updated_at: Utc::now(),
            }
        };
        let mut original = draft("imported", "Cinéma HD", MediaKind::Movie);
        original.source_app = Some("profilarr".into());
        original.trash_id = Some("original".into());
        original.score_set = Some("hd".into());
        original.managed_by = "bundle".into();
        save_editor_profile_conn(&mut conn, original, true).unwrap();
        let before = query_profile_rows(&conn, None, map_editable_profile).unwrap();
        let mut same_trash_id = draft("new", "Copy", MediaKind::Movie);
        same_trash_id.trash_id = Some("original".into());
        for duplicate in [
            draft("imported", "Replacement", MediaKind::Movie),
            draft("IMPORTED", "Replacement", MediaKind::Tv),
            draft("different-id", "  CINÉMA hd ", MediaKind::Movie),
            same_trash_id,
        ] {
            assert!(matches!(
                save_editor_profile_conn(&mut conn, duplicate, true),
                Err(MonarrError::Policy(msg)) if msg == QUALITY_PROFILE_CONFLICT
            ));
        }
        assert_eq!(
            before,
            query_profile_rows(&conn, None, map_editable_profile).unwrap()
        );

        let tv = draft("tv-id", "Cinéma HD", MediaKind::Tv);
        let created = save_editor_profile_conn(&mut conn, tv, true).unwrap();
        assert_eq!(created.managed_by, "user");
        let mut change = draft("imported", "Renamed", MediaKind::Movie);
        change.profile.min_format_score = 125;
        save_editor_profile_conn(&mut conn, change, false).unwrap();
        let edited =
            query_profile_rows(&conn, Some(MediaKind::Movie), map_editable_profile).unwrap();
        assert_eq!(edited.len(), 1);
        assert_eq!(edited[0]["name"], "Renamed");
        assert_eq!(edited[0]["profile_json"]["min_format_score"], 125);
        for key in ["source_app", "trash_id", "managed_by", "score_set"] {
            assert_eq!(edited[0][key], before[0][key], "lost {key}");
        }
        conn.execute(
            "UPDATE quality_profiles SET profile_json='{\"legacy\":true}' WHERE id='tv-id'",
            [],
        )
        .unwrap();
        let tv = query_profile_rows(&conn, Some(MediaKind::Tv), map_editable_profile).unwrap();
        assert_eq!(tv[0]["profile_json"], json!({"legacy":true}));
    }

    #[test]
    fn parses_trash_quality_sizes_with_preferred_ratio_and_unlimited_max() {
        let raw = json!({
            "qualities": [
                { "quality": "Bluray-1080p", "min": 4.0, "max": 150.0, "preferred": 100.0 },
                { "quality": "Remux-2160p", "min": 35.0, "max": null, "preferred": 1999.0 }
            ]
        });
        let defs = parse_trash_quality_sizes_json(&raw, MediaKind::Movie, Some(0.5)).unwrap();
        let bd = defs
            .iter()
            .find(|d| d.quality == ArrQuality::Bluray1080p)
            .unwrap();
        assert_eq!(bd.min_size, Some(4.0));
        assert_eq!(bd.max_size, Some(150.0));
        assert_eq!(bd.preferred_size, Some(77.0)); // 4.0 + (150.0 - 4.0) * 0.5

        let remux = defs
            .iter()
            .find(|d| d.quality == ArrQuality::Remux2160p)
            .unwrap();
        assert_eq!(remux.max_size, None);
    }

    #[test]
    fn score_explanation_from_decision_bridges_canonical_output() {
        let decision = DownloadDecision {
            policy_revision: None,
            release_title: "Dune.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-FraMeSToR".into(),
            approved: false,
            temporarily_rejected: false,
            quality: QualityModel {
                quality: ArrQuality::Remux2160p,
                revision: Default::default(),
            },
            custom_format_score: -9500,
            matched_custom_formats: vec![
                ("TrueHD ATMOS".into(), 500),
                ("Bad Group".into(), -10000),
            ],
            indexer_flags: 0,
            rejections: vec![DownloadRejection::permanent(
                DownloadRejectionReason::CustomFormatMinimumScore,
                "Custom Format score -9500 is below minimum 0",
            )],
        };
        let exp = score_explanation_from_decision(&decision, "");
        assert!(!exp.accepted);
        assert_eq!(exp.custom_format_score, -9500);
        assert_eq!(exp.total_score, -9500);
        assert_eq!(exp.hits.len(), 2);
        assert_eq!(exp.reject_reasons.len(), 1);
    }

    #[test]
    fn held_unbound_catalog_decision_holds_catalog_coverage_kinds() {
        for kind in [
            MediaKind::Music,
            MediaKind::Book,
            MediaKind::Audiobook,
            MediaKind::Comic,
            MediaKind::Manga,
        ] {
            assert!(CatalogCoverage::supports(kind));
            let (decision, explanation) =
                held_unbound_catalog_decision(kind, "Artist - Album (2024) [FLAC]");
            assert!(!decision.approved);
            assert!(decision.temporarily_rejected);
            assert!(!explanation.accepted);
            assert!(!explanation.meets_cutoff);
            assert_eq!(decision.rejections.len(), 1);
            assert_eq!(
                decision.rejections[0].rejection_type,
                RejectionType::Temporary
            );
            assert_eq!(
                decision.rejections[0].reason,
                DownloadRejectionReason::Availability
            );
        }
    }

    #[test]
    fn catalog_format_base_score_prefers_lossless_over_mp3() {
        assert!(
            catalog_format_base_score(MediaKind::Music, "FLAC 24-bit")
                > catalog_format_base_score(MediaKind::Music, "FLAC")
        );
        assert!(
            catalog_format_base_score(MediaKind::Music, "FLAC")
                > catalog_format_base_score(MediaKind::Music, "MP3 320")
        );
        assert!(
            catalog_format_base_score(MediaKind::Music, "MP3 320")
                > catalog_format_base_score(MediaKind::Music, "unknown")
        );
        assert!(
            catalog_format_base_score(MediaKind::Book, "EPUB")
                > catalog_format_base_score(MediaKind::Book, "PDF")
        );
        assert!(
            catalog_format_base_score(MediaKind::Comic, "CBZ")
                > catalog_format_base_score(MediaKind::Comic, "CBR")
        );
        assert!(
            catalog_format_base_score(MediaKind::Audiobook, "M4B")
                > catalog_format_base_score(MediaKind::Audiobook, "MP3")
        );
    }

    #[test]
    fn load_canonical_scoring_policy_conn_fails_closed_on_unknown_catalog_config() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE quality_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                source_app TEXT,
                profile_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                score_set TEXT,
                managed_by TEXT
            );
            CREATE TABLE quality_definitions (
                kind TEXT NOT NULL,
                quality_id INTEGER NOT NULL,
                title TEXT NOT NULL,
                min_size REAL NOT NULL,
                max_size REAL NOT NULL,
                preferred_size REAL NOT NULL
            );
            CREATE TABLE custom_formats (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                include_when_renaming INTEGER NOT NULL,
                specs_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                default_score INTEGER,
                managed_by TEXT,
                trash_scores_json TEXT
            );
            CREATE TABLE delay_profiles (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                order_index INTEGER NOT NULL,
                profile_json TEXT NOT NULL
            );
            CREATE TABLE release_profiles (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                enabled INTEGER NOT NULL,
                profile_json TEXT NOT NULL
            );",
        )
        .unwrap();

        let err = load_canonical_scoring_policy_conn(&conn, MediaKind::Music, "unknown-prof", true)
            .err()
            .expect("unknown catalog profile must fail closed");
        assert!(matches!(err, MonarrError::Policy(_)));

        // TV/Movie unbound fallback remains preserved when fail_closed_unknown = false.
        let movie_policy =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Movie, "unknown-prof", false)
                .unwrap();
        assert_eq!(movie_policy.profile.kind, MediaKind::Movie);

        // Corrupt delay_profiles JSON fails closed for catalog.
        conn.execute(
            "INSERT INTO delay_profiles (id, kind, order_index, profile_json) VALUES ('dp1', 'music', 0, '{bad json')",
            [],
        )
        .unwrap();
        let err_dp = load_canonical_scoring_policy_conn(&conn, MediaKind::Music, "default", true)
            .err()
            .expect("invalid delay profile JSON must fail closed for catalog");
        assert!(matches!(err_dp, MonarrError::Policy(_)));
    }

    #[test]
    fn blocklist_and_indexer_hints_conn_check_actual_candidate_fields() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE blocklist_entries (
                id TEXT PRIMARY KEY,
                catalog_item_id TEXT,
                node_ids_json TEXT NOT NULL DEFAULT '[]',
                source_title TEXT NOT NULL,
                info_hash TEXT,
                protocol TEXT NOT NULL DEFAULT 'torrent',
                indexer TEXT,
                quality_json TEXT NOT NULL DEFAULT '{}',
                languages_json TEXT NOT NULL DEFAULT '[]',
                message TEXT,
                created_at TEXT NOT NULL
            );
            CREATE TABLE native_indexers (
                id TEXT PRIMARY KEY,
                priority INTEGER NOT NULL DEFAULT 25,
                extra_json TEXT NOT NULL DEFAULT '{}'
            );",
        )
        .unwrap();

        conn.execute(
            "INSERT INTO blocklist_entries (id, catalog_item_id, source_title, info_hash, protocol, indexer, created_at)
             VALUES ('b1', 'item-1', 'Bad.Album.FLAC', 'deadbeef', 'torrent', 'idx-1', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO native_indexers (id, priority, extra_json) VALUES ('idx-1', 10, '{\"min_seeders\":3}')",
            [],
        )
        .unwrap();

        let cand = ReleaseCandidate {
            id: "c1".into(),
            indexer_id: "idx-1".into(),
            indexer_name: "Idx One".into(),
            title: "Bad.Album.FLAC".into(),
            download_url: "https://example.test/dl".into(),
            info_hash: Some("DEADBEEF".into()),
            size_bytes: 100_000_000,
            seeders: Some(2),
            leechers: Some(1),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: Vec::new(),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };

        assert!(is_candidate_blocklisted_conn(&conn, "item-1", &cand).unwrap());
        let (prio, min_seeders) =
            load_indexer_eval_hints_conn(&conn, &cand.indexer_id, &cand.protocol).unwrap();
        assert_eq!(prio, 10);
        assert_eq!(min_seeders, 3);
    }

    #[test]
    fn catalog_default_profile_fallback_is_language_neutral_and_distinguished_from_explicit_english(
    ) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE quality_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                source_app TEXT,
                profile_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                score_set TEXT,
                managed_by TEXT
            );
            CREATE TABLE quality_definitions (
                kind TEXT NOT NULL,
                quality_id INTEGER NOT NULL,
                title TEXT NOT NULL,
                min_size REAL NOT NULL,
                max_size REAL NOT NULL,
                preferred_size REAL NOT NULL
            );
            CREATE TABLE custom_formats (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                include_when_renaming INTEGER NOT NULL,
                specs_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                default_score INTEGER,
                managed_by TEXT,
                trash_scores_json TEXT
            );
            CREATE TABLE delay_profiles (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                order_index INTEGER NOT NULL,
                profile_json TEXT NOT NULL
            );
            CREATE TABLE release_profiles (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                enabled INTEGER NOT NULL,
                profile_json TEXT NOT NULL
            );",
        )
        .unwrap();

        let eval_catalog = |policy: &CanonicalScoringPolicy| {
            evaluate_download_decision(&DecisionEvaluationInput {
                release_title: "Artist - Album (2024) [FLAC]".to_string(),
                protocol: "torrent".to_string(),
                size_bytes: 300_000_000,
                seeders: Some(10),
                peers: Some(2),
                min_seeders: 1,
                age_minutes: 60.0,
                indexer_id: String::new(),
                indexer_priority: 25,
                indexer_flags: IndexerFlags::default(),
                blocklisted: false,
                user_invoked_search: true,
                proper_preference: ProperDownloadTypes::PreferAndUpgrade,
                rules: crate::DecisionRules::new(
                    &policy.profile,
                    &policy.custom_formats,
                    &policy.delay_profile,
                    &policy.release_profiles,
                ),
                item_tags: &[],
                existing_disk: Vec::new(),
                existing_queue: Vec::new(),
                domain: DomainDecisionContext::Catalog {
                    kind: MediaKind::Music,
                    target_revision: "rev-1",
                    format: "FLAC",
                    format_allowed: true,
                    title_matched: true,
                    original_language: None,
                },
            })
        };

        // 1. Absent persisted profile with "default" or "" uses native language-neutral fallback.
        let absent_default =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Music, "default", true).unwrap();
        assert_eq!(absent_default.profile.language, None);
        assert!(absent_default.profile.items.is_empty());
        assert!(absent_default.profile.quality_definitions.is_empty());
        assert_eq!(absent_default.profile.cutoff_id, 0);
        assert_eq!(absent_default.profile.cutoff_format_score, 0);

        let absent_empty =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Music, "", true).unwrap();
        assert_eq!(absent_empty.profile.language, None);
        assert!(absent_empty.profile.items.is_empty());

        let absent_decision = eval_catalog(&absent_default);
        assert!(
            absent_decision.approved,
            "unexpected rejections: {:?}",
            absent_decision.rejections
        );
        assert!(absent_decision.policy_revision.is_some());

        // Non-catalog default preset remains unchanged.
        let tv_default =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Tv, "default", true).unwrap();
        assert_eq!(tv_default.profile.language, Some(Language::English));
        assert!(!tv_default.profile.items.is_empty());

        // 2. Explicit persisted "default" profile with English requirement enforces language and changes policy_revision.
        let mut explicit_profile = default_catalog_quality_profile(MediaKind::Music);
        explicit_profile.id = "music:default".to_string();
        explicit_profile.language = Some(Language::English);
        let explicit_row = CanonicalQualityProfileRow {
            id: "music:default".to_string(),
            name: "default".to_string(),
            kind: MediaKind::Music,
            source_app: None,
            profile: explicit_profile,
            trash_id: None,
            score_set: None,
            managed_by: "user".to_string(),
            updated_at: Utc::now(),
        };
        exec_upsert_quality_profile(&conn, &explicit_row).unwrap();

        let explicit_loaded =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Music, "default", true).unwrap();
        assert_eq!(explicit_loaded.profile.language, Some(Language::English));

        let explicit_decision = eval_catalog(&explicit_loaded);
        assert!(!explicit_decision.approved);
        assert!(explicit_decision
            .rejections
            .iter()
            .any(|r| r.reason == DownloadRejectionReason::LanguageNotWanted));
        assert_ne!(
            absent_decision.policy_revision,
            explicit_decision.policy_revision
        );
    }

    #[test]
    fn catalog_existing_disk_coverage_enforces_strict_upgrades_and_preserves_siblings() {
        let mut profile = default_catalog_quality_profile(MediaKind::Music);
        let now = Utc::now();

        let make_file = |id: &str, path: &str, quality_label: &str, score: i32| MediaFileEntry {
            id: id.into(),
            catalog_item_id: "item-1".into(),
            path: std::path::PathBuf::from(path),
            size_bytes: 1024,
            dev: 1,
            ino: 1,
            quality_label: quality_label.into(),
            score,
            source_info_hash: None,
            imported_at: now,
        };
        let make_detail =
            |id: &str, node_ids: Vec<&str>, quality_json: Value| MediaFileDetailsRow {
                media_file_id: id.into(),
                node_ids: node_ids.into_iter().map(ToOwned::to_owned).collect(),
                quality_json,
                custom_formats_json: json!([]),
                release_group: None,
                scene_name: None,
                edition: None,
                languages_json: json!(["en"]),
                original_file_path: None,
                updated_at: now,
            };

        let target = vec!["track-1".to_string()];

        // 1. Unrelated sibling does not block.
        let sibling_file = make_file("mf-sib", "/music/track-2.flac", "FLAC", 1000);
        let sibling_detail = make_detail("mf-sib", vec!["track-2"], json!({}));
        assert!(check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            &[sibling_file],
            &[sibling_detail],
            "flac",
            0,
        )
        .is_empty());

        // 2. Superseded / held file (absent from active_files) does not block manual recovery.
        let held_detail = make_detail("mf-held", vec!["track-1"], json!({}));
        assert!(check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            &[],
            &[held_detail],
            "flac",
            0,
        )
        .is_empty());

        // 3. Partial overwrite of multi-occurrence file is rejected.
        let multi_file = make_file("mf-multi", "/comics/vol1.cbz", "CBZ", 1000);
        let multi_detail = make_detail("mf-multi", vec!["issue-1", "issue-2"], json!({}));
        let multi_rej = check_catalog_existing_disk_coverage(
            MediaKind::Comic,
            &profile,
            &["issue-1".to_string()],
            &[multi_file],
            &[multi_detail],
            "cbz",
            500,
        );
        assert_eq!(multi_rej.len(), 1);
        assert_eq!(
            multi_rej[0].reason,
            DownloadRejectionReason::AlreadyImported
        );

        // 4. Equal format & equal score (both 0 or 1000) is rejected.
        let eq_file = make_file("mf-eq", "/music/track-1.flac", "", 0);
        let eq_detail = make_detail("mf-eq", vec!["track-1"], json!({}));
        let eq_rej = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            &[eq_file],
            &[eq_detail],
            "flac",
            0,
        );
        assert_eq!(eq_rej.len(), 1);
        assert_eq!(
            eq_rej[0].reason,
            DownloadRejectionReason::CustomFormatScoreNotImproved
        );

        // 5. Downgrade (FLAC -> MP3) is rejected with BetterQualityExists.
        let flac_file = make_file("mf-flac", "/music/track-1.flac", "FLAC", 1000);
        let flac_detail = make_detail("mf-flac", vec!["track-1"], json!({}));
        let down_rej = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            std::slice::from_ref(&flac_file),
            std::slice::from_ref(&flac_detail),
            "mp3",
            0,
        );
        assert_eq!(down_rej.len(), 1);
        assert_eq!(
            down_rej[0].reason,
            DownloadRejectionReason::BetterQualityExists
        );

        // 6. Strict format upgrade (MP3 -> FLAC) is allowed when upgrades are enabled,
        //    and rejected when upgrades are disabled.
        let mp3_file = make_file("mf-mp3", "/music/track-1.mp3", "", 0);
        let mp3_detail = make_detail("mf-mp3", vec!["track-1"], json!({}));
        assert!(check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            std::slice::from_ref(&mp3_file),
            std::slice::from_ref(&mp3_detail),
            "flac",
            0,
        )
        .is_empty());

        // AS-35: penalized existing FLAC (fmt=1000, cf=-200 -> score=800) upgrades to clean +50 FLAC.
        let neg_cf_file = make_file("mf-neg", "/music/track-1.flac", "FLAC", 800);
        let neg_cf_detail = make_detail("mf-neg", vec!["track-1"], json!({}));
        assert!(check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            &[neg_cf_file],
            &[neg_cf_detail],
            "flac",
            50,
        )
        .is_empty());

        profile.upgrade_allowed = false;
        let no_upg_rej = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            &[mp3_file],
            &[mp3_detail],
            "flac",
            0,
        );
        assert_eq!(no_upg_rej.len(), 1);
        assert_eq!(
            no_upg_rej[0].reason,
            DownloadRejectionReason::UpgradesNotAllowed
        );
        profile.upgrade_allowed = true;

        // 7. Strict CF score upgrade on same format is allowed below cutoff, rejected at cutoff.
        profile.cutoff_format_score = 100;
        profile.min_upgrade_format_score = 10;
        assert!(check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            &[flac_file],
            &[flac_detail],
            "flac",
            50,
        )
        .is_empty());

        let cutoff_file = make_file("mf-cut", "/music/track-1.flac", "FLAC", 1100);
        let cutoff_detail = make_detail("mf-cut", vec!["track-1"], json!({}));
        let cut_rej = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            &[cutoff_file],
            &[cutoff_detail],
            "flac",
            150,
        );
        assert_eq!(cut_rej.len(), 1);
        assert_eq!(
            cut_rej[0].reason,
            DownloadRejectionReason::CustomFormatCutoffMet
        );

        // 8. Unknown / video-labeled existing file cannot prove upgrade -> temporary hold.
        let video_labeled = make_file("mf-vid", "/music/track-1.flac", "1080p", 0);
        let video_detail = make_detail("mf-vid", vec!["track-1"], json!({}));
        let hold_rej = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            &[video_labeled],
            &[video_detail],
            "flac",
            0,
        );
        assert_eq!(hold_rej.len(), 1);
        assert_eq!(hold_rej[0].rejection_type, RejectionType::Temporary);
        assert_eq!(hold_rej[0].reason, DownloadRejectionReason::Availability);

        // 9. Exact video-parser unset sentinel ('Unknown-Unknown', case-insensitive) falls back
        //    to extension/metadata for catalog files and quality_json, while arbitrary unknown
        //    labels and unrecognized file extensions remain held.
        let mp3_sentinel_file =
            make_file("mf-mp3-sent", "/music/track-1.mp3", "Unknown-Unknown", 0);
        let mp3_sentinel_detail = make_detail("mf-mp3-sent", vec!["track-1"], json!({}));
        assert!(check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            std::slice::from_ref(&mp3_sentinel_file),
            std::slice::from_ref(&mp3_sentinel_detail),
            "flac",
            0,
        )
        .is_empty());

        let mp3_sentinel_json_file =
            make_file("mf-mp3-jsent", "/music/track-1.mp3", "unknown-unknown", 0);
        let mp3_sentinel_json_detail = make_detail(
            "mf-mp3-jsent",
            vec!["track-1"],
            json!({ "format": "Unknown-Unknown" }),
        );
        assert!(check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            &[mp3_sentinel_json_file],
            &[mp3_sentinel_json_detail],
            "flac",
            0,
        )
        .is_empty());

        let mp3_sentinel_same_fmt = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            &[mp3_sentinel_file],
            &[mp3_sentinel_detail],
            "mp3",
            0,
        );
        assert_eq!(mp3_sentinel_same_fmt.len(), 1);
        assert_eq!(
            mp3_sentinel_same_fmt[0].reason,
            DownloadRejectionReason::CustomFormatScoreNotImproved
        );

        let arbitrary_unknown_label =
            make_file("mf-unk-ctrl", "/music/track-1.mp3", "Unknown-Web", 0);
        let arbitrary_unknown_detail = make_detail("mf-unk-ctrl", vec!["track-1"], json!({}));
        let arbitrary_hold = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            &[arbitrary_unknown_label],
            &[arbitrary_unknown_detail],
            "flac",
            0,
        );
        assert_eq!(arbitrary_hold.len(), 1);
        assert_eq!(arbitrary_hold[0].rejection_type, RejectionType::Temporary);
        assert_eq!(
            arbitrary_hold[0].reason,
            DownloadRejectionReason::Availability
        );

        let unrecognized_ext_file =
            make_file("mf-unk-ext", "/music/track-1.bin", "Unknown-Unknown", 0);
        let unrecognized_ext_detail = make_detail("mf-unk-ext", vec!["track-1"], json!({}));
        let unrecognized_hold = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &target,
            &[unrecognized_ext_file],
            &[unrecognized_ext_detail],
            "flac",
            0,
        );
        assert_eq!(unrecognized_hold.len(), 1);
        assert_eq!(
            unrecognized_hold[0].rejection_type,
            RejectionType::Temporary
        );
        assert_eq!(
            unrecognized_hold[0].reason,
            DownloadRejectionReason::Availability
        );
    }

    #[test]
    fn music_multi_disc_target_upgrades_covered_singles_with_veto_sibling_and_no_partial_overwrite()
    {
        let mut profile = default_catalog_quality_profile(MediaKind::Music);
        let now = Utc::now();

        let make_file = |id: &str, path: &str, quality_label: &str, score: i32| MediaFileEntry {
            id: id.into(),
            catalog_item_id: "item-1".into(),
            path: std::path::PathBuf::from(path),
            size_bytes: 1024,
            dev: 1,
            ino: 1,
            quality_label: quality_label.into(),
            score,
            source_info_hash: None,
            imported_at: now,
        };
        let make_detail = |id: &str, node_ids: Vec<&str>| MediaFileDetailsRow {
            media_file_id: id.into(),
            node_ids: node_ids.into_iter().map(ToOwned::to_owned).collect(),
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: json!(["en"]),
            original_file_path: None,
            updated_at: now,
        };

        let multi_disc_target = vec![
            "d1-t1".to_string(),
            "d1-t2".to_string(),
            "d2-t1".to_string(),
            "d2-t2".to_string(),
        ];

        // 1. Approved full two-disc lossless target over two individual lossy singles,
        //    preserving a disjoint higher-quality sibling track.
        let single_d1 = make_file("mf-d1", "/music/d1-t1.mp3", "MP3 320", 400);
        let detail_d1 = make_detail("mf-d1", vec!["d1-t1"]);
        let single_d2 = make_file("mf-d2", "/music/d2-t1.mp3", "MP3 320", 400);
        let detail_d2 = make_detail("mf-d2", vec!["d2-t1"]);
        let sibling_file = make_file("mf-sib", "/music/bonus-1.flac", "FLAC 24-bit", 1200);
        let sibling_detail = make_detail("mf-sib", vec!["bonus-1"]);

        assert!(check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &multi_disc_target,
            &[single_d1.clone(), single_d2.clone(), sibling_file.clone()],
            &[detail_d1.clone(), detail_d2.clone(), sibling_detail.clone()],
            "flac",
            0,
        )
        .is_empty());

        // 2. Veto by one covered track (d2-t1 is already higher quality / 24-bit FLAC).
        let hires_d2 = make_file("mf-d2-hires", "/music/d2-t1.flac", "FLAC 24-bit", 1200);
        let hires_detail_d2 = make_detail("mf-d2-hires", vec!["d2-t1"]);
        let veto_quality = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &multi_disc_target,
            &[single_d1.clone(), hires_d2, sibling_file.clone()],
            &[detail_d1.clone(), hires_detail_d2, sibling_detail.clone()],
            "flac",
            0,
        );
        assert_eq!(veto_quality.len(), 1);
        assert_eq!(
            veto_quality[0].reason,
            DownloadRejectionReason::BetterQualityExists
        );

        // 3. Veto by one covered track at CF cutoff on same format, while approved below cutoff.
        profile.cutoff_format_score = 100;
        profile.min_upgrade_format_score = 10;
        let flac_d1 = make_file("mf-d1-flac", "/music/d1-t1.flac", "FLAC", 1000);
        let flac_detail_d1 = make_detail("mf-d1-flac", vec!["d1-t1"]);
        let flac_d2_cut = make_file("mf-d2-cut", "/music/d2-t1.flac", "FLAC", 1100);
        let flac_detail_d2_cut = make_detail("mf-d2-cut", vec!["d2-t1"]);
        assert!(check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &multi_disc_target,
            std::slice::from_ref(&flac_d1),
            std::slice::from_ref(&flac_detail_d1),
            "flac",
            150,
        )
        .is_empty());
        let veto_cutoff = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &multi_disc_target,
            &[flac_d1, flac_d2_cut],
            &[flac_detail_d1, flac_detail_d2_cut],
            "flac",
            150,
        );
        assert_eq!(veto_cutoff.len(), 1);
        assert_eq!(
            veto_cutoff[0].reason,
            DownloadRejectionReason::CustomFormatCutoffMet
        );

        // 4. Veto by unknown quality on one covered track (temporary hold) and upgrades disabled.
        let unknown_d2 = make_file("mf-d2-unk", "/music/d2-t1.flac", "1080p", 0);
        let unknown_detail_d2 = make_detail("mf-d2-unk", vec!["d2-t1"]);
        let veto_unknown = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &multi_disc_target,
            &[single_d1.clone(), unknown_d2],
            &[detail_d1.clone(), unknown_detail_d2],
            "flac",
            0,
        );
        assert_eq!(veto_unknown.len(), 1);
        assert_eq!(veto_unknown[0].rejection_type, RejectionType::Temporary);
        assert_eq!(
            veto_unknown[0].reason,
            DownloadRejectionReason::Availability
        );

        profile.upgrade_allowed = false;
        let veto_disabled = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &multi_disc_target,
            &[single_d1.clone(), single_d2.clone()],
            &[detail_d1.clone(), detail_d2.clone()],
            "flac",
            0,
        );
        assert_eq!(veto_disabled.len(), 2);
        assert!(veto_disabled
            .iter()
            .all(|r| r.reason == DownloadRejectionReason::UpgradesNotAllowed));
        profile.upgrade_allowed = true;

        // 5. Partial multi-occurrence / anthology protections remain enforced.
        let anthology_file = make_file("mf-anth", "/music/anthology.mp3", "MP3 320", 400);
        let anthology_detail = make_detail("mf-anth", vec!["d1-t1", "bonus-1"]);
        let partial_rej = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &multi_disc_target,
            &[anthology_file],
            &[anthology_detail],
            "flac",
            0,
        );
        assert_eq!(partial_rej.len(), 1);
        assert_eq!(
            partial_rej[0].reason,
            DownloadRejectionReason::AlreadyImported
        );

        let multi_subset_file = make_file("mf-disc1", "/music/disc1.mp3", "MP3 320", 400);
        let multi_subset_detail = make_detail("mf-disc1", vec!["d1-t1", "d1-t2"]);
        let subset_multi_rej = check_catalog_existing_disk_coverage(
            MediaKind::Music,
            &profile,
            &multi_disc_target,
            &[multi_subset_file],
            &[multi_subset_detail],
            "flac",
            0,
        );
        assert_eq!(subset_multi_rej.len(), 1);
        assert_eq!(
            subset_multi_rej[0].reason,
            DownloadRejectionReason::AlreadyImported
        );

        let comic_single = make_file("mf-comic", "/comics/issue-1.cbr", "CBR", 800);
        let comic_detail = make_detail("mf-comic", vec!["issue-1"]);
        let comic_rej = check_catalog_existing_disk_coverage(
            MediaKind::Comic,
            &profile,
            &["issue-1".to_string(), "issue-2".to_string()],
            &[comic_single],
            &[comic_detail],
            "cbz",
            0,
        );
        assert_eq!(comic_rej.len(), 1);
        assert_eq!(
            comic_rej[0].reason,
            DownloadRejectionReason::AlreadyImported
        );
    }

    #[test]
    fn music_native_lossless_aliases_resolve_without_broadening_or_video_fallback() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE quality_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                source_app TEXT,
                profile_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                score_set TEXT,
                managed_by TEXT
            );
            CREATE TABLE quality_definitions (
                kind TEXT NOT NULL,
                quality_id INTEGER NOT NULL,
                title TEXT NOT NULL,
                min_size REAL NOT NULL,
                max_size REAL NOT NULL,
                preferred_size REAL NOT NULL
            );
            CREATE TABLE custom_formats (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                include_when_renaming INTEGER NOT NULL,
                specs_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                default_score INTEGER,
                managed_by TEXT,
                trash_scores_json TEXT
            );
            CREATE TABLE delay_profiles (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                order_index INTEGER NOT NULL,
                profile_json TEXT NOT NULL
            );
            CREATE TABLE release_profiles (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                enabled INTEGER NOT NULL,
                profile_json TEXT NOT NULL
            );",
        )
        .unwrap();

        let eval_music = |policy: &CanonicalScoringPolicy| {
            evaluate_download_decision(&DecisionEvaluationInput {
                release_title: "Artist - Track (2024) [FLAC]".to_string(),
                protocol: "torrent".to_string(),
                size_bytes: 35_000_000,
                seeders: Some(10),
                peers: Some(2),
                min_seeders: 1,
                age_minutes: 60.0,
                indexer_id: String::new(),
                indexer_priority: 25,
                indexer_flags: IndexerFlags::default(),
                blocklisted: false,
                user_invoked_search: true,
                proper_preference: ProperDownloadTypes::PreferAndUpgrade,
                rules: crate::DecisionRules::new(
                    &policy.profile,
                    &policy.custom_formats,
                    &policy.delay_profile,
                    &policy.release_profiles,
                ),
                item_tags: &[],
                existing_disk: Vec::new(),
                existing_queue: Vec::new(),
                domain: DomainDecisionContext::Catalog {
                    kind: MediaKind::Music,
                    target_revision: "rev-1",
                    format: "flac",
                    format_allowed: true,
                    title_matched: true,
                    original_language: None,
                },
            })
        };

        // 1. Both built-in music lossless names resolve on an unseeded DB without video items,
        //    preserving exact profile identity in the policy revision digest.
        let native_flac =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Music, "lossless-flac", true)
                .unwrap();
        assert_eq!(native_flac.profile.id, "native:music:lossless-flac");
        assert_eq!(native_flac.profile.name, "lossless-flac");
        assert_eq!(native_flac.profile.kind, MediaKind::Music);
        assert!(native_flac.profile.items.is_empty());
        assert_eq!(native_flac.profile.language, None);

        let legacy_lossless =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Music, "lossless", true).unwrap();
        assert_eq!(legacy_lossless.profile.id, "native:music:lossless");
        assert_eq!(legacy_lossless.profile.name, "lossless");
        assert_eq!(legacy_lossless.profile.kind, MediaKind::Music);
        assert!(legacy_lossless.profile.items.is_empty());
        assert_eq!(legacy_lossless.profile.language, None);

        let default_music =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Music, "default", true).unwrap();

        let flac_decision = eval_music(&native_flac);
        let lossless_decision = eval_music(&legacy_lossless);
        let default_decision = eval_music(&default_music);
        assert!(flac_decision.approved);
        assert!(lossless_decision.approved);
        assert_ne!(
            flac_decision.policy_revision,
            lossless_decision.policy_revision
        );
        assert_ne!(
            flac_decision.policy_revision,
            default_decision.policy_revision
        );

        // 2. Wrong domain fails closed; Book default remains native language-neutral.
        for wrong_kind in [
            MediaKind::Book,
            MediaKind::Audiobook,
            MediaKind::Comic,
            MediaKind::Manga,
        ] {
            assert!(matches!(
                load_canonical_scoring_policy_conn(&conn, wrong_kind, "lossless-flac", true),
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                load_canonical_scoring_policy_conn(&conn, wrong_kind, "lossless", true),
                Err(MonarrError::Policy(_))
            ));
        }
        let book_default =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Book, "default", true).unwrap();
        assert_eq!(book_default.profile.id, "native:book:default");
        assert!(book_default.profile.items.is_empty());

        // 3. Unknown music profiles fail closed without broadening.
        for unknown in ["unknown-prof", "mp3", "lossless-24bit", "hires"] {
            assert!(matches!(
                load_canonical_scoring_policy_conn(&conn, MediaKind::Music, unknown, true),
                Err(MonarrError::Policy(_))
            ));
        }

        // 4. Explicit stored profile takes priority over built-in native fallback.
        let mut custom_profile = native_catalog_quality_profile(MediaKind::Music, "lossless-flac");
        custom_profile.id = "music:custom-lossless-flac".to_string();
        custom_profile.language = Some(Language::English);
        let custom_row = CanonicalQualityProfileRow {
            id: custom_profile.id.clone(),
            name: "lossless-flac".to_string(),
            kind: MediaKind::Music,
            source_app: None,
            profile: custom_profile,
            trash_id: None,
            score_set: None,
            managed_by: "user".to_string(),
            updated_at: Utc::now(),
        };
        exec_upsert_quality_profile(&conn, &custom_row).unwrap();

        let loaded_custom =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Music, "lossless-flac", true)
                .unwrap();
        assert_eq!(loaded_custom.profile.id, "music:custom-lossless-flac");
        assert_eq!(loaded_custom.profile.language, Some(Language::English));
        let custom_decision = eval_music(&loaded_custom);
        assert!(!custom_decision.approved);
        assert_ne!(
            flac_decision.policy_revision,
            custom_decision.policy_revision
        );
    }

    #[test]
    fn audiobook_native_profiles_resolve_without_broadening_or_video_fallback() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE quality_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                source_app TEXT,
                profile_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                score_set TEXT,
                managed_by TEXT
            );
            CREATE TABLE quality_definitions (
                kind TEXT NOT NULL,
                quality_id INTEGER NOT NULL,
                title TEXT NOT NULL,
                min_size REAL NOT NULL,
                max_size REAL NOT NULL,
                preferred_size REAL NOT NULL
            );
            CREATE TABLE custom_formats (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                include_when_renaming INTEGER NOT NULL,
                specs_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                default_score INTEGER,
                managed_by TEXT,
                trash_scores_json TEXT
            );
            CREATE TABLE delay_profiles (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                order_index INTEGER NOT NULL,
                profile_json TEXT NOT NULL
            );
            CREATE TABLE release_profiles (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                enabled INTEGER NOT NULL,
                profile_json TEXT NOT NULL
            );",
        )
        .unwrap();

        let eval_audiobook = |policy: &CanonicalScoringPolicy, format: &str| {
            evaluate_download_decision(&DecisionEvaluationInput {
                release_title: format!("Author - Book Title (2024) [{format}]"),
                protocol: "torrent".to_string(),
                size_bytes: 250_000_000,
                seeders: Some(10),
                peers: Some(2),
                min_seeders: 1,
                age_minutes: 60.0,
                indexer_id: String::new(),
                indexer_priority: 25,
                indexer_flags: IndexerFlags::default(),
                blocklisted: false,
                user_invoked_search: true,
                proper_preference: ProperDownloadTypes::PreferAndUpgrade,
                rules: crate::DecisionRules::new(
                    &policy.profile,
                    &policy.custom_formats,
                    &policy.delay_profile,
                    &policy.release_profiles,
                ),
                item_tags: &[],
                existing_disk: Vec::new(),
                existing_queue: Vec::new(),
                domain: DomainDecisionContext::Catalog {
                    kind: MediaKind::Audiobook,
                    target_revision: "rev-1",
                    format,
                    format_allowed: true,
                    title_matched: true,
                    original_language: None,
                },
            })
        };

        // 1. Both built-in audiobook profile names resolve on an unseeded DB without video items,
        //    preserving exact profile identity in the policy revision digest.
        let native_mp3 =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Audiobook, "audiobook-mp3", true)
                .unwrap();
        assert_eq!(native_mp3.profile.id, "native:audiobook:audiobook-mp3");
        assert_eq!(native_mp3.profile.name, "audiobook-mp3");
        assert_eq!(native_mp3.profile.kind, MediaKind::Audiobook);
        assert!(native_mp3.profile.items.is_empty());
        assert_eq!(native_mp3.profile.language, None);

        let native_m4b =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Audiobook, "audiobook-m4b", true)
                .unwrap();
        assert_eq!(native_m4b.profile.id, "native:audiobook:audiobook-m4b");
        assert_eq!(native_m4b.profile.name, "audiobook-m4b");
        assert_eq!(native_m4b.profile.kind, MediaKind::Audiobook);
        assert!(native_m4b.profile.items.is_empty());
        assert_eq!(native_m4b.profile.language, None);

        let default_ab =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Audiobook, "default", true)
                .unwrap();

        let mp3_decision = eval_audiobook(&native_mp3, "mp3");
        let m4b_decision = eval_audiobook(&native_m4b, "m4b");
        let default_decision = eval_audiobook(&default_ab, "m4b");
        assert!(mp3_decision.approved);
        assert!(m4b_decision.approved);
        assert_ne!(mp3_decision.policy_revision, m4b_decision.policy_revision);
        assert_ne!(
            mp3_decision.policy_revision,
            default_decision.policy_revision
        );

        // 2. Cross-domain fails closed.
        for wrong_kind in [
            MediaKind::Music,
            MediaKind::Book,
            MediaKind::Comic,
            MediaKind::Manga,
            MediaKind::Movie,
            MediaKind::Tv,
        ] {
            assert!(matches!(
                load_canonical_scoring_policy_conn(&conn, wrong_kind, "audiobook-mp3", true),
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                load_canonical_scoring_policy_conn(&conn, wrong_kind, "audiobook-m4b", true),
                Err(MonarrError::Policy(_))
            ));
        }

        // 3. Unknown audiobook profiles fail closed without broadening.
        for unknown in ["unknown-prof", "mp3", "m4b", "audiobooks", "lossless-flac"] {
            assert!(matches!(
                load_canonical_scoring_policy_conn(&conn, MediaKind::Audiobook, unknown, true),
                Err(MonarrError::Policy(_))
            ));
        }

        // 4. Explicit stored profile takes priority over built-in native fallback.
        let mut custom_profile =
            native_catalog_quality_profile(MediaKind::Audiobook, "audiobook-mp3");
        custom_profile.id = "audiobook:custom-mp3".to_string();
        custom_profile.language = Some(Language::English);
        let custom_row = CanonicalQualityProfileRow {
            id: custom_profile.id.clone(),
            name: "audiobook-mp3".to_string(),
            kind: MediaKind::Audiobook,
            source_app: None,
            profile: custom_profile,
            trash_id: None,
            score_set: None,
            managed_by: "user".to_string(),
            updated_at: Utc::now(),
        };
        exec_upsert_quality_profile(&conn, &custom_row).unwrap();

        let loaded_custom =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Audiobook, "audiobook-mp3", true)
                .unwrap();
        assert_eq!(loaded_custom.profile.id, "audiobook:custom-mp3");
        assert_eq!(loaded_custom.profile.language, Some(Language::English));
        let custom_decision = eval_audiobook(&loaded_custom, "mp3");
        assert!(!custom_decision.approved);
        assert_ne!(
            mp3_decision.policy_revision,
            custom_decision.policy_revision
        );
    }

    #[test]
    fn automated_catalog_decision_obeys_configured_delay_profile_and_preserves_policy_revision() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE quality_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                source_app TEXT,
                profile_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                score_set TEXT,
                managed_by TEXT
            );
            CREATE TABLE quality_definitions (
                kind TEXT NOT NULL,
                quality_id INTEGER NOT NULL,
                title TEXT NOT NULL,
                min_size REAL NOT NULL,
                max_size REAL NOT NULL,
                preferred_size REAL NOT NULL
            );
            CREATE TABLE custom_formats (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                include_when_renaming INTEGER NOT NULL,
                specs_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                default_score INTEGER,
                managed_by TEXT,
                trash_scores_json TEXT
            );
            CREATE TABLE delay_profiles (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                order_index INTEGER NOT NULL,
                profile_json TEXT NOT NULL
            );
            CREATE TABLE release_profiles (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                enabled INTEGER NOT NULL,
                profile_json TEXT NOT NULL
            );",
        )
        .unwrap();

        let eval_young_track = |policy: &CanonicalScoringPolicy, user_invoked_search: bool| {
            evaluate_download_decision(&DecisionEvaluationInput {
                release_title: "Miles.Davis.So.What.2024.FLAC-GRP".to_string(),
                protocol: "torrent".to_string(),
                size_bytes: 35_000_000,
                seeders: Some(10),
                peers: Some(2),
                min_seeders: 1,
                age_minutes: 5.0,
                indexer_id: String::new(),
                indexer_priority: 25,
                indexer_flags: IndexerFlags::default(),
                blocklisted: false,
                user_invoked_search,
                proper_preference: ProperDownloadTypes::PreferAndUpgrade,
                rules: crate::DecisionRules::new(
                    &policy.profile,
                    &policy.custom_formats,
                    &policy.delay_profile,
                    &policy.release_profiles,
                ),
                item_tags: &[],
                existing_disk: Vec::new(),
                existing_queue: Vec::new(),
                domain: DomainDecisionContext::Catalog {
                    kind: MediaKind::Music,
                    target_revision: "rev-track-1",
                    format: "flac",
                    format_allowed: true,
                    title_matched: true,
                    original_language: None,
                },
            })
        };

        let baseline_policy =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Music, "default", true).unwrap();
        let baseline_automated = eval_young_track(&baseline_policy, false);
        assert!(baseline_automated.approved);

        let delay_profile = DelayProfile {
            id: "music-delay".to_string(),
            name: "Music Delay".to_string(),
            kind: MediaKind::Music,
            enable_usenet: true,
            enable_torrent: true,
            preferred_protocol: "torrent".to_string(),
            usenet_delay_mins: 0,
            torrent_delay_mins: 60,
            order: 1,
            bypass_if_highest_quality: false,
            bypass_if_above_custom_format_score: false,
            minimum_custom_format_score: 0,
            tags: Vec::new(),
        };
        conn.execute(
            "INSERT INTO delay_profiles (id, kind, order_index, profile_json) VALUES (?1, ?2, ?3, ?4)",
            params![
                delay_profile.id,
                "music",
                delay_profile.order,
                serde_json::to_string(&delay_profile).unwrap()
            ],
        )
        .unwrap();

        let configured_policy =
            load_canonical_scoring_policy_conn(&conn, MediaKind::Music, "default", true).unwrap();
        assert_eq!(configured_policy.delay_profile.torrent_delay_mins, 60);

        let automated = eval_young_track(&configured_policy, false);
        assert!(!automated.approved);
        assert!(automated.temporarily_rejected);
        assert!(automated
            .rejections
            .iter()
            .any(|r| r.reason == DownloadRejectionReason::MinimumAgeDelay));
        assert_ne!(
            automated.policy_revision,
            baseline_automated.policy_revision
        );

        let manual = eval_young_track(&configured_policy, true);
        assert!(manual.approved);
        assert!(manual.rejections.is_empty());
        assert_eq!(manual.policy_revision, automated.policy_revision);
    }

    #[test]
    fn apply_policy_sync_conn_preserves_user_cfs_scrubs_trash_prune_and_rejects_stale_guard() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE kv_settings (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE policy_sync_configs (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                enabled INTEGER NOT NULL,
                source_repo TEXT NOT NULL,
                source_branch TEXT NOT NULL,
                delete_old_custom_formats INTEGER NOT NULL,
                replace_existing_custom_formats INTEGER NOT NULL,
                quality_definition_type TEXT,
                naming_preset_json TEXT NOT NULL,
                quality_profiles_json TEXT NOT NULL,
                custom_formats_json TEXT NOT NULL,
                raw_yaml TEXT,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE quality_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                source_app TEXT,
                profile_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                score_set TEXT,
                managed_by TEXT
            );
            CREATE TABLE custom_formats (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                include_when_renaming INTEGER NOT NULL,
                specs_json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                trash_id TEXT,
                default_score INTEGER,
                managed_by TEXT,
                trash_scores_json TEXT
            );
            CREATE TABLE quality_definitions (
                kind TEXT NOT NULL,
                quality_id INTEGER NOT NULL,
                title TEXT NOT NULL,
                min_size REAL NOT NULL,
                max_size REAL NOT NULL,
                preferred_size REAL NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (kind, quality_id)
            );
            CREATE TABLE naming_configs (
                kind TEXT PRIMARY KEY,
                config_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE policy_sync_state (
                bundle_id TEXT PRIMARY KEY,
                etag TEXT,
                upstream_sha TEXT,
                last_checked_at TEXT NOT NULL,
                last_applied_at TEXT,
                last_diff_json TEXT NOT NULL,
                tree_sha TEXT,
                file_shas_json TEXT
            );",
        )
        .unwrap();

        let cfg = PolicySyncConfigRow {
            id: "recyclarr:movie:main".into(),
            name: "main".into(),
            kind: MediaKind::Movie,
            enabled: true,
            source_repo: "builtin".into(),
            source_branch: "master".into(),
            delete_old_custom_formats: true,
            replace_existing_custom_formats: true,
            quality_definition_type: None,
            naming_preset_json: json!({}),
            quality_profiles_json: json!([{ "name": "HD" }]),
            custom_formats_json: json!([]),
            raw_yaml: None,
            updated_at: Utc::now(),
        };
        write_config(&conn, &cfg).unwrap();

        let specs = CustomFormat::parse_specifications_canonical_or_arr(
            &json!([{
                "name": "Rule",
                "implementation": "ReleaseTitleSpecification",
                "fields": { "value": "Remux" }
            }]),
            MediaKind::Movie,
        )
        .unwrap();

        let user_cf = CanonicalCustomFormatRow {
            id: "cf:user:keep".into(),
            name: "User Rule".into(),
            kind: MediaKind::Movie,
            include_when_renaming: false,
            specifications: specs.clone(),
            trash_id: None,
            default_score: Some(150),
            managed_by: "user".into(),
            trash_scores: BTreeMap::new(),
            updated_at: Utc::now(),
        };
        let trash_cf = CanonicalCustomFormatRow {
            id: "trash:movie:old-tid".into(),
            name: "Old TRaSH Rule".into(),
            kind: MediaKind::Movie,
            include_when_renaming: false,
            specifications: specs,
            trash_id: Some("old-tid".into()),
            default_score: Some(250),
            managed_by: "trash".into(),
            trash_scores: BTreeMap::new(),
            updated_at: Utc::now(),
        };
        exec_upsert_custom_format(&conn, &user_cf).unwrap();
        exec_upsert_custom_format(&conn, &trash_cf).unwrap();

        let mut profile = ArrQualityProfile::preset("HD", MediaKind::Movie);
        profile.format_scores.insert(user_cf.id.clone(), 150);
        profile.format_scores.insert(trash_cf.id.clone(), 250);
        let qp_row = CanonicalQualityProfileRow {
            id: "policy:movie:hd".into(),
            name: "HD".into(),
            kind: MediaKind::Movie,
            source_app: Some("TRaSH-Guides".into()),
            profile,
            trash_id: None,
            score_set: None,
            managed_by: "trash".into(),
            updated_at: Utc::now(),
        };
        exec_upsert_quality_profile(&conn, &qp_row).unwrap();

        let guard = revisions::policy_revision_conn(&conn, &cfg).unwrap();
        let batch = PolicySyncApplyBatch {
            guard: Some(guard.clone()),
            prune_custom_format_ids: vec![
                (user_cf.id.clone(), MediaKind::Movie),
                (trash_cf.id.clone(), MediaKind::Movie),
            ],
            ..Default::default()
        };
        let stats = apply_policy_sync_conn(&mut conn, &batch).unwrap();
        assert_eq!(stats.pruned_custom_formats, 1);
        assert_eq!(stats.scrubbed_profiles, 1);

        let remaining_cfs = query_custom_formats_conn(&conn, Some(MediaKind::Movie)).unwrap();
        assert_eq!(remaining_cfs.len(), 1);
        assert_eq!(remaining_cfs[0].id, user_cf.id);

        let updated_qp = query_quality_profiles_conn(&conn, Some(MediaKind::Movie))
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            updated_qp.profile.format_scores.get(&user_cf.id),
            Some(&150)
        );
        assert!(!updated_qp.profile.format_scores.contains_key(&trash_cf.id));

        // Reusing the pre-commit PolicyRevision guard fails closed without mutating DB.
        let stale_err = apply_policy_sync_conn(
            &mut conn,
            &PolicySyncApplyBatch {
                guard: Some(guard),
                upsert_quality_profiles: vec![qp_row],
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            stale_err.to_string().contains("policy changed during sync"),
            "{stale_err}"
        );
    }

    #[test]
    fn w08_canonical_tags_select_best_delay_profile_across_domains_and_protect_user_formats() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE custom_formats (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                include_when_renaming INTEGER NOT NULL DEFAULT 0,
                specs_json TEXT NOT NULL DEFAULT '[]',
                trash_id TEXT,
                default_score INTEGER,
                managed_by TEXT NOT NULL DEFAULT 'user',
                trash_scores_json TEXT NOT NULL DEFAULT '{}',
                updated_at TEXT NOT NULL
            );
            CREATE TABLE quality_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                source_app TEXT,
                profile_json TEXT NOT NULL DEFAULT '{}',
                trash_id TEXT,
                score_set TEXT,
                managed_by TEXT NOT NULL DEFAULT 'user',
                updated_at TEXT NOT NULL
            );
            CREATE TABLE quality_definitions (
                kind TEXT NOT NULL,
                quality_id INTEGER NOT NULL,
                title TEXT NOT NULL,
                min_size REAL NOT NULL,
                preferred_size REAL NOT NULL,
                max_size REAL NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (kind, quality_id)
            );
            CREATE TABLE naming_configs (
                kind TEXT PRIMARY KEY,
                config_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE delay_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                order_index INTEGER NOT NULL DEFAULT 0,
                profile_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE release_profiles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                profile_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE policy_sync_configs (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                enabled INTEGER NOT NULL,
                source_repo TEXT NOT NULL,
                source_branch TEXT NOT NULL,
                delete_old_custom_formats INTEGER NOT NULL,
                replace_existing_custom_formats INTEGER NOT NULL,
                quality_definition_type TEXT,
                naming_preset_json TEXT NOT NULL,
                quality_profiles_json TEXT NOT NULL,
                custom_formats_json TEXT NOT NULL,
                raw_yaml TEXT,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE policy_bundles (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                source TEXT NOT NULL,
                target_kind TEXT NOT NULL,
                profile_name TEXT NOT NULL,
                custom_format_count INTEGER NOT NULL DEFAULT 0,
                revision TEXT NOT NULL,
                bundle_json TEXT NOT NULL DEFAULT '{}',
                updated_at TEXT NOT NULL
            );
            CREATE TABLE policy_sync_state (
                bundle_id TEXT PRIMARY KEY,
                etag TEXT,
                upstream_sha TEXT,
                last_checked_at TEXT NOT NULL,
                last_applied_at TEXT,
                last_diff_json TEXT NOT NULL,
                tree_sha TEXT,
                file_shas_json TEXT
            );
            CREATE TABLE policy_sync_pins (
                scope_key TEXT PRIMARY KEY NOT NULL,
                source TEXT NOT NULL,
                kind TEXT NOT NULL,
                etag TEXT,
                tree_sha TEXT,
                upstream_revision TEXT NOT NULL,
                content_digest TEXT NOT NULL,
                local_preview_revision TEXT NOT NULL,
                snapshot_json TEXT NOT NULL,
                applied_revision TEXT,
                applied_digest TEXT,
                pinned_at TEXT NOT NULL,
                applied_at TEXT
            );
            CREATE TABLE policy_revision_history (
                id TEXT PRIMARY KEY NOT NULL,
                scope_key TEXT NOT NULL,
                kind TEXT NOT NULL,
                policy_revision TEXT NOT NULL,
                content_digest TEXT NOT NULL,
                source TEXT NOT NULL,
                prior_snapshot_json TEXT NOT NULL,
                superseded_by_revision TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE kv_settings (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE catalog_items (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                title TEXT NOT NULL,
                metadata_json TEXT NOT NULL DEFAULT '{}'
            );
            CREATE TABLE tags (
                id TEXT PRIMARY KEY,
                label TEXT NOT NULL UNIQUE
            );
            CREATE TABLE catalog_tags (
                catalog_item_id TEXT NOT NULL,
                tag_id TEXT NOT NULL,
                PRIMARY KEY (catalog_item_id, tag_id)
            );",
        )
        .unwrap();

        let now = Utc::now();
        for kind in [
            MediaKind::Tv,
            MediaKind::Movie,
            MediaKind::Music,
            MediaKind::Book,
        ] {
            let tagged_dp = serde_json::json!({
                "id": format!("dp:{}:tagged", kind.as_str()),
                "name": "Slow Seed",
                "kind": kind.as_str(),
                "order": 0,
                "enable_usenet": true,
                "enable_torrent": true,
                "preferred_protocol": "usenet",
                "usenet_delay_mins": 0,
                "torrent_delay_mins": 180,
                "bypass_if_highest_quality": false,
                "bypass_if_above_custom_format_score": false,
                "minimum_custom_format_score": 0,
                "tags": ["slow-seed"]
            });
            let default_dp = serde_json::json!({
                "id": format!("dp:{}:default", kind.as_str()),
                "name": "Default",
                "kind": kind.as_str(),
                "order": 1,
                "enable_usenet": true,
                "enable_torrent": true,
                "preferred_protocol": "usenet",
                "usenet_delay_mins": 0,
                "torrent_delay_mins": 15,
                "bypass_if_highest_quality": false,
                "bypass_if_above_custom_format_score": false,
                "minimum_custom_format_score": 0,
                "tags": []
            });
            conn.execute(
                "INSERT INTO delay_profiles (id, name, kind, order_index, profile_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    format!("dp:{}:tagged", kind.as_str()),
                    "Slow Seed",
                    kind.as_str(),
                    0_i64,
                    tagged_dp.to_string(),
                    now.to_rfc3339()
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO delay_profiles (id, name, kind, order_index, profile_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    format!("dp:{}:default", kind.as_str()),
                    "Default",
                    kind.as_str(),
                    1_i64,
                    default_dp.to_string(),
                    now.to_rfc3339()
                ],
            )
            .unwrap();
        }

        // Canonical tag vs spoofed metadata_json["tags"]
        conn.execute(
            "INSERT INTO tags (id, label) VALUES ('t1', 'SLOW-SEED')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO catalog_items (id, kind, title, metadata_json)
             VALUES ('music-1', 'music', 'Tagged Artist', '{\"tags\": [\"wrong-tag\"]}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO catalog_items (id, kind, title, metadata_json)
             VALUES ('book-1', 'book', 'Untagged Book', '{\"tags\": [\"slow-seed\"]}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO catalog_tags (catalog_item_id, tag_id) VALUES ('music-1', 't1')",
            [],
        )
        .unwrap();

        let music_tags = load_item_tags_conn(&conn, "music-1").unwrap();
        let book_tags = load_item_tags_conn(&conn, "book-1").unwrap();
        assert_eq!(music_tags, vec!["SLOW-SEED".to_string()]);
        assert!(book_tags.is_empty());

        for kind in [
            MediaKind::Tv,
            MediaKind::Movie,
            MediaKind::Music,
            MediaKind::Book,
        ] {
            let tagged_pol = load_canonical_scoring_policy_for_tags_conn(
                &conn,
                kind,
                "default",
                &music_tags,
                true,
            )
            .unwrap();
            let untagged_pol = load_canonical_scoring_policy_for_tags_conn(
                &conn, kind, "default", &book_tags, true,
            )
            .unwrap();
            assert_eq!(tagged_pol.delay_profile.torrent_delay_mins, 180);
            assert_eq!(untagged_pol.delay_profile.torrent_delay_mins, 15);
        }

        // Verify delay enforcement differs at 30 minutes age for tagged music vs untagged book
        let music_pol = load_canonical_scoring_policy_for_tags_conn(
            &conn,
            MediaKind::Music,
            "default",
            &music_tags,
            true,
        )
        .unwrap();
        let book_pol = load_canonical_scoring_policy_for_tags_conn(
            &conn,
            MediaKind::Book,
            "default",
            &book_tags,
            true,
        )
        .unwrap();
        let music_dec = evaluate_download_decision(&DecisionEvaluationInput {
            release_title: "Tagged Artist - Tagged Album (2025) [FLAC]".into(),
            protocol: "torrent".into(),
            size_bytes: 300_000_000,
            seeders: Some(10),
            peers: Some(2),
            min_seeders: 1,
            age_minutes: 30.0,
            indexer_id: String::new(),
            indexer_priority: 25,
            indexer_flags: crate::IndexerFlags::default(),
            blocklisted: false,
            user_invoked_search: false,
            proper_preference: crate::ProperDownloadTypes::PreferAndUpgrade,
            rules: crate::DecisionRules::new(
                &music_pol.profile,
                &music_pol.custom_formats,
                &music_pol.delay_profile,
                &music_pol.release_profiles,
            ),
            item_tags: &music_tags,
            existing_disk: Vec::new(),
            existing_queue: Vec::new(),
            domain: crate::DomainDecisionContext::Catalog {
                kind: MediaKind::Music,
                target_revision: "rev-1",
                format: "FLAC",
                format_allowed: true,
                title_matched: true,
                original_language: None,
            },
        });
        assert!(!music_dec.approved);
        assert!(music_dec
            .rejections
            .iter()
            .any(|r| r.reason == DownloadRejectionReason::MinimumAgeDelay));

        let book_dec = evaluate_download_decision(&DecisionEvaluationInput {
            release_title: "Untagged Book - Edition [EPUB]".into(),
            protocol: "torrent".into(),
            size_bytes: 5_000_000,
            seeders: Some(10),
            peers: Some(2),
            min_seeders: 1,
            age_minutes: 30.0,
            indexer_id: String::new(),
            indexer_priority: 25,
            indexer_flags: crate::IndexerFlags::default(),
            blocklisted: false,
            user_invoked_search: false,
            proper_preference: crate::ProperDownloadTypes::PreferAndUpgrade,
            rules: crate::DecisionRules::new(
                &book_pol.profile,
                &book_pol.custom_formats,
                &book_pol.delay_profile,
                &book_pol.release_profiles,
            ),
            item_tags: &book_tags,
            existing_disk: Vec::new(),
            existing_queue: Vec::new(),
            domain: crate::DomainDecisionContext::Catalog {
                kind: MediaKind::Book,
                target_revision: "rev-1",
                format: "EPUB",
                format_allowed: true,
                title_matched: true,
                original_language: None,
            },
        });
        assert!(book_dec.approved, "{:?}", book_dec.rejections);

        // User-owned custom format collision must refuse overwrite cleanly in apply_policy_sync_conn.
        let user_cf = CanonicalCustomFormatRow {
            id: "cf:user:dv".into(),
            name: "DV Boost".into(),
            kind: MediaKind::Movie,
            include_when_renaming: false,
            specifications: Vec::new(),
            trash_id: None,
            default_score: Some(500),
            managed_by: "user".into(),
            trash_scores: BTreeMap::new(),
            updated_at: now,
        };
        exec_upsert_custom_format(&conn, &user_cf).unwrap();

        let colliding_trash_cf = CanonicalCustomFormatRow {
            id: "trash:movie:dv".into(),
            name: "DV Boost".into(),
            kind: MediaKind::Movie,
            include_when_renaming: false,
            specifications: Vec::new(),
            trash_id: Some("dv-tid".into()),
            default_score: Some(100),
            managed_by: "trash".into(),
            trash_scores: BTreeMap::new(),
            updated_at: now,
        };
        let collision_err = apply_policy_sync_conn(
            &mut conn,
            &PolicySyncApplyBatch {
                upsert_custom_formats: vec![colliding_trash_cf],
                upsert_pin: Some(json!({
                    "scope_key": "test:movie",
                    "kind": "movie",
                    "source": "recyclarr",
                    "upstream_revision": "u1",
                    "content_digest": "d1",
                    "local_preview_revision": "r1",
                    "snapshot_json": "{}",
                    "pinned_at": now.to_rfc3339()
                })),
                history_record: Some((
                    "test:movie".into(),
                    MediaKind::Movie,
                    "recyclarr".into(),
                    "d0".into(),
                    "r1".into(),
                )),
                upsert_sync_state: Some(CanonicalPolicySyncStateRow {
                    bundle_id: "test:movie".into(),
                    etag: None,
                    upstream_sha: None,
                    tree_sha: None,
                    file_shas: BTreeMap::new(),
                    last_checked_at: now,
                    last_applied_at: Some(now),
                    last_diff_json: json!({}),
                }),
                ..Default::default()
            },
        )
        .expect_err("must refuse overwriting user-owned custom format");
        assert!(
            collision_err.to_string().contains("user-owned"),
            "{collision_err}"
        );

        // Pin table and history table stay untouched when transaction fails and rolls back.
        let pin_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM policy_sync_pins", [], |r| r.get(0))
            .unwrap();
        let hist_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM policy_revision_history", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(pin_count, 0);
        assert_eq!(hist_count, 0);
    }

    #[test]
    fn custom_formats_arc_cache_reuses_snapshot_and_invalidates_on_upsert_delete_raw_sql_and_rollback(
    ) {
        let conn = Connection::open_in_memory().unwrap();
        let conn_other = Connection::open_in_memory().unwrap();
        let schema = "CREATE TABLE custom_formats (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            kind TEXT NOT NULL,
            include_when_renaming INTEGER NOT NULL DEFAULT 0,
            specs_json TEXT NOT NULL DEFAULT '[]',
            trash_id TEXT,
            default_score INTEGER,
            managed_by TEXT NOT NULL DEFAULT 'user',
            trash_scores_json TEXT NOT NULL DEFAULT '{}',
            updated_at TEXT NOT NULL
        );";
        conn.execute_batch(schema).unwrap();
        conn_other.execute_batch(schema).unwrap();
        let now = Utc::now();

        let cf1 = CanonicalCustomFormatRow {
            id: "cf:movie:remux".into(),
            name: "Remux Tier".into(),
            kind: MediaKind::Movie,
            include_when_renaming: false,
            specifications: Vec::new(),
            trash_id: Some("tid-remux".into()),
            default_score: Some(1500),
            managed_by: "trash".into(),
            trash_scores: BTreeMap::from([("default".into(), 1500)]),
            updated_at: now,
        };
        exec_upsert_custom_format(&conn, &cf1).unwrap();

        let snap_a = query_custom_formats_arc_conn(&conn, Some(MediaKind::Movie)).unwrap();
        let snap_b = query_custom_formats_arc_conn(&conn, Some(MediaKind::Movie)).unwrap();
        let models_a = query_custom_formats_models_arc_conn(&conn, MediaKind::Movie).unwrap();
        let models_b = query_custom_formats_models_arc_conn(&conn, MediaKind::Movie).unwrap();
        assert_eq!(snap_a.len(), 1);
        assert!(
            Arc::ptr_eq(&snap_a, &snap_b) && Arc::ptr_eq(&models_a, &models_b),
            "repeated custom_formats read should share cached Arc allocation"
        );

        // Independent DB connection must stay isolated from `conn`'s cached Arc.
        let other_rows =
            query_custom_formats_arc_conn(&conn_other, Some(MediaKind::Movie)).unwrap();
        assert!(other_rows.is_empty());

        // Rolled-back transaction mutating custom_formats must not poison the committed cache.
        {
            let tx = conn.unchecked_transaction().unwrap();
            tx.execute(
                "INSERT INTO custom_formats (id, name, kind, include_when_renaming, specs_json, updated_at, managed_by, trash_scores_json)
                 VALUES ('cf:rolled-back', 'Ghost', 'movie', 0, '[]', '2026-12-18T00:00:00Z', 'user', '{}')",
                [],
            )
            .unwrap();
            let in_tx = query_custom_formats_arc_conn(&tx, Some(MediaKind::Movie)).unwrap();
            assert_eq!(in_tx.len(), 2);
        }
        let after_rollback = query_custom_formats_arc_conn(&conn, Some(MediaKind::Movie)).unwrap();
        assert_eq!(after_rollback.len(), 1);
        assert!(Arc::ptr_eq(&snap_a, &after_rollback));

        // Direct raw SQL mutation (simulating external policy_revisions/recyclarr reset) must invalidate via temp trigger.
        conn.execute(
            "UPDATE custom_formats SET name = 'Remux Tier Updated' WHERE id = 'cf:movie:remux'",
            [],
        )
        .unwrap();
        let after_raw_upd = query_custom_formats_arc_conn(&conn, Some(MediaKind::Movie)).unwrap();
        assert!(!Arc::ptr_eq(&snap_a, &after_raw_upd));
        assert_eq!(after_raw_upd[0].name, "Remux Tier Updated");

        // Deletion invalidates immediately.
        conn.execute("DELETE FROM custom_formats WHERE id = 'cf:movie:remux'", [])
            .unwrap();
        let after_del = query_custom_formats_conn(&conn, Some(MediaKind::Movie)).unwrap();
        assert!(after_del.is_empty());
    }

    #[test]
    fn compat_row_ids_keep_numeric_suffixes_and_fit_int32() {
        assert_eq!(compat_row_id("sonarr:12"), 12);
        assert_eq!(compat_row_id("monarr:cf:movie:7"), 7);
        assert_eq!(compat_row_id("5"), 5);
        for id in [
            "trash:496f355514737f7d83bf7aa4d24f8169",
            "0b7c3f0e-5d3c-4d7e-9c55-0f3a4f1f2a11",
            "monarr:cf:tv:own format",
            "",
        ] {
            let compat = compat_row_id(id);
            assert!(
                (HASHED_COMPAT_ID_BASE..=i32::MAX as u64).contains(&compat),
                "{id}: {compat}"
            );
        }
    }

    #[test]
    fn stored_arr_profiles_load_with_row_order_and_tag_labels() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"CREATE TABLE tags (id TEXT PRIMARY KEY, label TEXT NOT NULL);
            CREATE TABLE delay_profiles (id TEXT PRIMARY KEY, name TEXT NOT NULL, kind TEXT NOT NULL,
                order_index INTEGER NOT NULL, profile_json TEXT NOT NULL);
            CREATE TABLE release_profiles (id TEXT PRIMARY KEY, name TEXT NOT NULL, kind TEXT NOT NULL,
                enabled INTEGER NOT NULL, profile_json TEXT NOT NULL);
            INSERT INTO tags VALUES ('sonarr:7', '4k'), ('radarr:7', 'other app');
            INSERT INTO delay_profiles VALUES
                ('dp-a', 'As a client sent it', 'tv', 2,
                 '{"id":3,"enableUsenet":false,"preferredProtocol":"torrent","torrentDelay":45,"order":9,"tags":[7]}'),
                ('dp-b', 'Own format', 'tv', 1,
                 '{"enable_usenet":true,"usenet_delay_mins":10,"order":5,"tags":["4k"]}'),
                ('dp-c', 'Broken', 'movie', 1, '{"torrentDelay":"soon"}');
            INSERT INTO release_profiles VALUES
                ('rp-a', 'No CAM', 'tv', 1, '{"id":4,"enabled":true,"ignored":"CAM, TS","tags":[7]}'),
                ('rp-b', 'Off', 'tv', 0, '{"ignored":["x265"]}');"#,
        )
        .unwrap();

        let delays = load_delay_profiles_conn(&conn, MediaKind::Tv, true).unwrap();
        let ids: Vec<&str> = delays.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["dp-b", "dp-a"]);
        assert_eq!(delays[1].torrent_delay_mins, 45);
        assert!(!delays[1].enable_usenet);
        assert_eq!(delays[1].tags, ["4k"]);
        assert_eq!(delays[0].usenet_delay_mins, 10);
        // The row's order decides, not the older number inside the JSON.
        let tags = ["4k".to_string()];
        assert_eq!(DelayProfile::best_for_tags(&delays, &tags).id, "dp-b");
        conn.execute(
            "UPDATE delay_profiles SET order_index = 3 WHERE id = 'dp-b'",
            [],
        )
        .unwrap();
        let delays = load_delay_profiles_conn(&conn, MediaKind::Tv, true).unwrap();
        assert_eq!(DelayProfile::best_for_tags(&delays, &tags).id, "dp-a");

        let releases = load_release_profiles_conn(&conn, MediaKind::Tv, true).unwrap();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].ignored, ["CAM", "TS"]);
        assert_eq!(releases[0].tags, ["4k"]);

        assert!(load_delay_profiles_conn(&conn, MediaKind::Movie, true).is_err());
        assert!(load_delay_profiles_conn(&conn, MediaKind::Movie, false)
            .unwrap()
            .is_empty());
    }
}
