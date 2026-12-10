use crate::sonarr_radarr::{
    parse_quality_definition_v3, quality_def_row_to_scoring, InteractiveSearchRequest,
};
use crate::tv_automation::{deterministic_compat_id, title_slug};
use crate::{
    build_safety_verdict, collect_importable_media_files, extract_arr_artwork_urls,
    MediaImportResult, MediaManager,
};
use chrono::{DateTime, Duration, Utc};
#[cfg(feature = "movies")]
use monarr_arr::domains::radarr::{
    normalize_whitelisted_subs, MinimumAvailability, RadarrDomain, RadarrMovieMeta,
};
#[cfg(feature = "tv")]
use monarr_arr::domains::sonarr::{SonarrDomain, SonarrSeriesMeta};
use monarr_core::{
    classify_movie_availability_state, redact_embedded_urls, CatalogItem, DeletePolicy,
    DiskSpaceInfo, ExternalIdRef, ExternalIdScheme, MediaInfoSummary, MediaKind, MonarrError,
    MonarrEvent, ReleaseCandidate, Result, SearchQuery, TransferAction, TransferBackend,
    TransferBinding, TransferBindingState,
};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::{
    ArrCommandRow, BlocklistEntryRow, CustomFormatRow, Database, ImportExclusionRow,
    MediaFileDetailsRow, MediaFileEntry, MovieCollectionRow, QualityDefinitionRow,
    QualityProfileRow,
};
use monarr_scoring::{
    canonical_title_matches, normalize_search_title, parse_episode_title, parse_movie_title,
    parse_release, ArrQuality, ArrQualityProfile, CustomFormat, CustomFormatHit, CustomFormatInput,
    CustomFormatSpecKind, CustomFormatSpecification, DelayProfile, DownloadDecision,
    ExistingMediaSnapshot, IndexerFlags, Language, QualityDefinition, QualityModel, ReleaseType,
    ScoreExplanation, UpgradableSpecification,
};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MovieRssSyncReport {
    pub dry_run: bool,
    pub rss_candidates: usize,
    pub monitored_movies: usize,
    pub matched_movies: usize,
    pub would_grab: Vec<Value>,
    pub grabbed: Vec<Value>,
    pub skipped: Vec<Value>,
    pub errors: BTreeMap<String, String>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualImportExecuteItem {
    pub path: String,
    pub catalog_item_id: String,
    #[serde(default)]
    pub node_ids: Vec<String>,
    #[serde(default)]
    pub release_title: Option<String>,
    #[serde(default)]
    pub info_hash: Option<String>,
}

/// Full native & Radarr-compat movie settings patch (`PATCH /api/v1/movies/{id}` / `PUT /radarr/api/v3/movie/{id}`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MovieUpdatePatch {
    pub monitored: Option<bool>,
    pub quality_profile: Option<String>,
    /// Accepts integer compat ID OR string (`"radarr:4"`, `"4"`, `"Ultra-HD"`, `"default"`).
    pub quality_profile_id: Option<Value>,
    pub minimum_availability: Option<String>,
    pub availability_delay_days: Option<i64>,
    pub root_path: Option<String>,
    #[serde(default)]
    pub move_files: bool,
    /// Tag labels or numeric compat tag IDs.
    pub tags: Option<Vec<String>>,
    pub allow_hardcoded_subs: Option<bool>,
    pub whitelisted_hardcoded_subs: Option<Vec<String>>,
    pub edition: Option<String>,
    pub release_group: Option<String>,
    pub certification: Option<String>,
    pub runtime_mins: Option<u32>,
    pub in_cinemas: Option<String>,
    pub digital_release: Option<String>,
    pub physical_release: Option<String>,
    pub collection_tmdb_id: Option<u64>,
}

