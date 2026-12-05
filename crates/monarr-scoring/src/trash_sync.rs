use crate::custom_formats::{CanonicalCustomFormat, CustomFormat, CustomFormatSpecification};
use crate::decision::{
    evaluate_download_decision, score_explanation_from_decision_with_profile,
    DecisionEvaluationInput, DomainDecisionContext, DownloadDecision,
};
use crate::parser::{parse_episode_title, parse_movie_title};
use crate::profiles::{ArrQualityProfile, DelayProfile, ReleaseProfile};
use crate::quality::{ArrQuality, IndexerFlags, Language, ProperDownloadTypes, QualityDefinition};
use crate::ScoreExplanation;
use chrono::{DateTime, Utc};
use monarr_core::{CatalogItem, MediaKind, MonarrError, Result};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, Row};
use monarr_db::{Database, QualityDefinitionRow};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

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
    pub upsert_custom_formats: Vec<CanonicalCustomFormatRow>,
    pub prune_custom_format_ids: Vec<(String, MediaKind)>,
    pub upsert_quality_profiles: Vec<CanonicalQualityProfileRow>,
    pub upsert_quality_definitions: Vec<QualityDefinitionRow>,
    pub upsert_naming_config: Option<(MediaKind, Value)>,
    pub upsert_sync_state: Option<CanonicalPolicySyncStateRow>,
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

/// Deterministic Sonarr/Radarr v3 compat ID matching `monarr-media::domain_automation::compat_quality_profile_id`.
pub fn compat_quality_profile_id(row_id: &str, prefix: &str, fallback_idx: usize) -> u64 {
    if let Some(rest) = row_id.strip_prefix(prefix) {
        if let Ok(parsed) = rest.parse::<u64>() {
            if parsed > 0 {
                return parsed;
            }
        }
    }
    100 + fallback_idx as u64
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

fn exec_upsert_quality_profile(conn: &Connection, r: &CanonicalQualityProfileRow) -> Result<()> {
    let pj = serde_json::to_string(&r.profile).map_err(|e| MonarrError::Database(e.to_string()))?;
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
    let sql = if kind.is_some() {
        "SELECT id, name, kind, source_app, profile_json, updated_at, trash_id, score_set, managed_by
         FROM quality_profiles WHERE kind = ?1 ORDER BY name ASC"
    } else {
        "SELECT id, name, kind, source_app, profile_json, updated_at, trash_id, score_set, managed_by
         FROM quality_profiles ORDER BY kind ASC, name ASC"
    };
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut out = Vec::new();
    if let Some(k) = kind {
        let rows = stmt
            .query_map(params![k.as_str()], map_quality_profile_row)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
    } else {
        let rows = stmt
            .query_map([], map_quality_profile_row)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        for r in rows {
            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
        }
    }
    Ok(out)
}

fn resolve_profile_in_slice<'a>(
    rows: &'a [CanonicalQualityProfileRow],
    kind: MediaKind,
    id_or_name_or_compat_id: &str,
) -> Option<&'a CanonicalQualityProfileRow> {
    let needle = id_or_name_or_compat_id.trim();
    if needle.is_empty() {
        return None;
    }
    let needle_l = needle.to_ascii_lowercase();
    if let Some(found) = rows.iter().find(|r| r.id == needle) {
        return Some(found);
    }
    if let Some(found) = rows.iter().find(|r| r.id.to_ascii_lowercase() == needle_l) {
        return Some(found);
    }
    if let Some(found) = rows.iter().find(|r| {
        r.trash_id
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case(needle))
    }) {
        return Some(found);
    }
    if let Ok(compat_id) = needle.parse::<u64>() {
        let prefix = if kind == MediaKind::Movie {
            "radarr:"
        } else {
            "sonarr:"
        };
        if let Some((_, found)) = rows
            .iter()
            .enumerate()
            .find(|(idx, r)| compat_quality_profile_id(&r.id, prefix, *idx) == compat_id)
        {
            return Some(found);
        }
    }
    rows.iter()
        .find(|r| r.name.to_ascii_lowercase() == needle_l)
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
        Ok(resolve_profile_in_slice(&rows, kind, &needle).cloned())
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

