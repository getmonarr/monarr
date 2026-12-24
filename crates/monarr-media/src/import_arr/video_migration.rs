//! Reviewed, digest-bound, idempotent detached Sonarr/Radarr migration and owned-only reversal.

use super::ArrSourceKind;
use crate::sonarr_radarr::parse_quality_definition_v3;
use crate::{arr_row_to_catalog_item, is_restricted_catalog_path, MediaManager};
use chrono::{DateTime, Utc};
use monarr_core::config::{ArrAppKind, ArrSourceConfig};
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, ExternalIdRef, ExternalIdScheme, IpScopePolicy,
    MediaKind, MonarrError, NodeStatus, Result, SecretString,
};
use monarr_db::video_migration::{
    sha256_hex, PlannedCatalogItem, PlannedCatalogNode, PlannedCustomFormat,
    PlannedImportExclusion, PlannedMediaFile, PlannedMovieCollection, PlannedNamingConfig,
    PlannedQualityProfile, PlannedTag, VideoMigrationCommitInput, VideoMigrationPlanRecord,
    VideoMigrationPlanSpec,
};
use monarr_db::{
    BlocklistEntryRow, CustomFormatRow, Database, DelayProfileRow, ImportExclusionRow,
    MediaFileDetailsRow, MediaFileEntry, MediaRevision, MovieCollectionRow, QualityProfileRow,
    ReleaseProfileRow, SceneMappingRow,
};
use monarr_scoring::{
    ArrQuality, ArrQualityProfile, CustomFormat, DelayProfile, QualityModel, RadarrNamingConfig,
    ReleaseProfile, Revision, SonarrNamingConfig, UpgradableSpecification,
};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachedVideoReviewSummary {
    pub plan_id: String,
    pub kind: String,
    pub state: String,
    pub source_digest: String,
    pub canonical_root: String,
    pub local_revision_before: String,
    pub planned_items: usize,
    pub skipped_existing_items: usize,
    pub planned_nodes: usize,
    pub planned_files: usize,
    pub planned_rules: usize,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachedVideoApplySummary {
    pub plan_id: String,
    pub kind: String,
    pub state: String,
    pub source_digest: String,
    pub canonical_root: String,
    pub local_revision_before: String,
    pub local_revision_after: String,
    pub idempotent_replay: bool,
    pub applied_items: usize,
    pub skipped_existing_items: usize,
    pub applied_nodes: usize,
    pub applied_files: usize,
    pub applied_rules: usize,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachedVideoReverseSummary {
    pub plan_id: String,
    pub kind: String,
    pub state: String,
    pub already_reversed: bool,
    pub reversed_count: usize,
    pub preserved_modified: usize,
    pub preserved_in_use: usize,
    pub local_revision_after: String,
}

/// Validate a detached Sonarr/Radarr snapshot against `root` and `db`, compute off-actor
/// SHA-256 evidence for every referenced media file, and persist a digest-bound plan in
/// `library_migration_plans` (`state = 'reviewed'`).
pub async fn review_detached_video_migration(
    db: &Database,
    kind: ArrSourceKind,
    root: &Path,
    snapshot: &Path,
) -> Result<DetachedVideoReviewSummary> {
    let (media_kind, app_kind) = match kind {
        ArrSourceKind::Sonarr => (MediaKind::Tv, ArrAppKind::Sonarr),
        ArrSourceKind::Radarr => (MediaKind::Movie, ArrAppKind::Radarr),
        ArrSourceKind::Prowlarr => {
            return Err(MonarrError::Policy(
                "prowlarr is not supported for detached video migration".into(),
            ));
        }
    };
    let approved_root = validate_approved_root(root, "root")?;
    let canonical_root_str = approved_root.to_string_lossy().to_string();

    let (snapshot_bytes, source_digest) = read_bounded_snapshot_bytes_and_digest(snapshot).await?;
    let root_val: Value = serde_json::from_slice(&snapshot_bytes)
        .map_err(|_| MonarrError::Parse("arr snapshot must be a valid JSON object".into()))?;
    reject_unsecured_urls_and_credentials(&root_val)?;

    let obj = root_val
        .as_object()
        .ok_or_else(|| MonarrError::Parse("arr snapshot must be a valid JSON object".into()))?;
    validate_top_level_shape(kind, obj)?;

    let local_revision_before = db
        .compute_video_migration_local_revision(media_kind)
        .await?;

    let src = synthetic_arr_source(kind);
    let now = Utc::now();

    let quality_profiles_raw = optional_object_array(obj, "qualityprofile")?;
    let quality_definitions_raw = optional_object_array(obj, "qualitydefinition")?;
    let custom_formats_raw = optional_object_array(obj, "customformat")?;
    let delay_profiles_raw = optional_object_array(obj, "delayprofile")?;
    let release_profiles_raw = optional_object_array(obj, "releaseprofile")?;
    let tags_raw = optional_object_array(obj, "tag")?;
    let naming_cfg_raw = optional_object(obj, "naming")?;
    let blocklist_raw = optional_blocklist_object(obj)?;

    let tag_map = parse_tag_map(&tags_raw)?;
    let mut profile_names = parse_profile_names(&quality_profiles_raw)?;
    check_unique_positive_ids(&quality_definitions_raw, "qualitydefinition")?;
    check_unique_positive_ids(&custom_formats_raw, "customformat")?;
    check_unique_positive_ids(&delay_profiles_raw, "delayprofile")?;
    check_unique_positive_ids(&release_profiles_raw, "releaseprofile")?;

    let existing_db_profiles = db.list_quality_profiles(Some(media_kind)).await?;
    for p in &existing_db_profiles {
        if let Some(suffix) = p.id.strip_prefix(&format!("{}:", src.id)) {
            if let Ok(num) = suffix.parse::<u64>() {
                profile_names.entry(num).or_insert_with(|| p.name.clone());
            }
        }
    }

    let mut spec = VideoMigrationPlanSpec::default();

    // Planned Tags
    let mut planned_tag_entries: Vec<(u64, String)> =
        tag_map.iter().map(|(&id, lbl)| (id, lbl.clone())).collect();
    planned_tag_entries.sort_by_key(|(id, _)| *id);
    for (id_num, label) in planned_tag_entries {
        spec.tags.push(PlannedTag {
            id: format!("{}:{id_num}", src.id),
            label,
            arr_id: Some(id_num),
        });
    }

    // Planned Quality Definitions
    for qd_val in &quality_definitions_raw {
        if let Some(qd) = parse_quality_definition_v3(qd_val, media_kind, now) {
            spec.quality_definitions.push(qd);
        }
    }

    // Planned Custom Formats
    let mut cf_name_map: HashMap<u64, String> = HashMap::new();
    for cf_val in &custom_formats_raw {
        if let (Some(id), Some(name)) = (
            cf_val.get("id").and_then(Value::as_u64),
            cf_val.get("name").and_then(Value::as_str),
        ) {
            cf_name_map.insert(id, name.to_string());
        }
        if let Ok(ccf) = CustomFormat::from_canonical_or_arr_json(cf_val, media_kind) {
            let cf = ccf.format;
            let default_score = cf.default_score.map(i64::from);
            spec.custom_formats.push(PlannedCustomFormat {
                row: CustomFormatRow {
                    id: format!("{}:{}", src.id, cf.id),
                    name: cf.name,
                    kind: media_kind,
                    include_when_renaming: cf.include_when_renaming,
                    specs_json: serde_json::to_value(&cf.specifications).unwrap_or_default(),
                    updated_at: now,
                },
                trash_id: ccf.trash_id,
                default_score,
                trash_scores_json: serde_json::to_value(&ccf.trash_scores).unwrap_or_default(),
            });
        }
    }

    // Planned Quality Profiles
    for qp_val in &quality_profiles_raw {
        let arr_id = qp_val.get("id").and_then(Value::as_u64).filter(|&v| v > 0);
        let parsed = ArrQualityProfile::from_arr_v3_json(qp_val, media_kind, &cf_name_map, &src.id)
            .or_else(|| {
                let raw_id = arr_id
                    .map(|n| format!("{}:{n}", src.id))
                    .unwrap_or_default();
                let raw_name = qp_val
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("Default");
                ArrQualityProfile::from_canonical_or_legacy_json(
                    qp_val, &raw_id, raw_name, media_kind,
                )
                .ok()
            });
        if let Some(qp) = parsed {
            spec.quality_profiles.push(PlannedQualityProfile {
                row: QualityProfileRow {
                    compat_id: 0,
                    id: qp.id.clone(),
                    name: qp.name.clone(),
                    kind: media_kind,
                    source_app: Some(src.id.clone()),
                    profile_json: serde_json::to_value(&qp).unwrap_or_default(),
                    updated_at: now,
                },
                arr_id,
                trash_id: qp_val
                    .get("trashId")
                    .or_else(|| qp_val.get("trash_id"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                score_set: qp_val
                    .get("scoreSet")
                    .or_else(|| qp_val.get("score_set"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            });
        }
    }

    // Planned Delay Profiles
    for dp_val in &delay_profiles_raw {
        if let Some(dp) = DelayProfile::from_arr_v3_json(dp_val, media_kind, &tag_map, &src.id) {
            spec.delay_profiles.push(DelayProfileRow {
                id: dp.id.clone(),
                name: dp.name.clone(),
                kind: media_kind,
                order_index: dp.order,
                profile_json: serde_json::to_value(&dp).unwrap_or_default(),
                updated_at: now,
            });
        }
    }

    // Planned Release Profiles
    for rp_val in &release_profiles_raw {
        if let Some(rp) = ReleaseProfile::from_arr_v3_json(rp_val, media_kind, &tag_map, &src.id) {
            spec.release_profiles.push(ReleaseProfileRow {
                id: rp.id.clone(),
                name: rp.name.clone(),
                kind: media_kind,
                enabled: rp.enabled,
                profile_json: serde_json::to_value(&rp).unwrap_or_default(),
                updated_at: now,
            });
        }
    }

    // Planned Naming Config
    if naming_cfg_raw.is_object() {
        let cfg_val = if media_kind == MediaKind::Movie {
            RadarrNamingConfig::from_arr_v3_json(&naming_cfg_raw)
                .map(|nc| serde_json::to_value(&nc).unwrap_or_default())
        } else {
            SonarrNamingConfig::from_arr_v3_json(&naming_cfg_raw)
                .map(|nc| serde_json::to_value(&nc).unwrap_or_default())
        };
        if let Some(config_json) = cfg_val {
            spec.naming_config = Some(PlannedNamingConfig {
                kind: media_kind,
                config_json,
            });
        }
    }

    // Existing DB state for matching
    let existing_items = db.list_catalog_items(Some(media_kind)).await?;
    let existing_item_map: HashMap<String, CatalogItem> = existing_items
        .iter()
        .map(|i| (i.id.clone(), i.clone()))
        .collect();
    let existing_files = db.list_media_files_including_superseded(None).await?;
    let mut existing_inodes: HashMap<(u64, u64), String> = HashMap::new();
    let mut existing_files_by_path: HashMap<PathBuf, MediaFileEntry> = HashMap::new();
    for f in existing_files {
        if f.ino != 0 {
            existing_inodes.insert((f.dev, f.ino), f.catalog_item_id.clone());
        }
        existing_files_by_path.insert(f.path.clone(), f);
    }

    let mut combined_profiles: Vec<QualityProfileRow> = existing_db_profiles;
    for qp in &spec.quality_profiles {
        if !combined_profiles
            .iter()
            .any(|p| p.id == qp.row.id || p.name.eq_ignore_ascii_case(&qp.row.name))
        {
            combined_profiles.push(qp.row.clone());
        }
    }
    let mut combined_qdefs = db.list_quality_definitions(media_kind).await?;
    for qd in &spec.quality_definitions {
        if !combined_qdefs.iter().any(|d| d.quality_id == qd.quality_id) {
            combined_qdefs.push(qd.clone());
        }
    }

    let parent_key = if kind == ArrSourceKind::Sonarr {
        "series"
    } else {
        "movie"
    };
    let parent_rows = require_object_array(obj, parent_key)?;

    let mut seen_arr_ids: HashSet<u64> = HashSet::new();
    let mut seen_item_ids: HashSet<String> = HashSet::new();
    let mut seen_imdb_ids: HashSet<String> = HashSet::new();
    let mut seen_item_paths: Vec<PathBuf> = Vec::new();
    let mut seen_file_paths: HashSet<PathBuf> = HashSet::new();
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();

    struct ResolvedParent {
        norm_row: Value,
        item: CatalogItem,
        preexisting_id: Option<String>,
        canon_dir: PathBuf,
    }
    let mut resolved_parents: Vec<ResolvedParent> = Vec::with_capacity(parent_rows.len());
    let mut parent_id_to_index: HashMap<u64, usize> = HashMap::new();

    for row in &parent_rows {
        if super::is_restricted_or_path_alias_row(row) {
            return Err(MonarrError::Policy(
                "restricted catalog row rejected in video migration".into(),
            ));
        }
        let arr_id = row
            .get("id")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| {
                MonarrError::Parse(format!("{parent_key} row requires positive integer id"))
            })?;
        if !seen_arr_ids.insert(arr_id) {
            return Err(MonarrError::Policy(format!(
                "duplicate {parent_key} id {arr_id}"
            )));
        }
        let raw_path = row
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Parse(format!("{parent_key} row {arr_id} requires non-empty path"))
            })?;
        let canon_item_path = validate_contained_dir(&approved_root, Path::new(raw_path), false)?;
        if seen_item_paths.iter().any(|p| {
            p == &canon_item_path
                || p.starts_with(&canon_item_path)
                || canon_item_path.starts_with(p)
        }) {
            return Err(MonarrError::Policy(format!(
                "duplicate or overlapping {parent_key} path"
            )));
        }
        seen_item_paths.push(canon_item_path.clone());

        if let Some(rf) = row
            .get("rootFolderPath")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_contained_dir(&approved_root, Path::new(rf), true)?;
        }

        if let Some(imdb) = row
            .get("imdbId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !seen_imdb_ids.insert(imdb.to_ascii_lowercase()) {
                return Err(MonarrError::Policy(format!(
                    "duplicate imdbId '{imdb}' in {parent_key}"
                )));
            }
        }

        let mut norm_row = row.clone();
        if let Some(map) = norm_row.as_object_mut() {
            map.insert(
                "path".to_string(),
                Value::String(canon_item_path.to_string_lossy().to_string()),
            );
        }

        let mut candidate = arr_row_to_catalog_item(&src, app_kind, &norm_row, &profile_names, now)
            .ok_or_else(|| MonarrError::Parse(format!("invalid {parent_key} row {arr_id}")))?;

        let matches: Vec<&CatalogItem> = existing_items
            .iter()
            .filter(|existing| {
                catalog_items_match_for_migration(existing, &candidate, &canon_item_path)
            })
            .collect();
        if matches.len() > 1 {
            return Err(MonarrError::Policy(format!(
                "ambiguous existing catalog item matches for {parent_key} {arr_id}"
            )));
        }

        let preexisting_id = if let Some(existing) = matches.into_iter().next() {
            candidate.id = existing.id.clone();
            candidate.monitored = existing.monitored;
            candidate.quality_profile = existing.quality_profile.clone();
            candidate.root_path = existing.root_path.clone();
            candidate.status = existing.status.clone();
            candidate.title = existing.title.clone();
            candidate.created_at = existing.created_at;
            Some(existing.id.clone())
        } else {
            None
        };

        if !seen_item_ids.insert(candidate.id.clone()) {
            return Err(MonarrError::Policy(format!(
                "conflicting catalog item id '{}'",
                candidate.id
            )));
        }

        let ext_ids = collect_external_ids(&norm_row, &candidate.id, kind);
        let tag_labels = resolve_row_tag_labels(&norm_row, &tag_map);

        spec.items.push(PlannedCatalogItem {
            item: candidate.clone(),
            arr_id,
            preexisting_id: preexisting_id.clone(),
            tag_labels,
            external_ids: ext_ids,
        });
        parent_id_to_index.insert(arr_id, resolved_parents.len());
        resolved_parents.push(ResolvedParent {
            norm_row,
            item: candidate,
            preexisting_id,
            canon_dir: canon_item_path,
        });
    }

    match kind {
        ArrSourceKind::Sonarr => {
            let episodes_arr = optional_object_array(obj, "episode")?;
            let epfiles_arr = optional_object_array(obj, "episodefile")?;
            let exclusions_arr =
                optional_object_array_any(obj, &["exclusions", "importExclusions"])?;
            let extra_scene_mappings = optional_object_array_any(
                obj,
                &["sceneMappings", "scenemapping", "scene_mappings"],
            )?;

            // Exclusions for Sonarr
            let mut seen_excl_tvdb = HashSet::new();
            for ex in &exclusions_arr {
                if super::is_restricted_or_path_alias_row(ex) {
                    return Err(MonarrError::Policy(
                        "restricted sonarr exclusion row rejected".into(),
                    ));
                }
                let tvdb_id = ex
                    .get("tvdbId")
                    .and_then(Value::as_u64)
                    .filter(|&id| id > 0)
                    .ok_or_else(|| {
                        MonarrError::Parse("sonarr exclusion requires positive tvdbId".into())
                    })?;
                if !seen_excl_tvdb.insert(tvdb_id) {
                    return Err(MonarrError::Policy(format!(
                        "duplicate sonarr exclusion tvdbId {tvdb_id}"
                    )));
                }
                let title = ex
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Excluded Series")
                    .to_string();
                spec.import_exclusions.push(PlannedImportExclusion {
                    row: ImportExclusionRow {
                        id: format!("{}:ex:{tvdb_id}", src.id),
                        kind: MediaKind::Tv,
                        external_id: tvdb_id.to_string(),
                        title,
                        year: ex
                            .get("year")
                            .and_then(Value::as_u64)
                            .and_then(|y| u16::try_from(y).ok()),
                        created_at: now,
                    },
                    arr_id: ex.get("id").and_then(Value::as_u64).filter(|&v| v > 0),
                });
            }

            // Scene mappings from series alternateTitles + optional top-level sceneMappings
            let mut seen_sm_ids = HashSet::new();
            for parent in &resolved_parents {
                let Some(tvdb_id) = parent
                    .norm_row
                    .get("tvdbId")
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0)
                else {
                    continue;
                };
                if let Some(alts) = parent
                    .norm_row
                    .get("alternateTitles")
                    .and_then(Value::as_array)
                {
                    for alt in alts {
                        if super::is_restricted_or_path_alias_row(alt) {
                            return Err(MonarrError::Policy(
                                "restricted alternateTitle row rejected".into(),
                            ));
                        }
                        let Some(alt_title) = alt
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        let season_number = alt
                            .get("seasonNumber")
                            .and_then(Value::as_i64)
                            .filter(|&n| n >= 0)
                            .map(|n| n as i32);
                        let scene_season_number = alt
                            .get("sceneSeasonNumber")
                            .and_then(Value::as_i64)
                            .filter(|&n| n >= 0)
                            .map(|n| n as i32);
                        let scene_origin = alt
                            .get("sceneOrigin")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned);
                        let sm_id = format!(
                            "sonarr:sm:{}",
                            &sha256_hex(
                                format!(
                                    "{tvdb_id}:{}:{season_number:?}:{scene_season_number:?}",
                                    alt_title.to_ascii_lowercase()
                                )
                                .as_bytes()
                            )[..16]
                        );
                        if seen_sm_ids.insert(sm_id.clone()) {
                            spec.scene_mappings.push(SceneMappingRow {
                                id: sm_id,
                                tvdb_id,
                                title: parent.item.title.clone(),
                                parse_term: alt_title.to_string(),
                                search_term: alt_title.to_string(),
                                season_number,
                                scene_season_number,
                                scene_origin,
                                updated_at: now,
                            });
                        }
                    }
                }
            }
            for sm_val in &extra_scene_mappings {
                if super::is_restricted_or_path_alias_row(sm_val) {
                    return Err(MonarrError::Policy(
                        "restricted sceneMapping row rejected".into(),
                    ));
                }
                let Some(tvdb_id) = sm_val
                    .get("tvdbId")
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0)
                else {
                    continue;
                };
                let parse_term = sm_val
                    .get("parseTerm")
                    .or_else(|| sm_val.get("title"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        MonarrError::Parse(
                            "sceneMapping requires non-empty parseTerm or title".into(),
                        )
                    })?;
                let search_term = sm_val
                    .get("searchTerm")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(parse_term);
                let title = sm_val
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(parse_term);
                let season_number = sm_val
                    .get("seasonNumber")
                    .and_then(Value::as_i64)
                    .filter(|&n| n >= 0)
                    .map(|n| n as i32);
                let scene_season_number = sm_val
                    .get("sceneSeasonNumber")
                    .and_then(Value::as_i64)
                    .filter(|&n| n >= 0)
                    .map(|n| n as i32);
                let scene_origin = sm_val
                    .get("sceneOrigin")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let sm_id = format!(
                    "sonarr:sm:{}",
                    &sha256_hex(
                        format!(
                            "{tvdb_id}:{}:{season_number:?}:{scene_season_number:?}",
                            parse_term.to_ascii_lowercase()
                        )
                        .as_bytes()
                    )[..16]
                );
                if seen_sm_ids.insert(sm_id.clone()) {
                    spec.scene_mappings.push(SceneMappingRow {
                        id: sm_id,
                        tvdb_id,
                        title: title.to_string(),
                        parse_term: parse_term.to_string(),
                        search_term: search_term.to_string(),
                        season_number,
                        scene_season_number,
                        scene_origin,
                        updated_at: now,
                    });
                }
            }

            // Validate & hash episodefiles off-actor
            let mut epfile_series: HashMap<u64, u64> = HashMap::new();
            let mut ep_file_by_arr_id: HashMap<u64, (String, QualityModel, i32, bool)> =
                HashMap::new();
            let mut file_index_by_id: HashMap<String, usize> = HashMap::new();

            for ef in &epfiles_arr {
                if super::is_restricted_or_path_alias_row(ef) {
                    return Err(MonarrError::Policy(
                        "restricted episodefile row rejected".into(),
                    ));
                }
                let ef_id = ef
                    .get("id")
                    .and_then(Value::as_u64)
                    .filter(|&id| id > 0)
                    .ok_or_else(|| {
                        MonarrError::Parse("episodefile requires positive integer id".into())
                    })?;
                let series_id = ef
                    .get("seriesId")
                    .and_then(Value::as_u64)
                    .filter(|&id| id > 0)
                    .ok_or_else(|| {
                        MonarrError::Parse("episodefile requires positive seriesId".into())
                    })?;
                let Some(&parent_idx) = parent_id_to_index.get(&series_id) else {
                    return Err(MonarrError::Policy(format!(
                        "episodefile {ef_id} references unknown seriesId {series_id}"
                    )));
                };
                if epfile_series.insert(ef_id, series_id).is_some() {
                    return Err(MonarrError::Policy(format!(
                        "duplicate episodefile id {ef_id}"
                    )));
                }

                let declared_size = parse_positive_size(ef.get("size"), "episodefile")?;
                let parent = &resolved_parents[parent_idx];
                let raw_file_path = resolve_row_file_path(ef, &parent.canon_dir)?;
                let (canon_file, dev, ino) = validate_contained_regular_file(
                    &approved_root,
                    &parent.canon_dir,
                    &raw_file_path,
                    declared_size,
                )?;
                if !seen_file_paths.insert(canon_file.clone()) || !seen_inodes.insert((dev, ino)) {
                    return Err(MonarrError::Policy(
                        "duplicate media file mapping in snapshot".into(),
                    ));
                }
                if let Some(owner) = existing_inodes.get(&(dev, ino)) {
                    if owner != &parent.item.id {
                        return Err(MonarrError::Policy(
                            "media file inode belongs to a different catalog item".into(),
                        ));
                    }
                }

                let existing_mf = existing_files_by_path.get(&canon_file);
                if let Some(ex) = existing_mf {
                    if ex.catalog_item_id != parent.item.id
                        || ex.size_bytes != declared_size
                        || ex.dev != dev
                        || ex.ino != ino
                    {
                        return Err(MonarrError::Policy(
                            "existing media file collision at episodefile path".into(),
                        ));
                    }
                }

                let mf_id = existing_mf
                    .map(|ex| ex.id.clone())
                    .unwrap_or_else(|| format!("sonarr:ef:{ef_id}"));
                let preexisting_mf_id = existing_mf.map(|ex| ex.id.clone());

                let qname = ef
                    .pointer("/quality/quality/name")
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown")
                    .to_string();
                let qid = ef
                    .pointer("/quality/quality/id")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let qrev = Revision {
                    version: ef
                        .pointer("/quality/revision/version")
                        .and_then(Value::as_u64)
                        .unwrap_or(1) as u32,
                    real: ef
                        .pointer("/quality/revision/real")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32,
                    is_repack: ef
                        .pointer("/quality/revision/isRepack")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                let qm = QualityModel {
                    quality: ArrQuality::from_sonarr_id(qid),
                    revision: qrev,
                };
                let cf_score = ef
                    .get("customFormatScore")
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32;

                let entry = MediaFileEntry {
                    id: mf_id.clone(),
                    catalog_item_id: parent.item.id.clone(),
                    path: canon_file,
                    size_bytes: declared_size,
                    dev,
                    ino,
                    quality_label: qname,
                    score: cf_score,
                    source_info_hash: None,
                    imported_at: now,
                };
                let rev = db.capture_file_revision(&entry).await?;
                let details = MediaFileDetailsRow {
                    media_file_id: mf_id.clone(),
                    node_ids: Vec::new(),
                    quality_json: serde_json::to_value(&qm).unwrap_or_default(),
                    custom_formats_json: ef
                        .get("customFormats")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                    release_group: ef
                        .get("releaseGroup")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    scene_name: ef
                        .get("sceneName")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    edition: None,
                    languages_json: ef.get("languages").cloned().unwrap_or_else(|| json!([])),
                    original_file_path: ef
                        .get("originalFilePath")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    updated_at: now,
                };

                ep_file_by_arr_id.insert(
                    ef_id,
                    (mf_id.clone(), qm, cf_score, preexisting_mf_id.is_some()),
                );
                file_index_by_id.insert(mf_id.clone(), spec.files.len());
                spec.files.push(PlannedMediaFile {
                    file: entry,
                    details,
                    sha256_hex: rev.sha256(),
                    arr_id: Some(ef_id),
                    preexisting_id: preexisting_mf_id,
                });
            }

            // Load existing nodes for any pre-existing series so special numbering & overrides survive
            let mut existing_nodes_by_item: HashMap<String, Vec<CatalogNode>> = HashMap::new();
            for parent in &resolved_parents {
                if parent.preexisting_id.is_some() {
                    let nodes = db.list_catalog_nodes(&parent.item.id).await?;
                    existing_nodes_by_item.insert(parent.item.id.clone(), nodes);
                }
            }

            // Plan Seasons / Specials per series
            let mut season_node_id_map: HashMap<(String, i32), String> = HashMap::new();
            let mut seen_node_ids: HashSet<String> = HashSet::new();
            for parent in &resolved_parents {
                let existing_nodes = existing_nodes_by_item
                    .get(&parent.item.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if let Some(seasons) = parent.norm_row.get("seasons").and_then(Value::as_array) {
                    for s in seasons {
                        let Some(s_num_i64) = s.get("seasonNumber").and_then(Value::as_i64) else {
                            continue;
                        };
                        let s_num = s_num_i64 as i32;
                        let matched = existing_nodes.iter().find(|n| {
                            matches!(
                                n.node_kind,
                                CatalogNodeKind::Season | CatalogNodeKind::Special
                            ) && n.index_number == Some(s_num)
                        });
                        if let Some(ex) = matched {
                            season_node_id_map
                                .insert((parent.item.id.clone(), s_num), ex.id.clone());
                            if seen_node_ids.insert(ex.id.clone()) {
                                spec.nodes.push(PlannedCatalogNode {
                                    node: ex.clone(),
                                    arr_id: None,
                                    preexisting_id: Some(ex.id.clone()),
                                });
                            }
                        } else {
                            let node_id = format!("{}:s{s_num:02}", parent.item.id);
                            season_node_id_map
                                .insert((parent.item.id.clone(), s_num), node_id.clone());
                            if seen_node_ids.insert(node_id.clone()) {
                                let mon =
                                    s.get("monitored").and_then(Value::as_bool).unwrap_or(true);
                                spec.nodes.push(PlannedCatalogNode {
                                    node: CatalogNode {
                                        id: node_id,
                                        catalog_item_id: parent.item.id.clone(),
                                        parent_node_id: None,
                                        node_kind: if s_num == 0 {
                                            CatalogNodeKind::Special
                                        } else {
                                            CatalogNodeKind::Season
                                        },
                                        index_number: Some(s_num),
                                        secondary_index: None,
                                        title: if s_num == 0 {
                                            "Specials".to_string()
                                        } else {
                                            format!("Season {s_num:02}")
                                        },
                                        monitored: mon,
                                        air_or_release_at: None,
                                        status: if mon {
                                            NodeStatus::Wanted
                                        } else {
                                            NodeStatus::Unmonitored
                                        },
                                        cutoff_met: false,
                                        domain_meta: json!({}),
                                        created_at: now,
                                        updated_at: now,
                                    },
                                    arr_id: None,
                                    preexisting_id: None,
                                });
                            }
                        }
                    }
                }
            }

            // Plan Episodes (matching specials by sonarr_episode_id/tvdb_id before (season, episode))
            let mut seen_ep_ids: HashSet<u64> = HashSet::new();
            let mut seen_ep_coords: HashSet<(u64, i64, i64)> = HashSet::new();
            let mut file_to_nodes: HashMap<String, Vec<String>> = HashMap::new();

            for ep in &episodes_arr {
                if super::is_restricted_or_path_alias_row(ep) {
                    return Err(MonarrError::Policy(
                        "restricted episode row rejected".into(),
                    ));
                }
                let series_id = ep
                    .get("seriesId")
                    .and_then(Value::as_u64)
                    .filter(|&id| id > 0)
                    .ok_or_else(|| {
                        MonarrError::Parse("episode requires positive seriesId".into())
                    })?;
                let Some(&parent_idx) = parent_id_to_index.get(&series_id) else {
                    return Err(MonarrError::Policy(format!(
                        "episode references unknown seriesId {series_id}"
                    )));
                };
                let ep_arr_id = ep.get("id").and_then(Value::as_u64);
                if let Some(ep_id) = ep_arr_id {
                    if ep_id == 0 || !seen_ep_ids.insert(ep_id) {
                        return Err(MonarrError::Policy(format!(
                            "invalid or duplicate episode id {ep_id}"
                        )));
                    }
                }
                let s_num = ep
                    .get("seasonNumber")
                    .and_then(Value::as_i64)
                    .filter(|&n| n >= 0)
                    .ok_or_else(|| {
                        MonarrError::Parse("episode requires non-negative seasonNumber".into())
                    })?;
                let e_num = ep
                    .get("episodeNumber")
                    .and_then(Value::as_i64)
                    .filter(|&n| n >= 0)
                    .ok_or_else(|| {
                        MonarrError::Parse("episode requires non-negative episodeNumber".into())
                    })?;
                if !seen_ep_coords.insert((series_id, s_num, e_num)) {
                    return Err(MonarrError::Policy(format!(
                        "duplicate episode mapping S{s_num:02}E{e_num:02} for series {series_id}"
                    )));
                }

                let has_file = ep.get("hasFile").and_then(Value::as_bool).unwrap_or(false);
                let ef_id_opt = ep.get("episodeFileId").and_then(Value::as_u64);
                if has_file {
                    let ef_id = ef_id_opt.filter(|&id| id > 0).ok_or_else(|| {
                        MonarrError::Policy(
                            "episode hasFile=true without valid episodeFileId".into(),
                        )
                    })?;
                    let Some(&ef_series_id) = epfile_series.get(&ef_id) else {
                        return Err(MonarrError::Policy(format!(
                            "episode references missing episodeFileId {ef_id}"
                        )));
                    };
                    if ef_series_id != series_id {
                        return Err(MonarrError::Policy(format!(
                            "cross-series leak: episode in series {series_id} references episodeFileId {ef_id} from series {ef_series_id}"
                        )));
                    }
                } else if ef_id_opt.is_some_and(|id| id > 0) {
                    return Err(MonarrError::Policy(
                        "episode hasFile=false with non-zero episodeFileId".into(),
                    ));
                }

                let parent = &resolved_parents[parent_idx];
                let existing_nodes = existing_nodes_by_item
                    .get(&parent.item.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let ep_tvdb_id = ep.get("tvdbId").and_then(Value::as_u64).filter(|&v| v > 0);
                let matched_node = match_existing_episode_node(
                    existing_nodes,
                    &parent.item.id,
                    ep_arr_id.filter(|&v| v > 0),
                    ep_tvdb_id,
                    s_num as i32,
                    e_num as i32,
                );

                let linked_file = ef_id_opt
                    .filter(|&v| v > 0)
                    .and_then(|id| ep_file_by_arr_id.get(&id));
                let mf_id_opt = linked_file.map(|(id, _, _, _)| id.clone());

                if let Some(ex_node) = matched_node {
                    if !seen_node_ids.insert(ex_node.id.clone()) {
                        return Err(MonarrError::Policy(format!(
                            "multiple snapshot episodes matched existing node '{}'",
                            ex_node.id
                        )));
                    }
                    if let Some((mf_id, _, _, is_preexisting_file)) = linked_file {
                        if !*is_preexisting_file {
                            file_to_nodes
                                .entry(mf_id.clone())
                                .or_default()
                                .push(ex_node.id.clone());
                        }
                    }
                    spec.nodes.push(PlannedCatalogNode {
                        node: ex_node.clone(),
                        arr_id: ep_arr_id.filter(|&v| v > 0),
                        preexisting_id: Some(ex_node.id.clone()),
                    });
                } else {
                    let s_i32 = s_num as i32;
                    let e_i32 = e_num as i32;
                    let node_id = format!("{}:s{s_i32:02}e{e_i32:02}", parent.item.id);
                    if !seen_node_ids.insert(node_id.clone()) {
                        return Err(MonarrError::Policy(format!(
                            "duplicate catalog node id '{node_id}'"
                        )));
                    }
                    if let Some((mf_id, _, _, is_preexisting_file)) = linked_file {
                        if !*is_preexisting_file {
                            file_to_nodes
                                .entry(mf_id.clone())
                                .or_default()
                                .push(node_id.clone());
                        }
                    }
                    let arr_profile = MediaManager::resolve_arr_quality_profile_from_rows(
                        MediaKind::Tv,
                        &parent.item.quality_profile,
                        &combined_profiles,
                        &combined_qdefs,
                    );
                    let cutoff_met = linked_file
                        .map(|(_, qm, _, _)| {
                            !UpgradableSpecification::quality_cutoff_not_met(&arr_profile, qm, None)
                        })
                        .unwrap_or(false);
                    let mon = ep.get("monitored").and_then(Value::as_bool).unwrap_or(true);
                    let air_utc = ep
                        .get("airDateUtc")
                        .and_then(Value::as_str)
                        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                        .map(|d| d.with_timezone(&Utc));
                    let parent_node_id = season_node_id_map
                        .get(&(parent.item.id.clone(), s_i32))
                        .cloned()
                        .or_else(|| Some(format!("{}:s{s_i32:02}", parent.item.id)));
                    let ep_meta = json!({
                        "sonarr_episode_id": ep_arr_id,
                        "air_date": ep.get("airDate").and_then(Value::as_str),
                        "tvdb_id": ep_tvdb_id,
                        "absolute_episode_number": ep.get("absoluteEpisodeNumber").and_then(Value::as_i64),
                        "scene_season_number": ep.get("sceneSeasonNumber").and_then(Value::as_i64),
                        "scene_episode_number": ep.get("sceneEpisodeNumber").and_then(Value::as_i64),
                        "scene_absolute_episode_number": ep.get("sceneAbsoluteEpisodeNumber").and_then(Value::as_i64),
                        "finale_type": ep.get("finaleType").and_then(Value::as_str),
                        "overview": ep.get("overview").and_then(Value::as_str),
                        "runtime": ep.get("runtime").and_then(Value::as_u64).unwrap_or(0),
                        "episode_file_id": mf_id_opt,
                    });
                    spec.nodes.push(PlannedCatalogNode {
                        node: CatalogNode {
                            id: node_id,
                            catalog_item_id: parent.item.id.clone(),
                            parent_node_id,
                            node_kind: CatalogNodeKind::Episode,
                            index_number: Some(s_i32),
                            secondary_index: Some(e_i32),
                            title: ep
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("Episode")
                                .to_string(),
                            monitored: mon,
                            air_or_release_at: air_utc,
                            status: if has_file {
                                NodeStatus::Available
                            } else if mon {
                                NodeStatus::Wanted
                            } else {
                                NodeStatus::Unmonitored
                            },
                            cutoff_met,
                            domain_meta: ep_meta,
                            created_at: now,
                            updated_at: now,
                        },
                        arr_id: ep_arr_id.filter(|&v| v > 0),
                        preexisting_id: None,
                    });
                }
            }

            for (mf_id, nids) in file_to_nodes {
                if let Some(&idx) = file_index_by_id.get(&mf_id) {
                    spec.files[idx].details.node_ids = nids;
                }
            }
        }
        ArrSourceKind::Radarr => {
            let collections = optional_object_array(obj, "collection")?;
            let exclusions = optional_object_array(obj, "exclusions")?;
            validate_radarr_collections_and_exclusions(&approved_root, &collections, &exclusions)?;

            let mut collection_profile_hints: HashMap<u64, String> = HashMap::new();
            for parent in &resolved_parents {
                if let Some(col_tmdb) = parent
                    .norm_row
                    .pointer("/collection/tmdbId")
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0)
                {
                    collection_profile_hints
                        .entry(col_tmdb)
                        .or_insert_with(|| parent.item.quality_profile.clone());
                }
            }

            for c in &collections {
                let Some(tmdb_id) = c.get("tmdbId").and_then(Value::as_u64) else {
                    continue;
                };
                let Some(title) = c.get("title").and_then(Value::as_str) else {
                    continue;
                };
                let resolved_qp = c
                    .get("qualityProfileId")
                    .and_then(Value::as_u64)
                    .and_then(|pid| profile_names.get(&pid).cloned())
                    .or_else(|| {
                        c.get("qualityProfileName")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                    })
                    .or_else(|| collection_profile_hints.get(&tmdb_id).cloned())
                    .unwrap_or_else(|| "default".to_string());
                let root_path = c
                    .get("rootFolderPath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|rf| validate_contained_dir(&approved_root, Path::new(rf), true))
                    .transpose()?
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                spec.movie_collections.push(PlannedMovieCollection {
                    row: MovieCollectionRow {
                        id: format!("{}:col:{tmdb_id}", src.id),
                        tmdb_id,
                        title: title.to_string(),
                        monitored: c.get("monitored").and_then(Value::as_bool).unwrap_or(false),
                        quality_profile: resolved_qp,
                        root_path,
                        overview: c
                            .get("overview")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        updated_at: now,
                    },
                    arr_id: c.get("id").and_then(Value::as_u64).filter(|&v| v > 0),
                });
            }

            for ex in &exclusions {
                let Some(tmdb) = ex.get("tmdbId").and_then(Value::as_u64) else {
                    continue;
                };
                let title = ex
                    .get("movieTitle")
                    .and_then(Value::as_str)
                    .unwrap_or("Excluded Movie")
                    .to_string();
                spec.import_exclusions.push(PlannedImportExclusion {
                    row: ImportExclusionRow {
                        id: format!("{}:ex:{tmdb}", src.id),
                        kind: MediaKind::Movie,
                        external_id: tmdb.to_string(),
                        title,
                        year: ex
                            .get("movieYear")
                            .and_then(Value::as_u64)
                            .and_then(|y| u16::try_from(y).ok()),
                        created_at: now,
                    },
                    arr_id: ex.get("id").and_then(Value::as_u64).filter(|&v| v > 0),
                });
            }

            // Load existing Edition nodes for pre-existing movies
            let mut existing_nodes_by_item: HashMap<String, Vec<CatalogNode>> = HashMap::new();
            for parent in &resolved_parents {
                if parent.preexisting_id.is_some() {
                    let nodes = db.list_catalog_nodes(&parent.item.id).await?;
                    existing_nodes_by_item.insert(parent.item.id.clone(), nodes);
                }
            }

            let mut seen_mf_ids: HashSet<u64> = HashSet::new();
            let mut seen_node_ids: HashSet<String> = HashSet::new();
            for parent in &resolved_parents {
                let row = &parent.norm_row;
                let has_file = row.get("hasFile").and_then(Value::as_bool).unwrap_or(false);
                let mf_present = row.get("movieFile").is_some_and(|v| !v.is_null());
                if has_file && !mf_present {
                    return Err(MonarrError::Policy(
                        "movie hasFile=true without movieFile".into(),
                    ));
                }
                if !has_file && mf_present {
                    return Err(MonarrError::Policy(
                        "movie hasFile=false with movieFile present".into(),
                    ));
                }
                if !mf_present {
                    continue;
                }
                let mf = row
                    .get("movieFile")
                    .and_then(Value::as_object)
                    .ok_or_else(|| MonarrError::Parse("movieFile must be a JSON object".into()))?;
                let mf_val = Value::Object(mf.clone());
                if super::is_restricted_or_path_alias_row(&mf_val) {
                    return Err(MonarrError::Policy(
                        "restricted movieFile row rejected".into(),
                    ));
                }
                let mf_arr_id = mf_val.get("id").and_then(Value::as_u64);
                if let Some(mf_id) = mf_arr_id {
                    if mf_id == 0 || !seen_mf_ids.insert(mf_id) {
                        return Err(MonarrError::Policy(format!(
                            "invalid or duplicate movieFile id {mf_id}"
                        )));
                    }
                }

                let declared_size = parse_positive_size(mf_val.get("size"), "movieFile")?;
                let raw_file_path = resolve_row_file_path(&mf_val, &parent.canon_dir)?;
                let (canon_file, dev, ino) = validate_contained_regular_file(
                    &approved_root,
                    &parent.canon_dir,
                    &raw_file_path,
                    declared_size,
                )?;
                if !seen_file_paths.insert(canon_file.clone()) || !seen_inodes.insert((dev, ino)) {
                    return Err(MonarrError::Policy(
                        "duplicate media file mapping in snapshot".into(),
                    ));
                }
                if let Some(owner) = existing_inodes.get(&(dev, ino)) {
                    if owner != &parent.item.id {
                        return Err(MonarrError::Policy(
                            "media file inode belongs to a different catalog item".into(),
                        ));
                    }
                }

                let existing_mf = existing_files_by_path.get(&canon_file);
                if let Some(ex) = existing_mf {
                    if ex.catalog_item_id != parent.item.id
                        || ex.size_bytes != declared_size
                        || ex.dev != dev
                        || ex.ino != ino
                    {
                        return Err(MonarrError::Policy(
                            "existing media file collision at movieFile path".into(),
                        ));
                    }
                }

                let mf_num = mf_arr_id.unwrap_or(0);
                let mf_id = existing_mf
                    .map(|ex| ex.id.clone())
                    .unwrap_or_else(|| format!("radarr:mf:{mf_num}:{}", parent.item.id));
                let preexisting_mf_id = existing_mf.map(|ex| ex.id.clone());

                let qid = mf_val
                    .pointer("/quality/quality/id")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let qname = mf_val
                    .pointer("/quality/quality/name")
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown")
                    .to_string();
                let qrev = Revision {
                    version: mf_val
                        .pointer("/quality/revision/version")
                        .and_then(Value::as_u64)
                        .unwrap_or(1) as u32,
                    real: mf_val
                        .pointer("/quality/revision/real")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32,
                    is_repack: mf_val
                        .pointer("/quality/revision/isRepack")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                let qm = QualityModel {
                    quality: ArrQuality::from_radarr_id(qid),
                    revision: qrev,
                };
                let cf_score = mf_val
                    .get("customFormatScore")
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32;

                let edition_opt = mf_val
                    .get("edition")
                    .or_else(|| row.get("edition"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);

                // Create or match Edition node slot when edition is non-empty or existing editions exist
                let mut bound_node_ids = Vec::new();
                if let Some(ref edition_name) = edition_opt {
                    let existing_nodes = existing_nodes_by_item
                        .get(&parent.item.id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let slug = slugify_edition(edition_name);
                    let candidate_node_id = format!("{}:edition:{slug}", parent.item.id);
                    let matched_ed = existing_nodes.iter().find(|n| {
                        n.node_kind == CatalogNodeKind::Edition
                            && (n.id == candidate_node_id
                                || n.title.trim().eq_ignore_ascii_case(edition_name)
                                || n.domain_meta
                                    .get("edition")
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| s.trim().eq_ignore_ascii_case(edition_name)))
                    });

                    let ed_node_id = if let Some(ex) = matched_ed {
                        if seen_node_ids.insert(ex.id.clone()) {
                            spec.nodes.push(PlannedCatalogNode {
                                node: ex.clone(),
                                arr_id: None,
                                preexisting_id: Some(ex.id.clone()),
                            });
                        }
                        ex.id.clone()
                    } else {
                        let arr_profile = MediaManager::resolve_arr_quality_profile_from_rows(
                            MediaKind::Movie,
                            &parent.item.quality_profile,
                            &combined_profiles,
                            &combined_qdefs,
                        );
                        let cutoff_met = !UpgradableSpecification::quality_cutoff_not_met(
                            &arr_profile,
                            &qm,
                            None,
                        );
                        if seen_node_ids.insert(candidate_node_id.clone()) {
                            spec.nodes.push(PlannedCatalogNode {
                                node: CatalogNode {
                                    id: candidate_node_id.clone(),
                                    catalog_item_id: parent.item.id.clone(),
                                    parent_node_id: None,
                                    node_kind: CatalogNodeKind::Edition,
                                    index_number: None,
                                    secondary_index: None,
                                    title: edition_name.clone(),
                                    monitored: parent.item.monitored,
                                    air_or_release_at: None,
                                    status: NodeStatus::Available,
                                    cutoff_met,
                                    domain_meta: json!({
                                        "edition": edition_name,
                                        "movie_file_id": mf_id,
                                    }),
                                    created_at: now,
                                    updated_at: now,
                                },
                                arr_id: None,
                                preexisting_id: None,
                            });
                        }
                        candidate_node_id
                    };
                    bound_node_ids.push(ed_node_id);
                }

                let entry = MediaFileEntry {
                    id: mf_id.clone(),
                    catalog_item_id: parent.item.id.clone(),
                    path: canon_file,
                    size_bytes: declared_size,
                    dev,
                    ino,
                    quality_label: qname,
                    score: cf_score,
                    source_info_hash: None,
                    imported_at: now,
                };
                let rev = db.capture_file_revision(&entry).await?;
                let details = MediaFileDetailsRow {
                    media_file_id: mf_id.clone(),
                    node_ids: bound_node_ids,
                    quality_json: serde_json::to_value(&qm).unwrap_or_default(),
                    custom_formats_json: mf_val
                        .get("customFormats")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                    release_group: mf_val
                        .get("releaseGroup")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    scene_name: mf_val
                        .get("sceneName")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    edition: edition_opt,
                    languages_json: mf_val
                        .get("languages")
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                    original_file_path: mf_val
                        .get("originalFilePath")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    updated_at: now,
                };

                spec.files.push(PlannedMediaFile {
                    file: entry,
                    details,
                    sha256_hex: rev.sha256(),
                    arr_id: mf_arr_id.filter(|&v| v > 0),
                    preexisting_id: preexisting_mf_id,
                });
            }
        }
        ArrSourceKind::Prowlarr => unreachable!(),
    }

    // Blocklist entries
    if let Some(records) = blocklist_raw
        .get("records")
        .and_then(Value::as_array)
        .or_else(|| blocklist_raw.as_array())
    {
        for rec in records {
            let Some(title) = rec.get("sourceTitle").and_then(Value::as_str) else {
                continue;
            };
            let bl_id = rec
                .get("id")
                .and_then(Value::as_u64)
                .map(|n| format!("{}:bl:{n}", src.id))
                .unwrap_or_else(|| {
                    format!("{}:bl:{}", src.id, &sha256_hex(title.as_bytes())[..12])
                });
            let linked_item_id = rec
                .get("seriesId")
                .or_else(|| rec.get("movieId"))
                .and_then(Value::as_u64)
                .and_then(|aid| parent_id_to_index.get(&aid))
                .map(|&idx| resolved_parents[idx].item.id.clone());
            spec.blocklist_entries.push(BlocklistEntryRow {
                id: bl_id,
                catalog_item_id: linked_item_id,
                node_ids: Vec::new(),
                source_title: title.to_string(),
                info_hash: rec
                    .get("infoHash")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase),
                protocol: rec
                    .get("protocol")
                    .and_then(Value::as_str)
                    .unwrap_or("torrent")
                    .to_ascii_lowercase(),
                indexer: rec
                    .get("indexer")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                quality_json: rec.get("quality").cloned().unwrap_or_default(),
                languages_json: rec.get("languages").cloned().unwrap_or_default(),
                message: rec
                    .get("message")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                created_at: rec
                    .get("date")
                    .and_then(Value::as_str)
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or(now),
            });
        }
    }

    // Ensure preexisting item map is referenced cleanly (no stale item IDs)
    let _ = &existing_item_map;

    let planned_items = spec
        .items
        .iter()
        .filter(|i| i.preexisting_id.is_none())
        .count();
    let skipped_existing_items = spec
        .items
        .iter()
        .filter(|i| i.preexisting_id.is_some())
        .count();
    let planned_nodes = spec
        .nodes
        .iter()
        .filter(|n| n.preexisting_id.is_none())
        .count();
    let planned_files = spec
        .files
        .iter()
        .filter(|f| f.preexisting_id.is_none())
        .count();
    let planned_rules = spec.tags.len()
        + spec.quality_definitions.len()
        + spec.custom_formats.len()
        + spec.quality_profiles.len()
        + spec.delay_profiles.len()
        + spec.release_profiles.len()
        + usize::from(spec.naming_config.is_some())
        + spec.scene_mappings.len()
        + spec.movie_collections.len()
        + spec.import_exclusions.len()
        + spec.blocklist_entries.len();

    let binding_seed = format!(
        "{}:{}:{}:{}",
        kind.as_str(),
        source_digest,
        canonical_root_str,
        local_revision_before
    );
    let plan_id = format!(
        "mig-{}-{}",
        kind.as_str(),
        &sha256_hex(binding_seed.as_bytes())[..16]
    );

    let plan_json = serde_json::to_value(&spec)
        .map_err(|e| MonarrError::Internal(format!("serialize migration plan: {e}")))?;
    let record = VideoMigrationPlanRecord {
        plan_id,
        kind: media_kind,
        source_digest,
        canonical_root: canonical_root_str,
        local_revision_before,
        local_revision_after: None,
        plan_json,
        state: "reviewed".into(),
        reviewed_at: now.to_rfc3339(),
        applied_at: None,
        reversed_at: None,
    };

    let saved = db.save_video_migration_plan(&record).await?;

    Ok(DetachedVideoReviewSummary {
        plan_id: saved.plan_id,
        kind: kind.as_str().to_string(),
        state: saved.state,
        source_digest: saved.source_digest,
        canonical_root: saved.canonical_root,
        local_revision_before: saved.local_revision_before,
        planned_items,
        skipped_existing_items,
        planned_nodes,
        planned_files,
        planned_rules,
        dry_run: true,
    })
}

/// Verify snapshot digest, canonical root, and on-disk file SHA-256 digests off-actor,
/// then apply the reviewed migration plan atomically in SQLite.
pub async fn apply_detached_video_migration(
    db: &Database,
    plan_id: &str,
    kind: ArrSourceKind,
    root: &Path,
    snapshot: &Path,
) -> Result<DetachedVideoApplySummary> {
    let media_kind = match kind {
        ArrSourceKind::Sonarr => MediaKind::Tv,
        ArrSourceKind::Radarr => MediaKind::Movie,
        ArrSourceKind::Prowlarr => {
            return Err(MonarrError::Policy(
                "prowlarr is not supported for detached video migration".into(),
            ));
        }
    };
    let approved_root = validate_approved_root(root, "root")?;
    let canonical_root_str = approved_root.to_string_lossy().to_string();

    let (snapshot_bytes, source_digest) = read_bounded_snapshot_bytes_and_digest(snapshot).await?;
    let root_val: Value = serde_json::from_slice(&snapshot_bytes)
        .map_err(|_| MonarrError::Parse("arr snapshot must be a valid JSON object".into()))?;
    reject_unsecured_urls_and_credentials(&root_val)?;
    let obj = root_val
        .as_object()
        .ok_or_else(|| MonarrError::Parse("arr snapshot must be a valid JSON object".into()))?;
    validate_top_level_shape(kind, obj)?;

    let plan = db
        .get_video_migration_plan(plan_id)
        .await?
        .ok_or_else(|| MonarrError::NotFound(format!("migration plan '{plan_id}'")))?;
    if plan.kind != media_kind {
        return Err(MonarrError::Policy("migration plan kind mismatch".into()));
    }
    if plan.source_digest != source_digest {
        return Err(MonarrError::Policy(
            "snapshot digest mismatch against reviewed plan".into(),
        ));
    }
    if plan.canonical_root != canonical_root_str {
        return Err(MonarrError::Policy(
            "canonical root mismatch against reviewed plan".into(),
        ));
    }

    let spec: VideoMigrationPlanSpec = serde_json::from_value(plan.plan_json.clone())
        .map_err(|e| MonarrError::Parse(format!("invalid migration plan_json: {e}")))?;

    let item_dirs: HashMap<String, PathBuf> = spec
        .items
        .iter()
        .filter_map(|pi| {
            let p = if !pi.item.root_path.as_os_str().is_empty() {
                std::fs::canonicalize(&pi.item.root_path).ok()?
            } else {
                return None;
            };
            Some((pi.item.id.clone(), p))
        })
        .collect();

    let mut file_revisions: Vec<(String, MediaRevision)> = Vec::with_capacity(spec.files.len());
    for pf in &spec.files {
        let Some(item_dir) = item_dirs
            .get(&pf.file.catalog_item_id)
            .map(PathBuf::as_path)
        else {
            return Err(MonarrError::Policy(format!(
                "missing canonical root_path for catalog item '{}'",
                pf.file.catalog_item_id
            )));
        };
        let (canon_file, dev, ino) = validate_contained_regular_file(
            &approved_root,
            item_dir,
            &pf.file.path,
            pf.file.size_bytes,
        )?;
        if canon_file != pf.file.path || dev != pf.file.dev || ino != pf.file.ino {
            return Err(MonarrError::Policy(
                "media file identity changed between review and apply".into(),
            ));
        }
        let rev = db.capture_file_revision(&pf.file).await?;
        if rev.sha256() != pf.sha256_hex {
            return Err(MonarrError::Policy(
                "media file digest changed between review and apply".into(),
            ));
        }
        file_revisions.push((pf.file.id.clone(), rev));
    }

    let res = db
        .apply_video_migration_plan(VideoMigrationCommitInput {
            plan_id: plan_id.to_string(),
            kind: media_kind,
            source_digest,
            canonical_root: canonical_root_str,
            file_revisions,
        })
        .await?;

    Ok(DetachedVideoApplySummary {
        plan_id: res.plan_id,
        kind: kind.as_str().to_string(),
        state: res.state,
        source_digest: res.source_digest,
        canonical_root: res.canonical_root,
        local_revision_before: res.local_revision_before,
        local_revision_after: res.local_revision_after,
        idempotent_replay: res.idempotent_replay,
        applied_items: res.created_items,
        skipped_existing_items: res.skipped_items,
        applied_nodes: res.created_nodes,
        applied_files: res.created_files,
        applied_rules: res.created_rules,
        dry_run: false,
    })
}

/// Reverse ONLY unmodified migration-created rows owned by `plan_id`.
pub async fn reverse_detached_video_migration(
    db: &Database,
    plan_id: &str,
) -> Result<DetachedVideoReverseSummary> {
    let res = db.reverse_video_migration_plan(plan_id).await?;
    let kind_str = match res.kind {
        MediaKind::Tv => "sonarr",
        MediaKind::Movie => "radarr",
        _ => res.kind.as_str(),
    };
    Ok(DetachedVideoReverseSummary {
        plan_id: res.plan_id,
        kind: kind_str.to_string(),
        state: res.state,
        already_reversed: res.already_reversed,
        reversed_count: res.reversed_count,
        preserved_modified: res.preserved_modified,
        preserved_in_use: res.preserved_in_use,
        local_revision_after: res.local_revision_after,
    })
}

fn match_existing_episode_node<'a>(
    existing_nodes: &'a [CatalogNode],
    item_id: &str,
    sonarr_episode_id: Option<u64>,
    tvdb_id: Option<u64>,
    season: i32,
    episode: i32,
) -> Option<&'a CatalogNode> {
    if let Some(ep_id) = sonarr_episode_id {
        if let Some(found) = existing_nodes.iter().find(|n| {
            n.node_kind == CatalogNodeKind::Episode
                && n.domain_meta
                    .get("sonarr_episode_id")
                    .and_then(Value::as_u64)
                    == Some(ep_id)
        }) {
            return Some(found);
        }
    }
    if let Some(tid) = tvdb_id {
        if let Some(found) = existing_nodes.iter().find(|n| {
            n.node_kind == CatalogNodeKind::Episode
                && n.domain_meta.get("tvdb_id").and_then(Value::as_u64) == Some(tid)
        }) {
            return Some(found);
        }
    }
    let deterministic_id = format!("{item_id}:s{season:02}e{episode:02}");
    existing_nodes.iter().find(|n| {
        n.node_kind == CatalogNodeKind::Episode
            && ((n.index_number == Some(season) && n.secondary_index == Some(episode))
                || n.id == deterministic_id)
    })
}