/// Full collection update patch (`PATCH /api/v1/movies/collections/{id}` / `PUT /radarr/api/v3/collection/{id}`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MovieCollectionPatch {
    pub monitored: Option<bool>,
    pub root_path: Option<String>,
    pub quality_profile: Option<String>,
    pub quality_profile_id: Option<Value>,
    pub minimum_availability: Option<String>,
    pub search_on_add: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionPartCache {
    pub tmdb_id: u64,
    pub title: String,
    pub release_date: Option<String>,
    pub poster_path: Option<String>,
    pub overview: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionCacheEntry {
    pub tmdb_id: u64,
    pub title: String,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub parts: Vec<CollectionPartCache>,
    pub fetched_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CollectionPrefs {
    #[serde(default)]
    pub minimum_availability: Option<String>,
    #[serde(default)]
    pub search_on_add: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CollectionSyncReport {
    pub synced: usize,
    pub added: usize,
    pub excluded_skipped: usize,
    pub already_in_library: usize,
    pub searches_triggered: usize,
    pub errors: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MovieImportScoringContext {
    pub canonical_score: i32,
    pub matched_cf_ids: Vec<String>,
    pub matched_cf_names: Vec<String>,
    pub rename_cf_names: Vec<String>,
    pub quality: QualityModel,
    pub quality_label: String,
    pub release_group: Option<String>,
    pub edition: Option<String>,
    pub scene_name: Option<String>,
    pub languages: Vec<Language>,
    pub mediainfo: Option<MediaInfoSummary>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MovieTransferFailedOutcome {
    pub handled: bool,
    pub catalog_item_id: Option<String>,
    pub blocklisted_inserted: bool,
    pub retry_triggered: bool,
    pub retry_skipped_reason: Option<String>,
    pub retries_in_window: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProvisionMovieRequest {
    pub tmdb_id: u64,
    pub title: String,
    pub year: Option<u16>,
    pub imdb_id: Option<String>,
    pub quality_profile: Option<String>,
    pub root_path: Option<PathBuf>,
    #[serde(default)]
    pub is_4k: bool,
    #[serde(default)]
    pub bypass_exclusion: bool,
    #[serde(default = "default_true_bool")]
    pub search_now: bool,
    pub minimum_availability: Option<String>,
}

fn default_true_bool() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvisionMovieOutcome {
    pub catalog_item_id: String,
    pub created: bool,
    pub upgraded_profile: bool,
    pub search_triggered: bool,
    pub available_now: bool,
}

pub fn radarr_compat_movie_id_preferred(item: &CatalogItem) -> u64 {
    if let Some(id) = item
        .metadata_json
        .get("radarr_id")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
    {
        return id;
    }
    if let Some(rest) = item.id.strip_prefix("radarr:") {
        if let Ok(parsed) = rest.parse::<u64>() {
            if parsed > 0 && parsed <= 1_000_000_000 {
                return parsed;
            }
        }
    }
    deterministic_compat_id(&item.id, 100_000_000)
}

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

fn quality_json_for_compat(kind: MediaKind, qm: &QualityModel) -> Value {
    let qid = match kind {
        MediaKind::Movie => qm.quality.radarr_id(),
        _ => qm.quality.sonarr_id(),
    };
    json!({
        "quality": {
            "id": qid,
            "name": qm.quality.title(),
            "source": qm.quality.source(),
            "resolution": qm.quality.resolution_px(),
        },
        "revision": qm.revision,
    })
}

fn command_row_to_arr_json(row: &ArrCommandRow) -> Value {
    let mut out = json!({
        "id": row.id,
        "name": row.name,
        "commandName": row.name,
        "message": row.message.clone().unwrap_or_else(|| "Completed".to_string()),
        "body": row.body_json,
        "priority": "normal",
        "status": row.status,
        "result": row.result.clone().unwrap_or_else(|| "successful".to_string()),
        "queued": row.queued_at.to_rfc3339(),
        "trigger": "manual",
    });
    if let Some(st) = row.started_at {
        out["started"] = json!(st.to_rfc3339());
    }
    if let Some(en) = row.ended_at {
        out["ended"] = json!(en.to_rfc3339());
    }
    if let Some(ref res) = row.result_json {
        out["monarrResult"] = res.clone();
    }
    out
}

#[cfg(feature = "movies")]
pub fn score_explanation_from_radarr_decision(
    release_title: &str,
    decision: &DownloadDecision,
    profile: &ArrQualityProfile,
) -> ScoreExplanation {
    let mut parsed = parse_release(release_title);
    let mv_parsed = parse_movie_title(release_title);
    parsed.quality_label = decision.quality.quality.title().to_string();
    parsed.quality = Some(decision.quality.clone());
    if parsed.edition.is_none() {
        parsed.edition = mv_parsed.edition;
    }
    if parsed.release_group.is_none() {
        parsed.release_group = mv_parsed.release_group;
    }
    let q_idx = profile.get_index(decision.quality.quality, true).index;
    let base_quality_score = q_idx.saturating_mul(100);
    let meets_cutoff =
        !UpgradableSpecification::quality_cutoff_not_met(profile, &decision.quality, None);
    let hits: Vec<CustomFormatHit> = decision
        .matched_custom_formats
        .iter()
        .map(|(name, score)| CustomFormatHit {
            name: name.clone(),
            score: *score,
        })
        .collect();
    let reject_reasons: Vec<String> = decision
        .rejections
        .iter()
        .map(|r| r.message.clone())
        .collect();
    ScoreExplanation {
        parsed,
        profile: profile.name.clone(),
        accepted: decision.approved,
        meets_cutoff,
        base_quality_score,
        custom_format_score: decision.custom_format_score,
        total_score: base_quality_score.saturating_add(decision.custom_format_score),
        hits,
        reject_reasons,
    }
}

/// Recompute and persist `catalog_items.status` for a movie based on active `media_files`,
/// `monitored` flag, and `RadarrDomain::is_movie_available_with_policy`.
#[cfg(feature = "movies")]
pub async fn recompute_movie_status(
    db: &Database,
    item: &mut CatalogItem,
    now: DateTime<Utc>,
) -> Result<bool> {
    if item.kind != MediaKind::Movie {
        return Ok(false);
    }
    let active_files = db.list_media_files(Some(item.id.clone())).await?;
    let meta = RadarrMovieMeta::from_catalog_item(item);
    let desired = if !active_files.is_empty() {
        "available"
    } else if !item.monitored {
        "unmonitored"
    } else if RadarrDomain::is_movie_available_with_policy(&meta, now) {
        "wanted"
    } else {
        let mut probe = item.clone();
        if probe.status == "available" {
            probe.status = "wanted".to_string();
        }
        classify_movie_availability_state(&probe, now).0
    };
    if item.status != desired {
        item.status = desired.to_string();
        item.updated_at = now;
        db.upsert_catalog_item(item).await?;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(feature = "movies")]
fn resolve_quality_profile_row_for_movie<'a>(
    raw: &str,
    profiles: &'a [QualityProfileRow],
) -> Option<&'a QualityProfileRow> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    if let Some(found) = profiles
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(trimmed) || p.name.to_ascii_lowercase() == lowered)
    {
        return Some(found);
    }
    let num_candidate = trimmed
        .strip_prefix("radarr:")
        .or_else(|| trimmed.strip_prefix("sonarr:"))
        .unwrap_or(trimmed);
    if let Ok(pid) = num_candidate.parse::<u64>() {
        return profiles
            .iter()
            .enumerate()
            .find(|(idx, p)| {
                compat_quality_profile_id(&p.id, "radarr:", *idx) == pid
                    || p.id == pid.to_string()
                    || p.profile_json.get("id").and_then(Value::as_u64) == Some(pid)
            })
            .map(|(_, p)| p);
    }
    None
}

async fn resolve_movie_tags_to_labels(db: &Database, raw_tags: &[String]) -> Result<Vec<String>> {
    if raw_tags.is_empty() {
        return Ok(Vec::new());
    }
    let existing = db.list_tags().await.unwrap_or_default();
    let mut resolved = Vec::new();
    let mut seen = HashSet::new();
    let mut max_num = existing
        .iter()
        .filter_map(|t| t.id.strip_prefix("radarr:")?.parse::<u64>().ok())
        .max()
        .unwrap_or(10);

    for raw in raw_tags {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let by_id = trimmed.parse::<u64>().ok().and_then(|num| {
            existing.iter().find(|t| {
                t.id == format!("radarr:{num}")
                    || t.id == num.to_string()
                    || t.id
                        .strip_prefix("radarr:")
                        .and_then(|s| s.parse::<u64>().ok())
                        == Some(num)
            })
        });
        let label = if let Some(tag_row) = by_id {
            tag_row.label.clone()
        } else if let Some(found) = existing
            .iter()
            .find(|t| t.label.eq_ignore_ascii_case(trimmed) || t.id == trimmed)
        {
            found.label.clone()
        } else {
            max_num += 1;
            let new_id = format!("radarr:{max_num}");
            db.upsert_tag(&new_id, trimmed).await?;
            trimmed.to_string()
        };
        if seen.insert(label.to_ascii_lowercase()) {
            resolved.push(label);
        }
    }
    Ok(resolved)
}

fn custom_format_spec_to_arr_v3(spec: &CustomFormatSpecification, is_movie: bool) -> Value {
    let (implementation, fields) = match &spec.spec {
        CustomFormatSpecKind::ReleaseTitle { pattern } => (
            "ReleaseTitleSpecification",
            vec![json!({ "name": "value", "value": pattern })],
        ),
        CustomFormatSpecKind::ReleaseGroup { pattern } => (
            "ReleaseGroupSpecification",
            vec![json!({ "name": "value", "value": pattern })],
        ),
        CustomFormatSpecKind::Edition { pattern } => (
            "EditionSpecification",
            vec![json!({ "name": "value", "value": pattern })],
        ),
        CustomFormatSpecKind::Source { source } => (
            "SourceSpecification",
            vec![json!({ "name": "value", "value": format!("{source:?}") })],
        ),
        CustomFormatSpecKind::Resolution { resolution } => (
            "ResolutionSpecification",
            vec![json!({ "name": "value", "value": resolution })],
        ),
        CustomFormatSpecKind::QualityModifier { modifier } => (
            "QualityModifierSpecification",
            vec![json!({ "name": "value", "value": format!("{modifier:?}") })],
        ),
        CustomFormatSpecKind::Language {
            language,
            except_language,
        } => (
            "LanguageSpecification",
            vec![
                json!({ "name": "value", "value": format!("{language:?}") }),
                json!({ "name": "exceptLanguage", "value": except_language }),
            ],
        ),
        CustomFormatSpecKind::IndexerFlag { flag } => {
            let _ = is_movie;
            (
                "IndexerFlagSpecification",
                vec![json!({ "name": "value", "value": flag })],
            )
        }
        CustomFormatSpecKind::Size { min_gb, max_gb } => (
            "SizeSpecification",
            vec![
                json!({ "name": "min", "value": min_gb }),
                json!({ "name": "max", "value": max_gb }),
            ],
        ),
        CustomFormatSpecKind::ReleaseType { release_type } => (
            "ReleaseTypeSpecification",
            vec![json!({ "name": "value", "value": format!("{release_type:?}") })],
        ),
        CustomFormatSpecKind::Year { min, max } => (
            "YearSpecification",
            vec![
                json!({ "name": "min", "value": min }),
                json!({ "name": "max", "value": max }),
            ],
        ),
    };
    json!({
        "name": spec.name,
        "implementation": implementation,
        "negate": spec.negate,
        "required": spec.required,
        "fields": fields,
    })
}

fn custom_format_to_arr_v3_json(row: &CustomFormatRow, compat_id: u64) -> Value {
    let is_movie = row.kind == MediaKind::Movie;
    let specifications = if let Ok(specs) =
        serde_json::from_value::<Vec<CustomFormatSpecification>>(row.specs_json.clone())
    {
        Value::Array(
            specs
                .iter()
                .map(|s| custom_format_spec_to_arr_v3(s, is_movie))
                .collect(),
        )
    } else {
        row.specs_json.clone()
    };
    json!({
        "id": compat_id,
        "name": row.name,
        "includeCustomFormatWhenRenaming": row.include_when_renaming,
        "specifications": specifications,
    })
}

async fn rename_sidecar_subtitles_for_video(
    old_video: &Path,
    new_video: &Path,
) -> Vec<(PathBuf, PathBuf)> {
    let (Some(old_dir), Some(old_stem), Some(new_dir), Some(new_stem)) = (
        old_video.parent(),
        old_video.file_stem().and_then(|s| s.to_str()),
        new_video.parent(),
        new_video.file_stem().and_then(|s| s.to_str()),
    ) else {
        return Vec::new();
    };
    let mut moved = Vec::new();
    let Ok(mut rd) = tokio::fs::read_dir(old_dir).await else {
        return moved;
    };
    while let Ok(Some(entry)) = rd.next_entry().await {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if !matches!(ext.as_str(), "srt" | "ass" | "vtt" | "sub" | "idx" | "sup") {
            continue;
        }
        let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let without_ext_len = fname.len().saturating_sub(ext.len() + 1);
        let Some(without_ext) = fname.get(..without_ext_len) else {
            continue;
        };
        if !without_ext.starts_with(old_stem) {
            continue;
        }
        let suffix = &without_ext[old_stem.len()..];
        if !suffix.is_empty() && !suffix.starts_with('.') {
            continue;
        }
        let dest = new_dir.join(format!("{new_stem}{suffix}.{ext}"));
        if dest != p && tokio::fs::rename(&p, &dest).await.is_ok() {
            moved.push((p, dest));
        }
    }
    moved
}

/// Lightweight pure-Rust MediaInfo summary extraction from filename/container metadata (zero subprocesses).
fn probe_movie_mediainfo_lightweight(
    path: &Path,
    release_title: Option<&str>,
) -> Option<MediaInfoSummary> {
    let hint = release_title
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string()
        });
    if hint.trim().is_empty() {
        return None;
    }
    let lower = hint.to_ascii_lowercase();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let video_codec = if lower.contains("x265")
        || lower.contains("h265")
        || lower.contains("h.265")
        || lower.contains("hevc")
    {
        Some("hevc".to_string())
    } else if lower.contains("x264")
        || lower.contains("h264")
        || lower.contains("h.264")
        || lower.contains("avc")
    {
        Some("h264".to_string())
    } else if lower.contains("av1") {
        Some("av1".to_string())
    } else {
        None
    };
    let has_dv = lower.contains("dolby.vision")
        || lower.contains("dolby vision")
        || lower.contains(".dv.")
        || lower.contains(" dv ");
    let has_hdr10plus = lower.contains("hdr10+") || lower.contains("hdr10plus");
    let has_hdr10 = lower.contains("hdr10") || lower.contains(".hdr.") || lower.contains(" hdr ");
    let video_dynamic_range_type = if has_dv && has_hdr10plus {
        Some("DV HDR10+".to_string())
    } else if has_dv && has_hdr10 {
        Some("DV HDR10".to_string())
    } else if has_dv {
        Some("DV".to_string())
    } else if has_hdr10plus {
        Some("HDR10+".to_string())
    } else if has_hdr10 {
        Some("HDR10".to_string())
    } else if lower.contains("hlg") {
        Some("HLG".to_string())
    } else {
        None
    };
    let video_dynamic_range = video_dynamic_range_type.as_ref().map(|_| "HDR".to_string());
    let video_bit_depth =
        if lower.contains("10bit") || lower.contains("10-bit") || video_dynamic_range.is_some() {
            Some(10)
        } else {
            None
        };
    let audio_atmos = lower.contains("atmos");
    let audio_dts_x = lower.contains("dts-x") || lower.contains("dtsx");
    let audio_codec = if lower.contains("truehd") {
        Some("truehd".to_string())
    } else if lower.contains("dts-hd") || lower.contains("dtshd") {
        Some("dts".to_string())
    } else if lower.contains("ddp") || lower.contains("dd+") || lower.contains("eac3") {
        Some("eac3".to_string())
    } else if lower.contains("ac3") || lower.contains("dd5.1") {
        Some("ac3".to_string())
    } else if lower.contains("flac") {
        Some("flac".to_string())
    } else if lower.contains("aac") {
        Some("aac".to_string())
    } else if lower.contains("opus") {
        Some("opus".to_string())
    } else {
        None
    };
    let audio_channels = if lower.contains("7.1") {
        Some("7.1".to_string())
    } else if lower.contains("5.1") {
        Some("5.1".to_string())
    } else if lower.contains("2.0") {
        Some("2.0".to_string())
    } else {
        None
    };
    Some(MediaInfoSummary {
        container: ext,
        video_codec,
        video_bit_depth,
        video_dynamic_range,
        video_dynamic_range_type,
        audio_codec,
        audio_channels,
        audio_atmos,
        audio_dts_x,
        probe_source: "container_header".to_string(),
        ..Default::default()
    })
}

fn collect_movie_manual_import_candidates(folder: &Path, max_count: usize) -> Vec<PathBuf> {
    let mut out = collect_importable_media_files(folder);
    let mut seen: HashSet<PathBuf> = out.iter().cloned().collect();

    fn walk_disc_images(
        dir: &Path,
        out: &mut Vec<PathBuf>,
        seen: &mut HashSet<PathBuf>,
        cap: usize,
    ) {
        if out.len() >= cap {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            if out.len() >= cap {
                break;
            }
            let name_l = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if name_l.starts_with('.') || name_l.contains("sample") {
                continue;
            }
            if p.is_file() {
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .unwrap_or_default();
                if matches!(ext.as_str(), "iso" | "m2ts") && seen.insert(p.clone()) {
                    out.push(p);
                }
            } else if p.is_dir()
                && !matches!(
                    name_l.as_str(),
                    "@eadir" | ".recyclebin" | "#recycle" | "extras" | "featurettes"
                )
            {
                if name_l == "bdmv" {
                    let stream_dir = p.join("STREAM");
                    let mut best_m2ts: Option<(u64, PathBuf)> = None;
                    if let Ok(srd) = std::fs::read_dir(&stream_dir) {
                        for se in srd.flatten() {
                            let sp = se.path();
                            if sp
                                .extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("m2ts"))
                            {
                                let sz = std::fs::metadata(&sp).map(|m| m.len()).unwrap_or(0);
                                if best_m2ts.as_ref().is_none_or(|(b, _)| sz > *b) {
                                    best_m2ts = Some((sz, sp));
                                }
                            }
                        }
                    }
                    if let Some((_, main_m2ts)) = best_m2ts {
                        if seen.insert(main_m2ts.clone()) {
                            out.push(main_m2ts);
                        }
                    } else {
                        let idx = p.join("index.bdmv");
                        if idx.is_file() && seen.insert(idx.clone()) {
                            out.push(idx);
                        }
                    }
                } else {
                    walk_disc_images(&p, out, seen, cap);
                }
            }
        }
    }

    if out.len() < max_count {
        walk_disc_images(folder, &mut out, &mut seen, max_count);
    }
    out.truncate(max_count);
    out
}

impl MediaManager {
    // -------------------------------------------------------------------------
    // Shared Unbound Completion & Movie Domain Automation
    // -------------------------------------------------------------------------

    /// Try binding a completed external transfer to TV first, then Movies (filtered by active kinds when provided).
    pub(crate) async fn try_bind_unbound_completion_for_kinds(
        &self,
        info_hash: &str,
        allowed_kinds: Option<&std::collections::HashSet<MediaKind>>,
    ) -> Result<Option<TransferBinding>> {
        if allowed_kinds.is_none_or(|k| k.contains(&MediaKind::Tv)) {
            if let Some(tv_binding) = self.try_bind_unbound_tv_completion(info_hash).await? {
                return Ok(Some(tv_binding));
            }
        }
        if allowed_kinds.is_none_or(|k| k.contains(&MediaKind::Movie)) {
            return self.try_bind_unbound_movie_completion(info_hash).await;
        }
        Ok(None)
    }

    #[cfg(feature = "movies")]
    pub(crate) async fn try_bind_unbound_movie_completion(
        &self,
        info_hash: &str,
    ) -> Result<Option<TransferBinding>> {
        let cfg = self.media_cfg();
        if cfg.movie_download_category.trim().is_empty() {
            return Ok(None);
        }
        let Some(transfer) = self.transfers.get_transfer(info_hash).await? else {
            return Ok(None);
        };
        let cat_matches = transfer
            .category
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(&cfg.movie_download_category));
        if !cat_matches {
            return Ok(None);
        }

        self.ensure_domain_mutation_allowed(MediaKind::Movie, "try_bind_unbound_movie_completion")?;

        let parsed = parse_movie_title(&transfer.name);
        if parsed.movie_titles.is_empty() {
            return Ok(None);
        }

        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let canary_active = !cfg.movie_canary_item_ids.is_empty();
        let matched_item = items.into_iter().find(|item| {
            if !item.monitored {
                return false;
            }
            if canary_active && !cfg.movie_canary_item_ids.contains(&item.id) {
                return false;
            }
            let meta = RadarrMovieMeta::from_catalog_item(item);
            RadarrDomain::title_matches_movie(&parsed, None, None, item, &meta)
        });
        let Some(item) = matched_item else {
            return Ok(None);
        };

        let now = Utc::now();
        let binding = TransferBinding {
            id: Uuid::new_v4().to_string(),
            info_hash: transfer.info_hash.to_ascii_lowercase(),
            catalog_item_id: item.id.clone(),
            node_ids: Vec::new(),
            indexer_id: transfer.tracker_domain.clone(),
            release_title: transfer.name.clone(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({
                "source": "external_category_match",
                "category": cfg.movie_download_category,
            }),
            state: TransferBindingState::Snatched,
            hnr_protected: transfer.is_private,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        self.db.upsert_transfer_binding(&binding).await?;
        tracing::info!(
            info_hash = %binding.info_hash,
            movie = %item.title,
            category = %cfg.movie_download_category,
            "bound unbound completed Movie transfer for auto-import"
        );
        Ok(Some(binding))
    }

    #[cfg(not(feature = "movies"))]
    pub(crate) async fn try_bind_unbound_movie_completion(
        &self,
        _info_hash: &str,
    ) -> Result<Option<TransferBinding>> {
        Ok(None)
    }

    #[cfg(feature = "movies")]
    pub async fn run_movie_rss_sync_cycle(
        &self,
        dry_run_override: Option<bool>,
    ) -> Result<MovieRssSyncReport> {
        let started = Instant::now();
        let domain_cfg = self.media_cfg().domain_automation(MediaKind::Movie);
        let dry_run = dry_run_override.unwrap_or(domain_cfg.dry_run);
        if !dry_run {
            self.ensure_domain_mutation_allowed(MediaKind::Movie, "movie_rss_sync")?;
        }

        let query = SearchQuery {
            kind: Some(MediaKind::Movie),
            categories: vec![2000],
            limit: Some(150),
            ..Default::default()
        };
        let search_rep = self.indexers.search(&query).await;
        let rss_candidates = search_rep.results.len();
        let errors = search_rep.errors;

        let all_movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let canary_only = !domain_cfg.canary_item_ids.is_empty();
        let monitored: Vec<CatalogItem> = all_movies
            .into_iter()
            .filter(|m| m.monitored && (!canary_only || domain_cfg.canary_item_ids.contains(&m.id)))
            .collect();
        let monitored_movies = monitored.len();

        let custom_formats = self.load_custom_formats_for(MediaKind::Movie).await;
        let delay_profiles = self.load_delay_profiles_for(MediaKind::Movie).await;
        let release_profiles = self.load_release_profiles_for(MediaKind::Movie).await;
        let blocklist_rows = self
            .db
            .list_all_blocklist_entries()
            .await
            .unwrap_or_default();
        let all_bindings = self
            .db
            .list_all_transfer_bindings()
            .await
            .unwrap_or_default();
        let mut bl_hashes = HashSet::new();
        let mut bl_titles = HashSet::new();
        for b in &blocklist_rows {
            if let Some(ref ih) = b.info_hash {
                bl_hashes.insert(ih.to_ascii_lowercase());
            }
            bl_titles.insert(b.source_title.clone());
        }
        for tb in &all_bindings {
            if tb.blocklisted {
                bl_hashes.insert(tb.info_hash.to_ascii_lowercase());
                bl_titles.insert(tb.release_title.clone());
            }
        }

        let now = Utc::now();
        let mut matched_movies = 0usize;
        let mut would_grab = Vec::new();
        let mut grabbed = Vec::new();
        let mut skipped = Vec::new();

        let (mut files_by_item, mut details_by_item, mut tags_by_item, movie_profiles, movie_qdefs) =
            if monitored.is_empty() {
                (
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    Vec::new(),
                    Vec::new(),
                )
            } else {
                let mut f_map: HashMap<String, Vec<MediaFileEntry>> = HashMap::new();
                for f in self.db.list_media_files(None).await.unwrap_or_default() {
                    f_map.entry(f.catalog_item_id.clone()).or_default().push(f);
                }
                let d_map = self
                    .db
                    .list_all_media_file_details()
                    .await
                    .unwrap_or_default();
                let t_map = self.db.list_all_item_tags().await.unwrap_or_default();
                let profs = self
                    .db
                    .list_quality_profiles(Some(MediaKind::Movie))
                    .await
                    .unwrap_or_default();
                let qdefs = self
                    .db
                    .list_quality_definitions(MediaKind::Movie)
                    .await
                    .unwrap_or_default();
                (f_map, d_map, t_map, profs, qdefs)
            };

        for item in &monitored {
            let meta = RadarrMovieMeta::from_catalog_item(item);
            let files = files_by_item.remove(&item.id).unwrap_or_default();
            if files.is_empty() && !RadarrDomain::is_movie_available_with_policy(&meta, now) {
                skipped.push(json!({
                    "catalog_item_id": item.id,
                    "title": item.title,
                    "reason": "not_yet_available",
                }));
                continue;
            }

            let matching_cands: Vec<ReleaseCandidate> = search_rep
                .results
                .iter()
                .filter(|c| {
                    let parsed = parse_movie_title(&c.title);
                    RadarrDomain::title_matches_movie(
                        &parsed,
                        c.imdb_id.as_deref(),
                        c.tmdb_id,
                        item,
                        &meta,
                    )
                })
                .cloned()
                .collect();
            if matching_cands.is_empty() {
                continue;
            }
            matched_movies += 1;

            let file_details = details_by_item.remove(&item.id).unwrap_or_default();
            let item_tags = tags_by_item.remove(&item.id).unwrap_or_default();
            let profile = Self::resolve_arr_quality_profile_from_rows(
                MediaKind::Movie,
                &item.quality_profile,
                &movie_profiles,
                &movie_qdefs,
            );
            let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();

            let existing_disk = files.first().map(|f| {
                let det = file_details.iter().find(|d| d.media_file_id == f.id);
                let parsed = parse_movie_title(&f.path.to_string_lossy());
                let qm = det
                    .and_then(|d| {
                        serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok()
                    })
                    .unwrap_or(parsed.quality);
                ExistingMediaSnapshot {
                    quality: qm,
                    custom_format_score: f.score,
                    release_group: det
                        .and_then(|d| d.release_group.clone())
                        .or(parsed.release_group),
                }
            });

            let existing_queue: Vec<ExistingMediaSnapshot> = all_bindings
                .iter()
                .filter(|tb| {
                    tb.catalog_item_id == item.id
                        && matches!(
                            tb.state,
                            TransferBindingState::Snatched
                                | TransferBindingState::Downloading
                                | TransferBindingState::PendingUnpack
                                | TransferBindingState::ReadyToImport
                        )
                        && !tb.blocklisted
                })
                .map(|tb| {
                    let p = parse_movie_title(&tb.release_title);
                    ExistingMediaSnapshot {
                        quality: p.quality,
                        custom_format_score: tb.grab_cf_score,
                        release_group: p.release_group,
                    }
                })
                .collect();

            let policy = RadarrDomain::movie_decision_policy(&meta);
            let decisions = RadarrDomain::evaluate_radarr_candidates(
                item,
                &matching_cands,
                &profile,
                &custom_formats,
                &delay_profile,
                &release_profiles,
                &item_tags,
                &bl_hashes,
                &bl_titles,
                existing_disk,
                existing_queue,
                policy.availability_delay_days,
                policy.allow_hardcoded_subs,
                &policy.whitelisted_hardcoded_subs,
                false,
            );

            let Some(best) = decisions
                .into_iter()
                .find(|d| d.decision.approved && !d.decision.temporarily_rejected)
            else {
                skipped.push(json!({
                    "catalog_item_id": item.id,
                    "title": item.title,
                    "reason": "no_approved_candidate",
                }));
                continue;
            };

            if dry_run {
                would_grab.push(json!({
                    "catalog_item_id": item.id,
                    "title": item.title,
                    "release_title": best.candidate.title,
                    "indexer_id": best.candidate.indexer_id,
                    "quality": best.decision.quality.quality.title(),
                    "custom_format_score": best.decision.custom_format_score,
                }));
                continue;
            }

            let eval = score_explanation_from_radarr_decision(
                &best.candidate.title,
                &best.decision,
                &profile,
            );
            match self
                .grab_candidate_for_item(
                    &item.id,
                    Vec::new(),
                    &best.candidate,
                    &eval,
                    Some(domain_cfg.download_category.clone()),
                )
                .await
            {
                Ok(binding) => {
                    grabbed.push(json!({
                        "catalog_item_id": item.id,
                        "title": item.title,
                        "release_title": binding.release_title,
                        "info_hash": binding.info_hash,
                        "category": domain_cfg.download_category,
                    }));
                }
                Err(e) => {
                    skipped.push(json!({
                        "catalog_item_id": item.id,
                        "title": item.title,
                        "release_title": best.candidate.title,
                        "reason": e.to_string(),
                    }));
                }
            }
        }

        Ok(MovieRssSyncReport {
            dry_run,
            rss_candidates,
            monitored_movies,
            matched_movies,
            would_grab,
            grabbed,
            skipped,
            errors,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }

    #[cfg(not(feature = "movies"))]
    pub async fn run_movie_rss_sync_cycle(
        &self,
        dry_run_override: Option<bool>,
    ) -> Result<MovieRssSyncReport> {
        Ok(MovieRssSyncReport {
            dry_run: dry_run_override.unwrap_or(true),
            rss_candidates: 0,
            monitored_movies: 0,
            matched_movies: 0,
            would_grab: Vec::new(),
            grabbed: Vec::new(),
            skipped: Vec::new(),
            errors: BTreeMap::new(),
            duration_ms: 0,
        })
    }

    #[cfg(feature = "movies")]
    pub async fn handle_irc_announce_movie_event(
        &self,
        ev: &MonarrEvent,
    ) -> Result<Option<TransferBinding>> {
        let MonarrEvent::ReleaseAnnounced {
            source,
            tracker,
            title,
            download_url,
            size_bytes,
            is_freeleech,
            announce_id,
            filter_id,
            target_catalog,
            category_override,
            at,
        } = ev
        else {
            return Ok(None);
        };
        if let Some(target) = target_catalog.as_deref() {
            let norm = target.trim().to_ascii_lowercase();
            if !norm.is_empty() && norm != "movie" && norm != "auto" {
                return Ok(None);
            }
        }
        self.handle_irc_announce_movie_with_options(
            source,
            tracker,
            title,
            download_url,
            *size_bytes,
            *is_freeleech,
            announce_id.as_deref(),
            filter_id.as_deref(),
            category_override.as_deref(),
            *at,
        )
        .await
    }

    #[cfg(not(feature = "movies"))]
    pub async fn handle_irc_announce_movie_event(
        &self,
        _ev: &MonarrEvent,
    ) -> Result<Option<TransferBinding>> {
        Ok(None)
    }

    #[cfg(feature = "movies")]
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_irc_announce_movie(
        &self,
        source: &str,
        tracker: &str,
        title: &str,
        download_url: &str,
        size_bytes: u64,
        is_freeleech: bool,
        at: DateTime<Utc>,
    ) -> Result<Option<TransferBinding>> {
        self.handle_irc_announce_movie_with_options(
            source,
            tracker,
            title,
            download_url,
            size_bytes,
            is_freeleech,
            None,
            None,
            None,
            at,
        )
        .await
    }

    #[cfg(feature = "movies")]
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_irc_announce_movie_with_options(
        &self,
        source: &str,
        tracker: &str,
        title: &str,
        download_url: &str,
        size_bytes: u64,
        is_freeleech: bool,
        announce_id: Option<&str>,
        filter_id: Option<&str>,
        category_override: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<Option<TransferBinding>> {
        let parsed = parse_movie_title(title);
        if parsed.movie_titles.is_empty() {
            return Ok(None);
        }

        let movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let domain_cfg = self.media_cfg().domain_automation(MediaKind::Movie);
        let canary_only = !domain_cfg.canary_item_ids.is_empty();
        let matched = movies.into_iter().find(|it| {
            if !it.monitored || (canary_only && !domain_cfg.canary_item_ids.contains(&it.id)) {
                return false;
            }
            let meta = RadarrMovieMeta::from_catalog_item(it);
            RadarrDomain::title_matches_movie(&parsed, None, None, it, &meta)
        });
        let Some(item) = matched else {
            return Ok(None);
        };

        if source == "racer:listen_only" {
            tracing::info!(
                tracker = %tracker,
                movie = %item.title,
                release = %title,
                "IRC announce matched Movie catalog (listen_only observation)"
            );
            return Ok(None);
        }
        if !domain_cfg.enabled || domain_cfg.dry_run {
            tracing::debug!(
                movie = %item.title,
                release = %title,
                "skipping live IRC announce grab (Movie automation disabled or dry-run)"
            );
            return Ok(None);
        }
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "handle_irc_announce_movie")?;

        // Deduplicate rapid repeat announces (15-minute sliding window).
        {
            let dedup_key = format!(
                "movie|{}|{}",
                download_url.trim().to_ascii_lowercase(),
                title.trim().to_ascii_lowercase()
            );
            let now = Utc::now();
            let cutoff = now - chrono::Duration::minutes(15);
            let mut guard = self
                .irc_announce_seen
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|_, seen_at| *seen_at >= cutoff);
            if guard.contains_key(&dedup_key) {
                return Ok(None);
            }
            guard.insert(dedup_key, now);
        }

        let files = self
            .db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap_or_default();
        let meta = RadarrMovieMeta::from_catalog_item(&item);
        if files.is_empty() && !RadarrDomain::is_movie_available_with_policy(&meta, Utc::now()) {
            return Ok(None);
        }

        let custom_formats = self.load_custom_formats_for(MediaKind::Movie).await;
        let delay_profiles = self.load_delay_profiles_for(MediaKind::Movie).await;
        let release_profiles = self.load_release_profiles_for(MediaKind::Movie).await;
        let item_tags = self.db.list_item_tags(&item.id).await.unwrap_or_default();
        let profile = self
            .resolve_arr_quality_profile(MediaKind::Movie, &item.quality_profile)
            .await;
        let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();

        let file_details = self
            .db
            .list_media_file_details_for_item(&item.id)
            .await
            .unwrap_or_default();
        let blocklist_rows = self
            .db
            .list_all_blocklist_entries()
            .await
            .unwrap_or_default();
        let all_bindings = self
            .db
            .list_transfer_bindings_for_item(&item.id)
            .await
            .unwrap_or_default();
        let mut bl_hashes = HashSet::new();
        let mut bl_titles = HashSet::new();
        for b in &blocklist_rows {
            if let Some(ref ih) = b.info_hash {
                bl_hashes.insert(ih.to_ascii_lowercase());
            }
            bl_titles.insert(b.source_title.clone());
        }
        for tb in &all_bindings {
            if tb.blocklisted {
                bl_hashes.insert(tb.info_hash.to_ascii_lowercase());
                bl_titles.insert(tb.release_title.clone());
            }
        }

        let existing_disk = files.first().map(|f| {
            let det = file_details.iter().find(|d| d.media_file_id == f.id);
            let fp = parse_movie_title(&f.path.to_string_lossy());
            let qm = det
                .and_then(|d| serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok())
                .unwrap_or(fp.quality);
            ExistingMediaSnapshot {
                quality: qm,
                custom_format_score: f.score,
                release_group: det
                    .and_then(|d| d.release_group.clone())
                    .or(fp.release_group),
            }
        });
        let existing_queue: Vec<ExistingMediaSnapshot> = all_bindings
            .iter()
            .filter(|tb| {
                matches!(
                    tb.state,
                    TransferBindingState::Snatched
                        | TransferBindingState::Downloading
                        | TransferBindingState::PendingUnpack
                        | TransferBindingState::ReadyToImport
                ) && !tb.blocklisted
            })
            .map(|tb| {
                let p = parse_movie_title(&tb.release_title);
                ExistingMediaSnapshot {
                    quality: p.quality,
                    custom_format_score: tb.grab_cf_score,
                    release_group: p.release_group,
                }
            })
            .collect();

        let mut extra = BTreeMap::new();
        extra.insert("origin".to_string(), "irc_announce".to_string());
        if let Some(aid) = announce_id {
            extra.insert("announce_id".to_string(), aid.to_string());
        }
        if let Some(fid) = filter_id {
            extra.insert("filter_id".to_string(), fid.to_string());
        }
        let cand = ReleaseCandidate {
            id: Uuid::new_v4().to_string(),
            indexer_id: format!("irc:{}", tracker.to_ascii_lowercase()),
            indexer_name: tracker.to_string(),
            title: title.to_string(),
            download_url: download_url.to_string(),
            info_hash: None,
            size_bytes,
            seeders: Some(10),
            leechers: Some(0),
            is_freeleech,
            download_volume_factor: if is_freeleech { 0.0 } else { 1.0 },
            upload_volume_factor: 1.0,
            published_at: Some(at),
            categories: vec![2000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".to_string(),
            extra,
        };

        let policy = RadarrDomain::movie_decision_policy(&meta);
        let decisions = RadarrDomain::evaluate_radarr_candidates(
            &item,
            &[cand.clone()],
            &profile,
            &custom_formats,
            &delay_profile,
            &release_profiles,
            &item_tags,
            &bl_hashes,
            &bl_titles,
            existing_disk,
            existing_queue,
            policy.availability_delay_days,
            policy.allow_hardcoded_subs,
            &policy.whitelisted_hardcoded_subs,
            false,
        );
        let Some(best) = decisions
            .into_iter()
            .find(|d| d.decision.approved && !d.decision.temporarily_rejected)
        else {
            return Ok(None);
        };

        let eval =
            score_explanation_from_radarr_decision(&best.candidate.title, &best.decision, &profile);
        let effective_category = category_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or(domain_cfg.download_category);
        let binding = self
            .grab_candidate_for_item(
                &item.id,
                Vec::new(),
                &best.candidate,
                &eval,
                Some(effective_category),
            )
            .await?;
        Ok(Some(binding))
    }

    #[cfg(not(feature = "movies"))]
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_irc_announce_movie(
        &self,
        _source: &str,
        _tracker: &str,
        _title: &str,
        _download_url: &str,
        _size_bytes: u64,
        _is_freeleech: bool,
        _at: DateTime<Utc>,
    ) -> Result<Option<TransferBinding>> {
        Ok(None)
    }

    #[cfg(feature = "movies")]
    pub async fn refresh_movie_metadata(&self, item_id: Option<&str>) -> Result<Value> {
        let targets: Vec<CatalogItem> = match item_id {
            Some(id) => {
                let it = self
                    .db
                    .get_catalog_item(id)
                    .await?
                    .ok_or_else(|| MonarrError::NotFound(format!("movie '{id}' not found")))?;
                if it.kind != MediaKind::Movie {
                    return Err(MonarrError::Config(format!(
                        "catalog item '{id}' is {}, not movie",
                        it.kind.as_str()
                    )));
                }
                vec![it]
            }
            None => self.db.list_catalog_items(Some(MediaKind::Movie)).await?,
        };

        let has_tmdb = self.tmdb_client().is_some();
        let started = Instant::now();
        let mut refreshed = 0usize;
        let mut skipped = 0usize;
        let mut errors = BTreeMap::new();
        let mut iter = targets.into_iter();
        let mut background_remaining = 0usize;

        while let Some(it) = iter.next() {
            if item_id.is_none()
                && (refreshed + skipped) > 0
                && started.elapsed() >= std::time::Duration::from_secs(4)
            {
                let remaining: Vec<CatalogItem> = std::iter::once(it).chain(iter).collect();
                background_remaining = remaining.len();
                let mgr = self.clone();
                tokio::spawn(async move {
                    for rem in remaining {
                        let _ = mgr
                            .refresh_single_movie_and_availability(rem, has_tmdb)
                            .await;
                    }
                });
                break;
            }
            match self
                .refresh_single_movie_and_availability(it, has_tmdb)
                .await
            {
                Ok(true) => refreshed += 1,
                Ok(false) => skipped += 1,
                Err((id, msg)) => {
                    errors.insert(id, msg);
                }
            }
        }

        Ok(json!({
            "refreshed": refreshed,
            "skipped": skipped,
            "errors": errors,
            "background_remaining": background_remaining,
            "status": if background_remaining > 0 { "in_progress" } else { "completed" },
        }))
    }

    #[cfg(feature = "movies")]
    async fn refresh_single_movie_and_availability(
        &self,
        mut it: CatalogItem,
        has_tmdb: bool,
    ) -> std::result::Result<bool, (String, String)> {
        let now = Utc::now();
        let mut did_refresh = false;
        let mut err_out: Option<(String, String)> = None;
        if has_tmdb {
            let item_res = match tokio::time::timeout(
                std::time::Duration::from_secs(4),
                self.refresh_item_metadata(&it.id, true),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err(MonarrError::Network(format!(
                    "metadata refresh timed out for '{}'",
                    it.title
                ))),
            };
            match item_res {
                Ok(rep) => {
                    if rep.updated {
                        did_refresh = true;
                        if let Ok(Some(fresh)) = self.db.get_catalog_item(&it.id).await {
                            it = fresh;
                        }
                    }
                }
                Err(e) => {
                    err_out = Some((it.id.clone(), e.to_string()));
                }
            }
        }

        let meta = RadarrMovieMeta::from_catalog_item(&it);
        let (avail_state, _) = classify_movie_availability_state(&it, now);
        let is_avail = RadarrDomain::is_movie_available_with_policy(&meta, now);
        let files = self
            .db
            .list_media_files(Some(it.id.clone()))
            .await
            .unwrap_or_default();
        let desired_status = if !files.is_empty() {
            "available"
        } else if !it.monitored {
            "unmonitored"
        } else if is_avail {
            "wanted"
        } else {
            avail_state
        };
        if it.status != desired_status {
            it.status = desired_status.to_string();
            it.updated_at = now;
            let _ = self.db.upsert_catalog_item(&it).await;
        }
        if let Some(err) = err_out {
            Err(err)
        } else {
            Ok(did_refresh)
        }
    }

    #[cfg(not(feature = "movies"))]
    pub async fn refresh_movie_metadata(&self, _item_id: Option<&str>) -> Result<Value> {
        Ok(json!({ "refreshed": 0, "skipped": 0, "errors": {} }))
    }

    // -------------------------------------------------------------------------
    // Native Movie Collection & Exclusion CRUD + Shared Manual Import
    // -------------------------------------------------------------------------

    /// Universal TMDB movie exclusion check matching both `"{tmdb_id}"` and `"tmdb:{tmdb_id}"`.
    pub async fn is_movie_excluded(&self, tmdb_id: u64) -> Result<bool> {
        if tmdb_id == 0 {
            return Ok(false);
        }
        if self
            .db
            .is_excluded(MediaKind::Movie, &tmdb_id.to_string())
            .await?
        {
            return Ok(true);
        }
        self.db
            .is_excluded(MediaKind::Movie, &format!("tmdb:{tmdb_id}"))
            .await
    }

    pub async fn update_movie_collection(&self, id: &str, monitored: bool) -> Result<Value> {
        let updated = self
            .db
            .set_movie_collection_monitored(id, monitored)
            .await?;
        if updated == 0 {
            return Err(MonarrError::NotFound(format!(
                "movie collection '{id}' not found"
            )));
        }
        Ok(json!({ "id": id, "monitored": monitored, "updated": true }))
    }

    #[cfg(feature = "movies")]
    pub async fn update_movie_collection_full(
        &self,
        id: &str,
        patch: MovieCollectionPatch,
    ) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "update_movie_collection_full")?;
        let rows = self.db.list_movie_collections().await?;
        let mut col = rows
            .into_iter()
            .find(|c| c.id == id || c.tmdb_id.to_string() == id)
            .ok_or_else(|| MonarrError::NotFound(format!("movie collection '{id}' not found")))?;

        let prev_monitored = col.monitored;
        if let Some(mon) = patch.monitored {
            col.monitored = mon;
        }
        if let Some(ref rp) = patch.root_path {
            let trimmed = rp.trim();
            if !trimmed.is_empty() {
                let root_pb = PathBuf::from(trimmed);
                self.validate_compat_media_paths(MediaKind::Movie, &root_pb, &root_pb)
                    .await?;
                col.root_path = trimmed.to_string();
            }
        }
        let profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Movie))
            .await?;
        if let Some(ref qp_raw) = patch.quality_profile {
            if let Some(row) = resolve_quality_profile_row_for_movie(qp_raw, &profiles) {
                col.quality_profile = row.name.clone();
            } else if !qp_raw.trim().is_empty() {
                col.quality_profile = qp_raw.trim().to_string();
            }
        } else if let Some(ref qp_val) = patch.quality_profile_id {
            let raw_str = qp_val
                .as_u64()
                .map(|n| n.to_string())
                .or_else(|| qp_val.as_i64().map(|n| n.to_string()))
                .or_else(|| qp_val.as_str().map(ToOwned::to_owned))
                .unwrap_or_default();
            if let Some(row) = resolve_quality_profile_row_for_movie(&raw_str, &profiles) {
                col.quality_profile = row.name.clone();
            } else {
                return Err(MonarrError::NotFound(format!(
                    "movie quality profile '{raw_str}' not found"
                )));
            }
        }
        col.updated_at = Utc::now();
        self.db.upsert_movie_collection(&col).await?;

        let prefs_key = format!("radarr:collection_prefs:{}", col.tmdb_id);
        let mut prefs = self
            .db
            .get_kv(&prefs_key)
            .await
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_value::<CollectionPrefs>(v).ok())
            .unwrap_or_default();
        if let Some(ref ma) = patch.minimum_availability {
            let parsed = MinimumAvailability::parse(ma)
                .ok_or_else(|| MonarrError::Parse(format!("invalid minimumAvailability '{ma}'")))?;
            prefs.minimum_availability = Some(parsed.as_radarr_str().to_string());
        }
        if let Some(soa) = patch.search_on_add {
            prefs.search_on_add = soa;
        }
        let _ = self
            .db
            .set_kv(
                &prefs_key,
                &serde_json::to_value(&prefs).unwrap_or_default(),
            )
            .await;

        let mut sync_report = None;
        if !prev_monitored && col.monitored {
            if let Ok(rep) = self.sync_movie_collections(Some(&col.id), false).await {
                sync_report = Some(rep);
            }
        }

        Ok(json!({
            "id": col.id,
            "tmdb_id": col.tmdb_id,
            "title": col.title,
            "monitored": col.monitored,
            "quality_profile": col.quality_profile,
            "root_path": col.root_path,
            "minimum_availability": prefs.minimum_availability.unwrap_or_else(|| "released".to_string()),
            "search_on_add": prefs.search_on_add,
            "sync_report": sync_report,
            "updated": true,
        }))
    }

    #[cfg(feature = "movies")]
    async fn fetch_tmdb_collection_cached(
        &self,
        tmdb_col_id: u64,
        force_refresh: bool,
    ) -> Result<CollectionCacheEntry> {
        let cache_key = format!("radarr:collection_cache:{tmdb_col_id}");
        if !force_refresh {
            if let Ok(Some(val)) = self.db.get_kv(&cache_key).await {
                if let Ok(entry) = serde_json::from_value::<CollectionCacheEntry>(val) {
                    if Utc::now() - entry.fetched_at < Duration::days(7) {
                        return Ok(entry);
                    }
                }
            }
        }

        let api_key = self
            .tmdb_api_key
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|s| !s.expose_secret().trim().is_empty())
            .ok_or_else(|| MonarrError::Config("TMDB API key not configured".into()))?;
        self.tmdb_limiter.acquire().await;
        let raw_key = api_key.expose_secret().trim().to_string();
        let is_bearer = raw_key.len() > 40 && raw_key.contains('.');
        let mut url = url::Url::parse(&format!(
            "https://api.themoviedb.org/3/collection/{tmdb_col_id}"
        ))
        .map_err(|e| MonarrError::Config(format!("invalid TMDB collection URL: {e}")))?;
        if !is_bearer {
            url.query_pairs_mut().append_pair("api_key", &raw_key);
        }
        let mut req = self
            .http
            .get(url)
            .timeout(std::time::Duration::from_secs(6));
        if is_bearer {
            req = req.bearer_auth(&raw_key);
        }
        let resp = req.send().await.map_err(|e| {
            MonarrError::Network(format!(
                "TMDB collection fetch failed for {tmdb_col_id}: {}",
                redact_embedded_urls(&e.to_string())
            ))
        })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "TMDB collection {tmdb_col_id} returned HTTP {}",
                resp.status()
            )));
        }
        let val: Value = resp.json().await.map_err(|e| {
            MonarrError::Parse(format!(
                "TMDB collection {tmdb_col_id} JSON parse error: {e}"
            ))
        })?;
        let parts: Vec<CollectionPartCache> = val
            .get("parts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| {
                let tid = p.get("id").and_then(Value::as_u64)?;
                let title = p
                    .get("title")
                    .or_else(|| p.get("original_title"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?
                    .to_string();
                Some(CollectionPartCache {
                    tmdb_id: tid,
                    title,
                    release_date: p
                        .get("release_date")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                    poster_path: p
                        .get("poster_path")
                        .and_then(Value::as_str)
                        .map(|s| format!("https://image.tmdb.org/t/p/w342{s}")),
                    overview: p
                        .get("overview")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                })
            })
            .take(64)
            .collect();
        let entry = CollectionCacheEntry {
            tmdb_id: tmdb_col_id,
            title: val
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Collection")
                .to_string(),
            overview: val
                .get("overview")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            poster_path: val
                .get("poster_path")
                .and_then(Value::as_str)
                .map(|s| format!("https://image.tmdb.org/t/p/w342{s}")),
            backdrop_path: val
                .get("backdrop_path")
                .and_then(Value::as_str)
                .map(|s| format!("https://image.tmdb.org/t/p/w1280{s}")),
            parts,
            fetched_at: Utc::now(),
        };
        let _ = self
            .db
            .set_kv(
                &cache_key,
                &serde_json::to_value(&entry).unwrap_or_default(),
            )
            .await;
        Ok(entry)
    }

    #[cfg(feature = "movies")]
    pub async fn get_movie_collection_detail(&self, id: &str) -> Result<Value> {
        let rows = self.db.list_movie_collections().await?;
        let col = rows
            .into_iter()
            .find(|c| c.id == id || c.tmdb_id.to_string() == id)
            .ok_or_else(|| MonarrError::NotFound(format!("movie collection '{id}' not found")))?;
        let cache = self
            .fetch_tmdb_collection_cached(col.tmdb_id, false)
            .await
            .ok();
        let prefs = self
            .db
            .get_kv(&format!("radarr:collection_prefs:{}", col.tmdb_id))
            .await
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_value::<CollectionPrefs>(v).ok())
            .unwrap_or_default();
        let existing_movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let mut by_tmdb: HashMap<u64, CatalogItem> = HashMap::new();
        for m in existing_movies {
            if let Some(tid) = RadarrMovieMeta::from_catalog_item(&m).tmdb_id {
                by_tmdb.insert(tid, m);
            }
        }
        let mut parts_out = Vec::new();
        if let Some(ref ce) = cache {
            for p in &ce.parts {
                let item = by_tmdb.get(&p.tmdb_id);
                let excluded = self.is_movie_excluded(p.tmdb_id).await.unwrap_or(false);
                parts_out.push(json!({
                    "tmdb_id": p.tmdb_id,
                    "title": p.title,
                    "release_date": p.release_date,
                    "poster_url": p.poster_path,
                    "overview": p.overview,
                    "in_library": item.is_some(),
                    "catalog_item_id": item.map(|i| i.id.clone()),
                    "status": item.map(|i| i.status.clone()),
                    "excluded": excluded,
                }));
            }
        }
        Ok(json!({
            "collection": col,
            "minimum_availability": prefs.minimum_availability.unwrap_or_else(|| "released".to_string()),
            "search_on_add": prefs.search_on_add,
            "parts": parts_out,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn sync_movie_collections(
        &self,
        collection_id: Option<&str>,
        force_refresh: bool,
    ) -> Result<CollectionSyncReport> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "sync_movie_collections")?;
        let mut report = CollectionSyncReport::default();
        let all_cols = self.db.list_movie_collections().await?;
        let targets: Vec<MovieCollectionRow> = if let Some(cid) = collection_id {
            all_cols
                .into_iter()
                .filter(|c| c.id == cid || c.tmdb_id.to_string() == cid)
                .take(1)
                .collect()
        } else {
            all_cols
                .into_iter()
                .filter(|c| c.monitored)
                .take(25)
                .collect()
        };
        if targets.is_empty() {
            return Ok(report);
        }

        let existing_movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let mut known_tmdb: HashSet<u64> = existing_movies
            .iter()
            .filter_map(|m| RadarrMovieMeta::from_catalog_item(m).tmdb_id)
            .collect();
        let default_root = self.media_cfg().movie_root;

        for col in targets {
            if !col.monitored && collection_id.is_none() {
                continue;
            }
            let cached = match self
                .fetch_tmdb_collection_cached(col.tmdb_id, force_refresh)
                .await
            {
                Ok(c) => c,
                Err(e) => {
                    report
                        .errors
                        .insert(col.id.clone(), redact_embedded_urls(&e.to_string()));
                    continue;
                }
            };
            report.synced += 1;

            let prefs = self
                .db
                .get_kv(&format!("radarr:collection_prefs:{}", col.tmdb_id))
                .await
                .ok()
                .flatten()
                .and_then(|v| serde_json::from_value::<CollectionPrefs>(v).ok())
                .unwrap_or_default();
            let min_avail_str = prefs.minimum_availability.as_deref().unwrap_or("released");
            let min_avail =
                MinimumAvailability::parse(min_avail_str).unwrap_or(MinimumAvailability::Released);

            let base_root = if !col.root_path.trim().is_empty() {
                PathBuf::from(col.root_path.trim())
            } else {
                default_root.clone()
            };

            for part in cached.parts.into_iter().take(64) {
                if report.added >= 25 {
                    break;
                }
                if known_tmdb.contains(&part.tmdb_id) {
                    report.already_in_library += 1;
                    continue;
                }
                if self.is_movie_excluded(part.tmdb_id).await.unwrap_or(false) {
                    report.excluded_skipped += 1;
                    continue;
                }
                let year = part
                    .release_date
                    .as_deref()
                    .and_then(|d| d.get(0..4))
                    .and_then(|y| y.parse::<u16>().ok());
                let folder_name = match year {
                    Some(y) if y > 0 => format!("{} ({y})", part.title),
                    _ => part.title.clone(),
                };
                let item_path = base_root.join(&folder_name);
                if self
                    .validate_compat_media_paths(MediaKind::Movie, &base_root, &item_path)
                    .await
                    .is_err()
                {
                    report.errors.insert(
                        format!("tmdb:{}", part.tmdb_id),
                        "collection root_path outside configured media roots".to_string(),
                    );
                    continue;
                }
                let release_dt = part.release_date.as_deref().and_then(|d| {
                    chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d")
                        .ok()
                        .and_then(|nd| nd.and_hms_opt(0, 0, 0))
                        .map(|ndt| ndt.and_utc())
                });
                let now = Utc::now();
                let mut item = CatalogItem {
                    id: format!("radarr:{}", part.tmdb_id),
                    kind: MediaKind::Movie,
                    title: part.title.clone(),
                    year,
                    external_id: Some(format!("tmdb:{}", part.tmdb_id)),
                    monitored: col.monitored,
                    quality_profile: col.quality_profile.clone(),
                    root_path: item_path,
                    status: if col.monitored {
                        "wanted"
                    } else {
                        "unmonitored"
                    }
                    .to_string(),
                    metadata_json: json!({
                        "source_app": "monarr-collection-sync",
                        "tmdb_id": part.tmdb_id,
                        "minimum_availability": min_avail.to_movie_status_type().as_str(),
                        "minimumAvailability": min_avail.as_radarr_str(),
                        "digital_release": release_dt,
                        "overview": part.overview,
                        "poster_url": part.poster_path,
                        "collection_tmdb_id": col.tmdb_id,
                        "collection_title": col.title,
                        "root_folder_path": base_root.to_string_lossy(),
                    }),
                    created_at: now,
                    updated_at: now,
                };
                let _ = recompute_movie_status(&self.db, &mut item, now).await;
                self.db.upsert_catalog_item(&item).await?;
                let _ = self
                    .db
                    .upsert_external_id(&ExternalIdRef {
                        catalog_item_id: item.id.clone(),
                        scheme: ExternalIdScheme::Tmdb,
                        value: part.tmdb_id.to_string(),
                    })
                    .await;
                let _ = self.radarr_movie_compat_id(&item).await;
                self.events.publish(MonarrEvent::CatalogItemAdded {
                    catalog_item_id: item.id.clone(),
                    kind: MediaKind::Movie,
                    title: item.title.clone(),
                    external_id: item.external_id.clone(),
                    at: now,
                });
                known_tmdb.insert(part.tmdb_id);
                report.added += 1;

                let meta = RadarrMovieMeta::from_catalog_item(&item);
                if prefs.search_on_add
                    && item.monitored
                    && RadarrDomain::is_movie_available_with_policy(&meta, now)
                {
                    if self.radarr_compat_search_movie(&item.id).await.is_ok() {
                        report.searches_triggered += 1;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            }
        }
        Ok(report)
    }

    pub async fn delete_movie_collection(&self, id: &str) -> Result<Value> {
        let rows = self.db.list_movie_collections().await.unwrap_or_default();
        let tmdb_id_opt = rows.iter().find(|r| r.id == id).map(|r| r.tmdb_id);
        let deleted = self.db.delete_movie_collection(id).await?;
        if deleted == 0 {
            return Err(MonarrError::NotFound(format!(
                "movie collection '{id}' not found"
            )));
        }
        if let Some(tid) = tmdb_id_opt {
            let cache_key = format!("radarr:collection_cache:{tid}");
            let prefs_key = format!("radarr:collection_prefs:{tid}");
            let _ = self
                .db
                .with_conn(move |conn| {
                    conn.execute(
                        "DELETE FROM kv_settings WHERE key IN (?1, ?2)",
                        params![cache_key, prefs_key],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                })
                .await;
        }
        let _ = self
            .db
            .delete_compat_id_for_internal("radarr", "collection", id)
            .await;
        Ok(json!({ "id": id, "deleted": true }))
    }

    pub async fn list_movie_exclusions(&self) -> Result<Vec<ImportExclusionRow>> {
        self.db.list_import_exclusions(Some(MediaKind::Movie)).await
    }

    pub async fn add_movie_exclusion(
        &self,
        tmdb_id: u64,
        title: String,
        year: Option<u16>,
    ) -> Result<ImportExclusionRow> {
        if tmdb_id == 0 {
            return Err(MonarrError::Parse("exclusion tmdb_id must be > 0".into()));
        }
        let row = ImportExclusionRow {
            id: format!("monarr:ex:movie:{tmdb_id}"),
            kind: MediaKind::Movie,
            external_id: tmdb_id.to_string(),
            title: title.trim().to_string(),
            year,
            created_at: Utc::now(),
        };
        self.db.upsert_import_exclusion(&row).await?;
        Ok(row)
    }

    pub async fn delete_movie_exclusion(&self, id: &str) -> Result<usize> {
        let deleted = self.db.delete_import_exclusion(id).await?;
        if deleted == 0 {
            return Err(MonarrError::NotFound(format!(
                "movie import exclusion '{id}' not found"
            )));
        }
        let _ = self
            .db
            .delete_compat_id_for_internal("radarr", "exclusion", id)
            .await;
        Ok(deleted)
    }

    pub async fn manual_import_preview(
        &self,
        folder: &Path,
        kind_hint: Option<MediaKind>,
    ) -> Result<Value> {
        let folder_owned = folder.to_path_buf();
        let files_with_sizes: Vec<(PathBuf, u64)> = tokio::task::spawn_blocking(move || {
            let paths = if kind_hint == Some(MediaKind::Movie) {
                collect_movie_manual_import_candidates(&folder_owned, 64)
            } else {
                collect_importable_media_files(&folder_owned)
            };
            paths
                .into_iter()
                .map(|p| {
                    let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                    (p, size)
                })
                .collect()
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("manual_import_preview fs task failed: {e}")))?;
        if files_with_sizes.is_empty() {
            return Ok(Value::Array(Vec::new()));
        }

        let tv_items = if kind_hint.is_none() || kind_hint == Some(MediaKind::Tv) {
            self.db.list_catalog_items(Some(MediaKind::Tv)).await?
        } else {
            Vec::new()
        };
        let movie_items = if kind_hint.is_none() || kind_hint == Some(MediaKind::Movie) {
            self.db.list_catalog_items(Some(MediaKind::Movie)).await?
        } else {
            Vec::new()
        };
        let all_scene_mappings = if tv_items.is_empty() {
            Vec::new()
        } else {
            self.db.list_scene_mappings(None).await.unwrap_or_default()
        };

        let mut records = Vec::with_capacity(files_with_sizes.len());
        for (idx, (path, size)) in files_with_sizes.iter().enumerate() {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            let size = *size;

            let parsed_ep = parse_episode_title(&name);
            let mv_hint =
                if path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    e.eq_ignore_ascii_case("m2ts") || e.eq_ignore_ascii_case("bdmv")
                }) {
                    path.ancestors()
                        .find(|a| {
                            a.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                                !n.eq_ignore_ascii_case("STREAM") && !n.eq_ignore_ascii_case("BDMV")
                            })
                        })
                        .and_then(|a| a.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or(&name)
                        .to_string()
                } else {
                    name.clone()
                };
            let parsed_mv = parse_movie_title(&mv_hint);
            let looks_tv = !parsed_ep.episode_numbers.is_empty()
                || parsed_ep.full_season
                || !parsed_ep.absolute_episode_numbers.is_empty();

            let mut matched_item: Option<&CatalogItem> = None;
            let mut matched_node_ids: Vec<String> = Vec::new();
            let mut quality = QualityModel::default();
            let mut rejections: Vec<String> = Vec::new();

            if kind_hint != Some(MediaKind::Movie) && (kind_hint == Some(MediaKind::Tv) || looks_tv)
            {
                matched_item = tv_items.iter().find(|it| {
                    canonical_title_matches(&parsed_ep.clean_series_title, &it.title, &[])
                });
                quality = parsed_ep.quality.clone();
                #[cfg(feature = "tv")]
                if let Some(it) = matched_item {
                    let meta = SonarrSeriesMeta::from_catalog_item(it);
                    let nodes = self.db.list_catalog_nodes(&it.id).await.unwrap_or_default();
                    let sm: Vec<_> = meta
                        .tvdb_id
                        .map(|tid| {
                            all_scene_mappings
                                .iter()
                                .filter(|m| m.tvdb_id == tid)
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    matched_node_ids = SonarrDomain::resolve_file_to_episodes(
                        &parsed_ep,
                        &nodes,
                        &sm,
                        meta.use_scene_numbering,
                    );
                }
            }

            if matched_item.is_none() && kind_hint != Some(MediaKind::Tv) {
                matched_item = movie_items.iter().find(|it| {
                    #[cfg(feature = "movies")]
                    {
                        let meta = RadarrMovieMeta::from_catalog_item(it);
                        RadarrDomain::title_matches_movie(&parsed_mv, None, None, it, &meta)
                    }
                    #[cfg(not(feature = "movies"))]
                    {
                        parsed_mv
                            .movie_titles
                            .iter()
                            .any(|pt| canonical_title_matches(pt, &it.title, &[]))
                    }
                });
                if matched_item.is_some() || kind_hint == Some(MediaKind::Movie) {
                    quality = parsed_mv.quality.clone();
                }
            }

            if matched_item.is_none() {
                rejections.push("no_matching_catalog_item".to_string());
            }

            let eff_kind = matched_item
                .map(|i| i.kind)
                .or(kind_hint)
                .unwrap_or(MediaKind::Movie);

            #[cfg(feature = "movies")]
            let variant = if eff_kind == MediaKind::Movie {
                Some(RadarrDomain::inspect_movie_release_variants(
                    path,
                    Some(&mv_hint),
                ))
            } else {
                None
            };
            #[cfg(not(feature = "movies"))]
            let variant: Option<Value> = None;

            let mediainfo = if eff_kind == MediaKind::Movie {
                probe_movie_mediainfo_lightweight(path, Some(&mv_hint))
            } else {
                None
            };

            let mut rec = json!({
                "id": idx + 1,
                "path": path.to_string_lossy(),
                "relativePath": name,
                "name": path.file_stem().and_then(|s| s.to_str()).unwrap_or_default(),
                "size": size,
                "kind": matched_item.map(|i| i.kind.as_str()),
                "catalogItemId": matched_item.map(|i| i.id.clone()),
                "title": matched_item.map(|i| i.title.clone()),
                "nodeIds": matched_node_ids,
                "quality": quality_json_for_compat(eff_kind, &quality),
                "rejections": rejections,
                "mediaInfo": mediainfo,
            });
            #[cfg(feature = "movies")]
            if let Some(ref v) = variant {
                rec["edition"] = json!(v.edition);
                rec["releaseGroup"] = json!(v.release_group);
                rec["partLabel"] = json!(v.part_label);
                rec["partNumber"] = json!(v.part_number);
                rec["discFormat"] = json!(v.disc_format);
            }
            records.push(rec);
        }

        Ok(Value::Array(records))
    }

    pub async fn manual_import_execute(
        &self,
        items: Vec<ManualImportExecuteItem>,
    ) -> Result<Value> {
        let mut imported = Vec::new();
        let mut failed = Vec::new();
        for entry in items {
            let item = match self.db.get_catalog_item(&entry.catalog_item_id).await? {
                Some(it) => it,
                None => {
                    failed.push(json!({
                        "path": entry.path,
                        "catalog_item_id": entry.catalog_item_id,
                        "error": "catalog item not found",
                    }));
                    continue;
                }
            };
            self.ensure_domain_mutation_allowed(item.kind, "manual_import_execute")?;
            let src_path = PathBuf::from(&entry.path);
            let rel_hint = entry
                .release_title
                .as_deref()
                .or_else(|| src_path.file_stem().and_then(|s| s.to_str()))
                .unwrap_or(&item.title);
            #[cfg(feature = "movies")]
            let res = if item.kind == MediaKind::Movie {
                self.import_movie_file_canonical(
                    &item.id,
                    &src_path,
                    rel_hint,
                    entry.info_hash.clone(),
                    None,
                )
                .await
            } else {
                self.import_file_with_nodes_and_safety(
                    &item.id,
                    &src_path,
                    rel_hint,
                    entry.info_hash.clone(),
                    &entry.node_ids,
                )
                .await
            };
            #[cfg(not(feature = "movies"))]
            let res = self
                .import_file_with_nodes_and_safety(
                    &item.id,
                    &src_path,
                    rel_hint,
                    entry.info_hash.clone(),
                    &entry.node_ids,
                )
                .await;
            match res {
                Ok(r) => imported.push(json!(r)),
                Err(e) => failed.push(json!({
                    "path": entry.path,
                    "catalog_item_id": item.id,
                    "error": e.to_string(),
                })),
            }
        }
        Ok(json!({
            "imported": imported,
            "failed": failed,
        }))
    }

    // -------------------------------------------------------------------------
    // Consolidated Shared *arr v3 Compat Backend Methods
    // -------------------------------------------------------------------------

    pub async fn arr_compat_root_folders(&self, kind: MediaKind) -> Result<Value> {
        let default_root = match kind {
            MediaKind::Tv => self.media_cfg().tv_root,
            _ => self.media_cfg().movie_root,
        };
        let items = self.db.list_catalog_items(Some(kind)).await?;
        let mut roots: BTreeMap<String, usize> = BTreeMap::new();
        roots
            .entry(default_root.to_string_lossy().to_string())
            .or_insert(0);
        for it in items {
            let r = it
                .metadata_json
                .get("root_folder_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    it.root_path
                        .parent()
                        .map(|p| p.to_string_lossy().to_string())
                });
            if let Some(root_s) = r {
                *roots.entry(root_s).or_insert(0) += 1;
            }
        }
        let root_paths: Vec<String> = roots.into_keys().collect();
        let disk_infos: Vec<DiskSpaceInfo> = tokio::task::spawn_blocking(move || {
            root_paths
                .into_iter()
                .map(|p| StorageEngine::disk_space(Path::new(&p)))
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("root_folders fs check failed: {e}")))?;
        let arr: Vec<Value> = disk_infos
            .into_iter()
            .enumerate()
            .map(|(idx, info)| {
                json!({
                    "id": idx + 1,
                    "path": info.path.to_string_lossy(),
                    "accessible": info.accessible,
                    "freeSpace": info.free_space_bytes,
                    "totalSpace": info.total_space_bytes,
                    "unmappedFolders": [],
                })
            })
            .collect();
        Ok(Value::Array(arr))
    }

    pub async fn arr_compat_diskspace(&self) -> Result<Value> {
        let cfg = self.media_cfg();
        let mut paths = vec![cfg.movie_root, cfg.tv_root, cfg.music_root, cfg.book_root];
        paths.extend(cfg.discovery_roots);
        let mut uniq = Vec::new();
        let mut seen = HashSet::new();
        for p in paths {
            if !p.as_os_str().is_empty() && seen.insert(p.clone()) {
                uniq.push(p);
            }
        }
        let infos: Vec<DiskSpaceInfo> = tokio::task::spawn_blocking(move || {
            uniq.into_iter()
                .map(|p| StorageEngine::disk_space(&p))
                .collect()
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("diskspace check failed: {e}")))?;
        let out: Vec<Value> = infos
            .into_iter()
            .map(|d| {
                json!({
                    "path": d.path.to_string_lossy(),
                    "label": d.label,
                    "freeSpace": d.free_space_bytes,
                    "totalSpace": d.total_space_bytes,
                })
            })
            .collect();
        Ok(Value::Array(out))
    }

    pub async fn arr_compat_quality_profiles(&self, kind: MediaKind) -> Result<Value> {
        let prefix = if kind == MediaKind::Tv {
            "sonarr:"
        } else {
            "radarr:"
        };
        let rows = self.db.list_quality_profiles(Some(kind)).await?;
        let cf_rows = self
            .db
            .list_custom_formats(Some(kind))
            .await
            .unwrap_or_default();
        let parsed_cfs: Vec<(u64, CustomFormat)> = cf_rows
            .iter()
            .enumerate()
            .map(|(idx, r)| {
                let cid =
                    r.id.rsplit(':')
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(idx as u64 + 1);
                let specs: Vec<CustomFormatSpecification> =
                    serde_json::from_value(r.specs_json.clone()).unwrap_or_default();
                let cf = CustomFormat {
                    id: r.id.clone(),
                    name: r.name.clone(),
                    include_when_renaming: r.include_when_renaming,
                    specifications: specs,
                    default_score: None,
                };
                (cid, cf)
            })
            .collect();
        let cf_refs: Vec<(u64, &CustomFormat)> =
            parsed_cfs.iter().map(|(id, cf)| (*id, cf)).collect();

        let mut out = Vec::with_capacity(rows.len());
        for (idx, row) in rows.iter().enumerate() {
            let pid = compat_quality_profile_id(&row.id, prefix, idx);
            let qp = ArrQualityProfile::from_canonical_or_legacy_json(
                &row.profile_json,
                &row.id,
                &row.name,
                kind,
            )
            .unwrap_or_else(|_| ArrQualityProfile::preset(&row.name, kind));
            out.push(qp.to_arr_v3_json(pid, &cf_refs));
        }
        Ok(Value::Array(out))
    }

    pub async fn arr_compat_quality_definitions(&self, kind: MediaKind) -> Result<Value> {
        let rows = self.db.list_quality_definitions(kind).await?;
        let defaults = match kind {
            MediaKind::Movie => QualityDefinition::default_radarr_definitions(),
            _ => QualityDefinition::default_sonarr_definitions(),
        };
        let overrides: Vec<QualityDefinition> = rows
            .into_iter()
            .map(|r| quality_def_row_to_scoring(r, kind))
            .collect();
        let merged = QualityDefinition::merge_overrides(defaults, &overrides);
        let qid_for = |q: ArrQuality| match kind {
            MediaKind::Movie => q.radarr_id(),
            _ => q.sonarr_id(),
        };
        let arr: Vec<Value> = merged
            .into_iter()
            .map(|d| {
                let id = qid_for(d.quality);
                json!({
                    "id": id,
                    "quality": {
                        "id": id,
                        "name": d.quality.title(),
                        "source": d.quality.source(),
                        "resolution": d.quality.resolution_px(),
                    },
                    "title": d.title,
                    "weight": d.weight,
                    "minSize": d.min_size.unwrap_or(0.0),
                    "maxSize": d.max_size.unwrap_or(0.0),
                    "preferredSize": d.preferred_size.unwrap_or(95.0),
                })
            })
            .collect();
        Ok(Value::Array(arr))
    }

    pub async fn arr_compat_quality_definition_upsert(
        &self,
        kind: MediaKind,
        body: Value,
    ) -> Result<QualityDefinitionRow> {
        let row = parse_quality_definition_v3(&body, kind, Utc::now()).ok_or_else(|| {
            MonarrError::Parse("quality definition missing 'id' or 'quality.id'".into())
        })?;
        self.db.upsert_quality_definition(&row).await?;
        Ok(row)
    }

    pub async fn arr_compat_custom_formats(&self, kind: MediaKind) -> Result<Value> {
        let rows = self.db.list_custom_formats(Some(kind)).await?;
        let arr: Vec<Value> = rows
            .iter()
            .enumerate()
            .map(|(idx, r)| {
                let cid =
                    r.id.rsplit(':')
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(idx as u64 + 1);
                custom_format_to_arr_v3_json(r, cid)
            })
            .collect();
        Ok(Value::Array(arr))
    }

    pub async fn arr_compat_history(&self, kind: MediaKind, page_size: usize) -> Result<Value> {
        self.arr_compat_history_paged(kind, 1, page_size).await
    }

    pub async fn radarr_compat_history_paged(
        &self,
        page: usize,
        page_size: usize,
    ) -> Result<Value> {
        self.arr_compat_history_paged(MediaKind::Movie, page, page_size)
            .await
    }

    pub async fn arr_compat_history_paged(
        &self,
        kind: MediaKind,
        page: usize,
        page_size: usize,
    ) -> Result<Value> {
        let eff_page = page.max(1);
        let eff_size = page_size.clamp(1, 500);
        let offset = (eff_page - 1).saturating_mul(eff_size);
        let total = self.db.count_grab_history_for_kind(kind).await?;
        let rows = self
            .db
            .list_grab_history_for_kind(kind, eff_size, offset)
            .await?;
        if rows.is_empty() {
            return Ok(json!({
                "page": eff_page,
                "pageSize": eff_size,
                "sortKey": "date",
                "sortDirection": "descending",
                "totalRecords": total,
                "records": [],
            }));
        }
        let row_item_ids: Vec<String> = rows
            .iter()
            .map(|r| r.catalog_item_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let items = self.db.get_catalog_items_by_ids(&row_item_ids).await?;
        let item_map: HashMap<String, CatalogItem> =
            items.into_iter().map(|i| (i.id.clone(), i)).collect();
        let domain = if kind == MediaKind::Tv {
            "sonarr"
        } else {
            "radarr"
        };
        let mut compat_map = self
            .db
            .list_compat_id_map(domain, "item")
            .await
            .unwrap_or_default();
        let missing_entries: Vec<(String, Option<u64>)> = rows
            .iter()
            .filter_map(|r| {
                let it = item_map.get(&r.catalog_item_id)?;
                if compat_map.contains_key(&it.id) {
                    return None;
                }
                let pref = if kind == MediaKind::Tv {
                    crate::tv_automation::sonarr_compat_series_id(it)
                } else {
                    radarr_compat_movie_id_preferred(it)
                };
                Some((it.id.clone(), Some(pref)))
            })
            .collect();
        if !missing_entries.is_empty() {
            if let Ok(assigned) = self
                .db
                .get_or_assign_compat_ids_batch(domain, "item", &missing_entries)
                .await
            {
                compat_map.extend(assigned);
            }
        }

        let unknown_item_ids: Vec<String> = rows
            .iter()
            .filter(|r| {
                let parsed = if kind == MediaKind::Tv {
                    parse_episode_title(&r.release_title).quality
                } else {
                    parse_movie_title(&r.release_title).quality
                };
                parsed.quality == ArrQuality::Unknown
            })
            .map(|r| r.catalog_item_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let (files_by_item, all_details) = if unknown_item_ids.is_empty() {
            (HashMap::new(), HashMap::new())
        } else {
            let mut f_map: HashMap<String, Vec<MediaFileEntry>> = HashMap::new();
            for f in self
                .db
                .list_media_files_for_items(&unknown_item_ids)
                .await
                .unwrap_or_default()
            {
                f_map.entry(f.catalog_item_id.clone()).or_default().push(f);
            }
            let d_map = self
                .db
                .list_media_file_details_for_items(&unknown_item_ids)
                .await
                .unwrap_or_default();
            (f_map, d_map)
        };

        let mut records = Vec::new();
        for r in rows {
            let Some(it) = item_map.get(&r.catalog_item_id) else {
                continue;
            };
            let pref = if kind == MediaKind::Tv {
                crate::tv_automation::sonarr_compat_series_id(it)
            } else {
                radarr_compat_movie_id_preferred(it)
            };
            let item_cid = compat_map.get(&it.id).copied().unwrap_or(pref);

            let mut qm = if kind == MediaKind::Tv {
                parse_episode_title(&r.release_title).quality
            } else {
                parse_movie_title(&r.release_title).quality
            };
            if qm.quality == ArrQuality::Unknown {
                if let Some(det) = all_details.get(&it.id).and_then(|v| v.first()) {
                    if let Ok(parsed_qm) =
                        serde_json::from_value::<QualityModel>(det.quality_json.clone())
                    {
                        if parsed_qm.quality != ArrQuality::Unknown {
                            qm = parsed_qm;
                        }
                    }
                }
            }
            if qm.quality == ArrQuality::Unknown {
                if let Some(mf) = files_by_item.get(&it.id).and_then(|v| v.first()) {
                    let aq = ArrQuality::from_name(&mf.quality_label);
                    if aq != ArrQuality::Unknown {
                        qm.quality = aq;
                    }
                }
            }

            let mut entry = json!({
                "id": deterministic_compat_id(&r.id, 1),
                "sourceTitle": r.release_title,
                "quality": quality_json_for_compat(kind, &qm),
                "date": r.created_at.to_rfc3339(),
                "eventType": if r.outcome == "imported" { "downloadFolderImported" } else { "grabbed" },
                "downloadId": r.info_hash.unwrap_or_default().to_ascii_uppercase(),
            });
            if kind == MediaKind::Tv {
                entry["seriesId"] = json!(item_cid);
                entry["episodeId"] = json!(r
                    .node_id
                    .as_ref()
                    .map(|n| deterministic_compat_id(n, 100_000_000))
                    .unwrap_or(0));
            } else {
                entry["movieId"] = json!(item_cid);
            }
            records.push(entry);
        }
        Ok(json!({
            "page": eff_page,
            "pageSize": eff_size,
            "sortKey": "date",
            "sortDirection": "descending",
            "totalRecords": total,
            "records": records,
        }))
    }

    pub async fn arr_compat_commands_list(&self, domain: &str) -> Result<Value> {
        let rows = self.db.list_arr_commands(domain, 100).await?;
        Ok(Value::Array(
            rows.iter().map(command_row_to_arr_json).collect(),
        ))
    }

    pub async fn arr_compat_command_get(&self, domain: &str, id: u64) -> Result<Value> {
        let row = self
            .db
            .get_arr_command(domain, id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("{domain} command {id} not found")))?;
        Ok(command_row_to_arr_json(&row))
    }

    fn arr_tag_prefixes(domain: &str) -> (&'static str, &'static str) {
        if domain.eq_ignore_ascii_case("radarr") {
            ("radarr:", "sonarr:")
        } else {
            ("sonarr:", "radarr:")
        }
    }

    fn tag_compat_id(tag_id: &str, prefix: &str) -> u64 {
        tag_id
            .strip_prefix(prefix)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or_else(|| deterministic_compat_id(tag_id, 100))
    }

    pub async fn arr_compat_tags(&self, domain: &str) -> Result<Value> {
        let (prefix, other_prefix) = Self::arr_tag_prefixes(domain);
        let tags = self.db.list_tags().await?;
        let arr: Vec<Value> = tags
            .into_iter()
            .filter(|t| t.id.starts_with(prefix) || !t.id.starts_with(other_prefix))
            .map(|t| {
                let tid = Self::tag_compat_id(&t.id, prefix);
                json!({ "id": tid, "label": t.label })
            })
            .collect();
        Ok(Value::Array(arr))
    }

    pub async fn arr_compat_tag_create(&self, domain: &str, label: &str) -> Result<Value> {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Parse("empty tag label".into()));
        }
        let (prefix, other_prefix) = Self::arr_tag_prefixes(domain);
        let existing = self.db.list_tags().await?;
        if let Some(found) = existing
            .iter()
            .filter(|t| t.id.starts_with(prefix) || !t.id.starts_with(other_prefix))
            .find(|t| t.label.eq_ignore_ascii_case(trimmed))
        {
            let tid = Self::tag_compat_id(&found.id, prefix);
            return Ok(json!({ "id": tid, "label": found.label }));
        }
        let next_num = existing
            .iter()
            .filter_map(|t| t.id.strip_prefix(prefix)?.parse::<u64>().ok())
            .max()
            .unwrap_or(10)
            + 1;
        let id = format!("{prefix}{next_num}");
        self.db.upsert_tag(&id, trimmed).await?;
        Ok(json!({ "id": next_num, "label": trimmed }))
    }

    pub async fn arr_compat_tag_update(&self, domain: &str, id: u64, label: &str) -> Result<Value> {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Parse("empty tag label".into()));
        }
        let (prefix, other_prefix) = Self::arr_tag_prefixes(domain);
        let existing = self.db.list_tags().await?;
        let found = existing
            .iter()
            .filter(|t| t.id.starts_with(prefix) || !t.id.starts_with(other_prefix))
            .find(|t| {
                Self::tag_compat_id(&t.id, prefix) == id
                    || t.id == id.to_string()
                    || t.id == format!("{prefix}{id}")
            })
            .ok_or_else(|| MonarrError::NotFound(format!("{domain} tag {id} not found")))?;
        let updated = self
            .db
            .rename_tag(&found.id, trimmed)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("{domain} tag {id} not found")))?;
        Ok(json!({
            "id": Self::tag_compat_id(&updated.id, prefix),
            "label": updated.label,
        }))
    }

    pub async fn arr_compat_tag_delete(&self, domain: &str, id: u64) -> Result<Value> {
        let (prefix, other_prefix) = Self::arr_tag_prefixes(domain);
        let existing = self.db.list_tags().await?;
        let found = existing
            .iter()
            .filter(|t| t.id.starts_with(prefix) || !t.id.starts_with(other_prefix))
            .find(|t| {
                Self::tag_compat_id(&t.id, prefix) == id
                    || t.id == id.to_string()
                    || t.id == format!("{prefix}{id}")
            })
            .ok_or_else(|| MonarrError::NotFound(format!("{domain} tag {id} not found")))?;
        let deleted = self.db.delete_tag(&found.id).await?;
        if deleted == 0 {
            return Err(MonarrError::NotFound(format!(
                "{domain} tag {id} not found"
            )));
        }
        Ok(json!({ "deleted": true, "id": id, "tag_id": found.id }))
    }

    pub async fn arr_compat_command_execute(&self, domain: &str, body: Value) -> Result<Value> {
        let cmd_name = body
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing command 'name'".into()))?
            .to_string();
        let row = self.db.insert_arr_command(domain, &cmd_name, &body).await?;

        let exec_res = match domain {
            #[cfg(feature = "tv")]
            "sonarr" => self.sonarr_compat_execute_command(&body).await,
            #[cfg(feature = "movies")]
            "radarr" => self.radarr_compat_execute_command(&body).await,
            _ => Err(MonarrError::ModuleUnavailable(domain.to_string())),
        };

        match exec_res {
            Ok(res) => {
                let updated = self
                    .db
                    .finish_arr_command(row.id, "completed", "successful", Some("Completed"), &res)
                    .await?
                    .unwrap_or(row);
                Ok(command_row_to_arr_json(&updated))
            }
            Err(e) => {
                let err_msg = e.to_string();
                let _ = self
                    .db
                    .finish_arr_command(
                        row.id,
                        "failed",
                        "unsuccessful",
                        Some(&err_msg),
                        &json!({ "error": err_msg }),
                    )
                    .await;
                Err(e)
            }
        }
    }

    // -------------------------------------------------------------------------
    // Radarr v3 Compatibility Backend
    // -------------------------------------------------------------------------

    #[cfg(feature = "movies")]
    async fn radarr_movie_compat_id(&self, item: &CatalogItem) -> u64 {
        let pref = radarr_compat_movie_id_preferred(item);
        self.db
            .get_or_assign_compat_id("radarr", "item", &item.id, Some(pref))
            .await
            .unwrap_or(pref)
    }

    #[cfg(feature = "movies")]
    async fn resolve_radarr_movie_item(&self, compat_id: u64) -> Result<CatalogItem> {
        if let Some(internal_id) = self
            .db
            .resolve_compat_id("radarr", "item", compat_id)
            .await?
        {
            if let Some(item) = self.db.get_catalog_item(&internal_id).await? {
                return Ok(item);
            }
        }
        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        for it in items {
            if radarr_compat_movie_id_preferred(&it) == compat_id {
                let _ = self
                    .db
                    .get_or_assign_compat_id("radarr", "item", &it.id, Some(compat_id))
                    .await;
                return Ok(it);
            }
        }
        Err(MonarrError::NotFound(format!(
            "radarr compat movie {compat_id} not found"
        )))
    }

    #[cfg(feature = "movies")]
    fn radarr_movie_file_preferred_id(mf: &MediaFileEntry) -> u64 {
        mf.id
            .strip_prefix("radarr:mf:")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or_else(|| deterministic_compat_id(&mf.id, 100_000_000))
    }

    #[cfg(feature = "movies")]
    fn radarr_movie_file_to_json_with_id(
        fid: u64,
        movie_cid: u64,
        mf: &MediaFileEntry,
        det: Option<&MediaFileDetailsRow>,
        profile: &ArrQualityProfile,
    ) -> Value {
        let parsed = parse_movie_title(&mf.path.to_string_lossy());
        let qm: QualityModel = det
            .and_then(|d| serde_json::from_value(d.quality_json.clone()).ok())
            .unwrap_or(parsed.quality);
        let cutoff_not_met = UpgradableSpecification::quality_cutoff_not_met(profile, &qm, None);
        let langs = det
            .map(|d| d.languages_json.clone())
            .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
            .unwrap_or_else(|| json!([{ "id": 1, "name": "English" }]));
        let rel_path = mf
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        json!({
            "id": fid,
            "movieId": movie_cid,
            "relativePath": rel_path,
            "path": mf.path.to_string_lossy(),
            "size": mf.size_bytes,
            "dateAdded": mf.imported_at.to_rfc3339(),
            "sceneName": det.and_then(|d| d.scene_name.clone()),
            "releaseGroup": det.and_then(|d| d.release_group.clone()),
            "edition": det.and_then(|d| d.edition.clone()),
            "languages": langs,
            "quality": quality_json_for_compat(MediaKind::Movie, &qm),
            "customFormats": det.map(|d| d.custom_formats_json.clone()).unwrap_or_else(|| json!([])),
            "customFormatScore": mf.score,
            "qualityCutoffNotMet": cutoff_not_met,
        })
    }

    #[cfg(feature = "movies")]
    #[allow(clippy::too_many_arguments)]
    fn catalog_item_to_radarr_json_with_data(
        &self,
        cid: u64,
        item: &CatalogItem,
        profiles: &[monarr_db::QualityProfileRow],
        qdefs: &[QualityDefinitionRow],
        default_root: &str,
        files: &[MediaFileEntry],
        details: &[MediaFileDetailsRow],
        file_compat_ids: Option<&HashMap<String, u64>>,
        tag_compat_ids: &[u64],
    ) -> Value {
        let meta = RadarrMovieMeta::from_catalog_item(item);
        let qp_id = profiles
            .iter()
            .enumerate()
            .find(|(_, p)| p.name.eq_ignore_ascii_case(&item.quality_profile))
            .map(|(idx, p)| compat_quality_profile_id(&p.id, "radarr:", idx))
            .unwrap_or(100);
        let root_folder_path = item
            .metadata_json
            .get("root_folder_path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                item.root_path
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|| default_root.to_string())
            });

        let mut images = Vec::new();
        let (poster, fanart) = extract_arr_artwork_urls(&item.metadata_json);
        if let Some(p) = poster {
            images.push(json!({ "coverType": "poster", "remoteUrl": p, "url": p }));
        }
        if let Some(f) = fanart {
            images.push(json!({ "coverType": "fanart", "remoteUrl": f, "url": f }));
        }

        let active_file = files.first();
        let size_on_disk: u64 = files.iter().map(|f| f.size_bytes).sum();
        let resolved_qp = Self::resolve_arr_quality_profile_from_rows(
            MediaKind::Movie,
            &item.quality_profile,
            profiles,
            qdefs,
        );
        let movie_file_json = active_file.map(|mf| {
            let det = details.iter().find(|d| d.media_file_id == mf.id);
            let fid = file_compat_ids
                .and_then(|m| m.get(&mf.id).copied())
                .unwrap_or_else(|| Self::radarr_movie_file_preferred_id(mf));
            Self::radarr_movie_file_to_json_with_id(fid, cid, mf, det, &resolved_qp)
        });
        let folder_name = item
            .root_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&item.title)
            .to_string();
        let is_avail = RadarrDomain::is_movie_available_with_policy(&meta, Utc::now());
        let status_s = item
            .metadata_json
            .get("movie_status")
            .and_then(Value::as_str)
            .unwrap_or("released");
        let slug = meta
            .tmdb_id
            .map(|id| format!("{}-{id}", title_slug(&item.title)))
            .unwrap_or_else(|| title_slug(&item.title));

        let mut out = json!({
            "id": cid,
            "title": item.title,
            "originalTitle": meta.original_title,
            "sortTitle": normalize_search_title(&item.title),
            "sizeOnDisk": size_on_disk,
            "status": status_s,
            "overview": item.metadata_json.get("overview").and_then(Value::as_str).unwrap_or(""),
            "inCinemas": meta.in_cinemas.map(|d| d.to_rfc3339()),
            "digitalRelease": meta.digital_release.map(|d| d.to_rfc3339()),
            "physicalRelease": meta.physical_release.map(|d| d.to_rfc3339()),
            "images": images,
            "year": item.year.unwrap_or(0),
            "hasFile": active_file.is_some(),
            "path": item.root_path.to_string_lossy(),
            "folderName": folder_name,
            "rootFolderPath": root_folder_path,
            "qualityProfileId": qp_id,
            "monitored": item.monitored,
            "minimumAvailability": meta.minimum_availability_radarr_str(),
            "isAvailable": is_avail,
            "availabilityDelayDays": meta.availability_delay_days,
            "allowHardcodedSubs": meta.allow_hardcoded_subs,
            "runtime": meta.runtime,
            "cleanTitle": normalize_search_title(&item.title),
            "imdbId": meta.imdb_id,
            "tmdbId": meta.tmdb_id.unwrap_or(0),
            "titleSlug": slug,
            "certification": meta.certification,
            "studio": meta.studio,
            "genres": meta.genres,
            "tags": tag_compat_ids,
            "inLibrary": true,
            "added": item.created_at.to_rfc3339(),
        });
        if let Some(ref ed) = meta.edition {
            out["edition"] = json!(ed);
        }
        if let Some(ref rg) = meta.release_group {
            out["releaseGroup"] = json!(rg);
        }
        if let Some(mfj) = movie_file_json {
            out["movieFile"] = mfj;
        }
        if let Some(ctid) = meta.collection_tmdb_id {
            out["collection"] = json!({
                "tmdbId": ctid,
                "title": meta.collection_title.unwrap_or_default(),
            });
        }
        out
    }

    #[cfg(feature = "movies")]
    async fn radarr_tag_id_lookup(&self) -> HashMap<String, u64> {
        let tags = self.db.list_tags().await.unwrap_or_default();
        let mut by_label = HashMap::with_capacity(tags.len());
        for t in tags {
            if !t.id.starts_with("sonarr:") {
                let cid = Self::tag_compat_id(&t.id, "radarr:");
                by_label.insert(t.label.to_ascii_lowercase(), cid);
            }
        }
        by_label
    }

    #[cfg(feature = "movies")]
    async fn item_radarr_tag_ids(&self, item_id: &str) -> Vec<u64> {
        let labels = self.db.list_item_tags(item_id).await.unwrap_or_default();
        if labels.is_empty() {
            return Vec::new();
        }
        let lookup = self.radarr_tag_id_lookup().await;
        labels
            .into_iter()
            .filter_map(|l| lookup.get(&l.to_ascii_lowercase()).copied())
            .collect()
    }

    #[cfg(feature = "movies")]
    async fn catalog_item_to_radarr_json(
        &self,
        item: &CatalogItem,
        profiles: &[monarr_db::QualityProfileRow],
        files: &[MediaFileEntry],
        details: &[MediaFileDetailsRow],
    ) -> Value {
        let cid = self.radarr_movie_compat_id(item).await;
        let qdefs = self
            .db
            .list_quality_definitions(MediaKind::Movie)
            .await
            .unwrap_or_default();
        let default_root = self.media_cfg().movie_root.to_string_lossy().to_string();
        let mut file_compat_ids = HashMap::new();
        if let Some(mf) = files.first() {
            let pref = Self::radarr_movie_file_preferred_id(mf);
            let fid = self
                .db
                .get_or_assign_compat_id("radarr", "file", &mf.id, Some(pref))
                .await
                .unwrap_or(pref);
            file_compat_ids.insert(mf.id.clone(), fid);
        }
        let tag_ids = self.item_radarr_tag_ids(&item.id).await;
        self.catalog_item_to_radarr_json_with_data(
            cid,
            item,
            profiles,
            &qdefs,
            &default_root,
            files,
            details,
            Some(&file_compat_ids),
            &tag_ids,
        )
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_lookup(
        &self,
        term: &str,
        tmdb_id: Option<u64>,
        imdb_id: Option<&str>,
    ) -> Result<Value> {
        let q = term.trim();
        let mut results = Vec::new();
        let mut seen_tmdb = HashSet::new();

        // Pre-index owned movies so TMDB hits hydrate full library fields (`id`, `path`, `hasFile`, `tags`, etc.).
        let existing = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Movie))
            .await?;
        let mut owned_by_tmdb: HashMap<u64, CatalogItem> = HashMap::new();
        let mut owned_by_imdb: HashMap<String, CatalogItem> = HashMap::new();
        for it in &existing {
            let meta = RadarrMovieMeta::from_catalog_item(it);
            if let Some(tid) = meta.tmdb_id {
                owned_by_tmdb.insert(tid, it.clone());
            }
            if let Some(ref iid) = meta.imdb_id {
                owned_by_imdb.insert(iid.to_ascii_lowercase(), it.clone());
            }
        }

        let effective_tmdb_id = tmdb_id.filter(|&v| v > 0).or_else(|| {
            q.strip_prefix("tmdb:")
                .map(str::trim)
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&v| v > 0)
        });
        let effective_imdb_id = imdb_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                q.strip_prefix("imdb:")
                    .map(str::trim)
                    .filter(|s| s.starts_with("tt"))
                    .map(ToOwned::to_owned)
            });

        // Check TMDB external/id lookup first if requested
        if let Some(tmdb) = self.tmdb_client() {
            if let Some(tid) = effective_tmdb_id {
                if let Some(owned) = owned_by_tmdb.get(&tid) {
                    seen_tmdb.insert(tid);
                    let files = self
                        .db
                        .list_media_files(Some(owned.id.clone()))
                        .await
                        .unwrap_or_default();
                    let details = self
                        .db
                        .list_media_file_details_for_item(&owned.id)
                        .await
                        .unwrap_or_default();
                    results.push(
                        self.catalog_item_to_radarr_json(owned, &profiles, &files, &details)
                            .await,
                    );
                } else if let Ok(det) = tmdb.movie_detail(tid).await {
                    seen_tmdb.insert(det.tmdb_id);
                    let mut imgs = Vec::new();
                    if let Some(p) = det.poster_url {
                        imgs.push(json!({ "coverType": "poster", "remoteUrl": p }));
                    }
                    if let Some(f) = det.fanart_url {
                        imgs.push(json!({ "coverType": "fanart", "remoteUrl": f }));
                    }
                    results.push(json!({
                        "title": det.title,
                        "originalTitle": det.original_title,
                        "sortTitle": normalize_search_title(&det.title),
                        "status": det.status,
                        "overview": det.overview.unwrap_or_default(),
                        "inCinemas": det.in_cinemas.map(|d| d.to_rfc3339()),
                        "digitalRelease": det.digital_release.map(|d| d.to_rfc3339()),
                        "physicalRelease": det.physical_release.map(|d| d.to_rfc3339()),
                        "images": imgs,
                        "year": det.year.unwrap_or(0),
                        "runtime": det.runtime,
                        "imdbId": det.imdb_id,
                        "tmdbId": det.tmdb_id,
                        "titleSlug": format!("{}-{}", title_slug(&det.title), det.tmdb_id),
                        "genres": det.genres,
                        "minimumAvailability": "released",
                        "monitored": true,
                        "inLibrary": false,
                    }));
                }
            } else if let Some(ref iid) = effective_imdb_id {
                if let Some(owned) = owned_by_imdb.get(&iid.to_ascii_lowercase()) {
                    if let Some(tid) = RadarrMovieMeta::from_catalog_item(owned).tmdb_id {
                        seen_tmdb.insert(tid);
                    }
                    let files = self
                        .db
                        .list_media_files(Some(owned.id.clone()))
                        .await
                        .unwrap_or_default();
                    let details = self
                        .db
                        .list_media_file_details_for_item(&owned.id)
                        .await
                        .unwrap_or_default();
                    results.push(
                        self.catalog_item_to_radarr_json(owned, &profiles, &files, &details)
                            .await,
                    );
                } else if let Ok(found) = tmdb.find_by_external_id(iid, "imdb_id").await {
                    if let Some(tid) = found.movie_id {
                        return Box::pin(self.radarr_compat_lookup(q, Some(tid), None)).await;
                    }
                }
            } else if !q.is_empty() {
                if let Ok(cands) = tmdb.search_movie(q, None).await {
                    for c in cands.into_iter().take(15) {
                        if let Some(tid) = c.tmdb_id {
                            if !seen_tmdb.insert(tid) {
                                continue;
                            }
                            if let Some(owned) = owned_by_tmdb.get(&tid) {
                                let files = self
                                    .db
                                    .list_media_files(Some(owned.id.clone()))
                                    .await
                                    .unwrap_or_default();
                                let details = self
                                    .db
                                    .list_media_file_details_for_item(&owned.id)
                                    .await
                                    .unwrap_or_default();
                                results.push(
                                    self.catalog_item_to_radarr_json(
                                        owned, &profiles, &files, &details,
                                    )
                                    .await,
                                );
                                continue;
                            }
                        }
                        let mut imgs = Vec::new();
                        if let Some(p) = c.poster_url {
                            imgs.push(json!({ "coverType": "poster", "remoteUrl": p }));
                        }
                        results.push(json!({
                            "title": c.title,
                            "sortTitle": normalize_search_title(&c.title),
                            "overview": c.overview.unwrap_or_default(),
                            "images": imgs,
                            "year": c.year.unwrap_or(0),
                            "imdbId": c.imdb_id,
                            "tmdbId": c.tmdb_id.unwrap_or(0),
                            "titleSlug": title_slug(&c.title),
                            "minimumAvailability": "released",
                            "monitored": true,
                            "inLibrary": false,
                        }));
                    }
                }
            }
        }

        // Catalog fallback when offline / no TMDB key / supplement matching items
        for it in existing {
            let meta = RadarrMovieMeta::from_catalog_item(&it);
            let tid_match = effective_tmdb_id.is_some_and(|tid| meta.tmdb_id == Some(tid));
            let iid_match = effective_imdb_id.as_deref().is_some_and(|iid| {
                meta.imdb_id
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(iid))
            });
            let term_match = !q.is_empty()
                && (it
                    .title
                    .to_ascii_lowercase()
                    .contains(&q.to_ascii_lowercase())
                    || q.strip_prefix("tmdb:")
                        .and_then(|s| s.parse::<u64>().ok())
                        .is_some_and(|tid| meta.tmdb_id == Some(tid))
                    || meta
                        .imdb_id
                        .as_deref()
                        .is_some_and(|i| i.eq_ignore_ascii_case(q)));
            if !(tid_match || iid_match || term_match) {
                continue;
            }
            if meta.tmdb_id.is_some_and(|tid| seen_tmdb.contains(&tid)) {
                continue;
            }
            let files = self
                .db
                .list_media_files(Some(it.id.clone()))
                .await
                .unwrap_or_default();
            let details = self
                .db
                .list_media_file_details_for_item(&it.id)
                .await
                .unwrap_or_default();
            results.push(
                self.catalog_item_to_radarr_json(&it, &profiles, &files, &details)
                    .await,
            );
        }

        Ok(Value::Array(results))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_list(&self, tmdb_id: Option<u64>) -> Result<Value> {
        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let filtered: Vec<CatalogItem> = items
            .into_iter()
            .filter(|it| match tmdb_id {
                Some(tid) => RadarrMovieMeta::from_catalog_item(it).tmdb_id == Some(tid),
                None => true,
            })
            .collect();
        if filtered.is_empty() {
            return Ok(Value::Array(Vec::new()));
        }

        let profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Movie))
            .await?;
        let qdefs = self
            .db
            .list_quality_definitions(MediaKind::Movie)
            .await
            .unwrap_or_default();
        let all_files = self
            .db
            .list_media_files_for_kind(MediaKind::Movie)
            .await
            .unwrap_or_default();
        let mut files_by_item: HashMap<String, Vec<MediaFileEntry>> = HashMap::new();
        for f in all_files {
            files_by_item
                .entry(f.catalog_item_id.clone())
                .or_default()
                .push(f);
        }
        let details_by_item = self
            .db
            .list_media_file_details_for_kind(MediaKind::Movie)
            .await
            .unwrap_or_default();
        let all_item_tags = self.db.list_all_item_tags().await.unwrap_or_default();
        let tag_lookup = self.radarr_tag_id_lookup().await;

        let item_compat_entries: Vec<(String, Option<u64>)> = filtered
            .iter()
            .map(|it| (it.id.clone(), Some(radarr_compat_movie_id_preferred(it))))
            .collect();
        let item_compat_ids = self
            .db
            .get_or_assign_compat_ids_batch("radarr", "item", &item_compat_entries)
            .await
            .unwrap_or_default();

        let file_compat_entries: Vec<(String, Option<u64>)> = filtered
            .iter()
            .filter_map(|it| files_by_item.get(&it.id).and_then(|fs| fs.first()))
            .map(|mf| {
                (
                    mf.id.clone(),
                    Some(Self::radarr_movie_file_preferred_id(mf)),
                )
            })
            .collect();
        let file_compat_ids = self
            .db
            .get_or_assign_compat_ids_batch("radarr", "file", &file_compat_entries)
            .await
            .unwrap_or_default();

        let default_root = self.media_cfg().movie_root.to_string_lossy().to_string();
        let mut out = Vec::with_capacity(filtered.len());
        for it in &filtered {
            let cid = item_compat_ids
                .get(&it.id)
                .copied()
                .unwrap_or_else(|| radarr_compat_movie_id_preferred(it));
            let item_files = files_by_item.get(&it.id).map(Vec::as_slice).unwrap_or(&[]);
            let details = details_by_item
                .get(&it.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let item_tag_ids: Vec<u64> = all_item_tags
                .get(&it.id)
                .into_iter()
                .flatten()
                .filter_map(|lbl| tag_lookup.get(&lbl.to_ascii_lowercase()).copied())
                .collect();
            out.push(self.catalog_item_to_radarr_json_with_data(
                cid,
                it,
                &profiles,
                &qdefs,
                &default_root,
                item_files,
                details,
                Some(&file_compat_ids),
                &item_tag_ids,
            ));
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_get(&self, id: u64) -> Result<Value> {
        let item = self.resolve_radarr_movie_item(id).await?;
        let profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Movie))
            .await?;
        let files = self
            .db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap_or_default();
        let details = self
            .db
            .list_media_file_details_for_item(&item.id)
            .await
            .unwrap_or_default();
        Ok(self
            .catalog_item_to_radarr_json(&item, &profiles, &files, &details)
            .await)
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_add(&self, body: Value) -> Result<Value> {
        let title = body
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing movie 'title'".into()))?
            .to_string();
        let tmdb_id = body
            .get("tmdbId")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0);
        let force_save = body
            .get("forceSave")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(tid) = tmdb_id {
            if !force_save && self.is_movie_excluded(tid).await.unwrap_or(false) {
                return Err(MonarrError::Policy(format!(
                    "movie tmdbId={tid} is on import exclusion list"
                )));
            }
        }

        let existing = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Movie))
            .await?;
        if let Some(tid) = tmdb_id {
            if let Some(found) = existing
                .iter()
                .find(|i| i.metadata_json.get("tmdb_id").and_then(Value::as_u64) == Some(tid))
            {
                let files = self
                    .db
                    .list_media_files(Some(found.id.clone()))
                    .await
                    .unwrap_or_default();
                let details = self
                    .db
                    .list_media_file_details_for_item(&found.id)
                    .await
                    .unwrap_or_default();
                return Ok(self
                    .catalog_item_to_radarr_json(found, &profiles, &files, &details)
                    .await);
            }
        }

        let imdb_id = body
            .get("imdbId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let year = body
            .get("year")
            .and_then(Value::as_u64)
            .and_then(|y| u16::try_from(y).ok());
        let req_qp_id = body.get("qualityProfileId").and_then(Value::as_u64);
        let quality_profile = req_qp_id
            .and_then(|pid| {
                resolve_quality_profile_row_for_movie(&pid.to_string(), &profiles)
                    .map(|p| p.name.clone())
            })
            .unwrap_or_else(|| {
                profiles
                    .first()
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| "default".into())
            });
        let root_folder_path = body
            .get("rootFolderPath")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.media_cfg().movie_root);
        let folder_name = match year {
            Some(y) if y > 0 => format!("{title} ({y})"),
            _ => title.clone(),
        };
        let movie_path = body
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| root_folder_path.join(&folder_name));
        self.validate_compat_media_paths(MediaKind::Movie, &root_folder_path, &movie_path)
            .await?;
        let monitored = body
            .get("monitored")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let min_avail_raw = body
            .get("minimumAvailability")
            .and_then(Value::as_str)
            .unwrap_or("released");
        let min_avail =
            MinimumAvailability::parse(min_avail_raw).unwrap_or(MinimumAvailability::Released);
        let (poster_url, fanart_url) = extract_arr_artwork_urls(&body);

        let now = Utc::now();
        let item_id = if let Some(tid) = tmdb_id {
            format!("radarr:{tid}")
        } else {
            format!("radarr:{}", Uuid::new_v4())
        };
        let mut item = CatalogItem {
            id: item_id.clone(),
            kind: MediaKind::Movie,
            title,
            year,
            external_id: imdb_id
                .clone()
                .or_else(|| tmdb_id.map(|t| format!("tmdb:{t}"))),
            monitored,
            quality_profile,
            root_path: movie_path,
            status: if monitored { "wanted" } else { "unmonitored" }.to_string(),
            metadata_json: json!({
                "source_app": "monarr-radarr-compat",
                "tmdb_id": tmdb_id,
                "imdb_id": imdb_id,
                "minimum_availability": min_avail.to_movie_status_type().as_str(),
                "minimumAvailability": min_avail.as_radarr_str(),
                "availability_delay_days": body.get("availabilityDelayDays").and_then(Value::as_i64).unwrap_or(0).clamp(-365, 365),
                "allow_hardcoded_subs": body.get("allowHardcodedSubs").and_then(Value::as_bool).unwrap_or(false),
                "in_cinemas": body.get("inCinemas").cloned(),
                "digital_release": body.get("digitalRelease").cloned(),
                "physical_release": body.get("physicalRelease").cloned(),
                "runtime": body.get("runtime").and_then(Value::as_u64).unwrap_or(0),
                "runtime_mins": body.get("runtime").and_then(Value::as_u64).unwrap_or(0),
                "certification": body.get("certification").and_then(Value::as_str),
                "studio": body.get("studio").and_then(Value::as_str),
                "overview": body.get("overview").and_then(Value::as_str),
                "genres": body.get("genres").cloned().unwrap_or_else(|| json!([])),
                "poster_url": poster_url,
                "fanart_url": fanart_url,
                "root_folder_path": root_folder_path.to_string_lossy(),
            }),
            created_at: now,
            updated_at: now,
        };
        self.db.upsert_catalog_item(&item).await?;
        let _ = recompute_movie_status(&self.db, &mut item, now).await;

        if let Some(raw_tags) = body.get("tags").and_then(Value::as_array) {
            let tag_strs: Vec<String> = raw_tags
                .iter()
                .filter_map(|t| {
                    t.as_u64()
                        .map(|n| n.to_string())
                        .or_else(|| t.as_str().map(ToOwned::to_owned))
                })
                .collect();
            if let Ok(labels) = resolve_movie_tags_to_labels(&self.db, &tag_strs).await {
                let _ = self.db.set_item_tags(&item.id, &labels).await;
            }
        }

        let mut ext_refs = Vec::new();
        if let Some(tid) = tmdb_id {
            ext_refs.push(ExternalIdRef {
                catalog_item_id: item.id.clone(),
                scheme: ExternalIdScheme::Tmdb,
                value: tid.to_string(),
            });
        }
        if let Some(ref iid) = imdb_id {
            ext_refs.push(ExternalIdRef {
                catalog_item_id: item.id.clone(),
                scheme: ExternalIdScheme::Imdb,
                value: iid.clone(),
            });
        }
        if !ext_refs.is_empty() {
            let _ = self.db.upsert_external_ids_batch(&ext_refs).await;
        }
        let _ = self.radarr_movie_compat_id(&item).await;
        self.events.publish(MonarrEvent::CatalogItemAdded {
            catalog_item_id: item.id.clone(),
            kind: MediaKind::Movie,
            title: item.title.clone(),
            external_id: item.external_id.clone(),
            at: now,
        });

        let search_now = body
            .pointer("/addOptions/searchForMovie")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if search_now {
            let mgr = self.clone();
            let id_clone = item.id.clone();
            tokio::spawn(async move {
                let _ = mgr.radarr_compat_search_movie(&id_clone).await;
            });
        }

        Ok(self
            .catalog_item_to_radarr_json(&item, &profiles, &[], &[])
            .await)
    }

    #[cfg(feature = "movies")]
    async fn apply_movie_update_patch_to_item(
        &self,
        item: &mut CatalogItem,
        patch: MovieUpdatePatch,
    ) -> Result<()> {
        let now = Utc::now();
        let profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Movie))
            .await?;

        if let Some(mon) = patch.monitored {
            item.monitored = mon;
        }
        if let Some(ref qp_name) = patch.quality_profile {
            if let Some(row) = resolve_quality_profile_row_for_movie(qp_name, &profiles) {
                item.quality_profile = row.name.clone();
            } else if !qp_name.trim().is_empty() {
                return Err(MonarrError::NotFound(format!(
                    "movie quality profile '{qp_name}' not found"
                )));
            }
        } else if let Some(ref qp_val) = patch.quality_profile_id {
            let raw_str = qp_val
                .as_u64()
                .map(|n| n.to_string())
                .or_else(|| qp_val.as_i64().map(|n| n.to_string()))
                .or_else(|| qp_val.as_str().map(ToOwned::to_owned))
                .ok_or_else(|| MonarrError::Parse("invalid quality_profile_id".into()))?;
            if let Some(row) = resolve_quality_profile_row_for_movie(&raw_str, &profiles) {
                item.quality_profile = row.name.clone();
            } else {
                return Err(MonarrError::NotFound(format!(
                    "movie quality profile '{raw_str}' not found"
                )));
            }
        }

        let mut meta = RadarrMovieMeta::from_catalog_item(item);
        if let Some(ref ma) = patch.minimum_availability {
            let parsed = MinimumAvailability::parse(ma)
                .ok_or_else(|| MonarrError::Parse(format!("invalid minimumAvailability '{ma}'")))?;
            meta.minimum_availability = parsed.to_movie_status_type();
            meta.minimum_availability_raw = Some(parsed.as_radarr_str().to_string());
        }
        if let Some(delay) = patch.availability_delay_days {
            meta.availability_delay_days = delay.clamp(-365, 365);
        }
        if let Some(allow_hc) = patch.allow_hardcoded_subs {
            meta.allow_hardcoded_subs = allow_hc;
        }
        if let Some(subs) = patch.whitelisted_hardcoded_subs {
            meta.whitelisted_hardcoded_subs = normalize_whitelisted_subs(subs);
        }
        if let Some(ed) = patch.edition {
            let trimmed = ed.trim().to_string();
            meta.edition = (!trimmed.is_empty()).then_some(trimmed);
        }
        if let Some(rg) = patch.release_group {
            let trimmed = rg.trim().to_string();
            meta.release_group = (!trimmed.is_empty()).then_some(trimmed);
        }
        if let Some(cert) = patch.certification {
            let trimmed = cert.trim().to_string();
            meta.certification = (!trimmed.is_empty()).then_some(trimmed);
        }
        if let Some(rt) = patch.runtime_mins {
            meta.runtime = rt;
        }
        if let Some(ref ic) = patch.in_cinemas {
            meta.in_cinemas = DateTime::parse_from_rfc3339(ic.trim())
                .map(|d| d.with_timezone(&Utc))
                .ok();
        }
        if let Some(ref dr) = patch.digital_release {
            meta.digital_release = DateTime::parse_from_rfc3339(dr.trim())
                .map(|d| d.with_timezone(&Utc))
                .ok();
        }
        if let Some(ref pr) = patch.physical_release {
            meta.physical_release = DateTime::parse_from_rfc3339(pr.trim())
                .map(|d| d.with_timezone(&Utc))
                .ok();
        }
        if let Some(ctid) = patch.collection_tmdb_id {
            meta.collection_tmdb_id = (ctid > 0).then_some(ctid);
        }

        if let Some(raw_tags) = patch.tags {
            let resolved_labels = resolve_movie_tags_to_labels(&self.db, &raw_tags).await?;
            self.db.set_item_tags(&item.id, &resolved_labels).await?;
            meta.tags = resolved_labels;
        }

        if let Some(obj) = item.metadata_json.as_object_mut() {
            meta.apply_to_json(obj);
        } else {
            let mut obj = serde_json::Map::new();
            meta.apply_to_json(&mut obj);
            item.metadata_json = Value::Object(obj);
        }

        if let Some(ref rp) = patch.root_path {
            let trimmed = rp.trim();
            if !trimmed.is_empty() {
                let candidate_pb = PathBuf::from(trimmed);
                // If caller passed a parent root folder (e.g. `/movies2`), compute movie subfolder;
                // if caller passed the full movie folder path (e.g. `/movies2/Arrival (2016)`), keep it.
                let folder_name = item
                    .root_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| match item.year {
                        Some(y) if y > 0 => format!("{} ({y})", item.title),
                        _ => item.title.clone(),
                    });
                let looks_like_movie_leaf = candidate_pb
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| {
                        normalize_search_title(n) == normalize_search_title(&folder_name)
                            || n.eq_ignore_ascii_case(&folder_name)
                    });
                let (root_folder_path, new_dir) = if looks_like_movie_leaf {
                    let parent = candidate_pb.parent().unwrap_or(&candidate_pb).to_path_buf();
                    (parent, candidate_pb)
                } else {
                    (candidate_pb.clone(), candidate_pb.join(&folder_name))
                };
                self.validate_compat_media_paths(MediaKind::Movie, &root_folder_path, &new_dir)
                    .await?;

                if patch.move_files && new_dir != item.root_path {
                    let files = self
                        .db
                        .list_media_files(Some(item.id.clone()))
                        .await
                        .unwrap_or_default();
                    let bindings = self
                        .db
                        .list_transfer_bindings_for_item(&item.id)
                        .await
                        .unwrap_or_default();
                    // Pre-flight check ALL active files before moving anything (zero partial moves!).
                    let mut planned_moves = Vec::with_capacity(files.len());
                    for mf in &files {
                        let fname = mf
                            .path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("movie.mkv");
                        let dest_path = new_dir.join(fname);
                        let src_path = mf.path.clone();
                        let dest_clone = dest_path.clone();
                        let (nlink, same_fs) = tokio::task::spawn_blocking(move || {
                            let nlink = StorageEngine::inspect_file(&src_path)
                                .map(|i| i.nlink)
                                .unwrap_or(1);
                            let same_fs = StorageEngine::same_filesystem(&src_path, &dest_clone)
                                .unwrap_or(false);
                            (nlink, same_fs)
                        })
                        .await
                        .unwrap_or((1, false));
                        let hnr_locked = mf.source_info_hash.as_ref().is_some_and(|h| {
                            bindings
                                .iter()
                                .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
                        });
                        let verdict = build_safety_verdict(nlink, hnr_locked);
                        if !verdict.safe_to_delete_file && !same_fs {
                            return Err(MonarrError::Policy(format!(
                                "cannot move protected file '{}' cross-device ({})",
                                mf.path.display(),
                                verdict.reasons.join("; ")
                            )));
                        }
                        planned_moves.push((mf.clone(), dest_path, nlink, same_fs));
                    }

                    tokio::fs::create_dir_all(&new_dir).await?;
                    for (mf, dest_path, nlink, same_fs) in planned_moves {
                        if mf.path == dest_path {
                            continue;
                        }
                        if same_fs && nlink > 1 {
                            let src_c = mf.path.clone();
                            let dst_c = dest_path.clone();
                            tokio::task::spawn_blocking(move || {
                                StorageEngine::link_file_strict(
                                    &src_c,
                                    &dst_c,
                                    monarr_core::CrossSeedLinkType::HardlinkStrict,
                                )
                            })
                            .await
                            .map_err(|e| MonarrError::Internal(e.to_string()))??;
                            // Unlink ONLY the old library path; torrent seed hardlink stays untouched.
                            let _ = tokio::fs::remove_file(&mf.path).await;
                        } else if same_fs {
                            tokio::fs::rename(&mf.path, &dest_path).await?;
                        } else {
                            tokio::fs::copy(&mf.path, &dest_path).await?;
                            tokio::fs::remove_file(&mf.path).await?;
                        }
                        let _ = rename_sidecar_subtitles_for_video(&mf.path, &dest_path).await;
                        self.db.update_media_file_path(&mf.id, &dest_path).await?;
                        self.events.publish(MonarrEvent::FileRenamed {
                            catalog_item_id: item.id.clone(),
                            media_file_id: mf.id.clone(),
                            old_path: mf.path.to_string_lossy().to_string(),
                            new_path: dest_path.to_string_lossy().to_string(),
                            at: now,
                        });
                    }
                }

                item.root_path = new_dir;
                if let Some(obj) = item.metadata_json.as_object_mut() {
                    obj.insert(
                        "root_folder_path".to_string(),
                        json!(root_folder_path.to_string_lossy()),
                    );
                }
            }
        }

        item.updated_at = now;
        self.db.upsert_catalog_item(item).await?;
        let _ = recompute_movie_status(&self.db, item, now).await?;
        Ok(())
    }

    #[cfg(feature = "movies")]
    pub async fn movie_update_patch(
        &self,
        item_id: &str,
        patch: MovieUpdatePatch,
    ) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "movie_update_patch")?;
        let mut item = self
            .db
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("movie '{item_id}' not found")))?;
        if item.kind != MediaKind::Movie {
            return Err(MonarrError::NotFound(format!(
                "movie '{item_id}' not found"
            )));
        }
        self.apply_movie_update_patch_to_item(&mut item, patch)
            .await?;
        self.movie_detail(item_id).await
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_update(&self, id: u64, body: Value) -> Result<Value> {
        let mut item = self.resolve_radarr_movie_item(id).await?;
        let profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Movie))
            .await?;
        let tags_opt = body.get("tags").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    t.as_u64()
                        .map(|n| n.to_string())
                        .or_else(|| t.as_str().map(ToOwned::to_owned))
                })
                .collect::<Vec<_>>()
        });
        let subs_opt = body
            .get("whitelistedHardcodedSubs")
            .or_else(|| body.get("whitelisted_hardcoded_subs"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect()
            });
        let patch = MovieUpdatePatch {
            monitored: body.get("monitored").and_then(Value::as_bool),
            quality_profile: None,
            quality_profile_id: body.get("qualityProfileId").cloned(),
            minimum_availability: body
                .get("minimumAvailability")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            availability_delay_days: body
                .get("availabilityDelayDays")
                .or_else(|| body.get("availability_delay_days"))
                .and_then(Value::as_i64),
            root_path: body
                .get("path")
                .or_else(|| body.get("rootFolderPath"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            move_files: body
                .get("moveFiles")
                .or_else(|| body.get("move_files"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            tags: tags_opt,
            allow_hardcoded_subs: body
                .get("allowHardcodedSubs")
                .or_else(|| body.get("allow_hardcoded_subs"))
                .and_then(Value::as_bool),
            whitelisted_hardcoded_subs: subs_opt,
            edition: body
                .get("edition")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            release_group: body
                .get("releaseGroup")
                .or_else(|| body.get("release_group"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            certification: body
                .get("certification")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            runtime_mins: body
                .get("runtime")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok()),
            in_cinemas: body
                .get("inCinemas")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            digital_release: body
                .get("digitalRelease")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            physical_release: body
                .get("physicalRelease")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            collection_tmdb_id: body.pointer("/collection/tmdbId").and_then(Value::as_u64),
        };
        self.apply_movie_update_patch_to_item(&mut item, patch)
            .await?;
        let files = self
            .db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap_or_default();
        let details = self
            .db
            .list_media_file_details_for_item(&item.id)
            .await
            .unwrap_or_default();
        Ok(self
            .catalog_item_to_radarr_json(&item, &profiles, &files, &details)
            .await)
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_delete(
        &self,
        id: u64,
        delete_files: bool,
        add_import_exclusion: bool,
    ) -> Result<Value> {
        let item = self.resolve_radarr_movie_item(id).await?;
        let meta = RadarrMovieMeta::from_catalog_item(&item);

        if add_import_exclusion {
            if let Some(tid) = meta.tmdb_id {
                let _ = self
                    .add_movie_exclusion(tid, item.title.clone(), item.year)
                    .await;
            }
        }

        let mut files_deleted = 0usize;
        let mut files_preserved = 0usize;
        if delete_files {
            let files = self
                .db
                .list_media_files(Some(item.id.clone()))
                .await
                .unwrap_or_default();
            let bindings = self
                .db
                .list_transfer_bindings_for_item(&item.id)
                .await
                .unwrap_or_default();
            let file_paths: Vec<PathBuf> = files.iter().map(|mf| mf.path.clone()).collect();
            let nlinks: Vec<u64> = tokio::task::spawn_blocking(move || {
                file_paths
                    .into_iter()
                    .map(|p| {
                        StorageEngine::inspect_file(&p)
                            .map(|i| i.nlink)
                            .unwrap_or(1)
                    })
                    .collect()
            })
            .await
            .unwrap_or_else(|_| vec![1; files.len()]);
            for (mf, nlink) in files.into_iter().zip(nlinks.into_iter()) {
                let hnr_locked = mf.source_info_hash.as_ref().is_some_and(|h| {
                    bindings
                        .iter()
                        .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
                });
                let verdict = build_safety_verdict(nlink, hnr_locked);
                if verdict.safe_to_delete_file {
                    if tokio::fs::try_exists(&mf.path).await.unwrap_or(false) {
                        let _ = tokio::fs::remove_file(&mf.path).await;
                    }
                    let _ = self.db.delete_media_file(&mf.id).await;
                    files_deleted += 1;
                } else {
                    files_preserved += 1;
                }
            }
        }

        self.db.delete_catalog_item(&item.id).await?;
        self.events.publish(MonarrEvent::CatalogItemDeleted {
            catalog_item_id: item.id.clone(),
            kind: MediaKind::Movie,
            title: item.title.clone(),
            deleted_files: files_deleted,
            added_exclusion: add_import_exclusion && meta.tmdb_id.is_some(),
            at: Utc::now(),
        });
        Ok(json!({
            "deleted": true,
            "id": id,
            "catalog_item_id": item.id,
            "files_deleted": files_deleted,
            "files_preserved_for_safety": files_preserved,
            "exclusion_added": add_import_exclusion && meta.tmdb_id.is_some(),
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_files(
        &self,
        movie_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<Value> {
        let items = match movie_id {
            Some(mid) => vec![self.resolve_radarr_movie_item(mid).await?],
            None => self.db.list_catalog_items(Some(MediaKind::Movie)).await?,
        };
        if items.is_empty() {
            return Ok(Value::Array(Vec::new()));
        }

        let item_compat_entries: Vec<(String, Option<u64>)> = items
            .iter()
            .map(|it| (it.id.clone(), Some(radarr_compat_movie_id_preferred(it))))
            .collect();
        let item_compat_ids = self
            .db
            .get_or_assign_compat_ids_batch("radarr", "item", &item_compat_entries)
            .await
            .unwrap_or_default();

        let profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Movie))
            .await?;
        let qdefs = self
            .db
            .list_quality_definitions(MediaKind::Movie)
            .await
            .unwrap_or_default();

        let (mut files_by_item, mut details_by_item) = if movie_id.is_some() {
            (HashMap::new(), HashMap::new())
        } else {
            let mut f_map: HashMap<String, Vec<MediaFileEntry>> = HashMap::new();
            for f in self.db.list_media_files(None).await.unwrap_or_default() {
                f_map.entry(f.catalog_item_id.clone()).or_default().push(f);
            }
            let d_map = self
                .db
                .list_all_media_file_details()
                .await
                .unwrap_or_default();
            (f_map, d_map)
        };

        let mut per_item_data: Vec<(
            CatalogItem,
            u64,
            Vec<MediaFileEntry>,
            Vec<MediaFileDetailsRow>,
        )> = Vec::with_capacity(items.len());
        let mut file_compat_entries: Vec<(String, Option<u64>)> = Vec::new();
        for it in items {
            let mcid = item_compat_ids
                .get(&it.id)
                .copied()
                .unwrap_or_else(|| radarr_compat_movie_id_preferred(&it));
            let files = if movie_id.is_some() {
                self.db
                    .list_media_files(Some(it.id.clone()))
                    .await
                    .unwrap_or_default()
            } else {
                files_by_item.remove(&it.id).unwrap_or_default()
            };
            if files.is_empty() {
                continue;
            }
            let details = if movie_id.is_some() {
                self.db
                    .list_media_file_details_for_item(&it.id)
                    .await
                    .unwrap_or_default()
            } else {
                details_by_item.remove(&it.id).unwrap_or_default()
            };
            for mf in &files {
                file_compat_entries.push((
                    mf.id.clone(),
                    Some(Self::radarr_movie_file_preferred_id(mf)),
                ));
            }
            per_item_data.push((it, mcid, files, details));
        }

        let file_compat_ids = self
            .db
            .get_or_assign_compat_ids_batch("radarr", "file", &file_compat_entries)
            .await
            .unwrap_or_default();

        let mut out = Vec::new();
        for (it, mcid, files, details) in per_item_data {
            let profile = Self::resolve_arr_quality_profile_from_rows(
                MediaKind::Movie,
                &it.quality_profile,
                &profiles,
                &qdefs,
            );
            for mf in files {
                let fid = file_compat_ids
                    .get(&mf.id)
                    .copied()
                    .unwrap_or_else(|| Self::radarr_movie_file_preferred_id(&mf));
                let det = details.iter().find(|d| d.media_file_id == mf.id);
                if let Some(ref wanted) = file_ids {
                    if !wanted.contains(&fid) {
                        continue;
                    }
                }
                out.push(Self::radarr_movie_file_to_json_with_id(
                    fid, mcid, &mf, det, &profile,
                ));
            }
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn movie_file_delete_strict(
        &self,
        media_file_id: &str,
        force_delete_protected: bool,
    ) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "movie_file_delete")?;
        let mf = self
            .db
            .get_media_file(media_file_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("movie file '{media_file_id}' not found"))
            })?;
        let bindings = self
            .db
            .list_transfer_bindings_for_item(&mf.catalog_item_id)
            .await
            .unwrap_or_default();
        let mf_path = mf.path.clone();
        let nlink = tokio::task::spawn_blocking(move || {
            StorageEngine::inspect_file(&mf_path)
                .map(|i| i.nlink)
                .unwrap_or(1)
        })
        .await
        .unwrap_or(1);
        let hnr_locked = mf.source_info_hash.as_ref().is_some_and(|h| {
            bindings
                .iter()
                .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
        });
        let verdict = build_safety_verdict(nlink, hnr_locked);
        if !verdict.safe_to_delete_file && !force_delete_protected {
            return Err(MonarrError::Policy(format!(
                "refusing protected movie file delete '{}': {}",
                mf.path.display(),
                verdict.reasons.join("; ")
            )));
        }
        let roots = self.configured_media_roots(MediaKind::Movie);
        if !crate::tv_automation::is_path_strictly_inside_roots(&mf.path, &roots) {
            return Err(MonarrError::Policy(format!(
                "refusing movie file delete outside configured media roots: '{}'",
                mf.path.display()
            )));
        }
        if tokio::fs::try_exists(&mf.path).await.unwrap_or(false) {
            let _ = tokio::fs::remove_file(&mf.path).await;
        }
        let _ = self.db.remove_inode(&mf.path).await;
        self.db.delete_media_file(&mf.id).await?;
        if let Some(mut item) = self.db.get_catalog_item(&mf.catalog_item_id).await? {
            let _ = recompute_movie_status(&self.db, &mut item, Utc::now()).await?;
        }
        self.events.publish(MonarrEvent::MediaFileDeleted {
            catalog_item_id: mf.catalog_item_id,
            media_file_id: mf.id,
            old_path: mf.path.to_string_lossy().to_string(),
            replaced_by_upgrade: false,
            at: Utc::now(),
        });
        Ok(json!({ "deleted": true, "superseded": false }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_file_delete(&self, file_id: u64) -> Result<Value> {
        let mf_id =
            if let Some(internal) = self.db.resolve_compat_id("radarr", "file", file_id).await? {
                internal
            } else {
                return Err(MonarrError::NotFound(format!(
                    "radarr moviefile {file_id} not found"
                )));
            };
        let files = self.db.list_media_files(None).await?;
        let mf = files.into_iter().find(|f| f.id == mf_id).ok_or_else(|| {
            MonarrError::NotFound(format!("radarr moviefile {file_id} not found"))
        })?;
        let bindings = self
            .db
            .list_transfer_bindings_for_item(&mf.catalog_item_id)
            .await
            .unwrap_or_default();
        let mf_path = mf.path.clone();
        let nlink = tokio::task::spawn_blocking(move || {
            StorageEngine::inspect_file(&mf_path)
                .map(|i| i.nlink)
                .unwrap_or(1)
        })
        .await
        .unwrap_or(1);
        let hnr_locked = mf.source_info_hash.as_ref().is_some_and(|h| {
            bindings
                .iter()
                .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
        });
        let verdict = build_safety_verdict(nlink, hnr_locked);
        let roots = self.configured_media_roots(MediaKind::Movie);
        let inside_roots = crate::tv_automation::is_path_strictly_inside_roots(&mf.path, &roots);
        if verdict.safe_to_delete_file {
            if !inside_roots {
                return Err(MonarrError::Policy(format!(
                    "refusing movie file delete outside configured media roots: '{}'",
                    mf.path.display()
                )));
            }
            if tokio::fs::try_exists(&mf.path).await.unwrap_or(false) {
                let _ = tokio::fs::remove_file(&mf.path).await;
            }
            let _ = self.db.remove_inode(&mf.path).await;
            self.db.delete_media_file(&mf.id).await?;
        } else {
            self.db.mark_media_file_superseded(&mf.id).await?;
        }
        let mut new_status = None;
        if let Some(mut item) = self.db.get_catalog_item(&mf.catalog_item_id).await? {
            let _ = recompute_movie_status(&self.db, &mut item, Utc::now()).await?;
            new_status = Some(item.status);
        }
        self.events.publish(MonarrEvent::MediaFileDeleted {
            catalog_item_id: mf.catalog_item_id,
            media_file_id: mf.id,
            old_path: mf.path.to_string_lossy().to_string(),
            replaced_by_upgrade: false,
            at: Utc::now(),
        });
        Ok(json!({
            "deleted": verdict.safe_to_delete_file,
            "superseded": !verdict.safe_to_delete_file,
            "id": file_id,
            "movie_status": new_status,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_collections(&self) -> Result<Value> {
        let rows = self.db.list_movie_collections().await?;
        let mut out = Vec::with_capacity(rows.len());
        for c in rows {
            let cid = self
                .db
                .get_or_assign_compat_id("radarr", "collection", &c.id, Some(c.tmdb_id))
                .await
                .unwrap_or(c.tmdb_id);
            let prefs = self
                .db
                .get_kv(&format!("radarr:collection_prefs:{}", c.tmdb_id))
                .await
                .ok()
                .flatten()
                .and_then(|v| serde_json::from_value::<CollectionPrefs>(v).ok())
                .unwrap_or_default();
            out.push(json!({
                "id": cid,
                "tmdbId": c.tmdb_id,
                "title": c.title,
                "monitored": c.monitored,
                "qualityProfile": c.quality_profile,
                "rootFolderPath": c.root_path,
                "overview": c.overview,
                "minimumAvailability": prefs.minimum_availability.unwrap_or_else(|| "released".to_string()),
                "searchOnAdd": prefs.search_on_add,
            }));
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_collection_update(&self, id: u64, body: Value) -> Result<Value> {
        let rows = self.db.list_movie_collections().await?;
        let internal_id = if let Some(iid) = self
            .db
            .resolve_compat_id("radarr", "collection", id)
            .await?
        {
            iid
        } else if let Some(found) = rows.iter().find(|r| r.tmdb_id == id) {
            found.id.clone()
        } else {
            return Err(MonarrError::NotFound(format!(
                "radarr collection {id} not found"
            )));
        };
        let patch = MovieCollectionPatch {
            monitored: body.get("monitored").and_then(Value::as_bool),
            root_path: body
                .get("rootFolderPath")
                .or_else(|| body.get("root_path"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            quality_profile: body
                .get("qualityProfile")
                .or_else(|| body.get("quality_profile"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            quality_profile_id: body.get("qualityProfileId").cloned(),
            minimum_availability: body
                .get("minimumAvailability")
                .or_else(|| body.get("minimum_availability"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            search_on_add: body
                .get("searchOnAdd")
                .or_else(|| body.get("search_on_add"))
                .and_then(Value::as_bool),
        };
        let updated = self
            .update_movie_collection_full(&internal_id, patch)
            .await?;
        Ok(json!({
            "id": id,
            "tmdbId": updated["tmdb_id"],
            "title": updated["title"],
            "monitored": updated["monitored"],
            "qualityProfile": updated["quality_profile"],
            "rootFolderPath": updated["root_path"],
            "minimumAvailability": updated["minimum_availability"],
            "searchOnAdd": updated["search_on_add"],
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_exclusions_list(&self) -> Result<Value> {
        let rows = self.list_movie_exclusions().await?;
        let mut out = Vec::with_capacity(rows.len());
        for ex in rows {
            let tmdb_u64 = ex.external_id.parse::<u64>().unwrap_or(0);
            let cid = self
                .db
                .get_or_assign_compat_id(
                    "radarr",
                    "exclusion",
                    &ex.id,
                    (tmdb_u64 > 0).then_some(tmdb_u64),
                )
                .await
                .unwrap_or_else(|_| deterministic_compat_id(&ex.id, 1));
            out.push(json!({
                "id": cid,
                "tmdbId": tmdb_u64,
                "movieTitle": ex.title,
                "movieYear": ex.year.unwrap_or(0),
            }));
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_exclusion_add(&self, body: Value) -> Result<Value> {
        let tmdb_id = body
            .get("tmdbId")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
            .ok_or_else(|| MonarrError::Parse("exclusion missing 'tmdbId'".into()))?;
        let title = body
            .get("movieTitle")
            .or_else(|| body.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("Excluded Movie")
            .to_string();
        let year = body
            .get("movieYear")
            .or_else(|| body.get("year"))
            .and_then(Value::as_u64)
            .and_then(|y| u16::try_from(y).ok())
            .filter(|&y| y > 0);
        let row = self.add_movie_exclusion(tmdb_id, title, year).await?;
        let cid = self
            .db
            .get_or_assign_compat_id("radarr", "exclusion", &row.id, Some(tmdb_id))
            .await
            .unwrap_or(tmdb_id);
        Ok(json!({
            "id": cid,
            "tmdbId": tmdb_id,
            "movieTitle": row.title,
            "movieYear": row.year.unwrap_or(0),
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_exclusion_delete(&self, id: u64) -> Result<Value> {
        let internal_id = if let Some(iid) =
            self.db.resolve_compat_id("radarr", "exclusion", id).await?
        {
            iid
        } else {
            let rows = self.list_movie_exclusions().await?;
            rows.into_iter()
                .find(|r| {
                    r.external_id == id.to_string() || deterministic_compat_id(&r.id, 1) == id
                })
                .map(|r| r.id)
                .ok_or_else(|| MonarrError::NotFound(format!("radarr exclusion {id} not found")))?
        };
        self.delete_movie_exclusion(&internal_id).await?;
        Ok(json!({ "deleted": true, "id": id }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_queue(&self) -> Result<Value> {
        let transfers = self.transfers.list_transfers().await.unwrap_or_default();
        if transfers.is_empty() {
            return Ok(json!({
                "page": 1,
                "pageSize": 20,
                "sortKey": "timeleft",
                "sortDirection": "ascending",
                "totalRecords": 0,
                "records": [],
            }));
        }
        let bindings = self
            .db
            .list_all_transfer_bindings()
            .await
            .unwrap_or_default();
        let mut binding_map: HashMap<String, Vec<&TransferBinding>> =
            HashMap::with_capacity(bindings.len());
        for b in &bindings {
            binding_map
                .entry(b.info_hash.to_ascii_lowercase())
                .or_default()
                .push(b);
        }
        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let item_map: HashMap<String, CatalogItem> =
            items.into_iter().map(|i| (i.id.clone(), i)).collect();
        let mut compat_map = self
            .db
            .list_compat_id_map("radarr", "item")
            .await
            .unwrap_or_default();
        let movie_cat = self.media_cfg().movie_download_category;

        let mut matched_rows = Vec::with_capacity(transfers.len());
        let mut missing_compat: Vec<(String, Option<u64>)> = Vec::new();
        for t in transfers {
            let is_mv_cat = t
                .category
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(&movie_cat));
            let hash_key = t.info_hash.to_ascii_lowercase();
            let binding = binding_map.get(&hash_key).and_then(|list| {
                list.iter()
                    .copied()
                    .find(|b| item_map.contains_key(&b.catalog_item_id))
                    .or_else(|| list.first().copied())
            });
            let matched_item = binding.and_then(|b| item_map.get(&b.catalog_item_id));
            if matched_item.is_none() && (!is_mv_cat || t.progress >= 1.0) {
                continue;
            }
            if t.progress >= 1.0
                && binding.is_some_and(|b| b.state == TransferBindingState::Seeding)
            {
                continue;
            }
            if let Some(it) = matched_item {
                if !compat_map.contains_key(&it.id) {
                    missing_compat
                        .push((it.id.clone(), Some(radarr_compat_movie_id_preferred(it))));
                }
            }
            matched_rows.push((t, matched_item.map(|it| it.id.clone())));
        }

        if !missing_compat.is_empty() {
            if let Ok(assigned) = self
                .db
                .get_or_assign_compat_ids_batch("radarr", "item", &missing_compat)
                .await
            {
                compat_map.extend(assigned);
            }
        }

        let mut records = Vec::with_capacity(matched_rows.len());
        for (t, matched_item_id) in matched_rows {
            let movie_cid = matched_item_id.as_deref().map(|iid| {
                compat_map.get(iid).copied().unwrap_or_else(|| {
                    item_map
                        .get(iid)
                        .map(radarr_compat_movie_id_preferred)
                        .unwrap_or(0)
                })
            });
            let size_left = ((t.total_bytes as f64) * (1.0_f64 - t.progress).max(0.0)) as u64;
            let parsed = parse_movie_title(&t.name);
            records.push(json!({
                "id": deterministic_compat_id(&t.info_hash, 1),
                "movieId": movie_cid,
                "title": t.name,
                "size": t.total_bytes,
                "sizeleft": size_left,
                "status": if t.progress >= 1.0 { "completed" } else { "downloading" },
                "trackedDownloadStatus": "ok",
                "trackedDownloadState": if t.progress >= 1.0 { "importPending" } else { "downloading" },
                "protocol": "torrent",
                "downloadClient": "qBittorrent",
                "indexer": t.tracker_domain,
                "downloadId": t.info_hash.to_ascii_uppercase(),
                "quality": quality_json_for_compat(MediaKind::Movie, &parsed.quality),
            }));
        }
        let total = records.len();
        Ok(json!({
            "page": 1,
            "pageSize": total.max(20),
            "sortKey": "timeleft",
            "sortDirection": "ascending",
            "totalRecords": total,
            "records": records,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_wanted(&self, cutoff: bool, page_size: usize) -> Result<Value> {
        self.radarr_compat_wanted_paged(cutoff, 1, page_size).await
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_wanted_paged(
        &self,
        cutoff: bool,
        page: usize,
        page_size: usize,
    ) -> Result<Value> {
        let profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Movie))
            .await?;
        let mut records = Vec::new();
        if cutoff {
            let rows = self.db.list_wanted_cutoff_movies().await?;
            for row in rows {
                let qp = self
                    .resolve_arr_quality_profile(MediaKind::Movie, &row.item.quality_profile)
                    .await;
                let parsed = parse_movie_title(&row.media_file.path.to_string_lossy());
                let qm: QualityModel = row
                    .details
                    .as_ref()
                    .and_then(|d| serde_json::from_value(d.quality_json.clone()).ok())
                    .unwrap_or(parsed.quality);
                if !UpgradableSpecification::quality_cutoff_not_met(&qp, &qm, None) {
                    continue;
                }
                let details = row.details.into_iter().collect::<Vec<_>>();
                records.push(
                    self.catalog_item_to_radarr_json(
                        &row.item,
                        &profiles,
                        &[row.media_file],
                        &details,
                    )
                    .await,
                );
            }
        } else {
            let now = Utc::now();
            let movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
            let items_with_files: HashSet<String> = self
                .db
                .list_media_files(None)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.catalog_item_id)
                .collect();
            for it in movies {
                if !it.monitored {
                    continue;
                }
                let meta = RadarrMovieMeta::from_catalog_item(&it);
                if !RadarrDomain::is_movie_available_with_policy(&meta, now) {
                    continue;
                }
                if items_with_files.contains(&it.id) {
                    continue;
                }
                records.push(
                    self.catalog_item_to_radarr_json(&it, &profiles, &[], &[])
                        .await,
                );
            }
        }
        let eff_page = page.max(1);
        let eff_size = page_size.max(1);
        let offset = (eff_page - 1).saturating_mul(eff_size);
        let total = records.len();
        let paged: Vec<Value> = records.into_iter().skip(offset).take(eff_size).collect();
        Ok(json!({
            "page": eff_page,
            "pageSize": eff_size,
            "sortKey": "digitalRelease",
            "sortDirection": "descending",
            "totalRecords": total,
            "records": paged,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_calendar(
        &self,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
    ) -> Result<Value> {
        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Movie))
            .await?;
        let mut out = Vec::new();
        for it in items {
            let meta = RadarrMovieMeta::from_catalog_item(&it);
            let rel = RadarrDomain::effective_release_date(&meta);
            let in_window = match (rel, start, end) {
                (Some(dt), Some(s), Some(e)) => dt >= s && dt <= e,
                (Some(dt), Some(s), None) => dt >= s,
                (Some(dt), None, Some(e)) => dt <= e,
                (Some(_), None, None) => true,
                (None, _, _) => false,
            };
            if !in_window {
                continue;
            }
            let files = self
                .db
                .list_media_files(Some(it.id.clone()))
                .await
                .unwrap_or_default();
            let details = if files.is_empty() {
                Vec::new()
            } else {
                self.db
                    .list_media_file_details_for_item(&it.id)
                    .await
                    .unwrap_or_default()
            };
            out.push(
                self.catalog_item_to_radarr_json(&it, &profiles, &files, &details)
                    .await,
            );
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_search_movie(&self, item_id: &str) -> Result<Value> {
        let rep = self
            .interactive_search(
                item_id,
                InteractiveSearchRequest {
                    node_id: None,
                    season: None,
                    profile: None,
                    user_invoked: Some(true),
                    ..Default::default()
                },
            )
            .await?;
        if let Some(best) = rep.results.into_iter().find(|r| r.approved) {
            let profile = self
                .resolve_arr_quality_profile(MediaKind::Movie, &rep.item.quality_profile)
                .await;
            let custom_formats = self.load_custom_formats_for(MediaKind::Movie).await;
            let delay_profiles = self.load_delay_profiles_for(MediaKind::Movie).await;
            let item_tags = self
                .db
                .list_item_tags(&rep.item.id)
                .await
                .unwrap_or_default();
            let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();
            let release_profiles = self.load_release_profiles_for(MediaKind::Movie).await;
            let meta = RadarrMovieMeta::from_catalog_item(&rep.item);
            let policy = RadarrDomain::movie_decision_policy(&meta);
            let eval = if let Some(dec) = RadarrDomain::evaluate_radarr_candidates(
                &rep.item,
                std::slice::from_ref(&best.candidate),
                &profile,
                &custom_formats,
                &delay_profile,
                &release_profiles,
                &item_tags,
                &HashSet::new(),
                &HashSet::new(),
                None,
                Vec::new(),
                policy.availability_delay_days,
                policy.allow_hardcoded_subs,
                &policy.whitelisted_hardcoded_subs,
                false,
            )
            .into_iter()
            .next()
            {
                score_explanation_from_radarr_decision(
                    &best.candidate.title,
                    &dec.decision,
                    &profile,
                )
            } else {
                let mut parsed = parse_release(&best.candidate.title);
                parsed.quality_label = best.quality_label.clone();
                let base_quality_score = profile
                    .get_index(best.quality.quality, true)
                    .index
                    .saturating_mul(100);
                ScoreExplanation {
                    parsed,
                    profile: profile.name.clone(),
                    accepted: true,
                    meets_cutoff: true,
                    base_quality_score,
                    custom_format_score: best.custom_format_score,
                    total_score: base_quality_score.saturating_add(best.custom_format_score),
                    hits: Vec::new(),
                    reject_reasons: Vec::new(),
                }
            };
            let binding = self
                .grab_candidate_for_item(
                    &rep.item.id,
                    Vec::new(),
                    &best.candidate,
                    &eval,
                    Some(self.media_cfg().movie_download_category),
                )
                .await?;
            return Ok(json!({
                "grabbed": true,
                "info_hash": binding.info_hash,
                "release_title": binding.release_title,
            }));
        }
        Ok(json!({ "grabbed": false }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_release_push(&self, body: Value) -> Result<Value> {
        let title = body
            .get("title")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("release/push missing 'title'".into()))?
            .to_string();
        let download_url = body
            .get("downloadUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("release/push missing 'downloadUrl'".into()))?
            .to_string();
        let cand_imdb = body
            .get("imdbId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let cand_tmdb = body
            .get("tmdbId")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0);
        let parsed = parse_movie_title(&title);
        let movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let canary_ids = self.media_cfg().movie_canary_item_ids;
        let canary_only = !canary_ids.is_empty();
        let matched = movies.into_iter().find(|it| {
            if !it.monitored || (canary_only && !canary_ids.contains(&it.id)) {
                return false;
            }
            let meta = RadarrMovieMeta::from_catalog_item(it);
            RadarrDomain::title_matches_movie(&parsed, cand_imdb.as_deref(), cand_tmdb, it, &meta)
        });
        let Some(item) = matched else {
            return Ok(json!([{ "approved": false, "rejections": ["Unknown Movie"] }]));
        };

        let profile = self
            .resolve_arr_quality_profile(MediaKind::Movie, &item.quality_profile)
            .await;
        let custom_formats = self.load_custom_formats_for(MediaKind::Movie).await;
        let delay_profiles = self.load_delay_profiles_for(MediaKind::Movie).await;
        let item_tags = self.db.list_item_tags(&item.id).await.unwrap_or_default();
        let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();
        let release_profiles = self.load_release_profiles_for(MediaKind::Movie).await;
        let files = self
            .db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap_or_default();
        let file_details = self
            .db
            .list_media_file_details_for_item(&item.id)
            .await
            .unwrap_or_default();
        let existing_disk = files.first().map(|f| {
            let det = file_details.iter().find(|d| d.media_file_id == f.id);
            let fp = parse_movie_title(&f.path.to_string_lossy());
            let qm = det
                .and_then(|d| serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok())
                .unwrap_or(fp.quality);
            ExistingMediaSnapshot {
                quality: qm,
                custom_format_score: f.score,
                release_group: det
                    .and_then(|d| d.release_group.clone())
                    .or(fp.release_group),
            }
        });

        let meta = RadarrMovieMeta::from_catalog_item(&item);
        let policy = RadarrDomain::movie_decision_policy(&meta);

        let blocklist_rows = self
            .db
            .list_blocklist_entries(Some(&item.id))
            .await
            .unwrap_or_default();
        let mut blocklisted_hashes = HashSet::new();
        let mut blocklisted_titles = HashSet::new();
        for bl in blocklist_rows {
            if let Some(h) = bl.info_hash.as_deref() {
                blocklisted_hashes.insert(h.to_ascii_lowercase());
            }
            blocklisted_titles.insert(bl.source_title.to_ascii_lowercase());
        }
        let bindings = self
            .db
            .list_transfer_bindings_for_item(&item.id)
            .await
            .unwrap_or_default();
        let active_queue: Vec<ExistingMediaSnapshot> = bindings
            .into_iter()
            .filter(|b| {
                matches!(
                    b.state,
                    TransferBindingState::Snatched
                        | TransferBindingState::Downloading
                        | TransferBindingState::PendingUnpack
                        | TransferBindingState::ReadyToImport
                )
            })
            .map(|b| {
                let p = parse_movie_title(&b.release_title);
                ExistingMediaSnapshot {
                    quality: p.quality,
                    custom_format_score: b.grab_cf_score,
                    release_group: p.release_group,
                }
            })
            .collect();

        let mut extra = BTreeMap::new();
        if let Some(rg) = body
            .get("releaseGroup")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            extra.insert("release_group".to_string(), rg.to_string());
        }
        if let Some(flags) = body.get("indexerFlags") {
            extra.insert(
                "indexer_flags".to_string(),
                flags
                    .as_str()
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| flags.to_string()),
            );
        }
        if let Some(guid) = body.get("guid").and_then(Value::as_str) {
            extra.insert("guid".to_string(), guid.to_string());
        }
        if let Some(dc) = body.get("downloadClientId") {
            extra.insert(
                "download_client_id".to_string(),
                dc.as_str()
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| dc.to_string()),
            );
        }
        let is_freeleech = body
            .get("isFreeleech")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let cand = ReleaseCandidate {
            id: Uuid::new_v4().to_string(),
            indexer_id: body
                .get("indexer")
                .and_then(Value::as_str)
                .unwrap_or("autobrr")
                .to_string(),
            indexer_name: body
                .get("indexer")
                .and_then(Value::as_str)
                .unwrap_or("Autobrr Push")
                .to_string(),
            title: title.clone(),
            download_url,
            info_hash: body
                .get("infoHash")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            size_bytes: body.get("size").and_then(Value::as_u64).unwrap_or(0),
            seeders: body
                .get("seeders")
                .and_then(Value::as_u64)
                .map(|n| n as u32),
            leechers: None,
            is_freeleech,
            download_volume_factor: if is_freeleech { 0.0 } else { 1.0 },
            upload_volume_factor: 1.0,
            published_at: body
                .get("publishDate")
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc)),
            categories: vec![2000],
            imdb_id: cand_imdb,
            tmdb_id: cand_tmdb,
            tvdb_id: None,
            protocol: body
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("torrent")
                .to_ascii_lowercase(),
            extra,
        };

        if self
            .db
            .is_release_blocklisted(cand.info_hash.as_deref(), &cand.title)
            .await
            .unwrap_or(false)
        {
            if let Some(ref h) = cand.info_hash {
                blocklisted_hashes.insert(h.to_ascii_lowercase());
            }
            blocklisted_titles.insert(cand.title.to_ascii_lowercase());
        }

        let decisions = RadarrDomain::evaluate_radarr_candidates(
            &item,
            &[cand.clone()],
            &profile,
            &custom_formats,
            &delay_profile,
            &release_profiles,
            &item_tags,
            &blocklisted_hashes,
            &blocklisted_titles,
            existing_disk,
            active_queue,
            policy.availability_delay_days,
            policy.allow_hardcoded_subs,
            &policy.whitelisted_hardcoded_subs,
            false,
        );
        let Some(dec) = decisions.into_iter().next() else {
            return Ok(json!([{ "approved": false, "rejections": ["Evaluation failed"] }]));
        };
        if !dec.decision.approved {
            let rejs: Vec<String> = dec
                .decision
                .rejections
                .into_iter()
                .map(|r| r.message)
                .collect();
            return Ok(json!([{ "approved": false, "rejections": rejs }]));
        }
        let eval = score_explanation_from_radarr_decision(&cand.title, &dec.decision, &profile);
        let binding = self
            .grab_candidate_for_item(
                &item.id,
                Vec::new(),
                &cand,
                &eval,
                Some(self.media_cfg().movie_download_category),
            )
            .await?;
        Ok(json!([{
            "approved": true,
            "rejections": [],
            "infoHash": binding.info_hash,
        }]))
    }

    pub(crate) async fn execute_shared_arr_periodic_command(
        &self,
        name: &str,
    ) -> Option<Result<Value>> {
        match name.trim().to_ascii_lowercase().as_str() {
            "refreshmonitoreddownloads" => {
                let (transfers_checked, reachable) = match tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    self.transfers.list_transfers(),
                )
                .await
                {
                    Ok(Ok(list)) => (list.len(), true),
                    _ => (0, false),
                };
                Some(Ok(json!({
                    "status": "completed",
                    "command": name,
                    "transfers_checked": transfers_checked,
                    "reachable": reachable,
                })))
            }
            "checkhealth" => Some(Ok(json!({ "health": "ok" }))),
            "messagingcleanup"
            | "housekeeping"
            | "backup"
            | "cleanuprecyclebin"
            | "applicationupdatecheck" => Some(Ok(json!({
                "status": "completed",
                "command": name,
            }))),
            _ => None,
        }
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_execute_command(&self, body: &Value) -> Result<Value> {
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing command 'name'".into()))?;
        let cmd_norm = name.trim().to_ascii_lowercase();
        match cmd_norm.as_str() {
            "rsssync" => {
                let rep = self.run_movie_rss_sync_cycle(None).await?;
                Ok(json!({ "rss_sync": rep }))
            }
            "refreshmovie" | "rescanmovie" => {
                let ids: Vec<u64> = body
                    .get("movieIds")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_u64).collect())
                    .or_else(|| {
                        body.get("movieId")
                            .and_then(Value::as_u64)
                            .map(|id| vec![id])
                    })
                    .unwrap_or_default();
                if ids.is_empty() {
                    return self.refresh_movie_metadata(None).await;
                }
                let mut out = Vec::new();
                for id in ids {
                    let it = self.resolve_radarr_movie_item(id).await?;
                    out.push(self.refresh_movie_metadata(Some(&it.id)).await?);
                }
                Ok(json!({ "refreshed": out }))
            }
            "moviessearch" => {
                let ids: Vec<u64> = body
                    .get("movieIds")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_u64).collect())
                    .or_else(|| {
                        body.get("movieId")
                            .and_then(Value::as_u64)
                            .map(|id| vec![id])
                    })
                    .unwrap_or_default();
                let mut results = Vec::new();
                for id in ids {
                    let it = self.resolve_radarr_movie_item(id).await?;
                    results.push(self.radarr_compat_search_movie(&it.id).await?);
                }
                Ok(json!({ "results": results }))
            }
            "missingmoviessearch" | "cutoffunmetmoviessearch" => {
                let cutoff = cmd_norm == "cutoffunmetmoviessearch";
                let wanted = self.arr_compat_wanted_movies(cutoff, 25).await?;
                let mut results = Vec::new();
                if let Some(recs) = wanted.get("records").and_then(Value::as_array) {
                    for rec in recs {
                        if let Some(id) = rec.get("id").and_then(Value::as_u64) {
                            if let Ok(it) = self.resolve_radarr_movie_item(id).await {
                                results.push(self.radarr_compat_search_movie(&it.id).await?);
                            }
                        }
                    }
                }
                Ok(json!({ "results": results }))
            }
            "downloadedmoviesscan" => {
                self.ensure_domain_mutation_allowed(MediaKind::Movie, "downloaded_movies_scan")?;
                let path = body
                    .get("path")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
                    .ok_or_else(|| {
                        MonarrError::Parse("DownloadedMoviesScan missing 'path'".into())
                    })?;
                if !path.is_absolute()
                    || path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return Err(MonarrError::Policy(
                        "DownloadedMoviesScan requires an absolute path without '..'".into(),
                    ));
                }
                let path_str = path.to_string_lossy();
                const FORBIDDEN_PREFIXES: &[&str] = &[
                    "/etc",
                    "/proc",
                    "/sys",
                    "/dev",
                    "/bin",
                    "/sbin",
                    "/usr",
                    "/lib",
                    "/boot",
                    "/root",
                    "/System",
                    "/Library",
                    "/private/etc",
                ];
                if path == Path::new("/")
                    || FORBIDDEN_PREFIXES
                        .iter()
                        .any(|p| path_str.as_ref() == *p || path_str.starts_with(&format!("{p}/")))
                {
                    return Err(MonarrError::Policy(format!(
                        "DownloadedMoviesScan rejected restricted path '{}'",
                        path.display()
                    )));
                }
                let preview = self
                    .manual_import_preview(&path, Some(MediaKind::Movie))
                    .await?;
                let items_to_import: Vec<ManualImportExecuteItem> = preview
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|rec| {
                        let rejs = rec
                            .get("rejections")
                            .and_then(Value::as_array)
                            .map(|a| a.len())
                            .unwrap_or(0);
                        if rejs > 0 {
                            return None;
                        }
                        let file_path = rec.get("path").and_then(Value::as_str)?.to_string();
                        let catalog_item_id = rec
                            .get("catalogItemId")
                            .and_then(Value::as_str)?
                            .to_string();
                        let release_title = rec
                            .get("name")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        Some(ManualImportExecuteItem {
                            path: file_path,
                            catalog_item_id,
                            node_ids: Vec::new(),
                            release_title,
                            info_hash: None,
                        })
                    })
                    .take(64)
                    .collect();
                let exec_res = if items_to_import.is_empty() {
                    json!({ "imported": [], "failed": [] })
                } else {
                    self.manual_import_execute(items_to_import).await?
                };
                Ok(json!({
                    "scan": preview,
                    "execute": exec_res,
                }))
            }
            "renamemovie" | "renamefiles" => {
                let ids: Vec<u64> = body
                    .get("movieIds")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_u64).collect())
                    .or_else(|| {
                        body.get("movieId")
                            .and_then(Value::as_u64)
                            .map(|id| vec![id])
                    })
                    .unwrap_or_default();
                let mut renamed = Vec::new();
                for id in ids {
                    let it = self.resolve_radarr_movie_item(id).await?;
                    renamed.push(self.rename_movie_files_with_sidecars(&it.id, false).await?);
                }
                Ok(json!({ "renamed": renamed }))
            }
            _ => {
                if let Some(res) = self.execute_shared_arr_periodic_command(name).await {
                    return res;
                }
                tracing::warn!(command = %name, "unsupported *arr compat command");
                Err(MonarrError::Parse(format!(
                    "unsupported radarr command '{name}'"
                )))
            }
        }
    }

    // -------------------------------------------------------------------------
    // Radarr Parity Services & Stage 3 Central Export Helpers
    // -------------------------------------------------------------------------

    #[cfg(feature = "movies")]
    pub async fn evaluate_movie_import_context(
        &self,
        item: &CatalogItem,
        source_path: &Path,
        release_title: &str,
        mediainfo_override: Option<MediaInfoSummary>,
    ) -> MovieImportScoringContext {
        let profile = self
            .resolve_arr_quality_profile(MediaKind::Movie, &item.quality_profile)
            .await;
        let custom_formats = self.load_custom_formats_for(MediaKind::Movie).await;
        let parsed = parse_movie_title(release_title);
        let variant =
            RadarrDomain::inspect_movie_release_variants(source_path, Some(release_title));
        let meta = RadarrMovieMeta::from_catalog_item(item);
        let orig_lang = meta.original_language;
        let size_bytes = std::fs::metadata(source_path).map(|m| m.len()).unwrap_or(0);
        let cf_input = CustomFormatInput {
            release_title: release_title.to_string(),
            release_group: parsed
                .release_group
                .clone()
                .or(variant.release_group.clone()),
            quality: parsed.quality.clone(),
            edition: parsed.edition.clone().or(variant.edition.clone()),
            languages: parsed.languages.clone(),
            original_language: orig_lang,
            indexer_flags: IndexerFlags::default(),
            size_bytes,
            release_type: ReleaseType::Unknown,
            year: parsed.year.or(item.year),
        };
        let matched = monarr_scoring::calculate_matching_custom_formats(&custom_formats, &cf_input);
        let cf_score = profile.calculate_custom_format_score(&matched);
        let base_quality_score = profile
            .get_index(parsed.quality.quality, true)
            .index
            .saturating_mul(100);
        let canonical_score = base_quality_score.saturating_add(cf_score);
        let rename_cf_names =
            RadarrDomain::filter_rename_custom_formats(&matched, &profile.format_scores);
        let matched_cf_ids = matched.iter().map(|c| c.id.clone()).collect();
        let matched_cf_names = matched.iter().map(|c| c.name.clone()).collect();
        let mediainfo = mediainfo_override
            .or_else(|| probe_movie_mediainfo_lightweight(source_path, Some(release_title)));
        let quality_label = parsed.quality.quality.title().to_string();
        MovieImportScoringContext {
            canonical_score,
            matched_cf_ids,
            matched_cf_names,
            rename_cf_names,
            quality: parsed.quality,
            quality_label,
            release_group: parsed.release_group.or(variant.release_group),
            edition: parsed.edition.or(variant.edition),
            scene_name: Some(release_title.to_string()),
            languages: parsed.languages,
            mediainfo,
        }
    }

    /// Canonical Radarr movie import preserving hardlink/HnR safety, canonical CF scoring,
    /// `include_when_renaming` CF tokens, `MediaInfoSummary` tokens/persistence, and `FileImported`.
    #[cfg(feature = "movies")]
    pub async fn import_movie_file_canonical(
        &self,
        item_id: &str,
        source_path: &Path,
        release_title: &str,
        source_info_hash: Option<String>,
        mediainfo_override: Option<MediaInfoSummary>,
    ) -> Result<MediaImportResult> {
        let mut item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        if item.kind != MediaKind::Movie {
            return self
                .import_file_with_nodes_and_safety(
                    item_id,
                    source_path,
                    release_title,
                    source_info_hash,
                    &[],
                )
                .await;
        }
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "import_movie_file_canonical")?;

        let ctx = self
            .evaluate_movie_import_context(&item, source_path, release_title, mediainfo_override)
            .await;
        let naming = self.load_radarr_naming().await;
        let dest_path = RadarrDomain::plan_radarr_import_path_with_mediainfo(
            &item,
            source_path,
            &naming,
            release_title,
            &ctx.rename_cf_names,
            ctx.mediainfo.as_ref(),
        );

        let existing_before = self.db.list_media_files(Some(item.id.clone())).await?;
        let is_upgrade = !existing_before.is_empty();

        let dest_existed_before = tokio::fs::try_exists(&dest_path).await.unwrap_or(true);
        let outcome = self
            .import_file_confined(
                MediaKind::Movie,
                source_path,
                &dest_path,
                source_info_hash.clone(),
            )
            .await?;

        let now = Utc::now();
        let mf_entry = MediaFileEntry {
            id: Uuid::new_v4().to_string(),
            catalog_item_id: item.id.clone(),
            path: dest_path.clone(),
            size_bytes: outcome.identity.size_bytes,
            dev: outcome.identity.dev,
            ino: outcome.identity.ino,
            quality_label: ctx.quality_label.clone(),
            score: ctx.canonical_score,
            source_info_hash,
            imported_at: now,
        };
        let mf_id = self
            .insert_media_file_or_rollback(&mf_entry, dest_existed_before)
            .await?;

        let bindings = self.db.list_transfer_bindings_for_item(&item.id).await?;
        for old_f in existing_before {
            if old_f.id == mf_id || old_f.path == dest_path {
                continue;
            }
            let nlink = match StorageEngine::inspect_file(&old_f.path) {
                Ok(id) => id.nlink,
                Err(_) if old_f.path.exists() => u64::MAX,
                Err(_) => 1,
            };
            let hnr_locked = old_f.source_info_hash.as_ref().is_some_and(|h| {
                bindings
                    .iter()
                    .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
            });
            let verdict = build_safety_verdict(nlink, hnr_locked);
            if verdict.safe_to_delete_file {
                if old_f.path.exists() {
                    let _ = tokio::fs::remove_file(&old_f.path).await;
                }
                let _ = self.db.delete_media_file(&old_f.id).await;
                self.events.publish(MonarrEvent::MediaFileDeleted {
                    catalog_item_id: item.id.clone(),
                    media_file_id: old_f.id,
                    old_path: old_f.path.to_string_lossy().to_string(),
                    replaced_by_upgrade: true,
                    at: now,
                });
            } else {
                let _ = self.db.mark_media_file_superseded(&old_f.id).await;
            }
        }

        self.db
            .upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: mf_id.clone(),
                node_ids: Vec::new(),
                quality_json: serde_json::to_value(&ctx.quality).unwrap_or_default(),
                custom_formats_json: serde_json::to_value(&ctx.matched_cf_names)
                    .unwrap_or_default(),
                release_group: ctx.release_group.clone(),
                scene_name: ctx.scene_name.clone(),
                edition: ctx.edition.clone(),
                languages_json: serde_json::to_value(&ctx.languages).unwrap_or_default(),
                original_file_path: Some(source_path.to_string_lossy().to_string()),
                updated_at: now,
            })
            .await?;

        if let Some(ref mi) = ctx.mediainfo {
            let mi_json = serde_json::to_string(mi).unwrap_or_else(|_| "{}".to_string());
            let mtime = std::fs::metadata(&dest_path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let fp = monarr_core::mediainfo_fingerprint(
                outcome.identity.dev,
                outcome.identity.ino,
                outcome.identity.size_bytes,
                mtime,
            );
            let mf_id_clone = mf_id.clone();
            let now_iso = now.to_rfc3339();
            let _ = self
                .db
                .with_conn(move |conn| {
                    conn.execute(
                        "UPDATE media_file_details
                         SET mediainfo_json = ?2, mediainfo_probed_at = ?3, mediainfo_fingerprint = ?4
                         WHERE media_file_id = ?1",
                        params![mf_id_clone, mi_json, now_iso, fp],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await;
        }

        recompute_movie_status(&self.db, &mut item, now).await?;

        self.events.publish(MonarrEvent::FileImported {
            catalog_item_id: item.id.clone(),
            kind: item.kind,
            source_path: source_path.to_path_buf(),
            dest_path: dest_path.clone(),
            hardlinked: outcome.hardlinked,
            media_file_id: Some(mf_id.clone()),
            is_upgrade,
            quality_label: Some(ctx.quality_label.clone()),
            release_group: ctx.release_group,
            custom_format_score: Some(ctx.canonical_score),
            season: None,
            episode: None,
            at: now,
        });

        Ok(MediaImportResult {
            media_file_id: mf_id,
            catalog_item_id: item.id,
            dest_path,
            hardlinked: outcome.hardlinked,
            quality_label: ctx.quality_label,
            score: ctx.canonical_score,
        })
    }

    /// Rename movie files using canonical `plan_radarr_import_path_with_mediainfo` (including
    /// `include_when_renaming` Custom Formats & `MediaInfoSummary`), rename sidecar subtitles,
    /// enforce `build_safety_verdict(nlink, hnr_locked)`, and emit `MonarrEvent::FileRenamed`.
    #[cfg(feature = "movies")]
    pub async fn rename_movie_files_with_sidecars(
        &self,
        item_id: &str,
        dry_run: bool,
    ) -> Result<Value> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        if !dry_run {
            self.ensure_domain_mutation_allowed(MediaKind::Movie, "rename_movie_files")?;
        }
        let files = self.db.list_media_files(Some(item.id.clone())).await?;
        let details = self.db.list_media_file_details_for_item(&item.id).await?;
        let bindings = self.db.list_transfer_bindings_for_item(&item.id).await?;
        let profile = self
            .resolve_arr_quality_profile(MediaKind::Movie, &item.quality_profile)
            .await;
        let custom_formats = self.load_custom_formats_for(MediaKind::Movie).await;
        let naming = self.load_radarr_naming().await;

        let mut planned = Vec::new();
        let mut renamed_count = 0usize;
        let mut sidecars_renamed = 0usize;
        for f in &files {
            let det = details.iter().find(|d| d.media_file_id == f.id);
            let rel_title = det.and_then(|d| d.scene_name.clone()).unwrap_or_else(|| {
                f.path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&item.title)
                    .to_string()
            });
            let parsed = parse_movie_title(&rel_title);
            let mi_id = f.id.clone();
            let db_mi: Option<MediaInfoSummary> = self
                .db
                .with_conn(move |conn| {
                    let s: Option<Option<String>> = conn
                        .query_row(
                            "SELECT mediainfo_json FROM media_file_details WHERE media_file_id = ?1",
                            params![mi_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(s.flatten()
                        .and_then(|raw| serde_json::from_str::<MediaInfoSummary>(&raw).ok()))
                })
                .await
                .unwrap_or(None);
            let mediainfo =
                db_mi.or_else(|| probe_movie_mediainfo_lightweight(&f.path, Some(&rel_title)));
            let cf_input = CustomFormatInput {
                release_title: rel_title.clone(),
                release_group: det
                    .and_then(|d| d.release_group.clone())
                    .or(parsed.release_group.clone()),
                quality: det
                    .and_then(|d| {
                        serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok()
                    })
                    .unwrap_or(parsed.quality.clone()),
                edition: det
                    .and_then(|d| d.edition.clone())
                    .or(parsed.edition.clone()),
                languages: parsed.languages.clone(),
                original_language: None,
                indexer_flags: IndexerFlags::default(),
                size_bytes: f.size_bytes,
                release_type: ReleaseType::Unknown,
                year: parsed.year,
            };
            let matched =
                monarr_scoring::calculate_matching_custom_formats(&custom_formats, &cf_input);
            let rename_cf_names =
                RadarrDomain::filter_rename_custom_formats(&matched, &profile.format_scores);
            let proposed = RadarrDomain::plan_radarr_import_path_with_mediainfo(
                &item,
                &f.path,
                &naming,
                &rel_title,
                &rename_cf_names,
                mediainfo.as_ref(),
            );
            let nlink = match StorageEngine::inspect_file(&f.path) {
                Ok(id) => id.nlink,
                Err(_) => 1,
            };
            let hnr_locked = f.source_info_hash.as_ref().is_some_and(|h| {
                bindings
                    .iter()
                    .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
            });
            let verdict = build_safety_verdict(nlink, hnr_locked);
            let safe_to_rename = !hnr_locked && verdict.safe_to_delete_file || nlink > 1;
            let same_fs = match (f.path.parent(), proposed.parent()) {
                (Some(a), Some(b)) => {
                    let _ = tokio::fs::create_dir_all(b).await;
                    StorageEngine::same_filesystem(a, b).unwrap_or(false)
                }
                _ => false,
            };
            let can_rename = proposed != f.path && (!hnr_locked && (nlink <= 1 || same_fs));
            let block_reason = if hnr_locked {
                Some("hnr_protected".to_string())
            } else if nlink > 1 && !same_fs {
                Some("cross_filesystem_seeding_hardlink".to_string())
            } else if !safe_to_rename {
                verdict.reasons.first().cloned()
            } else {
                None
            };

            let mut applied = false;
            let mut moved_sidecars = Vec::new();
            if !dry_run && can_rename && f.path.exists() {
                if let Some(parent) = proposed.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                tokio::fs::rename(&f.path, &proposed).await?;
                self.db.update_media_file_path(&f.id, &proposed).await?;
                moved_sidecars = rename_sidecar_subtitles_for_video(&f.path, &proposed).await;
                sidecars_renamed += moved_sidecars.len();
                renamed_count += 1;
                applied = true;
                self.events.publish(MonarrEvent::FileRenamed {
                    catalog_item_id: item.id.clone(),
                    media_file_id: f.id.clone(),
                    old_path: f.path.to_string_lossy().to_string(),
                    new_path: proposed.to_string_lossy().to_string(),
                    at: Utc::now(),
                });
            }

            planned.push(json!({
                "mediaFileId": f.id,
                "existingPath": f.path.to_string_lossy(),
                "newPath": proposed.to_string_lossy(),
                "safeToRename": can_rename,
                "blockReason": block_reason,
                "applied": applied,
                "sidecarsRenamed": moved_sidecars.len(),
            }));
        }

        Ok(json!({
            "catalogItemId": item.id,
            "dryRun": dry_run,
            "renamed": renamed_count,
            "sidecarsRenamed": sidecars_renamed,
            "items": planned,
        }))
    }

    /// Handle `MonarrEvent::TransferFailed` for Movie transfers with single-owner blocklist
    /// insertion and bounded retry budget (max 2 auto-retries per movie per 24h window).
    #[cfg(feature = "movies")]
    pub async fn handle_movie_transfer_failed(
        &self,
        ev: &MonarrEvent,
    ) -> Result<MovieTransferFailedOutcome> {
        let MonarrEvent::TransferFailed {
            info_hash,
            catalog_item_id,
            kind,
            release_title,
            reason,
            should_blocklist,
            already_blocklisted,
            auto_retry,
            ..
        } = ev
        else {
            return Ok(MovieTransferFailedOutcome::default());
        };

        let resolved_item_id: Option<String> = if let Some(cid) = catalog_item_id {
            Some(cid.clone())
        } else {
            self.db
                .find_transfer_bindings_by_hash(info_hash)
                .await?
                .into_iter()
                .next()
                .map(|b| b.catalog_item_id)
        };
        let Some(item_id) = resolved_item_id else {
            return Ok(MovieTransferFailedOutcome::default());
        };
        let Some(item) = self.db.get_catalog_item(&item_id).await? else {
            return Ok(MovieTransferFailedOutcome::default());
        };
        if item.kind != MediaKind::Movie || kind.is_some_and(|k| k != MediaKind::Movie) {
            return Ok(MovieTransferFailedOutcome::default());
        }

        let mut outcome = MovieTransferFailedOutcome {
            handled: true,
            catalog_item_id: Some(item.id.clone()),
            ..Default::default()
        };

        let now = Utc::now();
        if *should_blocklist && !*already_blocklisted {
            let exists = self
                .db
                .is_release_blocklisted(Some(info_hash), release_title)
                .await
                .unwrap_or(false);
            if !exists {
                let _ = self
                    .db
                    .insert_blocklist_entry(&BlocklistEntryRow {
                        id: Uuid::new_v4().to_string(),
                        catalog_item_id: Some(item.id.clone()),
                        node_ids: Vec::new(),
                        source_title: release_title.clone(),
                        info_hash: Some(info_hash.clone()),
                        protocol: "torrent".to_string(),
                        indexer: None,
                        quality_json: json!({}),
                        languages_json: json!([]),
                        message: Some(reason.clone()),
                        created_at: now,
                    })
                    .await;
                outcome.blocklisted_inserted = true;
                self.events.publish(MonarrEvent::ReleaseBlocklisted {
                    info_hash: info_hash.clone(),
                    catalog_item_id: Some(item.id.clone()),
                    release_title: release_title.clone(),
                    reason: reason.clone(),
                    at: now,
                });
            }
        }
        if *should_blocklist || *already_blocklisted {
            let _ = self
                .db
                .mark_transfer_binding_blocklisted(info_hash, reason)
                .await;
        }

        if !*auto_retry {
            outcome.retry_skipped_reason = Some("auto_retry_disabled".to_string());
            return Ok(outcome);
        }
        if let Err(e) =
            self.ensure_domain_mutation_allowed(MediaKind::Movie, "transfer_failed_retry")
        {
            outcome.retry_skipped_reason = Some(e.to_string());
            return Ok(outcome);
        }
        if !item.monitored {
            outcome.retry_skipped_reason = Some("movie_unmonitored".to_string());
            return Ok(outcome);
        }
        let meta = RadarrMovieMeta::from_catalog_item(&item);
        if !RadarrDomain::is_movie_available_with_policy(&meta, now) {
            outcome.retry_skipped_reason = Some("movie_not_available".to_string());
            return Ok(outcome);
        }

        const RETRY_KV_KEY: &str = "radarr:failed_retry_window";
        let cutoff = now - Duration::hours(24);
        let mut window_map: BTreeMap<String, Vec<DateTime<Utc>>> = self
            .db
            .get_kv(RETRY_KV_KEY)
            .await?
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        for timestamps in window_map.values_mut() {
            timestamps.retain(|ts| *ts >= cutoff);
        }
        window_map.retain(|_, v| !v.is_empty());
        while window_map.len() > 512 {
            if let Some(first_key) = window_map.keys().next().cloned() {
                window_map.remove(&first_key);
            } else {
                break;
            }
        }
        let count_in_window = window_map.get(&item.id).map(|v| v.len()).unwrap_or(0);
        outcome.retries_in_window = count_in_window;
        if count_in_window >= 2 {
            outcome.retry_skipped_reason = Some("retry_budget_exhausted".to_string());
            let _ = self.db.set_kv(RETRY_KV_KEY, &json!(window_map)).await;
            return Ok(outcome);
        }

        window_map.entry(item.id.clone()).or_default().push(now);
        outcome.retries_in_window = count_in_window + 1;
        let _ = self.db.set_kv(RETRY_KV_KEY, &json!(window_map)).await;

        let res = self.radarr_compat_search_movie(&item.id).await?;
        outcome.retry_triggered = res.get("grabbed").and_then(Value::as_bool).unwrap_or(false);
        Ok(outcome)
    }

    /// Provision or 4K-upgrade a requested movie (shared by Discover, Import Lists, and Requests)
    /// without clobbering existing 1080p files when switching an existing movie to a 4K profile.
    #[cfg(feature = "movies")]
    pub async fn provision_requested_movie(
        &self,
        req: ProvisionMovieRequest,
    ) -> Result<ProvisionMovieOutcome> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "provision_requested_movie")?;
        if !req.bypass_exclusion
            && (self.is_movie_excluded(req.tmdb_id).await?
                || match req.imdb_id.as_deref() {
                    Some(imdb) if !imdb.trim().is_empty() => {
                        self.db.is_excluded(MediaKind::Movie, imdb.trim()).await?
                    }
                    _ => false,
                })
        {
            return Err(MonarrError::Policy(format!(
                "movie tmdb:{} '{}' is on the import exclusion list",
                req.tmdb_id, req.title
            )));
        }

        let existing_items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        if let Some(mut existing) = existing_items.into_iter().find(|it| {
            let meta = RadarrMovieMeta::from_catalog_item(it);
            meta.tmdb_id == Some(req.tmdb_id)
                || req
                    .imdb_id
                    .as_deref()
                    .is_some_and(|imdb| meta.imdb_id.as_deref() == Some(imdb))
        }) {
            let mut upgraded_profile = false;
            if req.is_4k {
                let target_profile = req
                    .quality_profile
                    .clone()
                    .unwrap_or_else(|| "Ultra-HD".to_string());
                if !existing
                    .quality_profile
                    .eq_ignore_ascii_case(&target_profile)
                {
                    existing.quality_profile = target_profile;
                    existing.metadata_json["allow_dual_version"] = json!(true);
                    existing.updated_at = Utc::now();
                    self.db.upsert_catalog_item(&existing).await?;
                    upgraded_profile = true;
                }
            }
            let meta = RadarrMovieMeta::from_catalog_item(&existing);
            let available_now = RadarrDomain::is_movie_available_with_policy(&meta, Utc::now());
            let search_triggered = if req.search_now && available_now && upgraded_profile {
                self.radarr_compat_search_movie(&existing.id)
                    .await
                    .ok()
                    .and_then(|v| v.get("grabbed").and_then(Value::as_bool))
                    .unwrap_or(false)
            } else {
                false
            };
            return Ok(ProvisionMovieOutcome {
                catalog_item_id: existing.id,
                created: false,
                upgraded_profile,
                search_triggered,
                available_now,
            });
        }

        let root_folder = req
            .root_path
            .clone()
            .unwrap_or_else(|| self.media_cfg().movie_root);
        let slug = title_slug(&req.title);
        let folder_name = req
            .year
            .map(|y| format!("{slug} ({y})"))
            .unwrap_or_else(|| format!("{}-{}", slug, req.tmdb_id));
        let full_path = root_folder.join(folder_name);
        let add_body = json!({
            "tmdbId": req.tmdb_id,
            "imdbId": req.imdb_id,
            "title": req.title,
            "year": req.year,
            "monitored": true,
            "qualityProfile": req.quality_profile.unwrap_or_else(|| {
                if req.is_4k { "Ultra-HD".to_string() } else { "HD-1080p".to_string() }
            }),
            "rootFolderPath": root_folder.to_string_lossy(),
            "path": full_path.to_string_lossy(),
            "minimumAvailability": req.minimum_availability.unwrap_or_else(|| "released".to_string()),
            "addOptions": { "searchForMovie": false },
        });
        let added = self.radarr_compat_movie_add(add_body).await?;
        let catalog_item_id = added
            .get("monarrId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| {
                added
                    .get("id")
                    .and_then(Value::as_u64)
                    .map(|_| format!("radarr:{}", req.tmdb_id))
            })
            .ok_or_else(|| MonarrError::Internal("radarr_compat_movie_add missing id".into()))?;
        let item = match self.db.get_catalog_item(&catalog_item_id).await? {
            Some(it) => it,
            None => {
                let cid = added
                    .get("id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| MonarrError::NotFound(catalog_item_id.clone()))?;
                self.resolve_radarr_movie_item(cid).await?
            }
        };
        let meta = RadarrMovieMeta::from_catalog_item(&item);
        let available_now = RadarrDomain::is_movie_available_with_policy(&meta, Utc::now());
        let search_triggered = if req.search_now && available_now {
            self.radarr_compat_search_movie(&item.id)
                .await
                .ok()
                .and_then(|v| v.get("grabbed").and_then(Value::as_bool))
                .unwrap_or(false)
        } else {
            false
        };
        Ok(ProvisionMovieOutcome {
            catalog_item_id: item.id,
            created: true,
            upgraded_profile: false,
            search_triggered,
            available_now,
        })
    }

    #[cfg(feature = "movies")]
    pub async fn sync_movie_import_lists(&self, list_id: Option<&str>) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "sync_movie_import_lists")?;
        let target_list = list_id.map(ToOwned::to_owned);
        /// `(id, name, provider, enabled, enable_auto_add, search_on_add,
        ///   quality_profile, root_path, config_json)` from `import_lists`.
        type ImportListRow = (
            String,
            String,
            String,
            bool,
            bool,
            bool,
            String,
            String,
            Value,
        );
        let lists: Vec<ImportListRow> = self
            .db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, name, provider, enabled, enable_auto_add, search_on_add, quality_profile, root_path, config_json
                         FROM import_lists WHERE kind = 'movie'",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| {
                        let cfg_s: String = r.get(8)?;
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)? != 0,
                            r.get::<_, i64>(4)? != 0,
                            r.get::<_, i64>(5)? != 0,
                            r.get::<_, String>(6)?,
                            r.get::<_, String>(7)?,
                            serde_json::from_str::<Value>(&cfg_s).unwrap_or_else(|_| json!({})),
                        ))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for row in rows {
                    let item = row.map_err(|e| MonarrError::Database(e.to_string()))?;
                    if target_list.as_deref().is_none_or(|id| id == item.0) {
                        out.push(item);
                    }
                }
                Ok(out)
            })
            .await?;

        let existing = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let mut owned_tmdb: HashSet<u64> = existing
            .iter()
            .filter_map(|i| RadarrMovieMeta::from_catalog_item(i).tmdb_id)
            .collect();
        let mut remaining_budget = 25usize;
        let mut runs = Vec::new();

        for (id, name, provider, enabled, enable_auto_add, search_on_add, qp, root_path, cfg) in
            lists
        {
            if !enabled {
                continue;
            }
            let started_at = Utc::now();
            let mut fetch_error: Option<String> = None;
            let mut entries: Vec<(u64, String, Option<u16>, Option<String>)> = cfg
                .get("items")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| {
                            let tid = v
                                .get("tmdbId")
                                .or_else(|| v.get("tmdb_id"))
                                .and_then(Value::as_u64)?;
                            let title = v.get("title").and_then(Value::as_str)?.to_string();
                            let year = v
                                .get("year")
                                .and_then(Value::as_u64)
                                .and_then(|y| u16::try_from(y).ok());
                            let imdb = v
                                .get("imdbId")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned);
                            Some((tid, title, year, imdb))
                        })
                        .collect()
                })
                .unwrap_or_default();

            if entries.is_empty() {
                if let Some(url) = cfg
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    match fetch_movie_import_list_json_with_policy(
                        url,
                        monarr_core::IpScopePolicy::PublicOnly,
                        crate::tv_automation::MAX_IMPORT_LIST_BODY_BYTES,
                    )
                    .await
                    {
                        Ok(val) => {
                            if let Some(arr) = val
                                .as_array()
                                .or_else(|| val.get("results").and_then(Value::as_array))
                            {
                                for v in arr.iter().take(100) {
                                    if let (Some(tid), Some(title)) = (
                                        v.get("tmdb_id")
                                            .or_else(|| v.get("id"))
                                            .and_then(Value::as_u64),
                                        v.get("title").and_then(Value::as_str),
                                    ) {
                                        entries.push((
                                            tid,
                                            title.to_string(),
                                            v.get("year")
                                                .and_then(Value::as_u64)
                                                .and_then(|y| u16::try_from(y).ok()),
                                            v.get("imdb_id")
                                                .and_then(Value::as_str)
                                                .map(ToOwned::to_owned),
                                        ));
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                list_id = %id,
                                error = %err,
                                "movie import list fetch rejected or failed"
                            );
                            fetch_error = Some(err.to_string());
                        }
                    }
                }
            }

            let fetched_count = entries.len();
            let mut added_count = 0usize;
            let mut excluded_count = 0usize;

            let list_id_c = id.clone();
            let entries_for_db = entries.clone();
            let now_iso = Utc::now().to_rfc3339();
            let _ = self
                .db
                .with_conn(move |conn| {
                    for (rank, (tid, title, year, _)) in entries_for_db.iter().enumerate() {
                        conn.execute(
                            "INSERT INTO import_list_items (list_id, scheme, external_id, kind, title, year, rank, fetched_at)
                             VALUES (?1, 'tmdb', ?2, 'movie', ?3, ?4, ?5, ?6)
                             ON CONFLICT(list_id, scheme, external_id) DO UPDATE SET
                               title = excluded.title, year = excluded.year, rank = excluded.rank, fetched_at = excluded.fetched_at",
                            params![
                                list_id_c,
                                tid.to_string(),
                                title,
                                year.map(i64::from),
                                rank as i64,
                                now_iso
                            ],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                    Ok(())
                })
                .await;

            for (tid, title, year, imdb) in entries {
                if self.is_movie_excluded(tid).await?
                    || match imdb.as_deref() {
                        Some(im) if !im.trim().is_empty() => {
                            self.db.is_excluded(MediaKind::Movie, im.trim()).await?
                        }
                        _ => false,
                    }
                {
                    excluded_count += 1;
                    continue;
                }
                if !enable_auto_add || owned_tmdb.contains(&tid) || remaining_budget == 0 {
                    continue;
                }
                let req = ProvisionMovieRequest {
                    tmdb_id: tid,
                    title,
                    year,
                    imdb_id: imdb,
                    quality_profile: Some(qp.clone()),
                    root_path: if root_path.trim().is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(&root_path))
                    },
                    is_4k: qp.to_ascii_lowercase().contains("4k")
                        || qp.to_ascii_lowercase().contains("uhd")
                        || qp.to_ascii_lowercase().contains("2160"),
                    bypass_exclusion: false,
                    search_now: search_on_add,
                    minimum_availability: None,
                };
                if self.provision_requested_movie(req).await.is_ok() {
                    owned_tmdb.insert(tid);
                    remaining_budget -= 1;
                    added_count += 1;
                }
            }

            let finished_at = Utc::now();
            let lid_upd = id.clone();
            let fin_iso = finished_at.to_rfc3339();
            let st_iso = started_at.to_rfc3339();
            let run_id = Uuid::new_v4().to_string();
            let run_status = if fetch_error.is_some() {
                "error"
            } else {
                "completed"
            };
            let run_err = fetch_error.clone();
            let _ = self
                .db
                .with_conn(move |conn| {
                    conn.execute(
                        "UPDATE import_lists SET last_synced_at = ?2, last_error = ?3, updated_at = ?2 WHERE id = ?1",
                        params![lid_upd, fin_iso, run_err],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    conn.execute(
                        "INSERT INTO import_list_runs (id, list_id, status, fetched_count, added_count, excluded_count, error, started_at, finished_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        params![
                            run_id,
                            lid_upd,
                            run_status,
                            fetched_count as i64,
                            added_count as i64,
                            excluded_count as i64,
                            run_err,
                            st_iso,
                            fin_iso
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                })
                .await;

            let mut run_obj = json!({
                "listId": id,
                "name": name,
                "provider": provider,
                "fetched": fetched_count,
                "added": added_count,
                "excluded": excluded_count,
            });
            if let Some(err_msg) = fetch_error {
                run_obj["error"] = json!(err_msg);
            }
            runs.push(run_obj);
        }

        Ok(json!({ "runs": runs }))
    }

    #[cfg(feature = "movies")]
    pub async fn movie_discover_recommendations(&self) -> Result<Value> {
        let existing = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let owned_tmdb: HashSet<u64> = existing
            .iter()
            .filter_map(|i| RadarrMovieMeta::from_catalog_item(i).tmdb_id)
            .collect();
        let list_items: Vec<(String, String, Option<u16>, Option<i64>)> = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT external_id, title, year, rank FROM import_list_items
                         WHERE kind = 'movie' AND scheme = 'tmdb'
                         ORDER BY COALESCE(rank, 999999) ASC LIMIT 100",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<i64>>(2)?
                                .and_then(|y| u16::try_from(y).ok()),
                            r.get::<_, Option<i64>>(3)?,
                        ))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap_or_default();

        let mut recommendations = Vec::new();
        for (ext_id, title, year, rank) in list_items {
            let Ok(tmdb_id) = ext_id.parse::<u64>() else {
                continue;
            };
            if owned_tmdb.contains(&tmdb_id)
                || self.is_movie_excluded(tmdb_id).await.unwrap_or(false)
            {
                continue;
            }
            recommendations.push(json!({
                "tmdbId": tmdb_id,
                "title": title,
                "year": year,
                "rank": rank,
                "source": "import_list",
                "inLibrary": false,
            }));
        }
        Ok(Value::Array(recommendations))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_editor_put(&self, body: &Value) -> Result<Value> {
        let ids: Vec<u64> = body
            .get("movieIds")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_u64).take(200).collect())
            .unwrap_or_default();
        if ids.is_empty() {
            return Err(MonarrError::Parse(
                "movie/editor requires non-empty 'movieIds'".into(),
            ));
        }
        let patch = MovieUpdatePatch {
            monitored: body.get("monitored").and_then(Value::as_bool),
            quality_profile_id: body.get("qualityProfileId").cloned(),
            minimum_availability: body
                .get("minimumAvailability")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            root_path: body
                .get("rootFolderPath")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            move_files: body
                .get("moveFiles")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            tags: body.get("tags").and_then(Value::as_array).map(|arr| {
                arr.iter()
                    .filter_map(|v| {
                        v.as_str()
                            .map(ToOwned::to_owned)
                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                    })
                    .collect()
            }),
            ..Default::default()
        };
        let mut updated = Vec::new();
        for id in ids {
            let item = self.resolve_radarr_movie_item(id).await?;
            let res = self.movie_update_patch(&item.id, patch.clone()).await?;
            updated.push(res);
        }
        Ok(Value::Array(updated))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_editor_delete(&self, body: &Value) -> Result<Value> {
        let ids: Vec<u64> = body
            .get("movieIds")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_u64).take(200).collect())
            .unwrap_or_default();
        if ids.is_empty() {
            return Err(MonarrError::Parse(
                "movie/editor delete requires 'movieIds'".into(),
            ));
        }
        let delete_files = body
            .get("deleteFiles")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let add_import_exclusion = body
            .get("addImportExclusion")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        for id in &ids {
            self.radarr_compat_movie_delete(*id, delete_files, add_import_exclusion)
                .await?;
        }
        Ok(json!({ "deleted": ids.len(), "movieIds": ids }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_releases(&self, movie_compat_id: u64) -> Result<Value> {
        let item = self.resolve_radarr_movie_item(movie_compat_id).await?;
        let rep = self
            .interactive_search(
                &item.id,
                InteractiveSearchRequest {
                    node_id: None,
                    season: None,
                    profile: None,
                    user_invoked: Some(true),
                    ..Default::default()
                },
            )
            .await?;
        let mut out = Vec::new();
        for (idx, r) in rep.results.into_iter().take(250).enumerate() {
            let mv_parsed = parse_movie_title(&r.candidate.title);
            let rejections: Vec<String> = r.rejections.into_iter().map(|rj| rj.message).collect();
            out.push(json!({
                "guid": r.candidate.id,
                "quality": quality_json_for_compat(MediaKind::Movie, &r.quality),
                "customFormats": r.matched_custom_formats.iter().map(|name| json!({ "name": name })).collect::<Vec<_>>(),
                "customFormatScore": r.custom_format_score,
                "qualityWeight": idx + 1,
                "age": r.candidate.published_at.map(|d| (Utc::now() - d).num_days().max(0)).unwrap_or(0),
                "ageHours": r.candidate.published_at.map(|d| (Utc::now() - d).num_hours().max(0)).unwrap_or(0),
                "size": r.candidate.size_bytes,
                "indexerId": r.candidate.indexer_id,
                "indexer": r.candidate.indexer_name,
                "releaseGroup": mv_parsed.release_group,
                "edition": mv_parsed.edition,
                "title": r.candidate.title,
                "approved": r.approved,
                "temporarilyRejected": r.temporarily_rejected,
                "rejected": !r.approved,
                "rejections": rejections,
                "publishDate": r.candidate.published_at.map(|d| d.to_rfc3339()),
                "downloadUrl": redact_embedded_urls(&r.candidate.download_url),
                "infoHash": r.candidate.info_hash,
                "protocol": r.candidate.protocol,
                "seeders": r.candidate.seeders,
                "leechers": r.candidate.leechers,
                "movieId": movie_compat_id,
                "candidate": r.candidate,
            }));
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_release_grab(&self, body: &Value) -> Result<Value> {
        let movie_compat_id = body
            .get("movieId")
            .and_then(Value::as_u64)
            .ok_or_else(|| MonarrError::Parse("POST /release missing 'movieId'".into()))?;
        let item = self.resolve_radarr_movie_item(movie_compat_id).await?;
        let cand: ReleaseCandidate = if let Some(c) = body.get("candidate") {
            serde_json::from_value(c.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid release candidate: {e}")))?
        } else {
            let title = body
                .get("title")
                .and_then(Value::as_str)
                .ok_or_else(|| MonarrError::Parse("POST /release missing 'title'".into()))?
                .to_string();
            let download_url = body
                .get("downloadUrl")
                .and_then(Value::as_str)
                .ok_or_else(|| MonarrError::Parse("POST /release missing 'downloadUrl'".into()))?
                .to_string();
            ReleaseCandidate {
                id: body
                    .get("guid")
                    .and_then(Value::as_str)
                    .unwrap_or(&Uuid::new_v4().to_string())
                    .to_string(),
                indexer_id: body
                    .get("indexerId")
                    .and_then(Value::as_str)
                    .unwrap_or("radarr-manual")
                    .to_string(),
                indexer_name: body
                    .get("indexer")
                    .and_then(Value::as_str)
                    .unwrap_or("Interactive Search")
                    .to_string(),
                title,
                download_url,
                info_hash: body
                    .get("infoHash")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                size_bytes: body.get("size").and_then(Value::as_u64).unwrap_or(0),
                seeders: body
                    .get("seeders")
                    .and_then(Value::as_u64)
                    .map(|n| n as u32),
                leechers: body
                    .get("leechers")
                    .and_then(Value::as_u64)
                    .map(|n| n as u32),
                is_freeleech: false,
                download_volume_factor: 1.0,
                upload_volume_factor: 1.0,
                published_at: None,
                categories: vec![2000],
                imdb_id: None,
                tmdb_id: RadarrMovieMeta::from_catalog_item(&item).tmdb_id,
                tvdb_id: None,
                protocol: body
                    .get("protocol")
                    .and_then(Value::as_str)
                    .unwrap_or("torrent")
                    .to_string(),
                extra: BTreeMap::new(),
            }
        };
        let profile = self
            .resolve_arr_quality_profile(MediaKind::Movie, &item.quality_profile)
            .await;
        let custom_formats = self.load_custom_formats_for(MediaKind::Movie).await;
        let delay_profiles = self.load_delay_profiles_for(MediaKind::Movie).await;
        let item_tags = self.db.list_item_tags(&item.id).await.unwrap_or_default();
        let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();
        let release_profiles = self.load_release_profiles_for(MediaKind::Movie).await;
        let meta = RadarrMovieMeta::from_catalog_item(&item);
        let policy = RadarrDomain::movie_decision_policy(&meta);
        let eval = RadarrDomain::evaluate_radarr_candidates(
            &item,
            std::slice::from_ref(&cand),
            &profile,
            &custom_formats,
            &delay_profile,
            &release_profiles,
            &item_tags,
            &HashSet::new(),
            &HashSet::new(),
            None,
            Vec::new(),
            policy.availability_delay_days,
            policy.allow_hardcoded_subs,
            &policy.whitelisted_hardcoded_subs,
            true,
        )
        .into_iter()
        .next()
        .map(|d| score_explanation_from_radarr_decision(&cand.title, &d.decision, &profile))
        .unwrap_or_else(|| ScoreExplanation {
            parsed: parse_release(&cand.title),
            profile: profile.name.clone(),
            accepted: true,
            meets_cutoff: true,
            base_quality_score: 0,
            custom_format_score: 0,
            total_score: 0,
            hits: Vec::new(),
            reject_reasons: Vec::new(),
        });
        let binding = self
            .grab_candidate_for_item(
                &item.id,
                Vec::new(),
                &cand,
                &eval,
                Some(self.media_cfg().movie_download_category),
            )
            .await?;
        Ok(json!({
            "grabbed": true,
            "movieId": movie_compat_id,
            "infoHash": binding.info_hash,
            "title": binding.release_title,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_queue_delete(
        &self,
        queue_id: u64,
        remove_from_client: bool,
        blocklist: bool,
        skip_redownload: bool,
    ) -> Result<Value> {
        let queue = self.radarr_compat_queue().await?;
        let rec = queue
            .get("records")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|r| r.get("id").and_then(Value::as_u64) == Some(queue_id))
            })
            .cloned()
            .ok_or_else(|| MonarrError::NotFound(format!("queue id {queue_id} not found")))?;
        let info_hash = rec
            .get("downloadId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| MonarrError::Parse("queue item missing downloadId".into()))?;
        let title = rec
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&info_hash)
            .to_string();
        let movie_id = rec.get("movieId").and_then(Value::as_u64);
        let cat_id = match movie_id {
            Some(mid) => self.resolve_radarr_movie_item(mid).await.ok().map(|i| i.id),
            None => None,
        };
        if blocklist {
            let _ = self
                .db
                .insert_blocklist_entry(&BlocklistEntryRow {
                    id: Uuid::new_v4().to_string(),
                    catalog_item_id: cat_id.clone(),
                    node_ids: Vec::new(),
                    source_title: title.clone(),
                    info_hash: Some(info_hash.clone()),
                    protocol: "torrent".to_string(),
                    indexer: None,
                    quality_json: json!({}),
                    languages_json: json!([]),
                    message: Some("Removed from Radarr compat queue".to_string()),
                    created_at: Utc::now(),
                })
                .await;
            let _ = self
                .db
                .mark_transfer_binding_blocklisted(&info_hash, "Removed from Radarr compat queue")
                .await;
        }
        if remove_from_client {
            self.ensure_domain_mutation_allowed(MediaKind::Movie, "queue_delete_transfer")?;
            let _ = self
                .transfers
                .control_transfer(
                    &info_hash,
                    TransferAction::Remove,
                    DeletePolicy::SafeHardlink,
                )
                .await;
        }
        let mut redownload_triggered = false;
        if !skip_redownload {
            if let Some(ref cid) = cat_id {
                if self
                    .ensure_domain_mutation_allowed(MediaKind::Movie, "queue_redownload")
                    .is_ok()
                {
                    redownload_triggered = self
                        .radarr_compat_search_movie(cid)
                        .await
                        .ok()
                        .and_then(|v| v.get("grabbed").and_then(Value::as_bool))
                        .unwrap_or(false);
                }
            }
        }
        Ok(json!({
            "id": queue_id,
            "removedFromClient": remove_from_client,
            "blocklisted": blocklist,
            "redownloadTriggered": redownload_triggered,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_blocklist(&self, page: usize, page_size: usize) -> Result<Value> {
        let rows = self.db.list_all_blocklist_entries().await?;
        let eff_page = page.max(1);
        let eff_size = page_size.clamp(1, 200);
        let offset = (eff_page - 1).saturating_mul(eff_size);
        let total = rows.len();
        let records: Vec<Value> = rows
            .into_iter()
            .skip(offset)
            .take(eff_size)
            .map(|r| {
                json!({
                    "id": deterministic_compat_id(&r.id, 700_000_000),
                    "monarrId": r.id,
                    "movieId": r.catalog_item_id.as_deref().map(|s| deterministic_compat_id(s, 100_000_000)),
                    "sourceTitle": r.source_title,
                    "quality": r.quality_json,
                    "languages": r.languages_json,
                    "date": r.created_at.to_rfc3339(),
                    "protocol": r.protocol,
                    "indexer": r.indexer,
                    "message": r.message,
                    "infoHash": r.info_hash,
                })
            })
            .collect();
        Ok(json!({
            "page": eff_page,
            "pageSize": eff_size,
            "totalRecords": total,
            "records": records,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_blocklist_delete(&self, id_str: &str) -> Result<Value> {
        let rows = self.db.list_all_blocklist_entries().await?;
        let target_id = if let Ok(num) = id_str.parse::<u64>() {
            rows.into_iter()
                .find(|r| deterministic_compat_id(&r.id, 700_000_000) == num)
                .map(|r| r.id)
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("blocklist entry {id_str} not found"))
                })?
        } else {
            id_str.to_string()
        };
        let removed = self.db.delete_blocklist_entry(&target_id).await?;
        Ok(json!({ "deleted": removed, "id": target_id }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_rename_preview(&self, movie_compat_id: u64) -> Result<Value> {
        let item = self.resolve_radarr_movie_item(movie_compat_id).await?;
        let rep = self
            .rename_movie_files_with_sidecars(&item.id, true)
            .await?;
        let out: Vec<Value> = rep
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let existing = row.get("existingPath").and_then(Value::as_str)?;
                let new_path = row.get("newPath").and_then(Value::as_str)?;
                if existing == new_path {
                    return None;
                }
                let mf_id = row
                    .get("mediaFileId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Some(json!({
                    "movieId": movie_compat_id,
                    "movieFileId": deterministic_compat_id(mf_id, 500_000_000),
                    "existingPath": existing,
                    "newPath": new_path,
                }))
            })
            .collect();
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_custom_format_upsert(
        &self,
        body: &Value,
        id_override: Option<u64>,
    ) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "custom_format_upsert")?;
        let parsed = CustomFormat::from_arr_or_trash_json(body, true)
            .ok_or_else(|| MonarrError::Parse("invalid custom format payload".into()))?;
        let id = id_override
            .map(|n| format!("radarr:{n}"))
            .unwrap_or_else(|| parsed.id.clone());
        let row = CustomFormatRow {
            id: id.clone(),
            name: parsed.name.clone(),
            kind: MediaKind::Movie,
            include_when_renaming: parsed.include_when_renaming,
            specs_json: serde_json::to_value(&parsed.specifications).unwrap_or_default(),
            updated_at: Utc::now(),
        };
        self.db.upsert_custom_format(&row).await?;
        let cid = id_override.unwrap_or_else(|| deterministic_compat_id(&id, 300_000_000));
        Ok(custom_format_to_arr_v3_json(&row, cid))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_custom_format_delete(&self, compat_id: u64) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "custom_format_delete")?;
        let rows = self.db.list_custom_formats(Some(MediaKind::Movie)).await?;
        let target = rows
            .into_iter()
            .enumerate()
            .find(|(idx, r)| {
                r.id.strip_prefix("radarr:")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(10 + *idx as u64)
                    == compat_id
                    || deterministic_compat_id(&r.id, 300_000_000) == compat_id
            })
            .map(|(_, r)| r.id)
            .ok_or_else(|| MonarrError::NotFound(format!("custom format {compat_id} not found")))?;
        let target_c = target.clone();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "DELETE FROM custom_formats WHERE id = ?1",
                    params![target_c],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        Ok(json!({ "deleted": true, "id": compat_id }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_quality_profile_upsert(
        &self,
        body: &Value,
        id_override: Option<u64>,
    ) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "quality_profile_upsert")?;
        let cf_rows = self
            .db
            .list_custom_formats(Some(MediaKind::Movie))
            .await
            .unwrap_or_default();
        let cf_name_map: HashMap<u64, String> = cf_rows
            .iter()
            .enumerate()
            .map(|(idx, r)| {
                let cid =
                    r.id.strip_prefix("radarr:")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(10 + idx as u64);
                (cid, r.name.clone())
            })
            .collect();
        let qp = ArrQualityProfile::from_arr_v3_json(
            body,
            MediaKind::Movie,
            &cf_name_map,
            "radarr-compat",
        )
        .ok_or_else(|| MonarrError::Parse("invalid quality profile payload".into()))?;
        let id = id_override
            .map(|n| format!("radarr:{n}"))
            .unwrap_or_else(|| {
                format!("radarr:{}", qp.name.to_ascii_lowercase().replace(' ', "-"))
            });
        let mut profile_json = body.clone();
        if let Some(obj) = profile_json.as_object_mut() {
            if let Some(cid) = id_override {
                obj.insert("id".to_string(), json!(cid));
            }
        }
        let row = QualityProfileRow {
            id: id.clone(),
            name: qp.name.clone(),
            kind: MediaKind::Movie,
            source_app: Some("radarr-compat".to_string()),
            profile_json,
            updated_at: Utc::now(),
        };
        self.db.upsert_quality_profile(&row).await?;
        let cid = id_override.unwrap_or_else(|| compat_quality_profile_id(&id, "radarr:", 0));
        Ok(json!({
            "id": cid,
            "name": row.name,
            "upgradeAllowed": qp.upgrade_allowed,
            "cutoff": qp.cutoff_id,
            "minFormatScore": qp.min_format_score,
            "cutoffFormatScore": qp.cutoff_format_score,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_import_lists(&self) -> Result<Value> {
        let rows: Vec<Value> = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, name, provider, enabled, enable_auto_add, search_on_add, quality_profile, root_path, config_json
                         FROM import_lists WHERE kind = 'movie' ORDER BY name ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| {
                        let id: String = r.get(0)?;
                        let cfg_s: String = r.get(8)?;
                        let cfg: Value = serde_json::from_str(&cfg_s).unwrap_or_else(|_| json!({}));
                        Ok(json!({
                            "id": deterministic_compat_id(&id, 800_000_000),
                            "monarrId": id,
                            "name": r.get::<_, String>(1)?,
                            "implementation": r.get::<_, String>(2)?,
                            "enabled": r.get::<_, i64>(3)? != 0,
                            "enableAuto": r.get::<_, i64>(4)? != 0,
                            "searchOnAdd": r.get::<_, i64>(5)? != 0,
                            "qualityProfile": r.get::<_, String>(6)?,
                            "rootFolderPath": r.get::<_, String>(7)?,
                            "config": cfg,
                        }))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await?;
        Ok(Value::Array(rows))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_import_list_upsert(
        &self,
        body: &Value,
        id_override: Option<u64>,
    ) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "import_list_upsert")?;
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("importlist missing 'name'".into()))?
            .to_string();
        let provider = body
            .get("implementation")
            .or_else(|| body.get("provider"))
            .and_then(Value::as_str)
            .unwrap_or("TMDbListImport")
            .to_string();
        let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let enable_auto_add = body
            .get("enableAuto")
            .or_else(|| body.get("enableAutoAdd"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let search_on_add = body
            .get("searchOnAdd")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let quality_profile = body
            .get("qualityProfile")
            .and_then(Value::as_str)
            .unwrap_or("HD-1080p")
            .to_string();
        let root_path = body
            .get("rootFolderPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let config_json = body
            .get("config")
            .cloned()
            .or_else(|| body.get("fields").cloned())
            .unwrap_or_else(|| json!({}));
        let id = body
            .get("monarrId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| id_override.map(|n| format!("radarr-list:{n}")))
            .unwrap_or_else(|| format!("radarr-list:{}", Uuid::new_v4()));
        let now_iso = Utc::now().to_rfc3339();
        let cfg_s = serde_json::to_string(&config_json).unwrap_or_else(|_| "{}".to_string());
        let id_c = id.clone();
        let name_c = name.clone();
        let prov_c = provider.clone();
        let qp_c = quality_profile.clone();
        let root_c = root_path.clone();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO import_lists (id, name, kind, provider, enabled, enable_auto_add, search_on_add, monitor_mode, quality_profile, root_path, tags_json, config_json, created_at, updated_at)
                     VALUES (?1, ?2, 'movie', ?3, ?4, ?5, ?6, 'movieOnly', ?7, ?8, '[]', ?9, ?10, ?10)
                     ON CONFLICT(id) DO UPDATE SET
                       name = excluded.name, provider = excluded.provider, enabled = excluded.enabled,
                       enable_auto_add = excluded.enable_auto_add, search_on_add = excluded.search_on_add,
                       quality_profile = excluded.quality_profile, root_path = excluded.root_path,
                       config_json = excluded.config_json, updated_at = excluded.updated_at",
                    params![
                        id_c,
                        name_c,
                        prov_c,
                        i64::from(enabled),
                        i64::from(enable_auto_add),
                        i64::from(search_on_add),
                        qp_c,
                        root_c,
                        cfg_s,
                        now_iso
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        Ok(json!({
            "id": id_override.unwrap_or_else(|| deterministic_compat_id(&id, 800_000_000)),
            "monarrId": id,
            "name": name,
            "implementation": provider,
            "enabled": enabled,
            "enableAuto": enable_auto_add,
            "searchOnAdd": search_on_add,
            "qualityProfile": quality_profile,
            "rootFolderPath": root_path,
            "config": config_json,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_import_list_delete(&self, compat_id: u64) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "import_list_delete")?;
        let existing = self.radarr_compat_import_lists().await?;
        let target = existing
            .as_array()
            .and_then(|arr| {
                arr.iter().find(|v| {
                    v.get("id").and_then(Value::as_u64) == Some(compat_id)
                        || v.get("monarrId").and_then(Value::as_str)
                            == Some(&format!("radarr-list:{compat_id}"))
                })
            })
            .and_then(|v| v.get("monarrId").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .ok_or_else(|| MonarrError::NotFound(format!("importlist {compat_id} not found")))?;
        let target_c = target.clone();
        self.db
            .with_conn(move |conn| {
                conn.execute("DELETE FROM import_lists WHERE id = ?1", params![target_c])
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        Ok(json!({ "deleted": true, "id": compat_id }))
    }

    pub async fn arr_compat_wanted_movies(&self, cutoff: bool, page_size: usize) -> Result<Value> {
        #[cfg(feature = "movies")]
        {
            self.radarr_compat_wanted(cutoff, page_size).await
        }
        #[cfg(not(feature = "movies"))]
        {
            let _ = (cutoff, page_size);
            Ok(json!({ "page": 1, "pageSize": 20, "totalRecords": 0, "records": [] }))
        }
    }
}

/// Fetch and size-bound a remote movie import list JSON payload with SSRF redirect protection.
#[cfg(feature = "movies")]
pub(crate) async fn fetch_movie_import_list_json_with_policy(
    url: &str,
    policy: monarr_core::IpScopePolicy,
    max_bytes: usize,
) -> Result<Value> {
    let resp = monarr_kernel::send_with_ssrf_redirects_with_policy(
        monarr_kernel::HttpClientPool::shared(),
        reqwest::Method::GET,
        url,
        policy,
        false,
        monarr_kernel::MAX_SSRF_REDIRECT_HOPS,
        |req, _| req.timeout(std::time::Duration::from_secs(15)),
    )
    .await?;
    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "movie import list returned HTTP {}",
            resp.status()
        )));
    }
    monarr_kernel::read_bounded_json(resp, max_bytes).await
}

#[cfg(all(test, feature = "movies"))]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::{routing::get, Router};
    use chrono::Duration;
    use monarr_clients::TransferRouter;
    use monarr_core::config::{
        ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig, MutationPolicy,
    };
    use monarr_core::{
        AddTransferRequest, DeletePolicy, EventBus, ImportMode, SecretString, TransferAction,
        TransferBackendKind, TransferInfo, TransferState,
    };
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    struct MockMovieBackend {
        transfers: Mutex<Vec<TransferInfo>>,
        save_root: PathBuf,
    }

    #[async_trait]
    impl TransferBackend for MockMovieBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "mock-qbit-movies"
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.lock().unwrap().clone())
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .transfers
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }
        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            let idx = self.transfers.lock().unwrap().len() + 1;
            let ih = format!("feedbeef0000{idx:04}");
            let info = TransferInfo {
                id: format!("mv-{idx}"),
                info_hash: ih,
                name: format!("Arrival.2016.1080p.WEB-DL-GRP.{idx}"),
                backend: TransferBackendKind::Qbittorrent,
                state: TransferState::Downloading,
                is_private: true,
                tracker_domain: Some("passthepopcorn.me".into()),
                tracker_status: Some("working".into()),
                category: req.category,
                tags: req.tags,
                save_path: self.save_root.clone(),
                total_bytes: 2_000_000_000,
                downloaded_bytes: 0,
                uploaded_bytes: 0,
                download_rate_bps: 0,
                upload_rate_bps: 0,
                progress: 0.0,
                ratio: 0.0,
                seed_time_secs: 0,
                added_at: Utc::now(),
                completed_at: None,
                files: Vec::new(),
                last_activity_at: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                client_state: None,
                ..TransferInfo::default()
            };
            self.transfers.lock().unwrap().push(info.clone());
            Ok(info)
        }
        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    async fn spawn_movie_torznab(rss_xml: &'static str) -> String {
        let app = Router::new().route("/api", get(move || async move { rss_xml }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/api")
    }

    fn build_torznab_indexer(url: String) -> IndexerConfig {
        IndexerConfig {
            id: "ptp".into(),
            name: "PTP".into(),
            kind: IndexerKind::Torznab,
            url,
            api_key: Some(SecretString::new("ptp-test-key")),
            cookie: None,
            enabled: true,
            requests_per_minute: 60,
            burst: 10,
            priority: 1,
            categories: vec![2000],
            rss_interval_secs: None,
            max_queries_per_hour: None,
            interactive_reserve: None,
            hunt_enabled: true,
            proxy_url: None,
            ignore_env_proxy: None,
            egress_group: None,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn movie_rss_sync_dry_run_live_canary_availability_and_mutation_policy() {
        let dir = tempdir().unwrap();
        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP</title>
      <guid>m1</guid>
      <link>magnet:?xt=urn:btih:1111222233334444</link>
      <enclosure url="magnet:?xt=urn:btih:1111222233334444" length="4500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="imdb" value="2543164" />
      <torznab:attr name="tmdbid" value="329865" />
    </item>
    <item>
      <title>Future.Film.2028.1080p.WEB-DL-GRP</title>
      <guid>m2</guid>
      <link>magnet:?xt=urn:btih:5555666677778888</link>
      <enclosure url="magnet:?xt=urn:btih:5555666677778888" length="4500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#;
        let url = spawn_movie_torznab(rss_xml).await;

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers =
            IndexerHub::from_configs(&[build_torznab_indexer(url)], db.clone(), events.clone())
                .unwrap();
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let movie_root = dir.path().join("Library/movies");
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: true,
                movie_canary_item_ids: vec!["radarr:329865".into(), "radarr:999999".into()],
                movie_download_category: "movies".into(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        // Released available movie
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "hd-1080p".into(),
            root_path: movie_root.join("Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 329865,
                "imdb_id": "tt2543164",
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
                "runtime": 116,
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // Future unreleased movie (excluded until digital_release)
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:999999".into(),
            kind: MediaKind::Movie,
            title: "Future Film".into(),
            year: Some(2028),
            external_id: None,
            monitored: true,
            quality_profile: "hd-1080p".into(),
            root_path: movie_root.join("Future Film (2028)"),
            status: "unreleased".into(),
            metadata_json: json!({
                "tmdb_id": 999999,
                "minimum_availability": "released",
                "digital_release": (now + Duration::days(120)).to_rfc3339(),
                "runtime": 100,
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // 1. Default dry-run: simulates grab for Arrival, skips Future Film as not_yet_available
        let dry = mgr.run_movie_rss_sync_cycle(None).await.unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.would_grab.len(), 1);
        assert_eq!(dry.would_grab[0]["catalog_item_id"], "radarr:329865");
        assert!(dry.grabbed.is_empty());
        assert!(
            dry.skipped
                .iter()
                .any(|s| s["catalog_item_id"] == "radarr:999999"
                    && s["reason"] == "not_yet_available")
        );
        assert_eq!(backend.transfers.lock().unwrap().len(), 0);

        // 2. MutationPolicy locked with allow_movies_in_shadow = false must fail closed on live RSS sync
        mgr.set_mutation_policy(MutationPolicy {
            lock_runtime_mutations: true,
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: false,
        });
        let blocked = mgr.run_movie_rss_sync_cycle(Some(false)).await;
        assert!(matches!(blocked, Err(MonarrError::Policy(_))));

        // 3. Unlock and run live sync -> grabs Arrival into "movies" category
        mgr.set_mutation_policy(MutationPolicy::default());
        let live = mgr.run_movie_rss_sync_cycle(Some(false)).await.unwrap();
        assert!(!live.dry_run);
        assert_eq!(live.grabbed.len(), 1);
        assert_eq!(live.grabbed[0]["category"], "movies");
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);
        assert_eq!(
            backend.transfers.lock().unwrap()[0].category.as_deref(),
            Some("movies")
        );
    }

    #[tokio::test]
    async fn movie_irc_announce_auto_grabs_monitored_available_movie() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let movie_root = dir.path().join("Library/movies");
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                movie_download_category: "movies".into(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "hd-1080p".into(),
            root_path: movie_root.join("Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 329865,
                "imdb_id": "tt2543164",
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
                "runtime": 116,
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let binding = mgr
            .handle_irc_announce_movie(
                "racer:catalog",
                "ptp",
                "Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP",
                "magnet:?xt=urn:btih:aaaa2222bbbb3333",
                4_000_000_000,
                true,
                now,
            )
            .await
            .unwrap()
            .expect("IRC announce should grab monitored movie");
        assert_eq!(binding.catalog_item_id, "radarr:329865");
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);
        assert_eq!(
            backend.transfers.lock().unwrap()[0].category.as_deref(),
            Some("movies")
        );

        // Repeat within 15m deduplication window is skipped.
        let dup = mgr
            .handle_irc_announce_movie(
                "racer:catalog",
                "ptp",
                "Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP",
                "magnet:?xt=urn:btih:aaaa2222bbbb3333",
                4_000_000_000,
                true,
                now,
            )
            .await
            .unwrap();
        assert!(dup.is_none());
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unbound_movie_completion_imports_hardlink_and_upgrade_marks_locked_old_file_superseded(
    ) {
        let dir = tempdir().unwrap();
        let dl_v1 = dir.path().join("Downloads/Arrival.720p");
        let dl_v2 = dir.path().join("Downloads/Arrival.2160p");
        std::fs::create_dir_all(&dl_v1).unwrap();
        std::fs::create_dir_all(&dl_v2).unwrap();
        let src_v1 = dl_v1.join("Arrival.2016.720p.WEB-DL-OLD.mkv");
        let src_v2 = dl_v2.join("Arrival.2016.2160p.UHD.BluRay.REMUX-NEW.mkv");
        std::fs::write(&src_v1, b"v1-720p-movie-payload").unwrap();
        std::fs::write(&src_v2, b"v2-2160p-remux-payload").unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(vec![TransferInfo {
                id: "ext-mv-1".into(),
                info_hash: "cafe000011112222".into(),
                name: "Arrival.2016.720p.WEB-DL-OLD".into(),
                backend: TransferBackendKind::Qbittorrent,
                state: TransferState::Seeding,
                is_private: true,
                tracker_domain: Some("passthepopcorn.me".into()),
                tracker_status: Some("working".into()),
                category: Some("movies".into()),
                tags: Vec::new(),
                save_path: dl_v1.clone(),
                total_bytes: 21,
                downloaded_bytes: 21,
                uploaded_bytes: 0,
                download_rate_bps: 0,
                upload_rate_bps: 0,
                progress: 1.0,
                ratio: 1.0,
                seed_time_secs: 60,
                added_at: Utc::now(),
                completed_at: Some(Utc::now()),
                files: Vec::new(),
                last_activity_at: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                client_state: None,
                ..TransferInfo::default()
            }]),
            save_root: dl_v1.clone(),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let movie_root = dir.path().join("Library/movies");
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                movie_download_category: "movies".into(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "uhd-remux".into(),
            root_path: movie_root.join("Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({ "tmdb_id": 329865, "imdb_id": "tt2543164" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // Unbound completion binds via `movie_download_category = "movies"` and imports v1 hardlink.
        let imported1 = mgr
            .process_completed_transfer("cafe000011112222", &dl_v1)
            .await
            .unwrap();
        assert_eq!(imported1.len(), 1);
        assert!(imported1[0].hardlinked);
        assert!(imported1[0].dest_path.exists());

        // Import upgraded v2 while v1 has nlink > 1 + HnR lock -> v1 disk file preserved,
        // v1 DB row marked superseded = 1, and list_media_files returns only v2.
        let imported2 = mgr
            .import_file_with_nodes_and_safety(
                "radarr:329865",
                &src_v2,
                "Arrival.2016.2160p.UHD.BluRay.REMUX-NEW",
                Some("dead333344445555".into()),
                &[],
            )
            .await
            .unwrap();
        assert!(
            imported1[0].dest_path.exists(),
            "hardlinked v1 must not be unlinked"
        );
        assert!(imported2.dest_path.exists());

        let active = db
            .list_media_files(Some("radarr:329865".into()))
            .await
            .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, imported2.media_file_id);

        let all = db
            .list_media_files_including_superseded(Some("radarr:329865".into()))
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
    }

    #[tokio::test]
    async fn quality_definitions_override_applied_to_resolved_profile() {
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        mgr.arr_compat_quality_definition_upsert(
            MediaKind::Movie,
            json!({
                "id": 3,
                "quality": { "id": 3, "name": "WEBDL-1080p" },
                "title": "WEBDL-1080p",
                "minSize": 12.5,
                "maxSize": 88.0,
                "preferredSize": 70.0
            }),
        )
        .await
        .unwrap();

        let qp = mgr
            .resolve_arr_quality_profile(MediaKind::Movie, "hd-1080p")
            .await;
        let (min_sz, max_sz, pref_sz) = qp.size_bounds_for(ArrQuality::Webdl1080p);
        assert_eq!(min_sz, Some(12.5));
        assert_eq!(max_sz, Some(88.0));
        assert_eq!(pref_sz, Some(70.0));
    }

    #[tokio::test]
    async fn manual_import_preview_and_execute_imports_movie() {
        let dir = tempdir().unwrap();
        let inbox = dir.path().join("Inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let mkv = inbox.join("Arrival.2016.1080p.WEB-DL-GRP.mkv");
        std::fs::write(&mkv, b"manual-import-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let movie_root = dir.path().join("Library/movies");
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "hd-1080p".into(),
            root_path: movie_root.join("Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({ "tmdb_id": 329865, "imdb_id": "tt2543164" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let preview = mgr
            .manual_import_preview(&inbox, Some(MediaKind::Movie))
            .await
            .unwrap();
        let arr = preview.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["catalogItemId"], "radarr:329865");
        assert!(arr[0]["rejections"].as_array().unwrap().is_empty());

        let exec = mgr
            .manual_import_execute(vec![ManualImportExecuteItem {
                path: mkv.to_string_lossy().to_string(),
                catalog_item_id: "radarr:329865".into(),
                node_ids: Vec::new(),
                release_title: Some("Arrival.2016.1080p.WEB-DL-GRP".into()),
                info_hash: None,
            }])
            .await
            .unwrap();
        assert_eq!(exec["imported"].as_array().unwrap().len(), 1);
        assert!(exec["failed"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn radarr_compat_movie_crud_collections_exclusions_commands_and_release_push() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let movie_root = dir.path().join("Library/movies");
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                movie_download_category: "movies".into(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        // Add movie via Radarr compat
        let added = mgr
            .radarr_compat_movie_add(json!({
                "title": "Arrival",
                "year": 2016,
                "tmdbId": 329865,
                "imdbId": "tt2543164",
                "monitored": true,
                "minimumAvailability": "released",
                "digitalRelease": (now - Duration::days(30)).to_rfc3339(),
                "runtime": 116,
            }))
            .await
            .unwrap();
        let cid = added["id"].as_u64().unwrap();
        assert_eq!(cid, 329865);
        assert_eq!(
            mgr.radarr_compat_movie_get(cid).await.unwrap()["title"],
            "Arrival"
        );

        // Release push evaluates & grabs
        let push = mgr
            .radarr_compat_release_push(json!({
                "title": "Arrival.2016.1080p.WEB-DL-GRP",
                "downloadUrl": "magnet:?xt=urn:btih:bbbb111122223333",
                "imdbId": "tt2543164",
                "tmdbId": 329865,
                "size": 4_000_000_000_u64,
                "seeders": 12,
                "protocol": "torrent"
            }))
            .await
            .unwrap();
        assert_eq!(push[0]["approved"], true);
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);

        // DB-backed command lifecycle
        let cmd = mgr
            .arr_compat_command_execute("radarr", json!({ "name": "RssSync" }))
            .await
            .unwrap();
        let cmd_id = cmd["id"].as_u64().unwrap();
        assert_eq!(cmd["status"], "completed");
        assert_eq!(
            mgr.arr_compat_command_get("radarr", cmd_id).await.unwrap()["name"],
            "RssSync"
        );
        assert_eq!(
            mgr.arr_compat_commands_list("radarr")
                .await
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // Collection update + exclusion add/enforcement on re-add
        db.upsert_movie_collection(&monarr_db::MovieCollectionRow {
            id: "radarr-main:col:422837".into(),
            tmdb_id: 422837,
            title: "Dune Collection".into(),
            monitored: false,
            quality_profile: "default".into(),
            root_path: movie_root.to_string_lossy().to_string(),
            overview: None,
            updated_at: now,
        })
        .await
        .unwrap();
        let col_upd = mgr
            .radarr_compat_collection_update(422837, json!({ "monitored": true }))
            .await
            .unwrap();
        assert_eq!(col_upd["monitored"], true);

        let del = mgr
            .radarr_compat_movie_delete(cid, false, true)
            .await
            .unwrap();
        assert_eq!(del["deleted"], true);
        assert_eq!(del["exclusion_added"], true);

        let readd_err = mgr
            .radarr_compat_movie_add(json!({ "title": "Arrival", "tmdbId": 329865 }))
            .await
            .unwrap_err();
        assert!(matches!(readd_err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn movie_update_and_domain_tags_crud_work() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("Library/movies"),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        db.upsert_quality_profile(&monarr_db::QualityProfileRow {
            id: "radarr:4".into(),
            name: "Ultra-HD".into(),
            kind: MediaKind::Movie,
            source_app: Some("radarr".into()),
            profile_json: json!({ "id": 4, "name": "Ultra-HD" }),
            updated_at: now,
        })
        .await
        .unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:100".into(),
            kind: MediaKind::Movie,
            title: "Blade Runner".into(),
            year: Some(1982),
            external_id: Some("tmdb:78".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("Library/movies/Blade Runner (1982)"),
            status: "wanted".into(),
            metadata_json: json!({ "tmdb_id": 78 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:200".into(),
            kind: MediaKind::Tv,
            title: "Some Show".into(),
            year: Some(2020),
            external_id: Some("tvdb:200".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("Library/tv/Some Show"),
            status: "wanted".into(),
            metadata_json: json!({ "tvdb_id": 200 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // movie_update updates monitored + quality_profile_id
        let updated = mgr
            .movie_update("radarr:100", Some(false), Some(4))
            .await
            .unwrap();
        assert_eq!(updated["item"]["monitored"], false);
        assert_eq!(updated["item"]["status"], "unmonitored");
        assert_eq!(updated["item"]["quality_profile"], "Ultra-HD");

        // movie_update returns 404 NotFound for missing or non-movie items
        assert!(matches!(
            mgr.movie_update("radarr:missing", Some(true), None).await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            mgr.movie_update("sonarr:200", Some(true), None).await,
            Err(MonarrError::NotFound(_))
        ));

        // Domain-aware tags CRUD
        let rad_tag = mgr.arr_compat_tag_create("radarr", "hdr").await.unwrap();
        let rad_id = rad_tag["id"].as_u64().unwrap();
        let son_tag = mgr.arr_compat_tag_create("sonarr", "anime").await.unwrap();
        let son_id = son_tag["id"].as_u64().unwrap();

        let rad_tags = mgr.arr_compat_tags("radarr").await.unwrap();
        assert_eq!(rad_tags.as_array().unwrap().len(), 1);
        assert_eq!(rad_tags[0]["label"], "hdr");

        let son_tags = mgr.arr_compat_tags("sonarr").await.unwrap();
        assert_eq!(son_tags.as_array().unwrap().len(), 1);
        assert_eq!(son_tags[0]["label"], "anime");

        // Rename preserves ID and isolates domain
        let renamed = mgr
            .arr_compat_tag_update("radarr", rad_id, "dolby-vision")
            .await
            .unwrap();
        assert_eq!(renamed["id"], rad_id);
        assert_eq!(renamed["label"], "dolby-vision");

        // Updating/deleting wrong domain or missing ID returns 404
        assert!(matches!(
            mgr.arr_compat_tag_update("sonarr", 9999, "x").await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            mgr.arr_compat_tag_delete("radarr", 9999).await,
            Err(MonarrError::NotFound(_))
        ));

        let del = mgr.arr_compat_tag_delete("radarr", rad_id).await.unwrap();
        assert_eq!(del["deleted"], true);
        assert!(mgr
            .arr_compat_tags("radarr")
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(
            mgr.arr_compat_tags("sonarr").await.unwrap()[0]["id"],
            son_id
        );
    }

    #[tokio::test]
    async fn compat_history_pagination_quality_queue_and_path_containment_work() {
        let dir = tempdir().unwrap();
        let mv_root = dir.path().join("movies");
        std::fs::create_dir_all(&mv_root).unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        // Path traversal / outside-root add must fail closed.
        let bad_root = mgr
            .radarr_compat_movie_add(json!({
                "title": "Escape",
                "tmdbId": 1001,
                "rootFolderPath": "/etc"
            }))
            .await;
        assert!(matches!(bad_root, Err(MonarrError::Policy(_))));

        let bad_trav = mgr
            .radarr_compat_movie_add(json!({
                "title": "Escape2",
                "tmdbId": 1002,
                "rootFolderPath": mv_root.to_string_lossy(),
                "path": format!("{}/../outside", mv_root.display())
            }))
            .await;
        assert!(matches!(bad_trav, Err(MonarrError::Policy(_))));

        // Valid add succeeds.
        let added = mgr
            .radarr_compat_movie_add(json!({
                "title": "Dune",
                "year": 2021,
                "tmdbId": 438631,
                "rootFolderPath": mv_root.to_string_lossy()
            }))
            .await
            .unwrap();
        assert_eq!(added["title"], "Dune");

        // Standard periodic commands succeed cleanly; unsupported command returns explicit error.
        let rmd = mgr
            .arr_compat_command_execute("radarr", json!({ "name": "RefreshMonitoredDownloads" }))
            .await
            .unwrap();
        assert_eq!(rmd["status"], "completed");
        let health = mgr
            .arr_compat_command_execute("radarr", json!({ "name": "CheckHealth" }))
            .await
            .unwrap();
        assert_eq!(health["status"], "completed");
        for cmd in [
            "MessagingCleanup",
            "Housekeeping",
            "Backup",
            "CleanUpRecycleBin",
            "ApplicationUpdateCheck",
            "RenameMovie",
        ] {
            let res = mgr
                .radarr_compat_execute_command(&json!({ "name": cmd }))
                .await
                .unwrap();
            assert!(res.is_object());
        }
        let cmd_err = mgr
            .arr_compat_command_execute("radarr", json!({ "name": "BogusCommand" }))
            .await;
        assert!(matches!(cmd_err, Err(MonarrError::Parse(_))));

        // Paged history returns real totalRecords, (page-1)*pageSize slicing, and parsed quality.
        let now = Utc::now();
        for idx in 0..3 {
            db.insert_grab_history(&monarr_core::GrabHistoryRecord {
                id: format!("g-{idx}"),
                indexer_id: "btn".into(),
                catalog_item_id: "radarr:438631".into(),
                node_id: None,
                info_hash: Some(format!("hash{idx}")),
                release_title: format!("Dune.2021.2160p.WEB-DL.DDP5.1-GRP{idx}"),
                score: 100,
                outcome: "grabbed".into(),
                reason: Some("ok".into()),
                created_at: now - Duration::seconds(idx as i64 * 10),
            })
            .await
            .unwrap();
        }
        let page2 = mgr.radarr_compat_history_paged(2, 2).await.unwrap();
        assert_eq!(page2["page"], 2);
        assert_eq!(page2["pageSize"], 2);
        assert_eq!(page2["totalRecords"], 3);
        let recs = page2["records"].as_array().unwrap();
        assert_eq!(recs.len(), 1);
        assert_ne!(recs[0]["quality"]["quality"]["name"], "Unknown");
        assert_eq!(recs[0]["quality"]["quality"]["name"], "WEBDL-2160p");
    }

    #[tokio::test]
    async fn movie_update_patch_string_profile_tags_availability_and_file_delete_status_recompute()
    {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mv_root = dir.path().join("movies");
        let alt_root = dir.path().join("movies_4k");
        tokio::fs::create_dir_all(&mv_root).await.unwrap();
        tokio::fs::create_dir_all(&alt_root).await.unwrap();

        let mgr = MediaManager::with_discovery(
            MediaConfig {
                movie_root: mv_root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                ..Default::default()
            },
            ImportMode::Copy,
            vec![mv_root.clone(), alt_root.clone()],
            Vec::new(),
            db.clone(),
            storage,
            indexers,
            router,
            events.clone(),
        );

        let now = Utc::now();
        db.upsert_quality_profile(&QualityProfileRow {
            id: "radarr:4".into(),
            name: "Ultra-HD".into(),
            kind: MediaKind::Movie,
            source_app: Some("radarr".into()),
            profile_json: json!({
                "id": 4,
                "name": "Ultra-HD",
                "upgradeAllowed": true,
                "cutoff": 19,
                "items": [{ "allowed": true, "quality": { "id": 19, "name": "WEBDL-2160p" } }],
                "formatItems": [],
                "minFormatScore": 0,
                "cutoffFormatScore": 0
            }),
            updated_at: now,
        })
        .await
        .unwrap();

        let added = mgr
            .radarr_compat_movie_add(json!({
                "title": "Interstellar",
                "year": 2014,
                "tmdbId": 157336,
                "imdbId": "tt0816692",
                "rootFolderPath": mv_root.to_string_lossy(),
                "minimumAvailability": "inCinemas",
                "availabilityDelayDays": -7,
                "allowHardcodedSubs": true,
                "inCinemas": (now + Duration::days(3)).to_rfc3339(),
                "tags": ["ptp"]
            }))
            .await
            .unwrap();
        assert_eq!(added["minimumAvailability"], "inCinemas");
        assert_eq!(added["availabilityDelayDays"], -7);
        assert_eq!(added["allowHardcodedSubs"], true);
        assert_eq!(added["isAvailable"], true);

        let item_id = format!("radarr:{}", added["tmdbId"].as_u64().unwrap());
        let src_file = dir.path().join("Interstellar.2014.1080p.WEB-DL.mkv");
        tokio::fs::write(&src_file, b"video-bytes").await.unwrap();
        let imported = mgr
            .import_movie_file_canonical(
                &item_id,
                &src_file,
                "Interstellar.2014.1080p.WEB-DL-GRP",
                None,
                None,
            )
            .await
            .unwrap();
        assert!(imported.dest_path.exists());
        assert_eq!(
            db.get_catalog_item(&item_id).await.unwrap().unwrap().status,
            "available"
        );

        let patch_res = mgr
            .movie_update_patch(
                &item_id,
                MovieUpdatePatch {
                    quality_profile_id: Some(json!("radarr:4")),
                    minimum_availability: Some("preDB".to_string()),
                    availability_delay_days: Some(-14),
                    root_path: Some(alt_root.to_string_lossy().to_string()),
                    move_files: true,
                    tags: Some(vec!["4k-upgrade".to_string()]),
                    allow_hardcoded_subs: Some(false),
                    whitelisted_hardcoded_subs: Some(vec!["KOR".to_string(), "kor".to_string()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(patch_res["item"]["quality_profile"], "Ultra-HD");
        assert_eq!(
            patch_res["item"]["metadata_json"]["minimumAvailability"],
            "preDB"
        );
        let moved_files = db.list_media_files(Some(item_id.clone())).await.unwrap();
        assert_eq!(moved_files.len(), 1);
        assert!(moved_files[0].path.starts_with(&alt_root));
        assert!(moved_files[0].path.exists());

        // Lookup hydrates library movie cleanly
        let lookup = mgr
            .radarr_compat_lookup("", Some(157336), None)
            .await
            .unwrap();
        let lookup_arr = lookup.as_array().unwrap();
        assert_eq!(lookup_arr.len(), 1);
        assert_eq!(lookup_arr[0]["inLibrary"], true);
        assert_eq!(lookup_arr[0]["hasFile"], true);
        assert_eq!(lookup_arr[0]["minimumAvailability"], "preDB");

        // Deleting movie file flips status back from "available" (no longer "on_disk")
        let del_res = mgr
            .movie_file_delete_strict(&moved_files[0].id, false)
            .await
            .unwrap();
        assert_eq!(del_res["deleted"], true);
        let after_del = db.get_catalog_item(&item_id).await.unwrap().unwrap();
        assert_ne!(after_del.status, "available");
        assert_ne!(after_del.status, "on_disk");

        // Switch availability back to released with past digital_release -> status becomes "wanted"
        let patch2 = mgr
            .movie_update_patch(
                &item_id,
                MovieUpdatePatch {
                    minimum_availability: Some("released".to_string()),
                    digital_release: Some((now - Duration::days(30)).to_rfc3339()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(patch2["item"]["status"], "wanted");
    }

    #[tokio::test]
    async fn collection_cache_auto_add_respects_exclusions_and_budget() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mv_root = dir.path().join("movies");
        tokio::fs::create_dir_all(&mv_root).await.unwrap();

        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        db.upsert_movie_collection(&MovieCollectionRow {
            id: "radarr:col:777".into(),
            tmdb_id: 777,
            title: "Mega Saga Collection".into(),
            monitored: false,
            quality_profile: "HD-1080p".into(),
            root_path: mv_root.to_string_lossy().to_string(),
            overview: Some("Test collection".into()),
            updated_at: now,
        })
        .await
        .unwrap();

        // Populate warm cache with 28 parts; exclude 2 -> remaining 26 hit the 25-add budget.
        let mut parts = Vec::new();
        for idx in 1..=28_u64 {
            parts.push(CollectionPartCache {
                tmdb_id: 9000 + idx,
                title: format!("Saga Part {idx}"),
                release_date: Some("2020-05-01".to_string()),
                poster_path: None,
                overview: None,
            });
        }
        let cache = CollectionCacheEntry {
            tmdb_id: 777,
            title: "Mega Saga Collection".into(),
            overview: Some("Cached overview".into()),
            poster_path: None,
            backdrop_path: None,
            parts,
            fetched_at: now,
        };
        db.set_kv("radarr:collection_cache:777", &json!(cache))
            .await
            .unwrap();

        db.upsert_import_exclusion(&ImportExclusionRow {
            id: "excl-1".into(),
            kind: MediaKind::Movie,
            external_id: "9001".into(),
            title: "Saga Part 1".into(),
            year: Some(2020),
            created_at: now,
        })
        .await
        .unwrap();
        db.upsert_import_exclusion(&ImportExclusionRow {
            id: "excl-2".into(),
            kind: MediaKind::Movie,
            external_id: "tmdb:9002".into(),
            title: "Saga Part 2".into(),
            year: Some(2020),
            created_at: now,
        })
        .await
        .unwrap();

        let upd = mgr
            .update_movie_collection_full(
                "radarr:col:777",
                MovieCollectionPatch {
                    monitored: Some(true),
                    minimum_availability: Some("released".into()),
                    search_on_add: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(upd["monitored"], true);
        assert_eq!(upd["minimum_availability"], "released");
        assert_eq!(upd["sync_report"]["excluded_skipped"], 2);
        assert_eq!(upd["sync_report"]["added"], 25);

        let report = mgr.sync_movie_collections(None, false).await.unwrap();
        assert_eq!(report.synced, 1);
        assert_eq!(report.already_in_library, 25, "report={report:?}");
        assert_eq!(report.added, 1, "report={report:?}");

        let detail = mgr
            .get_movie_collection_detail("radarr:col:777")
            .await
            .unwrap();
        assert_eq!(detail["parts"].as_array().unwrap().len(), 28);
    }

    #[tokio::test]
    async fn canonical_movie_import_persists_score_cf_mediainfo_tokens_and_renames_sidecars() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mv_root = dir.path().join("movies");
        let dl_root = dir.path().join("downloads");
        tokio::fs::create_dir_all(&mv_root).await.unwrap();
        tokio::fs::create_dir_all(&dl_root).await.unwrap();

        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        // Configure Custom Format with include_when_renaming=true & score +150
        mgr.radarr_compat_custom_format_upsert(
            &json!({
                "name": "x265-HDR",
                "includeCustomFormatWhenRenaming": true,
                "specifications": [{
                    "name": "x265",
                    "implementation": "ReleaseTitleSpecification",
                    "negate": false,
                    "required": true,
                    "fields": [{ "name": "value", "value": "x265" }]
                }]
            }),
            Some(50),
        )
        .await
        .unwrap();

        db.upsert_quality_profile(&QualityProfileRow {
            id: "radarr:9".into(),
            name: "CF-Test".into(),
            kind: MediaKind::Movie,
            source_app: Some("radarr".into()),
            profile_json: json!({
                "id": 9,
                "name": "CF-Test",
                "upgradeAllowed": true,
                "cutoff": 3,
                "items": [{ "allowed": true, "quality": { "id": 3, "name": "WEBDL-1080p" } }],
                "formatItems": [{ "format": 50, "name": "x265-HDR", "score": 150 }],
                "minFormatScore": 0,
                "cutoffFormatScore": 150
            }),
            updated_at: now,
        })
        .await
        .unwrap();

        let naming = monarr_scoring::RadarrNamingConfig {
            rename_movies: true,
            standard_movie_format: "{Movie Title} ({Release Year}) {Edition Tags} {[Custom Formats]} {[MediaInfo VideoCodec]}-{Release Group}".into(),
            movie_folder_format: "{Movie Title} ({Release Year})".into(),
            ..Default::default()
        };
        db.upsert_naming_config(MediaKind::Movie, &serde_json::to_value(&naming).unwrap())
            .await
            .unwrap();

        let item = CatalogItem {
            id: "radarr:438631".into(),
            kind: MediaKind::Movie,
            title: "Dune".into(),
            year: Some(2021),
            external_id: Some("tt1160419".into()),
            monitored: true,
            quality_profile: "CF-Test".into(),
            root_path: mv_root.join("Dune (2021)"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 438631,
                "imdb_id": "tt1160419",
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
            }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();

        let rel_title = "Dune.2021.Extended.1080p.WEB-DL.x265.HDR10.DDP5.1.Atmos-NTb";
        let src_mkv = dl_root.join(format!("{rel_title}.mkv"));
        tokio::fs::write(&src_mkv, b"fake-mkv-payload")
            .await
            .unwrap();

        let res = mgr
            .import_movie_file_canonical(&item.id, &src_mkv, rel_title, None, None)
            .await
            .unwrap();
        let dest_str = res.dest_path.to_string_lossy().to_string();
        assert!(dest_str.contains("Extended"), "dest={dest_str}");
        assert!(dest_str.contains("[x265-HDR]"), "dest={dest_str}");
        assert!(dest_str.contains("-NTb"), "dest={dest_str}");
        assert!(
            res.score >= 150,
            "expected canonical score >= 150, got {}",
            res.score
        );

        let det = db
            .get_media_file_details(&res.media_file_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(det.edition.as_deref(), Some("Extended"));
        assert_eq!(det.release_group.as_deref(), Some("NTb"));
        assert_eq!(det.scene_name.as_deref(), Some(rel_title));
        assert!(det.custom_formats_json.to_string().contains("x265-HDR"));

        let mi_stored: Option<String> = db
            .with_conn({
                let mfid = res.media_file_id.clone();
                move |conn| {
                    conn.query_row(
                        "SELECT mediainfo_json FROM media_file_details WHERE media_file_id = ?1",
                        params![mfid],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                }
            })
            .await
            .unwrap();
        assert!(mi_stored.as_deref().unwrap_or("").contains("hevc"));

        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            ev,
            MonarrEvent::FileImported {
                custom_format_score: Some(s),
                release_group: Some(_),
                ..
            } if s >= 150
        ));

        // Add sidecar subtitle & rename via updated format
        let sidecar = res.dest_path.with_extension("en.srt");
        tokio::fs::write(&sidecar, b"1\n00:00:01,000 --> 00:00:02,000\nHi\n")
            .await
            .unwrap();
        let mut naming2 = naming;
        naming2.standard_movie_format = "{Movie Title} ({Release Year}) - {Release Group}".into();
        db.upsert_naming_config(MediaKind::Movie, &serde_json::to_value(&naming2).unwrap())
            .await
            .unwrap();

        let rename_res = mgr
            .rename_movie_files_with_sidecars(&item.id, false)
            .await
            .unwrap();
        assert_eq!(rename_res["renamed"], 1);
        assert_eq!(rename_res["sidecarsRenamed"], 1);
        assert!(!sidecar.exists());
        let expected_sidecar = PathBuf::from(rename_res["items"][0]["newPath"].as_str().unwrap())
            .with_extension("en.srt");
        assert!(expected_sidecar.exists());
    }

    #[tokio::test]
    async fn downloaded_movies_scan_executes_import_and_rejects_traversal() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mv_root = dir.path().join("movies");
        let dl_root = dir.path().join("downloads");
        tokio::fs::create_dir_all(&mv_root).await.unwrap();
        tokio::fs::create_dir_all(&dl_root).await.unwrap();

        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        // Traversal and system path rejection
        assert!(matches!(
            mgr.radarr_compat_execute_command(&json!({
                "name": "DownloadedMoviesScan",
                "path": "/etc"
            }))
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            mgr.radarr_compat_execute_command(&json!({
                "name": "DownloadedMoviesScan",
                "path": format!("{}/../etc", dl_root.display())
            }))
            .await,
            Err(MonarrError::Policy(_))
        ));

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:603".into(),
            kind: MediaKind::Movie,
            title: "The Matrix".into(),
            year: Some(1999),
            external_id: Some("tt0133093".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: mv_root.join("The Matrix (1999)"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 603,
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let dl_file = dl_root.join("The.Matrix.1999.1080p.BluRay.x264-GROUP.mkv");
        tokio::fs::write(&dl_file, b"matrix-stream").await.unwrap();

        let scan_res = mgr
            .radarr_compat_execute_command(&json!({
                "name": "DownloadedMoviesScan",
                "path": dl_root.to_string_lossy()
            }))
            .await
            .unwrap();
        assert_eq!(scan_res["execute"]["imported"].as_array().unwrap().len(), 1);
        assert_eq!(
            db.list_media_files(Some("radarr:603".into()))
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn release_push_blocklist_and_transfer_failed_retry_budget() {
        let dir = tempdir().unwrap();
        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Arrival.2016.1080p.BluRay.DDP5.1.H.264-ALT2</title>
      <guid>m-alt2</guid>
      <link>magnet:?xt=urn:btih:8888000011112222</link>
      <enclosure url="magnet:?xt=urn:btih:8888000011112222" length="5500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="30" />
      <torznab:attr name="tmdbid" value="329865" />
    </item>
    <item>
      <title>Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-ALT</title>
      <guid>m-alt</guid>
      <link>magnet:?xt=urn:btih:9999000011112222</link>
      <enclosure url="magnet:?xt=urn:btih:9999000011112222" length="4500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="tmdbid" value="329865" />
    </item>
  </channel>
</rss>"#;
        let url = spawn_movie_torznab(rss_xml).await;
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let mut idx_cfg = build_torznab_indexer(url);
        idx_cfg.ignore_env_proxy = Some(true);
        let indexers = IndexerHub::from_configs(&[idx_cfg], db.clone(), events.clone()).unwrap();
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mv_root = dir.path().join("movies");
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                movie_download_category: "movies".into(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: mv_root.join("Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 329865,
                "imdb_id": "tt2543164",
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        db.insert_blocklist_entry(&BlocklistEntryRow {
            id: "bl-1".into(),
            catalog_item_id: Some("radarr:329865".into()),
            node_ids: Vec::new(),
            source_title: "Arrival.2016.1080p.WEB-DL-BAD".into(),
            info_hash: Some("deadbeefcafebabe".into()),
            protocol: "torrent".into(),
            indexer: Some("ptp".into()),
            quality_json: json!({}),
            languages_json: json!([]),
            message: Some("corrupt".into()),
            created_at: now,
        })
        .await
        .unwrap();

        // Release push rejects blocklisted infoHash
        let push_rej = mgr
            .radarr_compat_release_push(json!({
                "title": "Arrival.2016.1080p.WEB-DL-BAD",
                "downloadUrl": "magnet:?xt=urn:btih:deadbeefcafebabe",
                "infoHash": "deadbeefcafebabe",
                "tmdbId": 329865,
                "size": 4_000_000_000_u64,
                "seeders": 12
            }))
            .await
            .unwrap();
        assert_eq!(push_rej[0]["approved"], false);

        // TransferFailed inserts blocklist (once) and honors 2 retries / 24h cap
        let fail_ev = |hash: &str, already_bl: bool| MonarrEvent::TransferFailed {
            info_hash: hash.into(),
            catalog_item_id: Some("radarr:329865".into()),
            node_ids: Vec::new(),
            kind: Some(MediaKind::Movie),
            release_title: format!("Arrival.2016.1080p.WEB-DL-{hash}"),
            category: Some("movies".into()),
            verdict: "corrupt".into(),
            reason: "crc_error".into(),
            should_blocklist: true,
            already_blocklisted: already_bl,
            auto_retry: true,
            at: now,
        };

        let out1 = mgr
            .handle_movie_transfer_failed(&fail_ev("hashfail1", false))
            .await
            .unwrap();
        assert!(out1.blocklisted_inserted);
        assert!(out1.retry_triggered);
        assert_eq!(out1.retries_in_window, 1);

        // Second failure references the active transfer grabbed by retry 1 so it gets blocklisted
        // instead of blocking retry 2 as "already in queue".
        let grabbed_hash = db
            .list_transfer_bindings_for_item("radarr:329865")
            .await
            .unwrap()
            .into_iter()
            .find(|b| !b.blocklisted)
            .expect("retry 1 should create an active transfer binding")
            .info_hash;
        let out2 = mgr
            .handle_movie_transfer_failed(&fail_ev(&grabbed_hash, true))
            .await
            .unwrap();
        assert!(!out2.blocklisted_inserted);
        assert!(out2.retry_triggered);
        assert_eq!(out2.retries_in_window, 2);

        // Third failure within 24h is throttled by retry budget
        let out3 = mgr
            .handle_movie_transfer_failed(&fail_ev("hashfail3", true))
            .await
            .unwrap();
        assert!(!out3.retry_triggered);
        assert_eq!(
            out3.retry_skipped_reason.as_deref(),
            Some("retry_budget_exhausted")
        );
        // Only bl-1 + hashfail1 in blocklist
        assert_eq!(
            db.list_blocklist_entries(Some("radarr:329865"))
                .await
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn import_list_sync_and_4k_provision_preserve_existing_1080p_file() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mv_root = dir.path().join("movies");
        tokio::fs::create_dir_all(&mv_root).await.unwrap();

        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        // Existing 1080p movie with file on disk
        let existing_file = mv_root.join("Blade Runner 2049 (2017)/Blade Runner 2049.mkv");
        tokio::fs::create_dir_all(existing_file.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&existing_file, b"1080p-bytes")
            .await
            .unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:335984".into(),
            kind: MediaKind::Movie,
            title: "Blade Runner 2049".into(),
            year: Some(2017),
            external_id: Some("tt1856101".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: mv_root.join("Blade Runner 2049 (2017)"),
            status: "available".into(),
            metadata_json: json!({
                "tmdb_id": 335984,
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-1080".into(),
            catalog_item_id: "radarr:335984".into(),
            path: existing_file.clone(),
            size_bytes: 11,
            dev: 1,
            ino: 1,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        // Provision 4K upgrade on existing 1080p movie -> preserves existing 1080p file!
        let upg = mgr
            .provision_requested_movie(ProvisionMovieRequest {
                tmdb_id: 335984,
                title: "Blade Runner 2049".into(),
                year: Some(2017),
                imdb_id: Some("tt1856101".into()),
                quality_profile: Some("Ultra-HD".into()),
                root_path: None,
                is_4k: true,
                bypass_exclusion: false,
                search_now: false,
                minimum_availability: None,
            })
            .await
            .unwrap();
        assert!(!upg.created);
        assert!(upg.upgraded_profile);
        assert!(existing_file.exists());
        assert_eq!(
            db.list_media_files(Some("radarr:335984".into()))
                .await
                .unwrap()
                .len(),
            1
        );

        // Import list honors exclusions and adds non-excluded movies
        db.upsert_import_exclusion(&ImportExclusionRow {
            id: "ex-list".into(),
            kind: MediaKind::Movie,
            external_id: "555001".into(),
            title: "Excluded Pick".into(),
            year: Some(2022),
            created_at: now,
        })
        .await
        .unwrap();
        mgr.radarr_compat_import_list_upsert(
            &json!({
                "name": "Curated Top",
                "implementation": "TMDbListImport",
                "enabled": true,
                "enableAuto": true,
                "searchOnAdd": false,
                "qualityProfile": "HD-1080p",
                "rootFolderPath": mv_root.to_string_lossy(),
                "config": {
                    "items": [
                        { "tmdbId": 555001, "title": "Excluded Pick", "year": 2022 },
                        { "tmdbId": 555002, "title": "Approved Pick", "year": 2023 }
                    ]
                }
            }),
            Some(1),
        )
        .await
        .unwrap();
        let sync = mgr.sync_movie_import_lists(None).await.unwrap();
        assert_eq!(sync["runs"][0]["excluded"], 1);
        assert_eq!(sync["runs"][0]["added"], 1);
        assert!(db
            .get_catalog_item("radarr:555001")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_catalog_item("radarr:555002")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn movie_import_list_blocks_localhost_ipv6_decimal_and_oversized_json() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let mv_root = dir.path().join("movies");
        std::fs::create_dir_all(&mv_root).unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_v4 = Arc::clone(&hits);
        let app_v4 = Router::new().route(
            "/list.json",
            get(move || {
                let h = Arc::clone(&hits_v4);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!([{ "tmdb_id": 123, "title": "Trap Movie", "year": 2024 }]))
                }
            }),
        );
        let listener_v4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_v4 = listener_v4.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener_v4, app_v4).await;
        });

        let mut urls = vec![
            (
                "ssrf-localhost",
                format!("http://localhost:{port_v4}/list.json"),
            ),
            (
                "ssrf-decimal",
                format!("http://2130706433:{port_v4}/list.json"),
            ),
            (
                "ssrf-imds",
                "http://169.254.169.254/latest/meta-data/".to_string(),
            ),
        ];
        if let Ok(listener_v6) = TcpListener::bind("[::1]:0").await {
            let port_v6 = listener_v6.local_addr().unwrap().port();
            let hits_v6 = Arc::clone(&hits);
            let app_v6 = Router::new().route(
                "/list.json",
                get(move || {
                    let h = Arc::clone(&hits_v6);
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        axum::Json(json!([{ "tmdb_id": 124, "title": "Trap V6", "year": 2024 }]))
                    }
                }),
            );
            tokio::spawn(async move {
                let _ = axum::serve(listener_v6, app_v6).await;
            });
            urls.push(("ssrf-ipv6", format!("http://[::1]:{port_v6}/list.json")));
        }

        for (idx, (id, url)) in urls.iter().enumerate() {
            mgr.radarr_compat_import_list_upsert(
                &json!({
                    "name": format!("Blocked {id}"),
                    "implementation": "CustomListImport",
                    "enabled": true,
                    "enableAuto": false,
                    "searchOnAdd": false,
                    "qualityProfile": "HD-1080p",
                    "rootFolderPath": mv_root.to_string_lossy(),
                    "config": { "url": url }
                }),
                Some((idx + 10) as u64),
            )
            .await
            .unwrap();
        }

        let sync = mgr.sync_movie_import_lists(None).await.unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "movie import list must never contact localhost, IPv6 loopback, or decimal 127.0.0.1"
        );
        let runs = sync["runs"].as_array().unwrap();
        assert_eq!(runs.len(), urls.len());
        for run in runs {
            assert_eq!(run["fetched"], 0);
            assert!(
                run.get("error").and_then(Value::as_str).is_some(),
                "blocked movie import list run must surface error: {run}"
            );
        }

        // Oversized JSON (> MAX_IMPORT_LIST_BODY_BYTES) must be rejected via bounded streaming reader.
        let big_app = Router::new().route(
            "/oversized.json",
            get(|| async {
                let pad = "a".repeat(crate::tv_automation::MAX_IMPORT_LIST_BODY_BYTES + 4096);
                format!(r#"[{{"tmdb_id":1,"title":"{pad}"}}]"#)
            }),
        );
        let big_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let big_addr = big_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(big_listener, big_app).await;
        });

        let oversized_err = fetch_movie_import_list_json_with_policy(
            &format!("http://{big_addr}/oversized.json"),
            monarr_core::IpScopePolicy::AllowPrivateButBlockMetadata,
            crate::tv_automation::MAX_IMPORT_LIST_BODY_BYTES,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(oversized_err, MonarrError::Policy(_)),
            "expected oversized Policy error, got {oversized_err}"
        );
    }
}