pub async fn upsert_canonical_quality_profile(
    db: &Database,
    row: &CanonicalQualityProfileRow,
) -> Result<()> {
    let r = row.clone();
    db.with_conn(move |conn| exec_upsert_quality_profile(conn, &r))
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
        if let Some(target) = resolve_profile_in_slice(&rows, kind, &ident) {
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
            let dest = resolve_profile_in_slice(&same_kind_rows, target.kind, dest_ident)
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

pub async fn list_canonical_custom_formats(
    db: &Database,
    kind: Option<MediaKind>,
) -> Result<Vec<CanonicalCustomFormatRow>> {
    db.with_conn(move |conn| {
        let sql = if kind.is_some() {
            "SELECT id, name, kind, include_when_renaming, specs_json, updated_at, trash_id, default_score, managed_by, trash_scores_json
             FROM custom_formats WHERE kind = ?1 ORDER BY name ASC"
        } else {
            "SELECT id, name, kind, include_when_renaming, specs_json, updated_at, trash_id, default_score, managed_by, trash_scores_json
             FROM custom_formats ORDER BY kind ASC, name ASC"
        };
        let mut stmt = conn
            .prepare(sql)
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
    })
    .await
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

pub async fn upsert_policy_sync_config(db: &Database, row: &PolicySyncConfigRow) -> Result<()> {
    let r = row.clone();
    db.with_conn(move |conn| {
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
                r.raw_yaml,
                r.updated_at.to_rfc3339(),
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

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

/// Apply an entire TRaSH / Recyclarr sync batch atomically inside a single SQLite transaction.
pub async fn apply_policy_sync_tx(
    db: &Database,
    batch: &PolicySyncApplyBatch,
) -> Result<PolicySyncApplyStats> {
    let b = batch.clone();
    db.with_conn(move |conn| {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let mut stats = PolicySyncApplyStats::default();

        for cf in &b.upsert_custom_formats {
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
            let cj = serde_json::to_string(cfg_val)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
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

        if let Some(ref state) = b.upsert_sync_state {
            exec_upsert_policy_sync_state(&tx, state)?;
        }

        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(stats)
    })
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
        Ok(report)
    })
    .await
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
    let profile_ident = item.quality_profile.clone();

    let (mut profile, custom_formats, delay_profile, release_profiles) = db
        .with_conn(move |conn| {
            let profiles = query_quality_profiles_conn(conn, Some(kind))?;
            let mut profile = resolve_profile_in_slice(&profiles, kind, &profile_ident)
                .map(|r| r.profile.clone())
                .unwrap_or_else(|| ArrQualityProfile::preset(&profile_ident, kind));

            let mut qd_stmt = conn
                .prepare(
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

            let mut cf_stmt = conn
                .prepare(
                    "SELECT id, name, kind, include_when_renaming, specs_json, updated_at, trash_id, default_score, managed_by, trash_scores_json
                     FROM custom_formats WHERE kind = ?1 ORDER BY name ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let cf_rows = cf_stmt
                .query_map(params![kind.as_str()], map_custom_format_row)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut cfs = Vec::new();
            for c in cf_rows {
                cfs.push(
                    c.map_err(|e| MonarrError::Database(e.to_string()))?
                        .to_custom_format(),
                );
            }

            let mut dp_stmt = conn
                .prepare(
                    "SELECT profile_json FROM delay_profiles WHERE kind = ?1 ORDER BY order_index ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let dp_rows = dp_stmt
                .query_map(params![kind.as_str()], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut delay = DelayProfile::default();
            if let Some(Ok(first_dp)) = dp_rows.into_iter().next() {
                if let Ok(dp) = serde_json::from_str::<DelayProfile>(&first_dp) {
                    delay = dp;
                }
            }

            let mut rp_stmt = conn
                .prepare(
                    "SELECT profile_json FROM release_profiles WHERE kind = ?1 AND enabled = 1",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rp_rows = rp_stmt
                .query_map(params![kind.as_str()], |r| r.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut rps = Vec::new();
            for r in rp_rows {
                if let Ok(s) = r {
                    if let Ok(rp) = serde_json::from_str::<ReleaseProfile>(&s) {
                        rps.push(rp);
                    }
                }
            }

            Ok((profile, cfs, delay, rps))
        })
        .await?;

    // Preserve empty-score fallback clean behavior
    let item_tags: Vec<String> = item
        .metadata_json
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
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
            profile: &profile,
            custom_formats: &custom_formats,
            delay_profile: &delay_profile,
            release_profiles: &release_profiles,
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
            profile: &profile,
            custom_formats: &custom_formats,
            delay_profile: &delay_profile,
            release_profiles: &release_profiles,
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
        score_explanation_from_decision, DownloadRejection, DownloadRejectionReason,
    };
    use crate::quality::QualityModel;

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
}