fn catalog_items_match_for_migration(
    existing: &CatalogItem,
    candidate: &CatalogItem,
    canon_candidate_path: &Path,
) -> bool {
    if super::catalog_item_conflicts(existing, candidate) {
        return true;
    }
    if existing.kind == candidate.kind && !existing.root_path.as_os_str().is_empty() {
        if let Ok(canon_existing) = std::fs::canonicalize(&existing.root_path) {
            if canon_existing == canon_candidate_path {
                return true;
            }
        }
    }
    false
}

fn collect_external_ids(row: &Value, item_id: &str, kind: ArrSourceKind) -> Vec<ExternalIdRef> {
    let mut out = Vec::new();
    if kind == ArrSourceKind::Sonarr {
        if let Some(tvdb) = row.get("tvdbId").and_then(Value::as_u64).filter(|&v| v > 0) {
            out.push(ExternalIdRef {
                catalog_item_id: item_id.to_string(),
                scheme: ExternalIdScheme::Tvdb,
                value: tvdb.to_string(),
            });
        }
        if let Some(maze) = row
            .get("tvMazeId")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
        {
            out.push(ExternalIdRef {
                catalog_item_id: item_id.to_string(),
                scheme: ExternalIdScheme::TvMaze,
                value: maze.to_string(),
            });
        }
    }
    if let Some(tmdb) = row.get("tmdbId").and_then(Value::as_u64).filter(|&v| v > 0) {
        out.push(ExternalIdRef {
            catalog_item_id: item_id.to_string(),
            scheme: ExternalIdScheme::Tmdb,
            value: tmdb.to_string(),
        });
    }
    if let Some(imdb) = row
        .get("imdbId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push(ExternalIdRef {
            catalog_item_id: item_id.to_string(),
            scheme: ExternalIdScheme::Imdb,
            value: imdb.to_string(),
        });
    }
    out
}

fn resolve_row_tag_labels(row: &Value, tag_map: &HashMap<u64, String>) -> Vec<String> {
    row.get("tags")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.as_u64().and_then(|id| tag_map.get(&id).cloned()))
                .collect()
        })
        .unwrap_or_default()
}

fn slugify_edition(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "edition".to_string()
    } else {
        out
    }
}

fn synthetic_arr_source(kind: ArrSourceKind) -> ArrSourceConfig {
    let (id, name, app_kind) = match kind {
        ArrSourceKind::Sonarr => ("sonarr", "Sonarr", ArrAppKind::Sonarr),
        ArrSourceKind::Radarr => ("radarr", "Radarr", ArrAppKind::Radarr),
        ArrSourceKind::Prowlarr => unreachable!(),
    };
    ArrSourceConfig {
        id: id.to_string(),
        name: name.to_string(),
        kind: app_kind,
        url: String::new(),
        api_key: SecretString::new(""),
        enabled: false,
        sync_indexers: false,
        sync_library: false,
    }
}

fn validate_top_level_shape(
    kind: ArrSourceKind,
    obj: &serde_json::Map<String, Value>,
) -> Result<()> {
    match kind {
        ArrSourceKind::Sonarr => {
            if obj.contains_key("movie") {
                return Err(MonarrError::Policy(
                    "sonarr snapshot cannot contain movie array".into(),
                ));
            }
            if !obj.get("series").is_some_and(Value::is_array) {
                return Err(MonarrError::Parse(
                    "sonarr snapshot requires top-level series array".into(),
                ));
            }
        }
        ArrSourceKind::Radarr => {
            if obj.contains_key("series") {
                return Err(MonarrError::Policy(
                    "radarr snapshot cannot contain series array".into(),
                ));
            }
            if !obj.get("movie").is_some_and(Value::is_array) {
                return Err(MonarrError::Parse(
                    "radarr snapshot requires top-level movie array".into(),
                ));
            }
        }
        ArrSourceKind::Prowlarr => unreachable!(),
    }
    Ok(())
}

async fn read_bounded_snapshot_bytes_and_digest(snapshot: &Path) -> Result<(Vec<u8>, String)> {
    let path = snapshot.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let bytes = read_bounded_snapshot_bytes_sync(&path)?;
        let digest = sha256_hex(&bytes);
        Ok((bytes, digest))
    })
    .await
    .map_err(|_| MonarrError::Internal("arr snapshot reader task failed".into()))?
}

fn read_bounded_snapshot_bytes_sync(snapshot: &Path) -> Result<Vec<u8>> {
    let meta_before = std::fs::symlink_metadata(snapshot)
        .map_err(|_| MonarrError::Policy("arr snapshot file unavailable".into()))?;
    if meta_before.file_type().is_symlink() {
        return Err(MonarrError::Policy("arr snapshot symlink rejected".into()));
    }
    if !meta_before.file_type().is_file() {
        return Err(MonarrError::Policy(
            "arr snapshot must be a regular file".into(),
        ));
    }
    if meta_before.len() > MAX_SNAPSHOT_BYTES as u64 {
        return Err(MonarrError::Policy(
            "arr snapshot exceeds 16 MiB limit".into(),
        ));
    }

    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(unix_open_flags());
    }
    let file = open_opts
        .open(snapshot)
        .map_err(|_| MonarrError::Policy("arr snapshot file unavailable".into()))?;
    let meta_opened = file
        .metadata()
        .map_err(|_| MonarrError::Policy("arr snapshot file unavailable".into()))?;
    if !meta_opened.file_type().is_file() || !metadata_matches(&meta_before, &meta_opened) {
        return Err(MonarrError::Policy(
            "arr snapshot changed before read".into(),
        ));
    }

    let mut buf = Vec::with_capacity((meta_before.len() as usize).min(MAX_SNAPSHOT_BYTES));
    (&file)
        .take((MAX_SNAPSHOT_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| MonarrError::Policy("arr snapshot read failed".into()))?;
    if buf.len() > MAX_SNAPSHOT_BYTES {
        return Err(MonarrError::Policy(
            "arr snapshot exceeds 16 MiB limit".into(),
        ));
    }

    let meta_after = file
        .metadata()
        .map_err(|_| MonarrError::Policy("arr snapshot changed during read".into()))?;
    let path_after = std::fs::symlink_metadata(snapshot)
        .map_err(|_| MonarrError::Policy("arr snapshot changed during read".into()))?;
    if path_after.file_type().is_symlink()
        || !meta_after.file_type().is_file()
        || meta_after.len() != buf.len() as u64
        || !metadata_matches(&meta_before, &meta_after)
        || !metadata_matches(&meta_before, &path_after)
    {
        return Err(MonarrError::Policy(
            "arr snapshot changed during read".into(),
        ));
    }

    Ok(buf)
}

fn metadata_matches(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    if a.len() != b.len() || a.modified().ok() != b.modified().ok() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if a.dev() != b.dev() || a.ino() != b.ino() {
            return false;
        }
    }
    true
}

#[cfg(unix)]
const fn unix_open_flags() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0x0004 | 0x0100
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0o4000 | 0o100000
    }
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        ))
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0o4000 | 0o400000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux"
    )))]
    {
        0
    }
}

fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

fn validate_approved_root(root: &Path, label: &str) -> Result<PathBuf> {
    if root.as_os_str().is_empty() {
        return Err(MonarrError::Policy(format!("{label} cannot be empty")));
    }
    if !root.is_absolute() {
        return Err(MonarrError::Policy(format!("{label} must be absolute")));
    }
    if has_parent_dir(root) {
        return Err(MonarrError::Policy(format!(
            "{label} cannot contain parent traversal"
        )));
    }
    if root.parent().is_none() {
        return Err(MonarrError::Policy(format!(
            "{label} cannot be filesystem root"
        )));
    }
    if is_restricted_catalog_path(root) {
        return Err(MonarrError::Policy(format!("{label} is restricted")));
    }
    let meta = std::fs::symlink_metadata(root)
        .map_err(|_| MonarrError::Policy(format!("{label} directory unavailable")))?;
    if meta.file_type().is_symlink() {
        return Err(MonarrError::Policy(format!("{label} symlink rejected")));
    }
    if !meta.is_dir() {
        return Err(MonarrError::Policy(format!(
            "{label} must be a regular directory"
        )));
    }
    let canon = std::fs::canonicalize(root)
        .map_err(|_| MonarrError::Policy(format!("{label} directory unavailable")))?;
    if canon.parent().is_none() || is_restricted_catalog_path(&canon) {
        return Err(MonarrError::Policy(format!("{label} is not allowed")));
    }
    Ok(canon)
}

fn validate_contained_dir(
    approved_root: &Path,
    raw_path: &Path,
    allow_root_itself: bool,
) -> Result<PathBuf> {
    if raw_path.as_os_str().is_empty() || !raw_path.is_absolute() || has_parent_dir(raw_path) {
        return Err(MonarrError::Policy(
            "directory path must be explicit, absolute, and traversal-free".into(),
        ));
    }
    if is_restricted_catalog_path(raw_path) {
        return Err(MonarrError::Policy(
            "restricted directory path rejected".into(),
        ));
    }

    let mut existing = raw_path.to_path_buf();
    let mut tail = Vec::new();
    while std::fs::symlink_metadata(&existing).is_err() {
        let Some(name) = existing.file_name().map(|s| s.to_os_string()) else {
            return Err(MonarrError::Policy("path outside approved root".into()));
        };
        tail.push(name);
        if !existing.pop() {
            return Err(MonarrError::Policy("path outside approved root".into()));
        }
    }

    let mut walk = existing.clone();
    loop {
        let canon_walk = std::fs::canonicalize(&walk)
            .map_err(|_| MonarrError::Policy("directory path unavailable".into()))?;
        if canon_walk == approved_root {
            break;
        }
        let meta = std::fs::symlink_metadata(&walk)
            .map_err(|_| MonarrError::Policy("directory path unavailable".into()))?;
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Policy("symlinked directory rejected".into()));
        }
        if !meta.is_dir() {
            return Err(MonarrError::Policy("expected regular directory".into()));
        }
        if !walk.pop() {
            return Err(MonarrError::Policy("path outside approved root".into()));
        }
    }

    let mut canon = std::fs::canonicalize(&existing)
        .map_err(|_| MonarrError::Policy("directory path unavailable".into()))?;
    for seg in tail.into_iter().rev() {
        canon.push(seg);
    }
    if !canon.starts_with(approved_root) || (!allow_root_itself && canon == approved_root) {
        return Err(MonarrError::Policy("path outside approved root".into()));
    }
    if is_restricted_catalog_path(&canon) {
        return Err(MonarrError::Policy(
            "restricted directory path rejected".into(),
        ));
    }
    Ok(canon)
}

fn resolve_row_file_path(row: &Value, parent_canon_dir: &Path) -> Result<PathBuf> {
    if let Some(p) = row
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(PathBuf::from(p));
    }
    if let Some(rel) = row
        .get("relativePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let rel_path = Path::new(rel);
        if rel_path.is_absolute() || has_parent_dir(rel_path) {
            return Err(MonarrError::Policy(
                "relativePath must be relative without parent traversal".into(),
            ));
        }
        return Ok(parent_canon_dir.join(rel_path));
    }
    Err(MonarrError::Parse(
        "media file entry requires path or relativePath".into(),
    ))
}

fn validate_contained_regular_file(
    approved_root: &Path,
    item_canon_dir: &Path,
    raw_file_path: &Path,
    declared_size: u64,
) -> Result<(PathBuf, u64, u64)> {
    if declared_size == 0 {
        return Err(MonarrError::Policy(
            "media file declared size must be positive".into(),
        ));
    }
    if raw_file_path.as_os_str().is_empty()
        || !raw_file_path.is_absolute()
        || has_parent_dir(raw_file_path)
    {
        return Err(MonarrError::Policy(
            "media file path must be explicit, absolute, and traversal-free".into(),
        ));
    }
    if is_restricted_catalog_path(raw_file_path) {
        return Err(MonarrError::Policy(
            "restricted media file path rejected".into(),
        ));
    }

    let leaf_meta = std::fs::symlink_metadata(raw_file_path)
        .map_err(|_| MonarrError::Policy("referenced media file is missing".into()))?;
    if leaf_meta.file_type().is_symlink() {
        return Err(MonarrError::Policy("media file symlink rejected".into()));
    }
    if !leaf_meta.is_file() {
        return Err(MonarrError::Policy(
            "referenced media file must be a regular file".into(),
        ));
    }

    let mut cur = raw_file_path.to_path_buf();
    let mut reached_parent = false;
    while cur.pop() {
        let canon_cur = std::fs::canonicalize(&cur)
            .map_err(|_| MonarrError::Policy("media file parent unavailable".into()))?;
        if canon_cur == item_canon_dir {
            reached_parent = true;
            break;
        }
        if canon_cur == approved_root {
            break;
        }
        let meta = std::fs::symlink_metadata(&cur)
            .map_err(|_| MonarrError::Policy("media file parent unavailable".into()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(MonarrError::Policy(
                "media file parent symlink or non-directory rejected".into(),
            ));
        }
    }
    if !reached_parent {
        return Err(MonarrError::Policy(
            "media file outside parent catalog item directory".into(),
        ));
    }

    let canon_file = std::fs::canonicalize(raw_file_path)
        .map_err(|_| MonarrError::Policy("referenced media file unavailable".into()))?;
    if !canon_file.starts_with(approved_root)
        || !canon_file.starts_with(item_canon_dir)
        || canon_file == item_canon_dir
    {
        return Err(MonarrError::Policy(
            "media file outside approved root".into(),
        ));
    }

    let id = StorageEngine::inspect_file(&canon_file)?;
    if id.ino == 0 || id.size_bytes != declared_size {
        return Err(MonarrError::Policy(
            "media file size mismatch against declared snapshot size".into(),
        ));
    }
    Ok((canon_file, id.dev, id.ino))
}

fn parse_positive_size(val: Option<&Value>, label: &str) -> Result<u64> {
    val.and_then(Value::as_u64)
        .filter(|&sz| sz > 0)
        .ok_or_else(|| MonarrError::Parse(format!("{label} requires positive integer size")))
}

fn require_object_array(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Vec<Value>> {
    let arr = obj
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| MonarrError::Parse(format!("snapshot requires '{key}' array")))?;
    if arr.iter().any(|v| !v.is_object()) {
        return Err(MonarrError::Parse(format!(
            "'{key}' elements must be JSON objects"
        )));
    }
    Ok(arr.clone())
}

fn optional_object_array(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Vec<Value>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            if arr.iter().any(|v| !v.is_object()) {
                return Err(MonarrError::Parse(format!(
                    "'{key}' elements must be JSON objects"
                )));
            }
            Ok(arr.clone())
        }
        Some(_) => Err(MonarrError::Parse(format!("'{key}' must be a JSON array"))),
    }
}

fn optional_object_array_any(
    obj: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for key in keys {
        out.extend(optional_object_array(obj, key)?);
    }
    Ok(out)
}

fn optional_object(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Value> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(v) if v.is_object() => Ok(v.clone()),
        Some(_) => Err(MonarrError::Parse(format!("'{key}' must be a JSON object"))),
    }
}

fn optional_blocklist_object(obj: &serde_json::Map<String, Value>) -> Result<Value> {
    let Some(bl) = obj.get("blocklist").filter(|v| !v.is_null()) else {
        return Ok(Value::Null);
    };
    let Some(bl_obj) = bl.as_object() else {
        return Err(MonarrError::Parse(
            "'blocklist' must be a JSON object containing 'records'".into(),
        ));
    };
    let records = bl_obj
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            MonarrError::Parse("'blocklist' object must contain 'records' array".into())
        })?;
    if records.iter().any(|v| !v.is_object()) {
        return Err(MonarrError::Parse(
            "'blocklist.records' elements must be JSON objects".into(),
        ));
    }
    check_unique_positive_ids(records, "blocklist.records")?;
    for rec in records {
        if super::is_restricted_or_path_alias_row(rec) {
            return Err(MonarrError::Policy(
                "restricted blocklist record rejected".into(),
            ));
        }
    }
    Ok(bl.clone())
}

fn check_unique_positive_ids(rows: &[Value], label: &str) -> Result<()> {
    let mut seen = HashSet::new();
    for row in rows {
        let Some(id) = row.get("id").and_then(Value::as_u64).filter(|&id| id > 0) else {
            return Err(MonarrError::Parse(format!(
                "{label} entry requires positive integer id"
            )));
        };
        if !seen.insert(id) {
            return Err(MonarrError::Policy(format!("duplicate id {id} in {label}")));
        }
    }
    Ok(())
}

fn parse_tag_map(tags: &[Value]) -> Result<HashMap<u64, String>> {
    let mut map = HashMap::with_capacity(tags.len());
    let mut seen_labels = HashSet::new();
    for tag in tags {
        let id = tag
            .get("id")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Parse("tag requires positive integer id".into()))?;
        let label = tag
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("tag requires non-empty label".into()))?;
        if !seen_labels.insert(label.to_ascii_lowercase()) {
            return Err(MonarrError::Policy(format!(
                "duplicate tag label '{label}'"
            )));
        }
        if map.insert(id, label.to_string()).is_some() {
            return Err(MonarrError::Policy(format!("duplicate tag id {id}")));
        }
    }
    Ok(map)
}

fn parse_profile_names(profiles: &[Value]) -> Result<HashMap<u64, String>> {
    let mut map = HashMap::with_capacity(profiles.len());
    for qp in profiles {
        let id = qp
            .get("id")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| {
                MonarrError::Parse("qualityprofile requires positive integer id".into())
            })?;
        let name = qp
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("qualityprofile requires non-empty name".into()))?;
        if map.insert(id, name.to_string()).is_some() {
            return Err(MonarrError::Policy(format!(
                "duplicate qualityprofile id {id}"
            )));
        }
    }
    Ok(map)
}

fn validate_radarr_collections_and_exclusions(
    approved_root: &Path,
    collections: &[Value],
    exclusions: &[Value],
) -> Result<()> {
    let mut seen_cols = HashSet::new();
    for c in collections {
        if super::is_restricted_or_path_alias_row(c) {
            return Err(MonarrError::Policy(
                "restricted collection row rejected".into(),
            ));
        }
        let tmdb_id = c
            .get("tmdbId")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Parse("collection requires positive tmdbId".into()))?;
        if !seen_cols.insert(tmdb_id) {
            return Err(MonarrError::Policy(format!(
                "duplicate collection tmdbId {tmdb_id}"
            )));
        }
        if let Some(rf) = c
            .get("rootFolderPath")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_contained_dir(approved_root, Path::new(rf), true)?;
        }
    }

    let mut seen_excl = HashSet::new();
    for ex in exclusions {
        if super::is_restricted_or_path_alias_row(ex) {
            return Err(MonarrError::Policy(
                "restricted exclusion row rejected".into(),
            ));
        }
        let tmdb_id = ex
            .get("tmdbId")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Parse("exclusion requires positive tmdbId".into()))?;
        if !seen_excl.insert(tmdb_id) {
            return Err(MonarrError::Policy(format!(
                "duplicate exclusion tmdbId {tmdb_id}"
            )));
        }
    }
    Ok(())
}

fn is_credential_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("password")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("passkey")
        || lower.contains("token")
        || lower.contains("cookie")
        || lower.contains("secret")
        || lower.contains("credential")
}

fn has_non_empty_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        _ => true,
    }
}

fn reject_unsecured_urls_and_credentials(val: &Value) -> Result<()> {
    match val {
        Value::Object(map) => {
            if map
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(is_credential_key)
                && map.get("value").is_some_and(has_non_empty_value)
            {
                return Err(MonarrError::Policy(
                    "snapshot contains disallowed credential field".into(),
                ));
            }
            for (k, v) in map {
                if is_credential_key(k) && has_non_empty_value(v) {
                    return Err(MonarrError::Policy(
                        "snapshot contains disallowed credential field".into(),
                    ));
                }
                reject_unsecured_urls_and_credentials(v)?;
            }
        }
        Value::Array(arr) => {
            for item in arr {
                reject_unsecured_urls_and_credentials(item)?;
            }
        }
        Value::String(raw) => {
            let trimmed = raw.trim();
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("http://") {
                return Err(MonarrError::Policy(
                    "unsecured http URL rejected in snapshot".into(),
                ));
            }
            if lower.starts_with("https://") {
                let parsed = monarr_kernel::validate_http_url_with_policy(
                    trimmed,
                    IpScopePolicy::PublicOnly,
                )
                .map_err(|_| MonarrError::Policy("unsafe URL rejected in snapshot".into()))?;
                if !parsed.username().is_empty() || parsed.password().is_some() {
                    return Err(MonarrError::Policy(
                        "URL credentials rejected in snapshot".into(),
                    ));
                }
                for (k, _) in parsed.query_pairs() {
                    if is_credential_key(&k) {
                        return Err(MonarrError::Policy(
                            "URL credential query parameter rejected in snapshot".into(),
                        ));
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn write_json(dir: &Path, name: &str, val: &Value) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, serde_json::to_vec_pretty(val).unwrap()).unwrap();
        p
    }

    #[tokio::test]
    async fn populated_copy_sonarr_and_radarr_preserves_ids_specials_rules_editions_and_links() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let existing_show_dir = tv_root.join("ExistingShow");
        let new_show_dir = tv_root.join("Severance");
        let existing_movie_dir = movie_root.join("Blade Runner (1982)");
        let new_movie_dir = movie_root.join("Arrival (2016)");
        std::fs::create_dir_all(existing_show_dir.join("Specials")).unwrap();
        std::fs::create_dir_all(new_show_dir.join("Season 01")).unwrap();
        std::fs::create_dir_all(&existing_movie_dir).unwrap();
        std::fs::create_dir_all(&new_movie_dir).unwrap();

        let ex_special_file = existing_show_dir.join("Specials/ExistingShow - S00E03.mkv");
        let new_ep_file = new_show_dir.join("Season 01/Severance - S01E01.mkv");
        let ex_movie_dc_file =
            existing_movie_dir.join("Blade Runner (1982) {edition-Director's Cut}.mkv");
        let new_movie_file = new_movie_dir.join("Arrival (2016) {edition-IMAX}.mkv");
        std::fs::write(&ex_special_file, b"existing-special-bytes").unwrap();
        std::fs::write(&new_ep_file, b"new-severance-ep-bytes").unwrap();
        std::fs::write(&ex_movie_dc_file, b"existing-directors-cut-bytes").unwrap();
        std::fs::write(&new_movie_file, b"new-arrival-imax-bytes").unwrap();

        let ex_special_stat = StorageEngine::inspect_file(&ex_special_file).unwrap();
        let new_ep_stat = StorageEngine::inspect_file(&new_ep_file).unwrap();
        let ex_dc_stat = StorageEngine::inspect_file(&ex_movie_dc_file).unwrap();
        let new_mv_stat = StorageEngine::inspect_file(&new_movie_file).unwrap();

        let now = Utc::now();
        {
            let db = Database::open(&db_path).unwrap();

            // Pre-populate user rules (managed_by = 'user')
            db.upsert_quality_profile(&QualityProfileRow {
                compat_id: 0,
                id: "user-tv-profile".into(),
                name: "HD-1080p".into(),
                kind: MediaKind::Tv,
                source_app: None,
                profile_json: json!({ "name": "HD-1080p", "user_locked": true }),
                updated_at: now,
            })
            .await
            .unwrap();
            db.upsert_custom_format(&CustomFormatRow {
                id: "user-tv-cf".into(),
                name: "x265".into(),
                kind: MediaKind::Tv,
                include_when_renaming: false,
                specs_json: json!([{ "name": "user_spec" }]),
                updated_at: now,
            })
            .await
            .unwrap();
            db.upsert_import_exclusion(&ImportExclusionRow {
                id: "user-ex-tv".into(),
                kind: MediaKind::Tv,
                external_id: "55555".into(),
                title: "User Excluded Show".into(),
                year: Some(2020),
                created_at: now,
            })
            .await
            .unwrap();

            // Pre-existing TV series with renumbered special (S00E01 -> S00E03, sonarr_episode_id=9001)
            let ex_series = CatalogItem {
                id: "custom-series-id".into(),
                kind: MediaKind::Tv,
                title: "ExistingShow".into(),
                year: Some(2021),
                external_id: Some("tt9000001".into()),
                monitored: false,
                quality_profile: "user-tv-profile".into(),
                root_path: existing_show_dir.clone(),
                status: "available".into(),
                metadata_json: json!({
                    "tvdb_id": 70001,
                    "imdb_id": "tt9000001",
                    "manual_note": "keep-me"
                }),
                created_at: now,
                updated_at: now,
            };
            db.upsert_catalog_item(&ex_series).await.unwrap();
            db.set_item_tags(&ex_series.id, &["operator-tag".into()])
                .await
                .unwrap();
            db.upsert_catalog_node(&CatalogNode {
                id: "custom-series-id:s00e03".into(),
                catalog_item_id: ex_series.id.clone(),
                parent_node_id: Some("custom-series-id:s00".into()),
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(0),
                secondary_index: Some(3),
                title: "Renumbered Special".into(),
                monitored: false,
                air_or_release_at: None,
                status: NodeStatus::Available,
                cutoff_met: true,
                domain_meta: json!({
                    "sonarr_episode_id": 9001,
                    "tvdb_id": 88001,
                    "manual_override": "renumbered-special"
                }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

            // Pre-existing Movie with 2 Edition slots ("Director's Cut" + "Theatrical")
            let ex_movie = CatalogItem {
                id: "custom-movie-id".into(),
                kind: MediaKind::Movie,
                title: "Blade Runner".into(),
                year: Some(1982),
                external_id: Some("tt0083658".into()),
                monitored: false,
                quality_profile: "user-movie-profile".into(),
                root_path: existing_movie_dir.clone(),
                status: "available".into(),
                metadata_json: json!({
                    "tmdb_id": 78,
                    "imdb_id": "tt0083658",
                    "manual_movie_edit": true
                }),
                created_at: now,
                updated_at: now,
            };
            db.upsert_catalog_item(&ex_movie).await.unwrap();
            db.upsert_catalog_nodes_batch(&[
                CatalogNode {
                    id: "custom-movie-id:edition:directors-cut".into(),
                    catalog_item_id: ex_movie.id.clone(),
                    parent_node_id: None,
                    node_kind: CatalogNodeKind::Edition,
                    index_number: None,
                    secondary_index: None,
                    title: "Director's Cut".into(),
                    monitored: true,
                    air_or_release_at: None,
                    status: NodeStatus::Available,
                    cutoff_met: true,
                    domain_meta: json!({ "edition": "Director's Cut", "manual": "keep-dc" }),
                    created_at: now,
                    updated_at: now,
                },
                CatalogNode {
                    id: "custom-movie-id:edition:theatrical".into(),
                    catalog_item_id: ex_movie.id.clone(),
                    parent_node_id: None,
                    node_kind: CatalogNodeKind::Edition,
                    index_number: None,
                    secondary_index: None,
                    title: "Theatrical".into(),
                    monitored: false,
                    air_or_release_at: None,
                    status: NodeStatus::Wanted,
                    cutoff_met: false,
                    domain_meta: json!({ "edition": "Theatrical", "manual": "keep-theatrical" }),
                    created_at: now,
                    updated_at: now,
                },
            ])
            .await
            .unwrap();
            db.upsert_import_exclusion(&ImportExclusionRow {
                id: "user-ex-movie".into(),
                kind: MediaKind::Movie,
                external_id: "99999".into(),
                title: "User Excluded Movie".into(),
                year: Some(2019),
                created_at: now,
            })
            .await
            .unwrap();
        }

        let sonarr_snap = write_json(
            dir.path(),
            "sonarr.json",
            &json!({
                "tag": [{ "id": 1, "label": "sci-fi" }],
                "qualityprofile": [
                    { "id": 10, "name": "HD-1080p", "upgradeAllowed": true, "cutoff": 7, "items": [] },
                    { "id": 11, "name": "Migrated-TV", "upgradeAllowed": true, "cutoff": 7, "items": [] }
                ],
                "qualitydefinition": [{ "id": 7, "title": "Bluray-1080p", "minSize": 0.0, "maxSize": 100.0, "preferredSize": 90.0 }],
                "customformat": [
                    {
                        "id": 2,
                        "name": "x265",
                        "includeCustomFormatWhenRenaming": false,
                        "specifications": [{
                            "name": "x265",
                            "implementation": "ReleaseTitleSpecification",
                            "negate": false,
                            "required": true,
                            "fields": [{ "name": "value", "value": "\\bx265\\b" }]
                        }]
                    },
                    {
                        "id": 3,
                        "name": "Repack",
                        "includeCustomFormatWhenRenaming": false,
                        "specifications": [{
                            "name": "RepackOrProper",
                            "implementation": "ReleaseTitleSpecification",
                            "negate": false,
                            "required": true,
                            "fields": [{ "name": "value", "value": "\\b(REPACK|PROPER)\\b" }]
                        }]
                    }
                ],
                "series": [
                    {
                        "id": 1,
                        "title": "ExistingShow Overwrite Attempt",
                        "year": 2021,
                        "tvdbId": 70001,
                        "imdbId": "tt9000001",
                        "qualityProfileId": 11,
                        "monitored": true,
                        "path": existing_show_dir.to_string_lossy(),
                        "rootFolderPath": tv_root.to_string_lossy(),
                        "tags": [1],
                        "seasons": [{ "seasonNumber": 0, "monitored": true }]
                    },
                    {
                        "id": 2,
                        "title": "Severance",
                        "year": 2022,
                        "tvdbId": 371980,
                        "imdbId": "tt11280740",
                        "qualityProfileId": 11,
                        "monitored": true,
                        "path": new_show_dir.to_string_lossy(),
                        "rootFolderPath": tv_root.to_string_lossy(),
                        "tags": [1],
                        "alternateTitles": [{ "title": "Severance Alt", "seasonNumber": 1, "sceneSeasonNumber": 1 }],
                        "seasons": [{ "seasonNumber": 1, "monitored": true }]
                    }
                ],
                "episode": [
                    {
                        "id": 9001,
                        "seriesId": 1,
                        "tvdbId": 88001,
                        "seasonNumber": 0,
                        "episodeNumber": 1,
                        "title": "Upstream Unrenumbered",
                        "monitored": true,
                        "hasFile": true,
                        "episodeFileId": 501
                    },
                    {
                        "id": 9002,
                        "seriesId": 2,
                        "tvdbId": 88002,
                        "seasonNumber": 1,
                        "episodeNumber": 1,
                        "title": "Good News About Hell",
                        "monitored": true,
                        "hasFile": true,
                        "episodeFileId": 502
                    }
                ],
                "episodefile": [
                    {
                        "id": 501,
                        "seriesId": 1,
                        "path": ex_special_file.to_string_lossy(),
                        "size": ex_special_stat.size_bytes,
                        "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
                    },
                    {
                        "id": 502,
                        "seriesId": 2,
                        "path": new_ep_file.to_string_lossy(),
                        "size": new_ep_stat.size_bytes,
                        "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
                    }
                ],
                "exclusions": [
                    { "id": 1, "tvdbId": 55555, "title": "Overwrite Exclusion Attempt" },
                    { "id": 2, "tvdbId": 66666, "title": "Migrated Exclusion" }
                ]
            }),
        );

        let radarr_snap = write_json(
            dir.path(),
            "radarr.json",
            &json!({
                "qualityprofile": [
                    { "id": 20, "name": "UHD-2160p", "upgradeAllowed": true, "cutoff": 19, "items": [] }
                ],
                "movie": [
                    {
                        "id": 10,
                        "title": "Blade Runner Overwrite Attempt",
                        "year": 1982,
                        "tmdbId": 78,
                        "imdbId": "tt0083658",
                        "qualityProfileId": 20,
                        "monitored": true,
                        "hasFile": true,
                        "path": existing_movie_dir.to_string_lossy(),
                        "rootFolderPath": movie_root.to_string_lossy(),
                        "movieFile": {
                            "id": 601,
                            "path": ex_movie_dc_file.to_string_lossy(),
                            "size": ex_dc_stat.size_bytes,
                            "edition": "Director's Cut",
                            "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
                        }
                    },
                    {
                        "id": 11,
                        "title": "Arrival",
                        "year": 2016,
                        "tmdbId": 329865,
                        "imdbId": "tt2543164",
                        "qualityProfileId": 20,
                        "monitored": true,
                        "hasFile": true,
                        "path": new_movie_dir.to_string_lossy(),
                        "rootFolderPath": movie_root.to_string_lossy(),
                        "collection": { "tmdbId": 422837, "title": "Arrival Collection" },
                        "movieFile": {
                            "id": 602,
                            "path": new_movie_file.to_string_lossy(),
                            "size": new_mv_stat.size_bytes,
                            "edition": "IMAX",
                            "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
                        }
                    }
                ],
                "collection": [
                    { "id": 1, "tmdbId": 422837, "title": "Arrival Collection", "monitored": true, "qualityProfileId": 20, "rootFolderPath": movie_root.to_string_lossy() }
                ],
                "exclusions": [
                    { "id": 1, "tmdbId": 99999, "movieTitle": "Overwrite Movie Exclusion" },
                    { "id": 2, "tmdbId": 88888, "movieTitle": "New Excluded Movie", "movieYear": 2021 }
                ]
            }),
        );

        let tv_plan_id;
        let movie_plan_id;
        {
            let db = Database::open(&db_path).unwrap();
            let tv_rev =
                review_detached_video_migration(&db, ArrSourceKind::Sonarr, &tv_root, &sonarr_snap)
                    .await
                    .unwrap();
            assert_eq!(tv_rev.planned_items, 1);
            assert_eq!(tv_rev.skipped_existing_items, 1);
            tv_plan_id = tv_rev.plan_id.clone();

            let tv_app = apply_detached_video_migration(
                &db,
                &tv_plan_id,
                ArrSourceKind::Sonarr,
                &tv_root,
                &sonarr_snap,
            )
            .await
            .unwrap();
            assert!(!tv_app.idempotent_replay);
            assert_eq!(tv_app.applied_items, 1);
            assert_eq!(tv_app.skipped_existing_items, 1);

            let mv_rev = review_detached_video_migration(
                &db,
                ArrSourceKind::Radarr,
                &movie_root,
                &radarr_snap,
            )
            .await
            .unwrap();
            assert_eq!(mv_rev.planned_items, 1);
            assert_eq!(mv_rev.skipped_existing_items, 1);
            movie_plan_id = mv_rev.plan_id.clone();

            let mv_app = apply_detached_video_migration(
                &db,
                &movie_plan_id,
                ArrSourceKind::Radarr,
                &movie_root,
                &radarr_snap,
            )
            .await
            .unwrap();
            assert!(!mv_app.idempotent_replay);
            assert_eq!(mv_app.applied_items, 1);
            assert_eq!(mv_app.skipped_existing_items, 1);
        }

        // Reopen DB twice and assert every invariant
        for _ in 0..2 {
            let db = Database::open(&db_path).unwrap();

            // Pre-existing series preserved without clobbering manual fields or tags
            let ex_series = db
                .get_catalog_item("custom-series-id")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ex_series.title, "ExistingShow");
            assert!(!ex_series.monitored);
            assert_eq!(ex_series.quality_profile, "user-tv-profile");
            assert_eq!(ex_series.metadata_json["manual_note"], "keep-me");
            assert_eq!(
                db.list_item_tags("custom-series-id").await.unwrap(),
                vec!["operator-tag".to_string()]
            );

            // Renumbered special S00E03 matched by sonarr_episode_id=9001 without duplicate S00E01
            let ex_nodes = db.list_catalog_nodes("custom-series-id").await.unwrap();
            assert!(!ex_nodes
                .iter()
                .any(|n| n.index_number == Some(0) && n.secondary_index == Some(1)));
            let special = ex_nodes
                .iter()
                .find(|n| n.id == "custom-series-id:s00e03")
                .unwrap();
            assert!(!special.monitored);
            assert!(special.cutoff_met);
            assert_eq!(special.domain_meta["manual_override"], "renumbered-special");

            // New series + tags + scene mapping + episode + verified SHA-256 revision
            let new_series = db.get_catalog_item("sonarr:371980").await.unwrap().unwrap();
            assert_eq!(new_series.title, "Severance");
            assert_eq!(
                db.list_item_tags("sonarr:371980").await.unwrap(),
                vec!["sci-fi".to_string()]
            );
            assert_eq!(db.list_scene_mappings(Some(371980)).await.unwrap().len(), 1);
            let new_files = db
                .list_media_files(Some("sonarr:371980".into()))
                .await
                .unwrap();
            assert_eq!(new_files.len(), 1);
            assert!(db
                .verified_media_file(&new_files[0].id)
                .await
                .unwrap()
                .is_some());

            // Pre-existing user quality profile & custom format preserved (managed_by = 'user')
            let tv_qps = db.list_quality_profiles(Some(MediaKind::Tv)).await.unwrap();
            let user_qp = tv_qps.iter().find(|p| p.id == "user-tv-profile").unwrap();
            assert_eq!(user_qp.profile_json["user_locked"], true);
            assert!(tv_qps.iter().any(|p| p.name == "Migrated-TV"));

            let tv_cfs = db.list_custom_formats(Some(MediaKind::Tv)).await.unwrap();
            let user_cf = tv_cfs.iter().find(|c| c.id == "user-tv-cf").unwrap();
            assert_eq!(user_cf.specs_json, json!([{ "name": "user_spec" }]));
            assert!(tv_cfs.iter().any(|c| c.name == "Repack"));

            // Exclusions preserved + new exclusion added
            let tv_excl = db
                .list_import_exclusions(Some(MediaKind::Tv))
                .await
                .unwrap();
            assert_eq!(tv_excl.len(), 2);
            assert_eq!(
                tv_excl
                    .iter()
                    .find(|e| e.external_id == "55555")
                    .unwrap()
                    .title,
                "User Excluded Show"
            );

            // Radarr: pre-existing movie + Edition slots ("Director's Cut" + "Theatrical") preserved
            let ex_mv = db
                .get_catalog_item("custom-movie-id")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ex_mv.title, "Blade Runner");
            assert!(!ex_mv.monitored);
            assert_eq!(ex_mv.quality_profile, "user-movie-profile");
            let ex_mv_nodes = db.list_catalog_nodes("custom-movie-id").await.unwrap();
            assert_eq!(ex_mv_nodes.len(), 2);
            assert_eq!(
                ex_mv_nodes
                    .iter()
                    .find(|n| n.title == "Director's Cut")
                    .unwrap()
                    .domain_meta["manual"],
                "keep-dc"
            );
            assert_eq!(
                ex_mv_nodes
                    .iter()
                    .find(|n| n.title == "Theatrical")
                    .unwrap()
                    .domain_meta["manual"],
                "keep-theatrical"
            );

            // Radarr: new movie + Edition slot ("IMAX") + collection quality_profile + verified file
            let new_mv_nodes = db.list_catalog_nodes("radarr:329865").await.unwrap();
            assert_eq!(new_mv_nodes.len(), 1);
            assert_eq!(new_mv_nodes[0].node_kind, CatalogNodeKind::Edition);
            assert_eq!(new_mv_nodes[0].title, "IMAX");
            let cols = db.list_movie_collections().await.unwrap();
            assert_eq!(cols.len(), 1);
            assert_eq!(cols[0].quality_profile, "UHD-2160p");
            let mv_files = db
                .list_media_files(Some("radarr:329865".into()))
                .await
                .unwrap();
            assert_eq!(mv_files.len(), 1);
            assert!(db
                .verified_media_file(&mv_files[0].id)
                .await
                .unwrap()
                .is_some());
        }
    }

    #[tokio::test]
    async fn detached_migration_idempotent_replay_and_drift_guards() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let tv_root = dir.path().join("tv");
        let show_dir = tv_root.join("Severance");
        std::fs::create_dir_all(show_dir.join("Season 01")).unwrap();
        let ep_file = show_dir.join("Season 01/Severance - S01E01.mkv");
        std::fs::write(&ep_file, b"severance-bytes").unwrap();
        let ep_sz = std::fs::metadata(&ep_file).unwrap().len();

        let snap = write_json(
            dir.path(),
            "sonarr.json",
            &json!({
                "qualityprofile": [{ "id": 10, "name": "HD-1080p", "upgradeAllowed": true, "cutoff": 7, "items": [] }],
                "series": [{
                    "id": 1,
                    "title": "Severance",
                    "year": 2022,
                    "tvdbId": 371980,
                    "qualityProfileId": 10,
                    "monitored": true,
                    "path": show_dir.to_string_lossy(),
                    "seasons": [{ "seasonNumber": 1, "monitored": true }]
                }],
                "episode": [{
                    "id": 100,
                    "seriesId": 1,
                    "seasonNumber": 1,
                    "episodeNumber": 1,
                    "title": "Pilot",
                    "monitored": true,
                    "hasFile": true,
                    "episodeFileId": 200
                }],
                "episodefile": [{
                    "id": 200,
                    "seriesId": 1,
                    "path": ep_file.to_string_lossy(),
                    "size": ep_sz,
                    "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
                }]
            }),
        );

        let db = Database::open(&db_path).unwrap();
        let rev = review_detached_video_migration(&db, ArrSourceKind::Sonarr, &tv_root, &snap)
            .await
            .unwrap();

        // Replay twice: apply #1 then apply #2 -> idempotent_replay == true
        let app1 = apply_detached_video_migration(
            &db,
            &rev.plan_id,
            ArrSourceKind::Sonarr,
            &tv_root,
            &snap,
        )
        .await
        .unwrap();
        assert!(!app1.idempotent_replay);

        let app2 = apply_detached_video_migration(
            &db,
            &rev.plan_id,
            ArrSourceKind::Sonarr,
            &tv_root,
            &snap,
        )
        .await
        .unwrap();
        assert!(app2.idempotent_replay);
        assert_eq!(app2.local_revision_after, app1.local_revision_after);
        assert_eq!(app2.applied_items, 0);
        assert_eq!(app2.applied_files, 0);

        // Mutate a DB row between review and apply -> fails closed with MonarrError::Policy and 0 writes
        let dir2 = tempdir().unwrap();
        let tv_root2 = dir2.path().join("tv");
        let show_dir2 = tv_root2.join("Andor");
        std::fs::create_dir_all(&show_dir2).unwrap();
        let db2 = Database::open(&dir2.path().join("monarr.db")).unwrap();
        let now = Utc::now();
        db2.upsert_catalog_item(&CatalogItem {
            id: "pre-existing".into(),
            kind: MediaKind::Tv,
            title: "PreExisting".into(),
            year: Some(2020),
            external_id: Some("tvdb:11111".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: tv_root2.join("PreExisting"),
            status: "wanted".into(),
            metadata_json: json!({ "tvdb_id": 11111 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let snap2 = write_json(
            dir2.path(),
            "andor.json",
            &json!({
                "series": [{
                    "id": 2,
                    "title": "Andor",
                    "year": 2022,
                    "tvdbId": 391060,
                    "monitored": true,
                    "path": show_dir2.to_string_lossy()
                }]
            }),
        );
        let rev2 = review_detached_video_migration(&db2, ArrSourceKind::Sonarr, &tv_root2, &snap2)
            .await
            .unwrap();

        // Mutate pre-existing row between review and apply
        let mut pre = db2.get_catalog_item("pre-existing").await.unwrap().unwrap();
        pre.monitored = false;
        db2.upsert_catalog_item(&pre).await.unwrap();

        let err_db = apply_detached_video_migration(
            &db2,
            &rev2.plan_id,
            ArrSourceKind::Sonarr,
            &tv_root2,
            &snap2,
        )
        .await
        .unwrap_err();
        assert!(matches!(err_db, MonarrError::Policy(_)));
        assert!(db2
            .get_catalog_item("sonarr:391060")
            .await
            .unwrap()
            .is_none());

        // Mutate snapshot bytes between review and apply -> fails closed
        let db3 = Database::open(&dir2.path().join("monarr3.db")).unwrap();
        let rev3 = review_detached_video_migration(&db3, ArrSourceKind::Sonarr, &tv_root2, &snap2)
            .await
            .unwrap();
        let mutated_snap2 = write_json(
            dir2.path(),
            "andor.json",
            &json!({
                "series": [{
                    "id": 2,
                    "title": "Andor Tampered",
                    "year": 2022,
                    "tvdbId": 391060,
                    "monitored": true,
                    "path": show_dir2.to_string_lossy()
                }]
            }),
        );
        let err_snap = apply_detached_video_migration(
            &db3,
            &rev3.plan_id,
            ArrSourceKind::Sonarr,
            &tv_root2,
            &mutated_snap2,
        )
        .await
        .unwrap_err();
        assert!(matches!(err_snap, MonarrError::Policy(_)));
        assert!(db3
            .get_catalog_item("sonarr:391060")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn owned_only_reversal_preserves_preexisting_and_operator_edited_migrated_items() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let movie_root = dir.path().join("movies");
        let pre_dir = movie_root.join("PreExisting (2010)");
        let mig1_dir = movie_root.join("Arrival (2016)");
        let mig2_dir = movie_root.join("Dune (2021)");
        std::fs::create_dir_all(&pre_dir).unwrap();
        std::fs::create_dir_all(&mig1_dir).unwrap();
        std::fs::create_dir_all(&mig2_dir).unwrap();

        let mig1_file = mig1_dir.join("Arrival (2016).mkv");
        let mig2_file = mig2_dir.join("Dune (2021).mkv");
        std::fs::write(&mig1_file, b"arrival-bytes").unwrap();
        std::fs::write(&mig2_file, b"dune-bytes").unwrap();
        let mig1_sz = std::fs::metadata(&mig1_file).unwrap().len();
        let mig2_sz = std::fs::metadata(&mig2_file).unwrap().len();

        let now = Utc::now();
        {
            let db = Database::open(&db_path).unwrap();
            db.upsert_catalog_item(&CatalogItem {
                id: "pre-movie".into(),
                kind: MediaKind::Movie,
                title: "PreExisting".into(),
                year: Some(2010),
                external_id: Some("tmdb:1001".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: pre_dir.clone(),
                status: "wanted".into(),
                metadata_json: json!({ "tmdb_id": 1001 }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        let snap = write_json(
            dir.path(),
            "radarr_reverse.json",
            &json!({
                "tag": [{ "id": 1, "label": "imax" }],
                "qualityprofile": [{ "id": 20, "name": "UHD-2160p", "upgradeAllowed": true, "cutoff": 19, "items": [] }],
                "movie": [
                    {
                        "id": 11,
                        "title": "Arrival",
                        "year": 2016,
                        "tmdbId": 329865,
                        "qualityProfileId": 20,
                        "monitored": true,
                        "hasFile": true,
                        "tags": [1],
                        "path": mig1_dir.to_string_lossy(),
                        "movieFile": {
                            "id": 701,
                            "path": mig1_file.to_string_lossy(),
                            "size": mig1_sz,
                            "edition": "Theatrical",
                            "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
                        }
                    },
                    {
                        "id": 12,
                        "title": "Dune",
                        "year": 2021,
                        "tmdbId": 438631,
                        "qualityProfileId": 20,
                        "monitored": true,
                        "hasFile": true,
                        "tags": [1],
                        "path": mig2_dir.to_string_lossy(),
                        "movieFile": {
                            "id": 702,
                            "path": mig2_file.to_string_lossy(),
                            "size": mig2_sz,
                            "edition": "IMAX",
                            "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
                        }
                    }
                ],
                "exclusions": [{ "id": 1, "tmdbId": 77777, "movieTitle": "Excluded" }]
            }),
        );

        let plan_id;
        {
            let db = Database::open(&db_path).unwrap();
            let rev =
                review_detached_video_migration(&db, ArrSourceKind::Radarr, &movie_root, &snap)
                    .await
                    .unwrap();
            plan_id = rev.plan_id.clone();
            apply_detached_video_migration(
                &db,
                &plan_id,
                ArrSourceKind::Radarr,
                &movie_root,
                &snap,
            )
            .await
            .unwrap();

            // Operator manually edits 1 migrated item ("Dune")
            let mut dune = db.get_catalog_item("radarr:438631").await.unwrap().unwrap();
            dune.quality_profile = "operator-custom".into();
            dune.monitored = false;
            db.upsert_catalog_item(&dune).await.unwrap();

            let rev_res = reverse_detached_video_migration(&db, &plan_id)
                .await
                .unwrap();
            assert!(!rev_res.already_reversed);
            assert!(rev_res.reversed_count > 0);
            assert!(rev_res.preserved_modified >= 1);
            assert!(rev_res.preserved_in_use >= 1);

            // Reversing a second time is idempotent
            let rev_res2 = reverse_detached_video_migration(&db, &plan_id)
                .await
                .unwrap();
            assert!(rev_res2.already_reversed);
        }

        // Reopen DB twice and verify pre-existing + operator-edited item survive, unmodified removed
        for _ in 0..2 {
            let db = Database::open(&db_path).unwrap();
            assert!(db.get_catalog_item("pre-movie").await.unwrap().is_some());
            let dune = db.get_catalog_item("radarr:438631").await.unwrap().unwrap();
            assert_eq!(dune.quality_profile, "operator-custom");
            assert!(!dune.monitored);
            assert_eq!(
                db.list_media_files(Some("radarr:438631".into()))
                    .await
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                db.list_catalog_nodes("radarr:438631").await.unwrap().len(),
                1
            );

            // Unmodified migrated item, nodes, files, and exclusion were reversed
            assert!(db
                .get_catalog_item("radarr:329865")
                .await
                .unwrap()
                .is_none());
            assert!(db
                .list_media_files(Some("radarr:329865".into()))
                .await
                .unwrap()
                .is_empty());
            assert!(db
                .list_catalog_nodes("radarr:329865")
                .await
                .unwrap()
                .is_empty());
            assert!(db
                .list_import_exclusions(Some(MediaKind::Movie))
                .await
                .unwrap()
                .is_empty());
        }
    }

    #[tokio::test]
    async fn video_migration_runtime_admission_256m_heavy_medium_hold_has_zero_deadlock() {
        use monarr_kernel::{AdmissionKind, ContainerMemoryBudget, SharedAdmissionController};
        use std::sync::Arc;
        use std::time::Duration;

        let dir = tempdir().unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * 1024 * 1024));
        let ctrl = Arc::new(SharedAdmissionController::new(&budget));
        let db = Database::open_in_memory().unwrap();
        db.set_byte_verification_admission(ctrl.clone());

        let now = Utc::now();
        let path = dir.path().join("movie.mkv");
        std::fs::write(&path, b"deadlock-free-256m-payload").unwrap();
        let file = MediaFileEntry::discovered(
            "movie-vm-deadlock",
            path.clone(),
            &std::fs::metadata(&path).unwrap(),
        );
        let item = CatalogItem {
            id: "movie-vm-deadlock".into(),
            kind: MediaKind::Movie,
            title: "Deadlock Check Movie".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.register_discovered_media(&[item], vec![file.clone()])
            .await
            .unwrap();

        // Saturate both Heavy and Medium slots on the 256 MiB mutual-exclusion profile.
        let heavy_hold = ctrl.acquire(AdmissionKind::OfflineTranscode).await.unwrap();
        let medium_hold = ctrl.acquire(AdmissionKind::InodeWalk).await.unwrap();
        assert!(ctrl.try_acquire(AdmissionKind::DiskProbe).is_none());

        // DB capture and verified-file reads use leaf-tier ByteVerify, avoiding any deadlock.
        let rev_inst =
            tokio::time::timeout(Duration::from_secs(5), db.capture_file_revision(&file))
                .await
                .expect("capture_file_revision timed out under Heavy+Medium hold")
                .unwrap();
        let rev_static = tokio::time::timeout(
            Duration::from_secs(5),
            Database::capture_media_revision(&file),
        )
        .await
        .expect("capture_media_revision timed out under Heavy+Medium hold")
        .unwrap();
        assert_eq!(rev_inst.sha256(), rev_static.sha256());

        let opened = tokio::time::timeout(
            Duration::from_secs(5),
            db.open_verified_media_file(&file.id),
        )
        .await
        .expect("open_verified_media_file timed out under Heavy+Medium hold")
        .unwrap();
        assert!(opened.is_some());
        drop(opened);

        let bulk = tokio::time::timeout(
            Duration::from_secs(5),
            db.verified_media_files(std::slice::from_ref(&file.id)),
        )
        .await
        .expect("verified_media_files timed out under Heavy+Medium hold")
        .unwrap();
        assert!(bulk.contains_key(&file.id));

        drop(medium_hold);
        drop(heavy_hold);

        let snap = ctrl.snapshot();
        assert!(snap.by_class["byte_verify"].granted >= 4);
        assert_eq!(snap.byte_verify_available, snap.byte_verify_capacity);
        assert_eq!(snap.reserved_memory_bytes, 0);
        assert!(!db
            .catalog_item_has_identity_hold("movie-vm-deadlock")
            .await
            .unwrap());

        drop(db);
        drop(ctrl);
        let fallback = Database::capture_media_revision(&file).await.unwrap();
        assert_eq!(fallback.sha256(), rev_inst.sha256());
    }
}
