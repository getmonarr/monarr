#[cfg(feature = "movies")]
use crate::sonarr_radarr::InteractiveSearchRequest;
use crate::sonarr_radarr::{parse_quality_definition_v3, quality_def_row_to_scoring};
use crate::tv_automation::deterministic_compat_id;
#[cfg(feature = "movies")]
use crate::tv_automation::title_slug;
#[cfg(feature = "movies")]
use crate::{build_safety_verdict, extract_arr_artwork_urls, MediaImportResult};
use crate::{collect_importable_media_files, MediaManager};
#[cfg(feature = "movies")]
use chrono::Duration;
use chrono::{DateTime, Utc};
#[cfg(feature = "movies")]
use monarr_arr::domains::radarr::{
    normalize_whitelisted_subs, MinimumAvailability, RadarrDomain, RadarrMovieMeta,
};
#[cfg(feature = "tv")]
use monarr_arr::domains::sonarr::{SonarrDomain, SonarrSeriesMeta};
#[cfg(feature = "movies")]
use monarr_core::TransferBackend;
#[cfg(feature = "movies")]
use monarr_core::{
    classify_movie_availability_state, redact_embedded_urls, ExternalIdRef, ExternalIdScheme,
    IndexerSearchIntent, ReleaseCandidate, SearchQuery, TransferBindingState,
};
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, DiskSpaceInfo, MediaInfoSummary, MediaKind,
    MonarrError, MonarrEvent, Result, TransferBinding,
};
use monarr_db::rusqlite::params;
#[cfg(feature = "movies")]
use monarr_db::rusqlite::OptionalExtension;
use monarr_db::{
    ArrCommandRow, CustomFormatRow, Database, ImportExclusionRow, MediaFileDetailsRow,
    MediaFileEntry, QualityDefinitionRow,
};
#[cfg(feature = "movies")]
use monarr_db::{BlocklistEntryRow, MovieCollectionRow, QualityProfileRow};
use monarr_scoring::{
    canonical_title_matches, parse_episode_title, parse_movie_title, ArrQuality, ArrQualityProfile,
    CustomFormat, CustomFormatSpecKind, CustomFormatSpecification, Language, QualityDefinition,
    QualityModel, Revision,
};
#[cfg(feature = "movies")]
use monarr_scoring::{
    normalize_search_title, parse_release, CustomFormatHit, CustomFormatInput, DelayProfile,
    DownloadDecision, ExistingMediaSnapshot, IndexerFlags, ReleaseType, ScoreExplanation,
    UpgradableSpecification,
};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(feature = "movies")]
use std::time::Instant;
#[cfg(feature = "movies")]
use uuid::Uuid;

#[cfg(all(test, unix, feature = "tv", feature = "movies"))]
mod backup_tests;

pub(crate) const MAX_FILE_UPDATE_BATCH: usize = 200;

pub(crate) struct ImmutableFileExpectations<'a> {
    pub(crate) path: &'a str,
    pub(crate) relative_path: Option<&'a str>,
    pub(crate) original_file_path: Option<&'a str>,
    pub(crate) size: u64,
    pub(crate) series_id: Option<u64>,
    pub(crate) movie_id: Option<u64>,
    pub(crate) artist_id: Option<u64>,
    pub(crate) album_id: Option<u64>,
    pub(crate) season_number: Option<i32>,
    pub(crate) episode_ids: Option<&'a [u64]>,
    pub(crate) media_info: Option<&'a Value>,
    pub(crate) audio_tags: Option<&'a Value>,
}

pub(crate) fn validate_file_update_batch_envelope(updates: &[(u64, Value)]) -> Result<()> {
    if updates.is_empty() {
        return Err(MonarrError::Parse(
            "file update batch must contain at least one entry".into(),
        ));
    }
    if updates.len() > MAX_FILE_UPDATE_BATCH {
        return Err(MonarrError::Parse(format!(
            "file update batch exceeds maximum of {MAX_FILE_UPDATE_BATCH} entries"
        )));
    }
    let mut seen = HashSet::with_capacity(updates.len());
    for (id, payload) in updates {
        if *id == 0 {
            return Err(MonarrError::Parse("file id must be positive".into()));
        }
        if !seen.insert(*id) {
            return Err(MonarrError::Parse(format!(
                "duplicate file id {id} in update batch"
            )));
        }
        let Some(obj) = payload.as_object() else {
            return Err(MonarrError::Parse(format!(
                "file update payload for id {id} must be a JSON object"
            )));
        };
        if let Some(body_id) = obj.get("id").filter(|v| !v.is_null()) {
            let parsed = body_id
                .as_u64()
                .filter(|&v| v > 0)
                .ok_or_else(|| MonarrError::Parse("invalid 'id' in file update payload".into()))?;
            if parsed != *id {
                return Err(MonarrError::Parse(format!(
                    "payload 'id' ({parsed}) does not match target file id ({id})"
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_optional_file_meta_string(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    max_len: usize,
) -> Result<Option<Option<String>>> {
    let Some(raw_val) = obj.get(key) else {
        return Ok(None);
    };
    if raw_val.is_null() {
        return Ok(Some(None));
    }
    let Some(raw) = raw_val.as_str() else {
        return Err(MonarrError::Parse(format!(
            "field '{key}' must be a string or null"
        )));
    };
    if raw.chars().any(|c| c.is_control()) {
        return Err(MonarrError::Parse(format!(
            "field '{key}' must not contain control characters"
        )));
    }
    if raw.contains('/') || raw.contains('\\') || raw.contains("..") {
        return Err(MonarrError::Parse(format!(
            "field '{key}' must not contain path separators or traversal"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Some(None));
    }
    if trimmed.chars().count() > max_len {
        return Err(MonarrError::Parse(format!(
            "field '{key}' exceeds maximum length of {max_len} characters"
        )));
    }
    Ok(Some(Some(trimmed.to_owned())))
}

pub(crate) fn validate_optional_indexer_flags(
    obj: &serde_json::Map<String, Value>,
) -> Result<Option<u32>> {
    let Some(val) = obj.get("indexerFlags").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let raw = val
        .as_i64()
        .filter(|&v| v >= 0 && v <= i64::from(i32::MAX))
        .ok_or_else(|| {
            MonarrError::Parse("field 'indexerFlags' must be a non-negative 32-bit integer".into())
        })?;
    Ok(Some(raw as u32))
}

fn parse_validated_revision(parent: &serde_json::Map<String, Value>) -> Result<Revision> {
    let Some(rev_val) = parent.get("revision").filter(|v| !v.is_null()) else {
        return Ok(Revision::default());
    };
    let Some(rev_obj) = rev_val.as_object() else {
        return Err(MonarrError::Parse(
            "field 'quality.revision' must be an object".into(),
        ));
    };
    let version = match rev_obj.get("version").filter(|v| !v.is_null()) {
        Some(v) => {
            let n = v
                .as_i64()
                .filter(|&x| x >= 0 && x <= i64::from(i32::MAX))
                .ok_or_else(|| {
                    MonarrError::Parse(
                        "field 'quality.revision.version' must be non-negative".into(),
                    )
                })?;
            n as u32
        }
        None => 1,
    };
    let real = match rev_obj.get("real").filter(|v| !v.is_null()) {
        Some(v) => {
            let n = v
                .as_i64()
                .filter(|&x| x >= 0 && x <= i64::from(i32::MAX))
                .ok_or_else(|| {
                    MonarrError::Parse("field 'quality.revision.real' must be non-negative".into())
                })?;
            n as u32
        }
        None => 0,
    };
    let is_repack = match rev_obj.get("isRepack").filter(|v| !v.is_null()) {
        Some(v) => v.as_bool().ok_or_else(|| {
            MonarrError::Parse("field 'quality.revision.isRepack' must be a boolean".into())
        })?,
        None => false,
    };
    Ok(Revision {
        version,
        real,
        is_repack,
    })
}

#[cfg(any(feature = "tv", feature = "movies"))]
pub(crate) fn parse_validated_video_quality(val: &Value, is_movie: bool) -> Result<QualityModel> {
    let Some(outer) = val.as_object() else {
        return Err(MonarrError::Parse(
            "field 'quality' must be an object".into(),
        ));
    };
    let Some(inner) = outer.get("quality").and_then(Value::as_object) else {
        return Err(MonarrError::Parse(
            "field 'quality.quality' must be an object".into(),
        ));
    };
    let parsed_by_id = match inner.get("id").filter(|v| !v.is_null()) {
        Some(v) => {
            let id_i64 = v
                .as_i64()
                .filter(|&x| x > 0 && x <= i64::from(u32::MAX))
                .ok_or_else(|| {
                    MonarrError::Parse(
                        "field 'quality.quality.id' must be a positive integer".into(),
                    )
                })?;
            let id = id_i64 as u32;
            let q = if is_movie {
                ArrQuality::from_radarr_id(id)
            } else {
                ArrQuality::from_sonarr_id(id)
            };
            if q == ArrQuality::Unknown {
                return Err(MonarrError::Parse(format!("unsupported quality id {id}")));
            }
            Some(q)
        }
        None => None,
    };
    let parsed_by_name = match inner.get("name").filter(|v| !v.is_null()) {
        Some(v) => {
            let raw = v.as_str().ok_or_else(|| {
                MonarrError::Parse("field 'quality.quality.name' must be a string".into())
            })?;
            if raw.chars().any(|c| c.is_control()) {
                return Err(MonarrError::Parse(
                    "field 'quality.quality.name' must not contain control characters".into(),
                ));
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 128 {
                return Err(MonarrError::Parse(
                    "field 'quality.quality.name' must be 1..=128 characters".into(),
                ));
            }
            let q = ArrQuality::from_name(trimmed);
            if q == ArrQuality::Unknown {
                return Err(MonarrError::Parse(format!(
                    "unsupported quality name '{trimmed}'"
                )));
            }
            Some((q, trimmed))
        }
        None => None,
    };

    let quality = match (parsed_by_id, parsed_by_name) {
        (Some(by_id), Some((by_name, raw_name))) => {
            if by_name != by_id && !raw_name.eq_ignore_ascii_case(by_id.title()) {
                return Err(MonarrError::Parse(format!(
                    "quality id and name mismatch ('{raw_name}' vs '{}')",
                    by_id.title()
                )));
            }
            by_id
        }
        (Some(by_id), None) => by_id,
        (None, Some((by_name, _))) => by_name,
        (None, None) => {
            return Err(MonarrError::Parse(
                "field 'quality.quality' must specify 'id' or 'name'".into(),
            ));
        }
    };
    let revision = parse_validated_revision(outer)?;
    Ok(QualityModel { quality, revision })
}

fn lidarr_audio_quality_name(id: u32) -> Option<&'static str> {
    match id {
        1 => Some("MP3-192"),
        2 => Some("MP3-320"),
        3 => Some("MP3-256"),
        4 => Some("MP3-VBR-V0"),
        5 => Some("MP3-VBR-V2"),
        6 => Some("FLAC"),
        7 => Some("ALAC"),
        8 => Some("MP3-128"),
        9 => Some("AAC-256"),
        10 => Some("AAC-320"),
        11 => Some("OGG Vorbis Q10"),
        12 => Some("AAC-VBR"),
        13 => Some("OGG Vorbis Q8"),
        14 => Some("MP3-160"),
        15 => Some("MP3-224"),
        16 => Some("WMA"),
        17 => Some("WAV"),
        18 => Some("APE"),
        19 => Some("WavPack"),
        20 => Some("FLAC 24bit"),
        21 => Some("ALAC 24bit"),
        22 => Some("Opus"),
        _ => None,
    }
}

pub(crate) fn parse_validated_audio_quality(val: &Value) -> Result<Value> {
    let Some(outer) = val.as_object() else {
        return Err(MonarrError::Parse(
            "field 'quality' must be an object".into(),
        ));
    };
    let Some(inner) = outer.get("quality").and_then(Value::as_object) else {
        return Err(MonarrError::Parse(
            "field 'quality.quality' must be an object".into(),
        ));
    };
    let qid = inner
        .get("id")
        .and_then(Value::as_i64)
        .filter(|&x| (1..=1000).contains(&x))
        .ok_or_else(|| {
            MonarrError::Parse("field 'quality.quality.id' must be a positive integer".into())
        })? as u32;
    let qname = match inner.get("name").filter(|v| !v.is_null()) {
        Some(v) => {
            let raw = v.as_str().ok_or_else(|| {
                MonarrError::Parse("field 'quality.quality.name' must be a string".into())
            })?;
            if raw.chars().any(|c| c.is_control())
                || raw.contains('/')
                || raw.contains('\\')
                || raw.contains("..")
            {
                return Err(MonarrError::Parse(
                    "field 'quality.quality.name' contains invalid characters".into(),
                ));
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 128 {
                return Err(MonarrError::Parse(
                    "field 'quality.quality.name' must be 1..=128 characters".into(),
                ));
            }
            trimmed.to_owned()
        }
        None => lidarr_audio_quality_name(qid)
            .ok_or_else(|| {
                MonarrError::Parse(format!("unsupported audio quality id {qid} without name"))
            })?
            .to_owned(),
    };
    let revision = parse_validated_revision(outer)?;
    Ok(json!({
        "quality": {
            "id": qid,
            "name": qname,
        },
        "revision": {
            "version": revision.version,
            "real": revision.real,
            "isRepack": revision.is_repack,
        }
    }))
}

pub(crate) fn parse_validated_languages(val: &Value) -> Result<Value> {
    let Some(arr) = val.as_array() else {
        return Err(MonarrError::Parse(
            "field 'languages' must be a non-empty array".into(),
        ));
    };
    if arr.is_empty() || arr.len() > 32 {
        return Err(MonarrError::Parse(
            "field 'languages' must contain between 1 and 32 entries".into(),
        ));
    }
    let mut normalized = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            return Err(MonarrError::Parse(
                "each entry in 'languages' must be an object".into(),
            ));
        };
        let raw_id = match obj.get("id").filter(|v| !v.is_null()) {
            Some(v) => {
                let n = v
                    .as_i64()
                    .filter(|&x| x >= 0 && x <= i64::from(i32::MAX))
                    .ok_or_else(|| {
                        MonarrError::Parse("language 'id' must be a non-negative integer".into())
                    })?;
                Some(n as i32)
            }
            None => None,
        };
        let raw_name = match obj.get("name").filter(|v| !v.is_null()) {
            Some(v) => {
                let s = v
                    .as_str()
                    .ok_or_else(|| MonarrError::Parse("language 'name' must be a string".into()))?;
                if s.chars().any(|c| c.is_control())
                    || s.contains('/')
                    || s.contains('\\')
                    || s.contains("..")
                {
                    return Err(MonarrError::Parse(
                        "language 'name' contains invalid characters".into(),
                    ));
                }
                let trimmed = s.trim();
                if trimmed.is_empty() || trimmed.chars().count() > 64 {
                    return Err(MonarrError::Parse(
                        "language 'name' must be 1..=64 characters".into(),
                    ));
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };
        let (final_id, final_name) = match (raw_id, raw_name) {
            (Some(id), Some(name)) => {
                if id == 0 && !name.eq_ignore_ascii_case("unknown") {
                    let from_name = Language::from_name(&name);
                    if from_name == Language::Unknown {
                        return Err(MonarrError::Parse(format!(
                            "invalid language id 0 with name '{name}'"
                        )));
                    }
                    (from_name.to_arr_id(), from_name.arr_name().to_owned())
                } else {
                    let by_id = Language::from_arr_id(id);
                    if by_id != Language::Unknown
                        && !by_id.arr_name().eq_ignore_ascii_case(&name)
                        && Language::from_name(&name) != by_id
                    {
                        return Err(MonarrError::Parse(format!(
                            "language id {id} does not match name '{name}'"
                        )));
                    }
                    (id, name)
                }
            }
            (Some(id), None) => {
                let by_id = Language::from_arr_id(id);
                if by_id == Language::Unknown {
                    return Err(MonarrError::Parse(format!("unsupported language id {id}")));
                }
                (by_id.to_arr_id(), by_id.arr_name().to_owned())
            }
            (None, Some(name)) => {
                let by_name = Language::from_name(&name);
                if by_name == Language::Unknown {
                    return Err(MonarrError::Parse(format!(
                        "unsupported language name '{name}'"
                    )));
                }
                (by_name.to_arr_id(), by_name.arr_name().to_owned())
            }
            (None, None) => {
                return Err(MonarrError::Parse(
                    "language entry must specify 'id' or 'name'".into(),
                ));
            }
        };
        normalized.push(json!({ "id": final_id, "name": final_name }));
    }
    Ok(Value::Array(normalized))
}

fn reject_immutable_field(key: &str) -> MonarrError {
    MonarrError::Parse(format!("mutating '{key}' is not supported"))
}

pub(crate) fn validate_immutable_file_fields(
    obj: &serde_json::Map<String, Value>,
    exp: &ImmutableFileExpectations<'_>,
) -> Result<()> {
    if let Some(val) = obj.get("path").filter(|v| !v.is_null()) {
        if val.as_str() != Some(exp.path) {
            return Err(reject_immutable_field("path"));
        }
    }
    if let Some(val) = obj.get("relativePath").filter(|v| !v.is_null()) {
        match exp.relative_path {
            Some(expected) if val.as_str() == Some(expected) => {}
            _ => return Err(reject_immutable_field("relativePath")),
        }
    }
    if let Some(val) = obj.get("originalFilePath").filter(|v| !v.is_null()) {
        match (exp.original_file_path, val.as_str()) {
            (Some(expected), Some(got)) if got == expected => {}
            (None, Some("")) => {}
            _ => return Err(reject_immutable_field("originalFilePath")),
        }
    }
    if let Some(val) = obj.get("size").filter(|v| !v.is_null()) {
        if val.as_u64() != Some(exp.size) {
            return Err(reject_immutable_field("size"));
        }
    }
    for (key, expected) in [
        ("seriesId", exp.series_id),
        ("movieId", exp.movie_id),
        ("artistId", exp.artist_id),
        ("albumId", exp.album_id),
    ] {
        if let Some(val) = obj.get(key).filter(|v| !v.is_null()) {
            if expected.is_none() || val.as_u64() != expected {
                return Err(reject_immutable_field(key));
            }
        }
    }
    if let Some(val) = obj.get("seasonNumber").filter(|v| !v.is_null()) {
        let got = val.as_i64().and_then(|n| i32::try_from(n).ok());
        if exp.season_number.is_none() || got != exp.season_number {
            return Err(reject_immutable_field("seasonNumber"));
        }
    }
    if let Some(val) = obj.get("episodeIds").filter(|v| !v.is_null()) {
        let Some(expected) = exp.episode_ids else {
            return Err(reject_immutable_field("episodeIds"));
        };
        let Some(arr) = val.as_array() else {
            return Err(reject_immutable_field("episodeIds"));
        };
        let mut got: Vec<u64> = Vec::with_capacity(arr.len());
        for elem in arr {
            let Some(n) = elem.as_u64() else {
                return Err(reject_immutable_field("episodeIds"));
            };
            got.push(n);
        }
        got.sort_unstable();
        got.dedup();
        let mut exp_sorted = expected.to_vec();
        exp_sorted.sort_unstable();
        exp_sorted.dedup();
        if got != exp_sorted {
            return Err(reject_immutable_field("episodeIds"));
        }
    }
    if let Some(val) = obj.get("mediaInfo").filter(|v| !v.is_null()) {
        if exp.media_info != Some(val) {
            return Err(reject_immutable_field("mediaInfo"));
        }
    }
    if let Some(val) = obj.get("audioTags").filter(|v| !v.is_null()) {
        if exp.audio_tags != Some(val) {
            return Err(reject_immutable_field("audioTags"));
        }
    }
    Ok(())
}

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
    #[serde(default)]
    pub custom_format_score: i32,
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

fn is_valid_video_history_event_type(kind: MediaKind, event_type: &str) -> bool {
    match kind {
        MediaKind::Tv => matches!(
            event_type,
            "unknown"
                | "grabbed"
                | "seriesFolderImported"
                | "downloadFolderImported"
                | "downloadFailed"
                | "episodeFileDeleted"
                | "episodeFileRenamed"
                | "downloadIgnored"
        ),
        MediaKind::Movie => matches!(
            event_type,
            "unknown"
                | "grabbed"
                | "downloadFolderImported"
                | "downloadFailed"
                | "movieFileDeleted"
                | "movieFolderImported"
                | "movieFileRenamed"
                | "downloadIgnored"
        ),
        _ => false,
    }
}

pub(crate) fn command_preview(body: &Value, command: &str) -> Result<bool> {
    let mut requested = false;
    for key in ["dryRun", "dry_run", "preview"] {
        if let Some(value) = body.get(key) {
            requested |= value
                .as_bool()
                .ok_or_else(|| MonarrError::Parse(format!("invalid {key} flag")))?;
        }
    }
    if requested
        && !matches!(
            command,
            "rsssync"
                | "downloadedepisodesscan"
                | "downloadedmoviesscan"
                | "renamemovie"
                | "renameseries"
                | "rescanseries"
                | "rescanmovie"
        )
    {
        return Err(MonarrError::Parse(format!(
            "unsupported preview for {command}"
        )));
    }
    Ok(requested)
}

pub(crate) fn command_target_ids(body: &Value, single: &str, many: &str) -> Result<Vec<u64>> {
    let invalid = || MonarrError::Parse(format!("expected positive {single} or nonempty {many}"));
    let values = match (body.get(single), body.get(many)) {
        (Some(one), None) => std::slice::from_ref(one),
        (None, Some(Value::Array(ids))) if !ids.is_empty() => ids.as_slice(),
        _ => return Err(invalid()),
    };
    let mut seen = HashSet::new();
    values
        .iter()
        .map(|v| {
            v.as_u64()
                .filter(|id| *id > 0 && seen.insert(*id))
                .ok_or_else(invalid)
        })
        .collect()
}

/// Scrub `RescanSeries` and `RescanMovie` command receipts down to an allowlist of
/// safe typed scope fields so rejected `path` values, tokens, or unknown inputs
/// are never persisted or serialized.
fn sanitize_arr_command_body(cmd_name: &str, body: &Value) -> Value {
    let cmd_norm = cmd_name.trim().to_ascii_lowercase();
    let (single_key, many_key) = match cmd_norm.as_str() {
        "rescanseries" => ("seriesId", "seriesIds"),
        "rescanmovie" => ("movieId", "movieIds"),
        _ => return body.clone(),
    };
    let mut sanitized = serde_json::Map::new();
    let name_val = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cmd_name.trim());
    if !name_val.is_empty() {
        sanitized.insert("name".to_string(), json!(name_val));
    }
    if let Some(id) = body
        .get(single_key)
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
    {
        sanitized.insert(single_key.to_string(), json!(id));
    }
    if let Some(ids) = body
        .get(many_key)
        .and_then(Value::as_array)
        .and_then(|arr| {
            if arr.is_empty() {
                return None;
            }
            arr.iter()
                .map(|v| v.as_u64().filter(|&id| id > 0))
                .collect::<Option<Vec<u64>>>()
        })
    {
        sanitized.insert(many_key.to_string(), json!(ids));
    }
    for key in ["dryRun", "dry_run", "preview"] {
        if let Some(flag) = body.get(key).and_then(Value::as_bool) {
            sanitized.insert(key.to_string(), json!(flag));
        }
    }
    Value::Object(sanitized)
}

fn command_row_to_arr_json(row: &ArrCommandRow) -> Value {
    let body = sanitize_arr_command_body(&row.name, &row.body_json);
    let mut out = json!({
        "id": row.id,
        "name": row.name,
        "commandName": row.name,
        "message": row.message,
        "body": body,
        "priority": "normal",
        "status": row.status,
        "result": row.result,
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

fn command_payload_has_errors(v: &Value) -> bool {
    ["error", "errors", "failed"]
        .iter()
        .any(|key| match v.get(*key) {
            Some(Value::Object(m)) => !m.is_empty(),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::String(s)) => !s.trim().is_empty(),
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_f64() != Some(0.0),
            _ => false,
        })
}

/// Classify a command execution payload into `(status, result, message, outcome)`.
///
/// Queued, in-progress, partial, unsupported, or error-bearing payloads must never
/// be reported as `completed`/`successful`, while valid synchronous replies keep
/// their existing `completed`/`successful` or `preview` classification.
fn classify_arr_command_outcome(
    res: &Value,
) -> (&'static str, &'static str, &'static str, &'static str) {
    // Inspect only command envelopes. Metadata inside a search hit may
    // contain an unrelated catalog status such as "wanted".
    let reports = || {
        std::iter::once(res)
            .chain(res.get("rss_sync"))
            .chain(res.get("execute"))
            .chain(res["refreshed"].as_array().into_iter().flatten())
    };
    let has_failed_payload = !res.is_object()
        || res.as_object().is_some_and(|obj| obj.is_empty())
        || reports().any(command_payload_has_errors);
    let states = || {
        reports().flat_map(|report| {
            ["status", "outcome", "result"]
                .into_iter()
                .filter_map(move |key| report.get(key).and_then(Value::as_str))
        })
    };
    let has_state = |expected: &[&str]| {
        states().any(|raw| {
            expected
                .iter()
                .any(|cand| raw.trim().eq_ignore_ascii_case(cand))
        })
    };
    let flag =
        |key: &str| reports().any(|report| report.get(key).and_then(Value::as_bool) == Some(true));

    if has_failed_payload
        || has_state(&[
            "failed",
            "error",
            "unsuccessful",
            "aborted",
            "cancelled",
            "canceled",
            "rejected",
            "skipped",
        ])
    {
        return (
            "failed",
            "unsuccessful",
            "Command reported failures",
            "failed",
        );
    }

    if has_state(&["unsupported"]) || flag("unsupported") {
        return (
            "failed",
            "unsuccessful",
            "Unsupported command",
            "unsupported",
        );
    }

    if has_state(&["partial", "partially_completed", "partiallycompleted"])
        || res.get("partial").and_then(Value::as_bool) == Some(true)
    {
        return (
            "partial",
            "partial",
            "Command partially completed",
            "partial",
        );
    }

    if has_state(&["queued"]) || flag("queued") {
        return ("queued", "queued", "Command queued", "queued");
    }

    if has_state(&["started", "in_progress", "inprogress", "running", "pending"])
        || flag("in_progress")
        || flag("inProgress")
    {
        return (
            "started",
            "in_progress",
            "Command in progress",
            "in_progress",
        );
    }
    if has_state(&["preview"]) || flag("dry_run") || flag("preview") {
        return ("preview", "preview", "Preview only", "preview");
    }
    if states().any(|s| {
        !matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "completed" | "executed" | "ok" | "success" | "successful" | "done"
        )
    }) {
        return (
            "failed",
            "unsuccessful",
            "Command did not complete",
            "failed",
        );
    }

    ("completed", "successful", "Completed", "executed")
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
        policy_revision: decision.policy_revision.clone(),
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
        // An import can hold this snapshot for minutes. Store only the verdict, so a
        // profile or monitoring change made meanwhile survives.
        let id = item.id.clone();
        db.with_conn(move |conn| Database::set_catalog_item_status_conn(conn, &id, desired, now))
            .await?;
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
        return profiles.iter().find(|p| p.compat_id == pid).or_else(|| {
            profiles.iter().find(|p| {
                p.id == pid.to_string()
                    || p.profile_json.get("id").and_then(Value::as_u64) == Some(pid)
            })
        });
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

fn is_forbidden_system_scan_path(path: &Path) -> bool {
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
    let check_one = |candidate: &Path| {
        let path_str = candidate.to_string_lossy();
        candidate == Path::new("/")
            || FORBIDDEN_PREFIXES
                .iter()
                .any(|p| path_str.as_ref() == *p || path_str.starts_with(&format!("{p}/")))
    };
    if check_one(path) {
        return true;
    }
    // Canonicalize the path (or nearest existing ancestor) so ancestor symlinks like
    // `/tmp/link_to_etc/subdir` cannot bypass prefix checks.
    let mut probe = Some(path);
    while let Some(cur) = probe {
        if let Ok(canon) = std::fs::canonicalize(cur) {
            if check_one(&canon) {
                return true;
            }
            break;
        }
        probe = cur.parent();
    }
    false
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
            if name_l.starts_with('.')
                || crate::is_sample_or_trailer_extra_path(&p)
                || crate::is_restricted_catalog_component(&name_l)
                || p.is_symlink()
            {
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
                    if std::fs::symlink_metadata(&stream_dir)
                        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                    {
                        if let Ok(srd) = std::fs::read_dir(&stream_dir) {
                            for se in srd.flatten() {
                                let sp = se.path();
                                if se
                                    .file_name()
                                    .to_str()
                                    .is_some_and(crate::is_restricted_catalog_component)
                                {
                                    continue;
                                }
                                let Ok(meta) = std::fs::symlink_metadata(&sp) else {
                                    continue;
                                };
                                if meta.file_type().is_symlink() || !meta.is_file() {
                                    continue;
                                }
                                if sp
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .is_some_and(|e| e.eq_ignore_ascii_case("m2ts"))
                                {
                                    let sz = meta.len();
                                    if best_m2ts.as_ref().is_none_or(|(b, _)| sz > *b) {
                                        best_m2ts = Some((sz, sp));
                                    }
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
                        if std::fs::symlink_metadata(&idx)
                            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
                            && seen.insert(idx.clone())
                        {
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

#[cfg(feature = "movies")]
#[derive(Debug)]
struct MovieReservations(monarr_db::video_reservations::VideoReservations);

#[cfg(feature = "movies")]
impl MovieReservations {
    fn blocks_candidate(&self, release_title: &str, target_node_ids: &[String]) -> bool {
        let quality = parse_movie_title(release_title).quality.quality;
        let incoming_uhd =
            (quality != ArrQuality::Unknown).then(|| quality.resolution_px() >= 2160);
        self.0
            .blocks_movie(release_title, target_node_ids, incoming_uhd)
    }
}

impl MediaManager {
    #[cfg(feature = "movies")]
    async fn movie_rss_reserved(&self, item_id: &str) -> Result<MovieReservations> {
        let item_id = item_id.to_owned();
        let reservations = self
            .db
            .with_conn(move |conn| {
                monarr_db::video_reservations::VideoReservations::read(conn, &item_id)
            })
            .await?;
        Ok(MovieReservations(reservations))
    }

    #[cfg(feature = "movies")]
    pub async fn run_movie_rss_sync_cycle(
        &self,
        dry_run_override: Option<bool>,
    ) -> Result<MovieRssSyncReport> {
        let guard = self.automation_guard(MediaKind::Movie);
        let storage = self.storage_resolution().await?;
        let _rss = self.rss_locks[1].lock().await;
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
        let sources = self.rss_sources().await?;
        let search_rep = self
            .indexers
            .search_with_intent(&query, monarr_core::IndexerSearchIntent::RssSync)
            .await;
        let mut pending = self
            .pending_releases(
                MediaKind::Movie,
                sources,
                &search_rep.queried_indexers,
                &search_rep.errors,
            )
            .await?;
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
        let blocklist_rows = self.db.list_all_blocklist_entries().await?;
        let all_bindings = self.db.list_all_transfer_bindings().await?;
        let mut bl_hashes = HashSet::new();
        let mut bl_titles = HashSet::new();
        for b in &blocklist_rows {
            if let Some(ref ih) = b.info_hash {
                bl_hashes.insert(ih.to_ascii_lowercase());
            }
            bl_titles.insert(b.source_title.to_ascii_lowercase());
        }
        for tb in &all_bindings {
            if tb.blocklisted {
                bl_hashes.insert(tb.info_hash.to_ascii_lowercase());
                bl_titles.insert(tb.release_title.to_ascii_lowercase());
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
                for f in self.db.list_media_files(None).await? {
                    f_map.entry(f.catalog_item_id.clone()).or_default().push(f);
                }
                let d_map = self.db.list_all_media_file_details().await?;
                let t_map = self.db.list_all_item_tags().await?;
                let profs = self
                    .db
                    .list_quality_profiles(Some(MediaKind::Movie))
                    .await?;
                let qdefs = self.db.list_quality_definitions(MediaKind::Movie).await?;
                (f_map, d_map, t_map, profs, qdefs)
            };

        for item in &monitored {
            let meta = RadarrMovieMeta::from_catalog_item(item);
            let files = files_by_item.remove(&item.id).unwrap_or_default();
            if storage.is_some() && !files.is_empty() {
                continue; // Let the storage worker verify the original before searching.
            }
            if files.is_empty() && !RadarrDomain::can_search_missing_item(item, &meta, now) {
                skipped.push(json!({
                    "catalog_item_id": item.id,
                    "title": item.title,
                    "reason": "not_yet_available",
                }));
                continue;
            }

            let mut matching_cands: Vec<ReleaseCandidate> = search_rep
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
            pending.merge(&item.id, &mut matching_cands);
            if matching_cands.is_empty() {
                continue;
            }
            matched_movies += 1;

            let file_details = details_by_item.remove(&item.id).unwrap_or_default();
            let item_tags = tags_by_item.remove(&item.id).unwrap_or_default();
            let mut profile = Self::resolve_arr_quality_profile_from_rows(
                MediaKind::Movie,
                &item.quality_profile,
                &movie_profiles,
                &movie_qdefs,
            );
            if let Some(target) = storage {
                crate::wanted_search::storage::require_resolution(&mut profile, target);
            }
            let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();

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

            let reserved = self.movie_rss_reserved(&item.id).await?;
            let policy = RadarrDomain::movie_decision_policy(&meta);
            let mut decisions = crate::sonarr_radarr::evaluate_movie_candidates_band_aware(
                item,
                &matching_cands,
                &files,
                &file_details,
                &profile,
                &custom_formats,
                &delay_profile,
                &release_profiles,
                &item_tags,
                &bl_hashes,
                &bl_titles,
                existing_queue,
                policy.availability_delay_days,
                policy.allow_hardcoded_subs,
                &policy.whitelisted_hardcoded_subs,
                false,
            );

            decisions.retain(|d| {
                !reserved.blocks_candidate(&d.candidate.title, &[])
                    && pending.consider(&item.id, &[], &d.candidate, &d.decision, &delay_profile)
            });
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
                    "policy_revision": best.decision.policy_revision,
                }));
                continue;
            }

            let eval = score_explanation_from_radarr_decision(
                &best.candidate.title,
                &best.decision,
                &profile,
            );
            pending
                .ensure_source(self, &best.candidate.indexer_id)
                .await?;
            let _dispatch_guard = self.lock_item_dispatch(&item.id).await;
            let fresh_reserved = self.movie_rss_reserved(&item.id).await?;
            if fresh_reserved.blocks_candidate(&best.candidate.title, &[]) {
                skipped.push(json!({
                    "catalog_item_id": item.id,
                    "title": item.title,
                    "release_title": best.candidate.title,
                    "reason": "reserved",
                }));
                continue;
            }
            match crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
                .scope(
                    IndexerSearchIntent::RssSync,
                    self.grab_automated_candidate(
                        guard,
                        &item.id,
                        Vec::new(),
                        &best.candidate,
                        &eval,
                        Some(domain_cfg.download_category.clone()),
                    ),
                )
                .await
            {
                Ok(binding) => {
                    pending.fulfilled(&item.id, &[]);
                    grabbed.push(json!({
                        "policy_revision": eval.policy_revision,
                        "custom_format_score": eval.custom_format_score,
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

        pending.save(self, dry_run).await?;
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
        let guard = self.automation_guard(MediaKind::Movie);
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
        if files.is_empty() && !RadarrDomain::can_search_missing_item(&item, &meta, Utc::now()) {
            return Ok(None);
        }
        if self
            .movie_rss_reserved(&item.id)
            .await?
            .blocks_candidate(title, &[])
        {
            return Ok(None);
        }

        let custom_formats = self.load_custom_formats_for(MediaKind::Movie).await;
        let delay_profiles = self.load_delay_profiles_for(MediaKind::Movie).await;
        let release_profiles = self.load_release_profiles_for(MediaKind::Movie).await;
        let item_tags = self.db.list_item_tags(&item.id).await.unwrap_or_default();
        let profile = self
            .search_quality_profile(MediaKind::Movie, &item.quality_profile)
            .await?;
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
            bl_titles.insert(b.source_title.to_ascii_lowercase());
        }
        for tb in &all_bindings {
            if tb.blocklisted {
                bl_hashes.insert(tb.info_hash.to_ascii_lowercase());
                bl_titles.insert(tb.release_title.to_ascii_lowercase());
            }
        }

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
        let decisions = crate::sonarr_radarr::evaluate_movie_candidates_band_aware(
            &item,
            std::slice::from_ref(&cand),
            &files,
            &file_details,
            &profile,
            &custom_formats,
            &delay_profile,
            &release_profiles,
            &item_tags,
            &bl_hashes,
            &bl_titles,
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
        let _dispatch_guard = self.lock_item_dispatch(&item.id).await;
        if self
            .movie_rss_reserved(&item.id)
            .await?
            .blocks_candidate(&best.candidate.title, &[])
        {
            return Ok(None);
        }
        let binding = crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
            .scope(
                IndexerSearchIntent::RacerAnnounce,
                self.grab_automated_candidate(
                    guard,
                    &item.id,
                    Vec::new(),
                    &best.candidate,
                    &eval,
                    Some(effective_category),
                ),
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
                if it.kind.is_restricted() {
                    return Err(MonarrError::NotFound(format!("movie '{id}' not found")));
                }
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
        let cfg_base = self
            .media_cfg()
            .tmdb_base_url
            .unwrap_or_else(|| "https://api.themoviedb.org/3".to_string());
        let base_trimmed = cfg_base.trim().trim_end_matches('/');
        let mut url = url::Url::parse(base_trimmed)
            .map_err(|e| MonarrError::Config(format!("invalid TMDB collection URL: {e}")))?;
        {
            let mut segs = url
                .path_segments_mut()
                .map_err(|_| MonarrError::Config("TMDB base URL cannot be a base".into()))?;
            segs.pop_if_empty();
            segs.push("collection");
            segs.push(&tmdb_col_id.to_string());
        }
        if !is_bearer {
            url.query_pairs_mut().append_pair("api_key", &raw_key);
        }
        let tmdb_http = self.tmdb_http_client_for(Some(base_trimmed));
        let mut req = tmdb_http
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
        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(5);
            self.tmdb_limiter
                .note_retry_after(retry_after.min(60))
                .await;
            return Err(MonarrError::RateLimited {
                retry_after_ms: retry_after.saturating_mul(1000),
            });
        }
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "TMDB collection {tmdb_col_id} returned HTTP {}",
                resp.status()
            )));
        }
        let val: Value = monarr_kernel::read_bounded_json(resp, 8 * 1024 * 1024)
            .await
            .map_err(|e| {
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
                let safe_title = crate::sanitize_filename(&part.title);
                let folder_name = match year {
                    Some(y) if y > 0 => format!("{safe_title} ({y})"),
                    _ => safe_title,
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
                    && RadarrDomain::can_search_missing_item(&item, &meta, now)
                {
                    if self
                        .radarr_compat_search_movie_with_intent(
                            &item.id,
                            IndexerSearchIntent::BacklogHunt,
                        )
                        .await
                        .is_ok()
                    {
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
        if let Some(kind) = kind_hint {
            kind.ensure_public_catalog()?;
        }
        let raw_folder = folder.to_string_lossy();
        let trimmed = raw_folder.trim();
        if trimmed.is_empty()
            || trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
            || trimmed.contains('\\')
        {
            return Err(MonarrError::Policy(
                "manual_import folder must be a canonical POSIX path".into(),
            ));
        }
        let folder_clean = PathBuf::from(trimmed);
        if !folder_clean.is_absolute() || crate::has_parent_dir_component(&folder_clean) {
            return Err(MonarrError::Policy(
                "manual_import folder must be an absolute path without '..'".into(),
            ));
        }
        if is_forbidden_system_scan_path(&folder_clean) {
            return Err(MonarrError::Policy(format!(
                "manual_import rejected restricted path '{}'",
                folder_clean.display()
            )));
        }
        if crate::is_restricted_catalog_path(&folder_clean) {
            return Err(MonarrError::Policy("catalog scope unavailable".into()));
        }
        let dl_roots = self.storage_download_roots();
        let media_roots = self.storage_media_roots();
        let discovery_roots = {
            let mut roots = self.discovery_roots.clone();
            roots.extend(self.media_cfg().discovery_roots);
            roots
        };
        let files_with_sizes: Vec<(PathBuf, u64)> =
            tokio::task::spawn_blocking(move || -> Result<_> {
                if std::fs::symlink_metadata(&folder_clean)
                    .is_ok_and(|m| m.file_type().is_symlink())
                {
                    return Err(MonarrError::Policy(
                        "manual_import folder must not be a symlink".into(),
                    ));
                }
                if !dl_roots.is_empty() || !media_roots.is_empty() {
                    let mut allowed_roots = dl_roots;
                    allowed_roots.extend(media_roots);
                    allowed_roots.extend(discovery_roots);
                    allowed_roots.retain(|r| {
                        !r.as_os_str().is_empty()
                            && !crate::has_parent_dir_component(r)
                            && !crate::is_restricted_catalog_path(r)
                    });
                    crate::ensure_path_within_roots_sync(&folder_clean, &allowed_roots, "folder")?;
                }
                let paths = if kind_hint == Some(MediaKind::Movie) {
                    collect_movie_manual_import_candidates(&folder_clean, 64)
                } else {
                    collect_importable_media_files(&folder_clean)
                };
                Ok(paths
                    .into_iter()
                    .filter_map(|p| {
                        if crate::is_restricted_catalog_path(&p) {
                            return None;
                        }
                        let meta = std::fs::symlink_metadata(&p).ok()?;
                        if meta.file_type().is_symlink() || !meta.is_file() {
                            return None;
                        }
                        Some((p, meta.len()))
                    })
                    .collect())
            })
            .await
            .map_err(|e| {
                MonarrError::Internal(format!("manual_import_preview fs task failed: {e}"))
            })??;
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
        #[cfg(feature = "tv")]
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
            #[cfg(feature = "tv")]
            let mut matched_node_ids: Vec<String> = Vec::new();
            #[cfg(not(feature = "tv"))]
            let matched_node_ids: Vec<String> = Vec::new();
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

            let mediainfo = if eff_kind == MediaKind::Movie {
                probe_movie_mediainfo_lightweight(path, Some(&mv_hint))
            } else {
                None
            };

            let is_disc = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("m2ts") || e.eq_ignore_ascii_case("bdmv"));
            let emit_name = if is_disc {
                mv_hint.as_str()
            } else {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
            };
            let rec = json!({
                "id": idx + 1,
                "path": path.to_string_lossy(),
                "relativePath": name,
                "name": emit_name,
                "releaseTitle": if is_disc { mv_hint.as_str() } else { name.as_str() },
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
            let rec = {
                let mut rec = rec;
                if let Some(ref v) = variant {
                    rec["edition"] = json!(v.edition);
                    rec["releaseGroup"] = json!(v.release_group);
                    rec["partLabel"] = json!(v.part_label);
                    rec["partNumber"] = json!(v.part_number);
                    rec["discFormat"] = json!(v.disc_format);
                }
                rec
            };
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
            if let Some(hash) = &entry.info_hash {
                crate::movie_owner_import::reject_claimed_hash(&self.db, hash.trim()).await?;
            }
            let src_path = PathBuf::from(&entry.path);
            let rel_hint = entry
                .release_title
                .as_deref()
                .or_else(|| src_path.file_stem().and_then(|s| s.to_str()))
                .unwrap_or(&item.title);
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
        kind.ensure_public_catalog()?;
        let default_root = self
            .default_root_for(kind)
            .unwrap_or_else(|_| self.media_cfg().movie_root);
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
        kind.ensure_public_catalog()?;
        let rows = self.db.list_quality_profiles(Some(kind)).await?;
        let cf_rows = self
            .db
            .list_custom_formats(Some(kind))
            .await
            .unwrap_or_default();
        let parsed_cfs: Vec<(u64, CustomFormat)> = cf_rows
            .iter()
            .map(|r| {
                let cid = monarr_scoring::compat_row_id(&r.id);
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
        for row in &rows {
            let pid = row.compat_id;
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
        kind.ensure_public_catalog()?;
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
        kind.ensure_public_catalog()?;
        let rows = self.db.list_custom_formats(Some(kind)).await?;
        let arr: Vec<Value> = rows
            .iter()
            .map(|r| custom_format_to_arr_v3_json(r, monarr_scoring::compat_row_id(&r.id)))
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
        kind.ensure_public_catalog()?;
        let eff_page = page.max(1);
        let eff_size = page_size.clamp(1, 500);
        let offset = (eff_page - 1).saturating_mul(eff_size);
        let total = self.db.count_grab_history_for_kind(kind).await?;
        let rows = self
            .db
            .list_grab_history_for_kind(kind, eff_size, offset)
            .await?;
        let records = self
            .project_arr_history_records(kind, rows, None, false, false)
            .await?;
        Ok(json!({
            "page": eff_page,
            "pageSize": eff_size,
            "sortKey": "date",
            "sortDirection": "descending",
            "totalRecords": total,
            "records": records,
        }))
    }

    /// Native TV/Movie history read returning full projected `HistoryResource` rows.
    pub async fn video_history(
        &self,
        kind: MediaKind,
        query: monarr_core::VideoHistoryQuery,
    ) -> Result<Value> {
        if !matches!(kind, MediaKind::Tv | MediaKind::Movie) {
            return Err(MonarrError::Parse(format!(
                "video_history only supports tv or movie, got '{}'",
                kind.as_str()
            )));
        }
        match (query.item_id, query.since) {
            (Some(_), None) | (None, Some(_)) => {}
            (Some(_), Some(_)) => {
                return Err(MonarrError::Parse(
                    "item_id and since filters are mutually exclusive".into(),
                ));
            }
            (None, None) => {
                return Err(MonarrError::Parse(
                    "either item_id or since filter is required".into(),
                ));
            }
        }
        if query.season.is_some() && (kind != MediaKind::Tv || query.item_id.is_none()) {
            return Err(MonarrError::Parse(
                "season filter is only supported on a tv item".into(),
            ));
        }
        if query.include_episode && kind != MediaKind::Tv {
            return Err(MonarrError::Parse(
                "include_episode is only supported for tv history".into(),
            ));
        }
        if let Some(ref et) = query.event_type {
            if !is_valid_video_history_event_type(kind, et) {
                return Err(MonarrError::Parse(format!(
                    "unsupported event_type '{et}' for {}",
                    kind.as_str()
                )));
            }
        }

        #[cfg(not(feature = "tv"))]
        if kind == MediaKind::Tv
            && (query.item_id.is_some() || query.include_item || query.include_episode)
        {
            return Err(MonarrError::ModuleUnavailable("media-tv".into()));
        }
        #[cfg(not(feature = "movies"))]
        if kind == MediaKind::Movie && (query.item_id.is_some() || query.include_item) {
            return Err(MonarrError::ModuleUnavailable("media-movies".into()));
        }

        let resolved_item: Option<CatalogItem> = match (kind, query.item_id) {
            (MediaKind::Tv, Some(sid)) => {
                #[cfg(feature = "tv")]
                {
                    Some(self.resolve_sonarr_series_item(sid).await?)
                }
                #[cfg(not(feature = "tv"))]
                {
                    let _ = sid;
                    return Err(MonarrError::ModuleUnavailable("media-tv".into()));
                }
            }
            (MediaKind::Movie, Some(mid)) => {
                #[cfg(feature = "movies")]
                {
                    Some(self.resolve_unambiguous_radarr_movie_item(mid).await?)
                }
                #[cfg(not(feature = "movies"))]
                {
                    let _ = mid;
                    return Err(MonarrError::ModuleUnavailable("media-movies".into()));
                }
            }
            (_, None) => None,
            (other, Some(_)) => {
                return Err(MonarrError::Policy(format!(
                    "video_history only supports tv or movie, got '{}'",
                    other.as_str()
                )));
            }
        };

        let rows = self
            .db
            .filtered_video_history(
                kind,
                resolved_item.as_ref().map(|it| it.id.as_str()),
                &query,
            )
            .await?;
        let records = self
            .project_arr_history_records(
                kind,
                rows,
                resolved_item.as_ref(),
                query.include_item,
                query.include_episode,
            )
            .await?;
        Ok(Value::Array(records))
    }

    async fn project_arr_history_records(
        &self,
        kind: MediaKind,
        rows: Vec<monarr_core::GrabHistoryRecord>,
        resolved_item: Option<&CatalogItem>,
        include_item: bool,
        include_episode: bool,
    ) -> Result<Vec<Value>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }

        let mut item_map: HashMap<String, CatalogItem> = HashMap::new();
        if let Some(it) = resolved_item {
            item_map.insert(it.id.clone(), it.clone());
        }
        let missing_item_ids: Vec<String> = rows
            .iter()
            .map(|r| &r.catalog_item_id)
            .filter(|id| !item_map.contains_key(*id))
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if !missing_item_ids.is_empty() {
            for it in self.db.get_catalog_items_by_ids(&missing_item_ids).await? {
                item_map.insert(it.id.clone(), it);
            }
        }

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
            .collect::<HashMap<String, Option<u64>>>()
            .into_iter()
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

        let need_all_item_files = include_item || (kind == MediaKind::Tv && include_episode);
        let detail_item_ids: Vec<String> = if need_all_item_files {
            item_map.keys().cloned().collect()
        } else {
            rows.iter()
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
                .collect()
        };
        let (files_by_item, all_details) = if detail_item_ids.is_empty() {
            (HashMap::new(), HashMap::new())
        } else {
            let mut f_map: HashMap<String, Vec<MediaFileEntry>> = HashMap::new();
            for f in self
                .db
                .list_media_files_for_items(&detail_item_ids)
                .await
                .unwrap_or_default()
            {
                f_map.entry(f.catalog_item_id.clone()).or_default().push(f);
            }
            let d_map = self
                .db
                .list_media_file_details_for_items(&detail_item_ids)
                .await
                .unwrap_or_default();
            (f_map, d_map)
        };

        let mut nodes_by_item: HashMap<String, Vec<monarr_core::CatalogNode>> = HashMap::new();
        if kind == MediaKind::Tv {
            let node_item_ids: HashSet<String> = if include_item {
                item_map.keys().cloned().collect()
            } else {
                rows.iter()
                    .filter(|r| r.node_id.is_some() && item_map.contains_key(&r.catalog_item_id))
                    .map(|r| r.catalog_item_id.clone())
                    .collect()
            };
            for iid in node_item_ids {
                let nodes = self.db.list_catalog_nodes(&iid).await.unwrap_or_default();
                nodes_by_item.insert(iid, nodes);
            }
        }

        #[cfg(feature = "tv")]
        let preferences = if kind == MediaKind::Tv && include_episode && !nodes_by_item.is_empty() {
            self.db.verified_episode_preferences(None).await?
        } else {
            HashMap::new()
        };
        #[cfg(feature = "tv")]
        let series_json_by_item: HashMap<String, Value> = if kind == MediaKind::Tv && include_item {
            let profiles = self.db.list_quality_profiles(Some(MediaKind::Tv)).await?;
            let tags_rows = self.db.list_tags().await.unwrap_or_default();
            let item_tags_map = if tags_rows.is_empty() {
                HashMap::new()
            } else {
                self.db.list_all_item_tags().await.unwrap_or_default()
            };
            let mut map = HashMap::with_capacity(item_map.len());
            for (iid, it) in &item_map {
                let nodes = nodes_by_item.get(iid).map(Vec::as_slice).unwrap_or(&[]);
                let files = files_by_item.get(iid).map(Vec::as_slice).unwrap_or(&[]);
                let item_tags = item_tags_map.get(iid).map(Vec::as_slice).unwrap_or(&[]);
                let mut dto = self.catalog_item_to_sonarr_json_with_data(
                    it, &profiles, nodes, files, &tags_rows, item_tags,
                );
                let item_cid = compat_map
                    .get(iid)
                    .copied()
                    .unwrap_or_else(|| crate::tv_automation::sonarr_compat_series_id(it));
                dto["id"] = json!(item_cid);
                map.insert(iid.clone(), dto);
            }
            map
        } else {
            HashMap::new()
        };

        #[cfg(feature = "tv")]
        let files_by_id_by_item: HashMap<String, HashMap<String, MediaFileEntry>> =
            if kind == MediaKind::Tv && include_episode {
                files_by_item
                    .iter()
                    .map(|(iid, files)| {
                        (
                            iid.clone(),
                            files.iter().map(|f| (f.id.clone(), f.clone())).collect(),
                        )
                    })
                    .collect()
            } else {
                HashMap::new()
            };

        #[cfg(feature = "movies")]
        let movie_json_by_item: HashMap<String, Value> = if kind == MediaKind::Movie && include_item
        {
            let profiles = self
                .db
                .list_quality_profiles(Some(MediaKind::Movie))
                .await?;
            let mut map = HashMap::with_capacity(item_map.len());
            for (iid, it) in &item_map {
                let files = files_by_item.get(iid).map(Vec::as_slice).unwrap_or(&[]);
                let details = all_details.get(iid).map(Vec::as_slice).unwrap_or(&[]);
                let mut dto = self
                    .catalog_item_to_radarr_json(it, &profiles, files, details)
                    .await;
                let item_cid = compat_map
                    .get(iid)
                    .copied()
                    .unwrap_or_else(|| radarr_compat_movie_id_preferred(it));
                dto["id"] = json!(item_cid);
                map.insert(iid.clone(), dto);
            }
            map
        } else {
            HashMap::new()
        };

        let mut records = Vec::with_capacity(rows.len());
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
                "eventType": monarr_core::arr::video_history_event_type(&r.outcome),
                "downloadId": r.info_hash.unwrap_or_default().to_ascii_uppercase(),
            });
            if kind == MediaKind::Tv {
                entry["seriesId"] = json!(item_cid);
                let matched_node = r.node_id.as_deref().and_then(|nid| {
                    nodes_by_item.get(&it.id).and_then(|nodes| {
                        nodes
                            .iter()
                            .find(|n| n.id == nid && n.catalog_item_id == it.id)
                    })
                });
                let episode_id = matched_node
                    .map(crate::tv_automation::sonarr_compat_episode_id)
                    .unwrap_or_else(|| {
                        r.node_id
                            .as_deref()
                            .map(|n| deterministic_compat_id(n, 100_000_000))
                            .unwrap_or(0)
                    });
                entry["episodeId"] = json!(episode_id);
                #[cfg(feature = "tv")]
                if include_item {
                    if let Some(series_json) = series_json_by_item.get(&it.id) {
                        entry["series"] = series_json.clone();
                    }
                }
                #[cfg(feature = "tv")]
                if include_episode {
                    if let Some(node) = matched_node {
                        let empty_files = HashMap::new();
                        let files_map = files_by_id_by_item.get(&it.id).unwrap_or(&empty_files);
                        let details = all_details.get(&it.id).map(Vec::as_slice).unwrap_or(&[]);
                        if let Some(ep_json) =
                            crate::tv_automation::sonarr_compat_episode_json_for_node(
                                it,
                                item_cid,
                                node,
                                files_map,
                                details,
                                &preferences,
                            )
                        {
                            entry["episode"] = ep_json;
                        }
                    }
                }
            } else {
                entry["movieId"] = json!(item_cid);
                #[cfg(feature = "movies")]
                if include_item {
                    if let Some(movie_json) = movie_json_by_item.get(&it.id) {
                        entry["movie"] = movie_json.clone();
                    }
                }
            }
            records.push(entry);
        }
        Ok(records)
    }

    pub async fn arr_compat_commands_list(&self, domain: &str) -> Result<Value> {
        let rows = self.db.list_arr_commands(domain, 100).await?;
        Ok(Value::Array(
            rows.iter().map(command_row_to_arr_json).collect(),
        ))
    }

    pub async fn arr_compat_backups_list(&self, domain: &str) -> Result<Value> {
        self.db.list_arr_backups(domain).await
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

    pub async fn arr_compat_tags(&self, domain: &str) -> Result<Value> {
        let (prefix, other_prefix) = Self::arr_tag_prefixes(domain);
        let tags = self.db.list_tags().await?;
        let arr: Vec<Value> = tags
            .into_iter()
            .filter(|t| t.id.starts_with(prefix) || !t.id.starts_with(other_prefix))
            .map(|t| {
                let tid = monarr_db::tag_compat_id(&t.id, prefix);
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
            let tid = monarr_db::tag_compat_id(&found.id, prefix);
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
                monarr_db::tag_compat_id(&t.id, prefix) == id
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
            "id": monarr_db::tag_compat_id(&updated.id, prefix),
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
                monarr_db::tag_compat_id(&t.id, prefix) == id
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
        let supports_backup = (domain == "sonarr" && cfg!(feature = "tv"))
            || (domain == "radarr" && cfg!(feature = "movies"));
        let is_backup = cmd_name.trim().eq_ignore_ascii_case("backup");
        if is_backup && !supports_backup {
            return Err(MonarrError::ModuleUnavailable(domain.to_string()));
        }
        if is_backup {
            // Finish both the SQLite operation and its receipt if the HTTP
            // caller disconnects. Never echo arbitrary backup paths to history.
            let manager = self.clone();
            let domain = domain.to_owned();
            return tokio::spawn(async move {
                let row = manager
                    .db
                    .insert_arr_command(&domain, "Backup", &json!({"name":"Backup"}))
                    .await?;
                let result = manager.execute_arr_backup(&row, &body).await;
                manager.finish_compat_command(row.id, result).await
            })
            .await
            .map_err(|_| MonarrError::Internal("backup task interrupted".into()))?;
        }
        let stored_body = sanitize_arr_command_body(&cmd_name, &body);
        let row = self
            .db
            .insert_arr_command(domain, &cmd_name, &stored_body)
            .await?;
        let exec_res = match domain {
            #[cfg(feature = "tv")]
            "sonarr" => self.sonarr_compat_execute_command(&body).await,
            #[cfg(feature = "movies")]
            "radarr" => self.radarr_compat_execute_command(&body).await,
            _ => Err(MonarrError::ModuleUnavailable(domain.to_string())),
        };
        self.finish_compat_command(row.id, exec_res).await
    }

    async fn finish_compat_command(&self, id: u64, exec_res: Result<Value>) -> Result<Value> {
        match exec_res {
            Ok(mut res) => {
                let (status, result, message, outcome) = classify_arr_command_outcome(&res);
                res["outcome"] = json!(outcome);
                let updated = self
                    .db
                    .finish_arr_command(id, status, result, Some(message), &res)
                    .await?
                    .ok_or_else(|| MonarrError::Database("command record disappeared".into()))?;
                Ok(command_row_to_arr_json(&updated))
            }
            Err(e) => {
                let err_msg = e.to_string();
                let outcome = match &e {
                    MonarrError::Parse(reason) if reason.starts_with("unsupported") => {
                        "unsupported"
                    }
                    MonarrError::Parse(_) | MonarrError::NotFound(_) => "invalid",
                    _ => "failed",
                };
                self.db
                    .finish_arr_command(
                        id,
                        "failed",
                        "unsuccessful",
                        Some(&err_msg),
                        &json!({ "error": err_msg, "outcome": outcome }),
                    )
                    .await?;
                Err(e)
            }
        }
    }

    async fn execute_arr_backup(&self, command: &ArrCommandRow, body: &Value) -> Result<Value> {
        command_preview(body, "backup")?;
        // Accept only the manual command. The client never chooses an output,
        // supplies backup bytes, or asks the running process to restore them.
        if body.as_object().is_none_or(|body| {
            body.keys()
                .any(|key| !matches!(key.as_str(), "name" | "dryRun" | "dry_run" | "preview"))
        }) {
            return Err(MonarrError::Parse("unsupported backup options".into()));
        }
        if self.db.is_arr_backup_read_only(&command.domain).await? {
            return Ok(json!({
                "error": "private backup directory is read-only"
            }));
        }
        let artifact = self
            .db
            .create_arr_backup(&command.domain, command.id)
            .await?;
        Ok(json!({"backup": artifact}))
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
    async fn resolve_unambiguous_radarr_movie_item(&self, compat_id: u64) -> Result<CatalogItem> {
        if let Some(internal_id) = self
            .db
            .resolve_compat_id("radarr", "item", compat_id)
            .await?
        {
            let item = self
                .db
                .get_catalog_item(&internal_id)
                .await?
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("radarr compat movie {compat_id} not found"))
                })?;
            if item.kind != MediaKind::Movie || item.kind.is_restricted() {
                return Err(MonarrError::NotFound(format!(
                    "radarr compat movie {compat_id} not found"
                )));
            }
            return Ok(item);
        }
        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let mut matches = items
            .into_iter()
            .filter(|it| radarr_compat_movie_id_preferred(it) == compat_id);
        let Some(first) = matches.next() else {
            return Err(MonarrError::NotFound(format!(
                "radarr compat movie {compat_id} not found"
            )));
        };
        if matches.next().is_some() {
            return Err(MonarrError::Parse(format!(
                "ambiguous radarr movie id {compat_id}"
            )));
        }
        let assigned = self
            .db
            .get_or_assign_compat_id("radarr", "item", &first.id, Some(compat_id))
            .await?;
        if assigned != compat_id {
            return Err(MonarrError::Parse(format!(
                "ambiguous radarr movie id {compat_id}"
            )));
        }
        Ok(first)
    }

    #[cfg(feature = "movies")]
    async fn resolve_radarr_movie_item(&self, compat_id: u64) -> Result<CatalogItem> {
        if let Some(internal_id) = self
            .db
            .resolve_compat_id("radarr", "item", compat_id)
            .await?
        {
            if let Some(item) = self.db.get_catalog_item(&internal_id).await? {
                if item.kind == MediaKind::Movie {
                    return Ok(item);
                }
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
        monarr_verified: bool,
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
            "monarrVerified": monarr_verified,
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
        badges: &HashMap<String, MediaFileEntry>,
        tag_compat_ids: &[u64],
    ) -> Value {
        let meta = RadarrMovieMeta::from_catalog_item(item);
        let qp_id = profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(&item.quality_profile))
            .or_else(|| profiles.first())
            .map_or(1, |p| p.compat_id);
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
            Self::radarr_movie_file_to_json_with_id(
                mf.is_monarr_verified(badges),
                fid,
                cid,
                mf,
                det,
                &resolved_qp,
            )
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
                let cid = monarr_db::tag_compat_id(&t.id, "radarr:");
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
        let badges = self
            .db
            .monarr_verified_files(&file_compat_ids.keys().cloned().collect::<Vec<_>>())
            .await
            .unwrap_or_default();
        self.catalog_item_to_radarr_json_with_data(
            cid,
            item,
            profiles,
            &qdefs,
            &default_root,
            files,
            details,
            Some(&file_compat_ids),
            &badges,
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
        let badges = self
            .db
            .monarr_verified_files(
                &file_compat_entries
                    .iter()
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>(),
            )
            .await?;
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
                &badges,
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
        let req_qp_name = body
            .get("qualityProfile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let quality_profile = if let Some(pid) = req_qp_id {
            resolve_quality_profile_row_for_movie(&pid.to_string(), &profiles)
                .map(|p| p.name.clone())
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("movie quality profile id {pid} not found"))
                })?
        } else if let Some(pname) = req_qp_name {
            if let Some(p) = resolve_quality_profile_row_for_movie(pname, &profiles) {
                p.name.clone()
            } else if profiles.is_empty() {
                pname.to_string()
            } else {
                return Err(MonarrError::NotFound(format!(
                    "movie quality profile '{pname}' not found"
                )));
            }
        } else {
            profiles
                .first()
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "default".into())
        };
        let root_folder_path = body
            .get("rootFolderPath")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.media_cfg().movie_root);
        let safe_title = crate::sanitize_filename(&title);
        let folder_name = match year {
            Some(y) if y > 0 => format!("{safe_title} ({y})"),
            _ => safe_title,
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
                let _ = mgr
                    .radarr_compat_search_movie_with_intent(
                        &id_clone,
                        IndexerSearchIntent::BacklogHunt,
                    )
                    .await;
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
                    let files = self.db.list_media_files(Some(item.id.clone())).await?;
                    let bindings = self.db.list_transfer_bindings_for_item(&item.id).await?;
                    // Preflight every seed lock before publishing the first file set.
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
                        self.finish_pending_rename(mf, item.kind).await?;
                        let (nlink, same_fs) = tokio::task::spawn_blocking(move || -> Result<_> {
                            Ok((
                                StorageEngine::inspect_file(&src_path)?.nlink,
                                StorageEngine::same_filesystem(&src_path, &dest_clone)?,
                            ))
                        })
                        .await
                        .map_err(|e| MonarrError::Internal(e.to_string()))??;
                        let hnr_locked = mf.source_info_hash.as_ref().is_some_and(|h| {
                            bindings
                                .iter()
                                .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
                        });
                        let verdict = build_safety_verdict(nlink, hnr_locked);
                        if hnr_locked || (!verdict.safe_to_delete_file && !same_fs) {
                            return Err(MonarrError::Policy(format!(
                                "cannot move protected file '{}' ({})",
                                mf.path.display(),
                                verdict.reasons.join("; ")
                            )));
                        }
                        planned_moves.push((mf.clone(), dest_path));
                    }
                    for (mf, dest_path) in planned_moves {
                        if mf.path == dest_path {
                            continue;
                        }
                        self.publish_video_rename(&item.id, &mf.id, &mf.path, &dest_path)
                            .await?;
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
        let report = self
            .delete_catalog_item_with_files(
                &item.id,
                crate::tv_automation::CatalogDeleteOptions {
                    delete_files,
                    add_import_exclusion,
                    ..Default::default()
                },
            )
            .await?;
        Ok(json!({
            "deleted": report.deleted,
            "id": id,
            "catalog_item_id": report.catalog_item_id,
            "files_deleted": report.files_deleted,
            "files_preserved_for_safety": report.files_skipped_protected,
            "exclusion_added": report.exclusion_added,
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

        let badges = self
            .db
            .monarr_verified_files(
                &file_compat_entries
                    .iter()
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>(),
            )
            .await?;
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
                    mf.is_monarr_verified(&badges),
                    fid,
                    mcid,
                    &mf,
                    det,
                    &profile,
                ));
            }
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_file_update_batch(
        &self,
        updates: Vec<(u64, Value)>,
    ) -> Result<Vec<Value>> {
        self.ensure_domain_mutation_allowed(
            MediaKind::Movie,
            "radarr_compat_movie_file_update_batch",
        )?;
        validate_file_update_batch_envelope(&updates)?;

        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let item_by_id: HashMap<String, CatalogItem> = items
            .into_iter()
            .filter(|it| it.kind == MediaKind::Movie && !it.kind.is_restricted())
            .map(|it| (it.id.clone(), it))
            .collect();
        let item_compat_entries: Vec<(String, Option<u64>)> = item_by_id
            .values()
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

        let active_files = self.db.list_media_files_for_kind(MediaKind::Movie).await?;
        let file_compat_entries: Vec<(String, Option<u64>)> = active_files
            .iter()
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
        let files_by_internal_id: HashMap<String, MediaFileEntry> = active_files
            .into_iter()
            .map(|mf| (mf.id.clone(), mf))
            .collect();
        let details_by_item = self
            .db
            .list_media_file_details_for_kind(MediaKind::Movie)
            .await
            .unwrap_or_default();
        let mut details_by_file_id: HashMap<String, MediaFileDetailsRow> = HashMap::new();
        for rows in details_by_item.into_values() {
            for row in rows {
                details_by_file_id.insert(row.media_file_id.clone(), row);
            }
        }

        let now = Utc::now();
        struct PreparedMovieUpdate {
            fid: u64,
            movie_cid: u64,
            mf: MediaFileEntry,
            row: MediaFileDetailsRow,
            profile: ArrQualityProfile,
        }
        let mut prepared = Vec::with_capacity(updates.len());
        let mut rows_to_upsert = Vec::with_capacity(updates.len());

        for (fid, payload) in updates {
            let internal_id =
                if let Some(mapped) = self.db.resolve_compat_id("radarr", "file", fid).await? {
                    mapped
                } else if let Some((iid, _)) = file_compat_ids.iter().find(|(_, &cid)| cid == fid) {
                    iid.clone()
                } else {
                    files_by_internal_id
                        .values()
                        .find(|mf| Self::radarr_movie_file_preferred_id(mf) == fid)
                        .map(|mf| mf.id.clone())
                        .ok_or_else(|| {
                            MonarrError::NotFound(format!("radarr moviefile {fid} not found"))
                        })?
                };
            let mf = files_by_internal_id
                .get(&internal_id)
                .cloned()
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("radarr moviefile {fid} not found"))
                })?;
            let item = item_by_id.get(&mf.catalog_item_id).ok_or_else(|| {
                MonarrError::NotFound(format!("radarr moviefile {fid} not found"))
            })?;
            let movie_cid = item_compat_ids
                .get(&item.id)
                .copied()
                .unwrap_or_else(|| radarr_compat_movie_id_preferred(item));
            let existing = details_by_file_id.get(&mf.id);
            let path_str = mf.path.to_string_lossy().to_string();
            let rel_path = mf
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            let obj = payload
                .as_object()
                .ok_or_else(|| MonarrError::Parse("moviefile payload must be an object".into()))?;
            validate_immutable_file_fields(
                obj,
                &ImmutableFileExpectations {
                    path: &path_str,
                    relative_path: Some(&rel_path),
                    original_file_path: existing.and_then(|d| d.original_file_path.as_deref()),
                    size: mf.size_bytes,
                    series_id: None,
                    movie_id: Some(movie_cid),
                    artist_id: None,
                    album_id: None,
                    season_number: None,
                    episode_ids: None,
                    media_info: None,
                    audio_tags: None,
                },
            )?;
            let _ = validate_optional_indexer_flags(obj)?;

            let mut row = existing.cloned().unwrap_or_else(|| {
                let parsed = parse_movie_title(&path_str);
                MediaFileDetailsRow {
                    media_file_id: mf.id.clone(),
                    node_ids: Vec::new(),
                    quality_json: serde_json::to_value(&parsed.quality)
                        .unwrap_or_else(|_| json!({})),
                    custom_formats_json: json!([]),
                    release_group: None,
                    scene_name: None,
                    edition: None,
                    languages_json: json!([{ "id": 1, "name": "English" }]),
                    original_file_path: None,
                    updated_at: now,
                }
            });

            if let Some(q_val) = obj.get("quality").filter(|v| !v.is_null()) {
                let parsed_qm = parse_validated_video_quality(q_val, true)?;
                row.quality_json = serde_json::to_value(&parsed_qm)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
            }
            if let Some(l_val) = obj.get("languages").filter(|v| !v.is_null()) {
                row.languages_json = parse_validated_languages(l_val)?;
            }
            if let Some(rg) = validate_optional_file_meta_string(obj, "releaseGroup", 128)? {
                row.release_group = rg;
            }
            if let Some(sn) = validate_optional_file_meta_string(obj, "sceneName", 256)? {
                row.scene_name = sn;
            }
            if let Some(ed) = validate_optional_file_meta_string(obj, "edition", 128)? {
                row.edition = ed;
            }
            row.updated_at = now;

            let profile = Self::resolve_arr_quality_profile_from_rows(
                MediaKind::Movie,
                &item.quality_profile,
                &profiles,
                &qdefs,
            );
            rows_to_upsert.push(row.clone());
            prepared.push(PreparedMovieUpdate {
                fid,
                movie_cid,
                mf,
                row,
                profile,
            });
        }

        self.db
            .upsert_media_file_details_batch(&rows_to_upsert)
            .await?;

        let badges = self
            .db
            .monarr_verified_files(&prepared.iter().map(|p| p.mf.id.clone()).collect::<Vec<_>>())
            .await?;
        let out = prepared
            .into_iter()
            .map(|p| {
                Self::radarr_movie_file_to_json_with_id(
                    p.mf.is_monarr_verified(&badges),
                    p.fid,
                    p.movie_cid,
                    &p.mf,
                    Some(&p.row),
                    &p.profile,
                )
            })
            .collect();
        Ok(out)
    }

    pub async fn lidarr_compat_track_file_update_batch(
        &self,
        updates: Vec<(u64, Value)>,
    ) -> Result<Vec<Value>> {
        self.ensure_domain_mutation_allowed(
            MediaKind::Music,
            "lidarr_compat_track_file_update_batch",
        )?;
        validate_file_update_batch_envelope(&updates)?;

        let items = self.db.list_catalog_items(Some(MediaKind::Music)).await?;
        let item_by_id: HashMap<String, CatalogItem> = items
            .into_iter()
            .filter(|it| it.kind == MediaKind::Music && !it.kind.is_restricted())
            .map(|it| (it.id.clone(), it))
            .collect();

        let mut active_files = self.db.list_media_files_for_kind(MediaKind::Music).await?;
        active_files.sort_by(|a, b| a.id.cmp(&b.id));
        let file_compat_entries: Vec<(String, Option<u64>)> = active_files
            .iter()
            .map(|mf| (mf.id.clone(), None))
            .collect();
        let file_compat_ids = self
            .db
            .get_or_assign_compat_ids_batch("lidarr", "track_file", &file_compat_entries)
            .await
            .unwrap_or_default();
        let files_by_internal_id: HashMap<String, MediaFileEntry> = active_files
            .into_iter()
            .map(|mf| (mf.id.clone(), mf))
            .collect();
        let details_by_item = self
            .db
            .list_media_file_details_for_kind(MediaKind::Music)
            .await
            .unwrap_or_default();
        let mut details_by_file_id: HashMap<String, MediaFileDetailsRow> = HashMap::new();
        for rows in details_by_item.into_values() {
            for row in rows {
                details_by_file_id.insert(row.media_file_id.clone(), row);
            }
        }

        let mut nodes_by_item: HashMap<String, Vec<CatalogNode>> = HashMap::new();
        let now = Utc::now();

        struct PreparedTrackUpdate {
            fid: u64,
            artist_cid: u64,
            album_cid: u64,
            mf: MediaFileEntry,
            row: MediaFileDetailsRow,
            cutoff_met: bool,
        }
        let mut prepared = Vec::with_capacity(updates.len());
        let mut rows_to_upsert = Vec::with_capacity(updates.len());

        for (fid, payload) in updates {
            let internal_id = if let Some(mapped) = self
                .db
                .resolve_compat_id("lidarr", "track_file", fid)
                .await?
            {
                mapped
            } else if let Some((iid, _)) = file_compat_ids.iter().find(|(_, &cid)| cid == fid) {
                iid.clone()
            } else {
                return Err(MonarrError::NotFound(format!(
                    "lidarr trackfile {fid} not found"
                )));
            };
            let mf = files_by_internal_id
                .get(&internal_id)
                .cloned()
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("lidarr trackfile {fid} not found"))
                })?;
            let item = item_by_id.get(&mf.catalog_item_id).ok_or_else(|| {
                MonarrError::NotFound(format!("lidarr trackfile {fid} not found"))
            })?;
            let artist_cid = self
                .db
                .get_or_assign_compat_id("lidarr", "artist", &item.id, None)
                .await?;
            let existing = details_by_file_id.get(&mf.id);

            if !nodes_by_item.contains_key(&item.id) {
                let nodes = self
                    .db
                    .list_catalog_nodes(&item.id)
                    .await
                    .unwrap_or_default();
                nodes_by_item.insert(item.id.clone(), nodes);
            }
            let item_nodes = nodes_by_item
                .get(&item.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let node_by_id: HashMap<&str, &CatalogNode> =
                item_nodes.iter().map(|n| (n.id.as_str(), n)).collect();
            let linked_track = existing
                .and_then(|d| {
                    d.node_ids
                        .iter()
                        .find_map(|nid| node_by_id.get(nid.as_str()).copied())
                })
                .filter(|n| n.node_kind == CatalogNodeKind::Track);
            let linked_album = linked_track.and_then(|track| {
                let mut cur = track.parent_node_id.as_deref();
                while let Some(pid) = cur {
                    let Some(parent) = node_by_id.get(pid).copied() else {
                        break;
                    };
                    if parent.node_kind == CatalogNodeKind::Album {
                        return Some(parent);
                    }
                    cur = parent.parent_node_id.as_deref();
                }
                None
            });
            let album_cid = match linked_album {
                Some(album) => {
                    self.db
                        .get_or_assign_compat_id("lidarr", "album", &album.id, None)
                        .await?
                }
                None => 0,
            };
            let cutoff_met = linked_track.map(|n| n.cutoff_met).unwrap_or(true);

            let path_str = mf.path.to_string_lossy().to_string();
            let rel_path = mf
                .path
                .strip_prefix(&item.root_path)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| {
                    mf.path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| path_str.clone())
                });
            let obj = payload
                .as_object()
                .ok_or_else(|| MonarrError::Parse("trackfile payload must be an object".into()))?;
            validate_immutable_file_fields(
                obj,
                &ImmutableFileExpectations {
                    path: &path_str,
                    relative_path: Some(&rel_path),
                    original_file_path: existing.and_then(|d| d.original_file_path.as_deref()),
                    size: mf.size_bytes,
                    series_id: None,
                    movie_id: None,
                    artist_id: Some(artist_cid),
                    album_id: Some(album_cid),
                    season_number: None,
                    episode_ids: None,
                    media_info: None,
                    audio_tags: None,
                },
            )?;
            let _ = validate_optional_indexer_flags(obj)?;

            let mut row = existing.cloned().unwrap_or_else(|| MediaFileDetailsRow {
                media_file_id: mf.id.clone(),
                node_ids: Vec::new(),
                quality_json: json!({}),
                custom_formats_json: json!([]),
                release_group: None,
                scene_name: None,
                edition: None,
                languages_json: json!([]),
                original_file_path: None,
                updated_at: now,
            });
            if let Some(q_val) = obj.get("quality").filter(|v| !v.is_null()) {
                row.quality_json = parse_validated_audio_quality(q_val)?;
            }
            if let Some(l_val) = obj.get("languages").filter(|v| !v.is_null()) {
                row.languages_json = parse_validated_languages(l_val)?;
            }
            if let Some(rg) = validate_optional_file_meta_string(obj, "releaseGroup", 128)? {
                row.release_group = rg;
            }
            if let Some(sn) = validate_optional_file_meta_string(obj, "sceneName", 256)? {
                row.scene_name = sn;
            }
            if let Some(ed) = validate_optional_file_meta_string(obj, "edition", 128)? {
                row.edition = ed;
            }
            row.updated_at = now;

            rows_to_upsert.push(row.clone());
            prepared.push(PreparedTrackUpdate {
                fid,
                artist_cid,
                album_cid,
                mf,
                row,
                cutoff_met,
            });
        }

        self.db
            .upsert_media_file_details_batch(&rows_to_upsert)
            .await?;

        let mut out = Vec::with_capacity(prepared.len());
        for p in prepared {
            let mut obj = serde_json::Map::new();
            obj.insert("id".to_owned(), json!(p.fid));
            obj.insert("artistId".to_owned(), json!(p.artist_cid));
            obj.insert("albumId".to_owned(), json!(p.album_cid));
            obj.insert("path".to_owned(), json!(p.mf.path.to_string_lossy()));
            obj.insert(
                "size".to_owned(),
                json!(i64::try_from(p.mf.size_bytes).unwrap_or(i64::MAX)),
            );
            obj.insert("dateAdded".to_owned(), json!(p.mf.imported_at.to_rfc3339()));
            obj.insert(
                "customFormats".to_owned(),
                p.row.custom_formats_json.clone(),
            );
            obj.insert("qualityCutoffNotMet".to_owned(), json!(!p.cutoff_met));
            if let Some(sn) = p
                .row
                .scene_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("sceneName".to_owned(), json!(sn));
            }
            if let Some(rg) = p
                .row
                .release_group
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("releaseGroup".to_owned(), json!(rg));
            }
            if let Some(ed) = p
                .row
                .edition
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("edition".to_owned(), json!(ed));
            }
            if p.row
                .quality_json
                .as_object()
                .is_some_and(|m| !m.is_empty())
            {
                obj.insert("quality".to_owned(), p.row.quality_json.clone());
            }
            if p.row
                .languages_json
                .as_array()
                .is_some_and(|a| !a.is_empty())
            {
                obj.insert("languages".to_owned(), p.row.languages_json.clone());
            }
            out.push(Value::Object(obj));
        }
        Ok(out)
    }

    #[cfg(feature = "movies")]
    pub async fn movie_file_delete_strict(
        &self,
        media_file_id: &str,
        force_delete_protected: bool,
    ) -> Result<Value> {
        let _publication = self.lock_transfer_publication().await;
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "movie_file_delete")?;
        let mf = self
            .db
            .get_media_file(media_file_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("movie file '{media_file_id}' not found"))
            })?;
        self.require_clear_catalog_identity(&mf.catalog_item_id)
            .await?;
        let mf_path = mf.path.clone();
        let inspect = tokio::task::spawn_blocking(move || StorageEngine::inspect_file(&mf_path))
            .await
            .map_err(|e| MonarrError::Internal(format!("movie file inspect task failed: {e}")))?
            .map_err(|e| {
                MonarrError::Policy(format!(
                    "refusing movie file delete; unable to inspect '{}': {e}",
                    mf.path.display()
                ))
            })?;
        let verdict = crate::catalog_seeding::CatalogDeleteGuard::load(
            self,
            std::slice::from_ref(&mf.catalog_item_id),
        )
        .await?
        .require_complete()?
        .verdict(&mf, inspect.nlink);
        if !verdict.safe_to_delete_file {
            return Err(MonarrError::Policy(format!(
                "refusing protected movie file delete '{}': {}",
                mf.path.display(),
                verdict.reasons.join("; ")
            )));
        }
        let roots = self.configured_media_roots(MediaKind::Movie);
        self.remove_catalog_output(&mf, &roots, force_delete_protected)
            .await?;
        if self.db.delete_media_file(&mf.id).await? != 1 {
            return Err(MonarrError::Policy(
                "movie ownership changed during removal".into(),
            ));
        }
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
        let _publication = self.lock_transfer_publication().await;
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "movie_file_delete")?;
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
        self.require_clear_catalog_identity(&mf.catalog_item_id)
            .await?;
        let mf_path = mf.path.clone();
        let inspect = tokio::task::spawn_blocking(move || StorageEngine::inspect_file(&mf_path))
            .await
            .map_err(|e| MonarrError::Internal(format!("movie file inspect task failed: {e}")))?
            .map_err(|e| {
                MonarrError::Policy(format!(
                    "refusing movie file delete; unable to inspect '{}': {e}",
                    mf.path.display()
                ))
            })?;
        let verdict = crate::catalog_seeding::CatalogDeleteGuard::load(
            self,
            std::slice::from_ref(&mf.catalog_item_id),
        )
        .await?
        .require_complete()?
        .verdict(&mf, inspect.nlink);
        let roots = self.configured_media_roots(MediaKind::Movie);
        let changed = if verdict.safe_to_delete_file {
            self.remove_catalog_output(&mf, &roots, false).await?;
            self.db.delete_media_file(&mf.id).await?
        } else {
            self.db.mark_media_file_superseded(&mf.id).await?
        };
        if changed != 1 {
            return Err(MonarrError::Policy(
                "movie ownership changed during removal".into(),
            ));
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
            "reasons": verdict.reasons,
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
        let transfer_holds = self.db.list_transfer_holds().await.unwrap_or_default();
        let mut binding_map: HashMap<String, Vec<&TransferBinding>> =
            HashMap::with_capacity(bindings.len());
        for b in &bindings {
            if b.blocklisted || b.state == TransferBindingState::Blocklisted {
                continue;
            }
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
        let mut observations = Vec::new();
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
                    .find(|b| {
                        b.state != TransferBindingState::Held
                            && item_map.contains_key(&b.catalog_item_id)
                    })
                    .or_else(|| {
                        list.iter()
                            .copied()
                            .find(|b| item_map.contains_key(&b.catalog_item_id))
                    })
                    .or_else(|| {
                        list.iter()
                            .copied()
                            .find(|b| b.state != TransferBindingState::Held)
                    })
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
            let matched_binding = binding.filter(|_| matched_item.is_some());
            observations.push(crate::tv_automation::QueueSelection::from_row(
                &t,
                matched_binding,
            ));
            matched_rows.push((
                t,
                matched_item.map(|it| it.id.clone()),
                matched_binding.map(|b| (b.id.clone(), b.state)),
            ));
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
        for (t, matched_item_id, matched_binding_meta) in matched_rows {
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
            let durable_hold = matched_binding_meta
                .as_ref()
                .and_then(|(bid, _)| transfer_holds.get(bid));
            let is_held = durable_hold.is_some()
                || matched_binding_meta
                    .as_ref()
                    .is_some_and(|(_, st)| *st == TransferBindingState::Held);
            let mut rec = json!({
                "id": deterministic_compat_id(&t.info_hash, 1),
                "movieId": movie_cid,
                "title": t.name,
                "size": t.total_bytes,
                "sizeleft": size_left,
                "status": if t.progress >= 1.0 { "completed" } else { "downloading" },
                "trackedDownloadStatus": if is_held { "warning" } else { "ok" },
                "trackedDownloadState": if is_held {
                    "importBlocked"
                } else if t.progress >= 1.0 {
                    "importPending"
                } else {
                    "downloading"
                },
                "protocol": if t.backend == monarr_core::TransferBackendKind::Usenet {"usenet"} else {"torrent"},
                "downloadClientInstance": t.instance_id,
                "indexer": t.tracker_domain,
                "downloadId": t.info_hash.to_ascii_uppercase(),
                "quality": quality_json_for_compat(MediaKind::Movie, &parsed.quality),
            });
            if is_held {
                let code = durable_hold
                    .and_then(|h| h.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("import_held");
                let reason = durable_hold
                    .and_then(|h| h.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("Import held pending operator review.");
                if let Some(obj) = rec.as_object_mut() {
                    obj.insert("errorMessage".to_owned(), json!(reason));
                    obj.insert(
                        "statusMessages".to_owned(),
                        json!([{ "title": code, "messages": [reason] }]),
                    );
                }
            }
            records.push(rec);
        }
        self.assign_queue_ids(MediaKind::Movie, &mut records, observations)
            .await?;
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
        let records = self.wanted_movie_records(cutoff).await?;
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
    async fn wanted_movie_records(&self, cutoff: bool) -> Result<Vec<Value>> {
        let profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Movie))
            .await?;
        let mut records = Vec::new();
        if cutoff {
            let rows = self.db.list_wanted_cutoff_movie_files().await?;
            let qdefs = self
                .db
                .list_quality_definitions(MediaKind::Movie)
                .await
                .unwrap_or_default();
            for (row, _) in
                crate::sonarr_radarr::select_unmet_cutoff_movie_rows(rows, &profiles, &qdefs)
            {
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
                .await?
                .into_iter()
                .map(|f| f.catalog_item_id)
                .collect();
            for it in movies {
                if !it.monitored {
                    continue;
                }
                let meta = RadarrMovieMeta::from_catalog_item(&it);
                if !RadarrDomain::can_search_missing_item(&it, &meta, now) {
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
        Ok(records)
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_calendar(
        &self,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
    ) -> Result<Value> {
        self.radarr_compat_calendar_filtered(start, end, true).await
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_calendar_filtered(
        &self,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        include_unmonitored: bool,
    ) -> Result<Value> {
        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Movie))
            .await?;
        let mut out = Vec::new();
        for it in items {
            if !include_unmonitored && !it.monitored {
                continue;
            }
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
        self.radarr_compat_search_movie_with_intent(item_id, IndexerSearchIntent::Interactive)
            .await
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_search_movie_with_intent(
        &self,
        item_id: &str,
        intent: IndexerSearchIntent,
    ) -> Result<Value> {
        let rep = if intent == IndexerSearchIntent::Interactive {
            self.interactive_search(
                item_id,
                InteractiveSearchRequest {
                    node_id: None,
                    season: None,
                    profile: None,
                    user_invoked: Some(true),
                    ..Default::default()
                },
            )
            .await?
        } else {
            self.backlog_search(
                item_id,
                InteractiveSearchRequest {
                    node_id: None,
                    season: None,
                    profile: None,
                    user_invoked: Some(false),
                    ..Default::default()
                },
            )
            .await?
        };
        let reserved = self.movie_rss_reserved(&rep.item.id).await?;
        let rep_empty = rep.results.is_empty();
        if let Some(best) = rep
            .results
            .into_iter()
            .find(|r| r.approved && !reserved.blocks_candidate(&r.candidate.title, &[]))
        {
            let (_, eval) = self
                .review_manual_grab(&rep.item.id, &best.candidate, None, Vec::new(), false)
                .await?;
            let _dispatch_guard = self.lock_item_dispatch(&rep.item.id).await;
            if self
                .movie_rss_reserved(&rep.item.id)
                .await?
                .blocks_candidate(&best.candidate.title, &[])
            {
                return Ok(json!({ "grabbed": false, "reason": "reserved" }));
            }
            let binding = crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
                .scope(
                    intent,
                    self.grab_candidate_for_item(
                        &rep.item.id,
                        Vec::new(),
                        &best.candidate,
                        &eval,
                        Some(self.media_cfg().movie_download_category),
                    ),
                )
                .await?;
            return Ok(json!({
                "grabbed": true,
                "info_hash": binding.info_hash,
                "release_title": binding.release_title,
            }));
        }
        let deferred_all = crate::sonarr_radarr::catalog_review::search_report_deferred_all(
            &rep.queried_indexers,
            &rep.errors,
            rep_empty,
        );
        if deferred_all {
            return Ok(json!({ "grabbed": false, "deferred": true }));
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
            .search_quality_profile(MediaKind::Movie, &item.quality_profile)
            .await?;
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
                !b.blocklisted
                    && matches!(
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

        let decisions = crate::sonarr_radarr::evaluate_movie_candidates_band_aware(
            &item,
            std::slice::from_ref(&cand),
            &files,
            &file_details,
            &profile,
            &custom_formats,
            &delay_profile,
            &release_profiles,
            &item_tags,
            &blocklisted_hashes,
            &blocklisted_titles,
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
        let _dispatch_guard = self.lock_item_dispatch(&item.id).await;
        if self
            .movie_rss_reserved(&item.id)
            .await?
            .blocks_candidate(&cand.title, &[])
        {
            return Ok(json!([{
                "approved": false,
                "rejections": ["Release already reserved or in queue"],
            }]));
        }
        let binding = crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
            .scope(
                IndexerSearchIntent::RssSync,
                self.grab_candidate_for_item(
                    &item.id,
                    Vec::new(),
                    &cand,
                    &eval,
                    Some(self.media_cfg().movie_download_category),
                ),
            )
            .await?;
        Ok(json!([{
            "approved": true,
            "rejections": [],
            "infoHash": binding.info_hash,
        }]))
    }

    pub(crate) fn command_scan_path(&self, body: &Value, name: &str) -> Result<PathBuf> {
        let path = body
            .get("path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .ok_or_else(|| MonarrError::Parse(format!("{name} missing 'path'")))?;
        if !path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(MonarrError::Policy(format!(
                "{name} requires an absolute path without '..'"
            )));
        }
        if is_forbidden_system_scan_path(&path) {
            return Err(MonarrError::Policy(format!(
                "{name} rejected restricted path '{}'",
                path.display()
            )));
        }
        if path.is_symlink() || !path.exists() {
            return Err(MonarrError::Policy(format!(
                "{name} requires an existing, non-link path"
            )));
        }
        let roots = self.storage_download_roots();
        if !roots.is_empty() {
            crate::ensure_path_within_roots_sync(&path, &roots, name)?;
        }
        Ok(path)
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_execute_command(&self, body: &Value) -> Result<Value> {
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing command 'name'".into()))?;
        let cmd_norm = name.trim().to_ascii_lowercase();
        let preview_only = command_preview(body, &cmd_norm)?;
        match cmd_norm.as_str() {
            "rsssync" => {
                let rep = self
                    .run_movie_rss_sync_cycle(preview_only.then_some(true))
                    .await?;
                Ok(json!({ "rss_sync": rep }))
            }
            "refreshmovie" | "moviessearch" | "renamemovie" => {
                let ids = command_target_ids(body, "movieId", "movieIds")?;
                let mut targets = Vec::new();
                for id in ids {
                    if cmd_norm == "renamemovie" {
                        targets.push(self.resolve_unambiguous_radarr_movie_item(id).await?);
                    } else {
                        targets.push(self.resolve_radarr_movie_item(id).await?);
                    }
                }
                let mut results = Vec::new();
                match cmd_norm.as_str() {
                    "refreshmovie" => {
                        for it in targets {
                            results.push(self.refresh_movie_metadata(Some(&it.id)).await?);
                        }
                        Ok(json!({ "refreshed": results }))
                    }
                    "moviessearch" => {
                        for it in targets {
                            results.push(self.radarr_compat_search_movie(&it.id).await?);
                        }
                        Ok(json!({ "results": results }))
                    }
                    _ if preview_only
                        && body.get("files").is_none()
                        && body.get("fileIds").is_none() =>
                    {
                        for it in targets {
                            results.push(self.preview_rename(&it.id).await?);
                        }
                        Ok(json!({ "status": "preview", "preview": results }))
                    }
                    _ if !preview_only
                        && body.get("dryRun").and_then(Value::as_bool) == Some(false)
                        && body.get("files").is_none()
                        && body.get("fileIds").is_none() =>
                    {
                        self.ensure_domain_mutation_allowed(
                            MediaKind::Movie,
                            "rename_movie_files",
                        )?;
                        for it in targets {
                            results
                                .push(self.rename_movie_files_with_sidecars(&it.id, false).await?);
                        }
                        Ok(json!({ "results": results }))
                    }
                    _ => Err(MonarrError::Parse(
                        "unsupported live or partial movie rename".into(),
                    )),
                }
            }
            "missingmoviessearch" | "cutoffunmetmoviessearch" => {
                let cutoff = cmd_norm == "cutoffunmetmoviessearch";
                // Snapshot all targets before grabs can change the wanted list.
                let records = self.wanted_movie_records(cutoff).await?;
                let mut results = Vec::with_capacity(records.len());
                for rec in records {
                    let id = rec["id"].as_u64().ok_or_else(|| {
                        MonarrError::Database("wanted movie missing compatibility ID".into())
                    })?;
                    let it = self.resolve_radarr_movie_item(id).await?;
                    results.push(
                        self.radarr_compat_search_movie_with_intent(
                            &it.id,
                            IndexerSearchIntent::BacklogHunt,
                        )
                        .await?,
                    );
                }
                Ok(json!({ "results": results }))
            }
            "downloadedmoviesscan" => {
                if !preview_only {
                    self.ensure_domain_mutation_allowed(
                        MediaKind::Movie,
                        "downloaded_movies_scan",
                    )?;
                }
                let path = self.command_scan_path(body, name)?;
                let preview = self
                    .manual_import_preview(&path, Some(MediaKind::Movie))
                    .await?;
                if preview_only {
                    return Ok(json!({ "status": "preview", "scan": preview }));
                }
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
                            .get("releaseTitle")
                            .or_else(|| rec.get("name"))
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
            "rescanmovie" => {
                if body.get("path").is_some()
                    || (body.get("movieId").is_none() && body.get("movieIds").is_none())
                {
                    return Err(MonarrError::Parse(format!(
                        "unsupported radarr command '{name}'"
                    )));
                }
                let ids = command_target_ids(body, "movieId", "movieIds")?;
                if ids.len() != 1 {
                    return Err(MonarrError::Parse(format!(
                        "unsupported radarr command '{name}'"
                    )));
                }
                let item = self.resolve_unambiguous_radarr_movie_item(ids[0]).await?;
                if !preview_only && crate::movie_owner_import::pilot(&item)? {
                    return Err(monarr_core::movie_owner::denied());
                }
                let scan = self.rescan_video_item(&item, preview_only).await?;
                if preview_only {
                    Ok(json!({ "status": "preview", "scan": scan }))
                } else {
                    Ok(json!({ "scan": scan }))
                }
            }
            _ => {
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
            custom_format_score: cf_score,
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
        self.import_movie_with_nodes(
            item_id,
            source_path,
            release_title,
            source_info_hash,
            mediainfo_override,
            &[],
        )
        .await
    }

    #[cfg(feature = "movies")]
    pub(crate) async fn import_movie_with_nodes(
        &self,
        item_id: &str,
        source_path: &Path,
        release_title: &str,
        source_info_hash: Option<String>,
        mediainfo_override: Option<MediaInfoSummary>,
        node_ids: &[String],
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
        let pilot = crate::movie_owner_import::pilot(&item)?;
        if pilot && crate::IMPORT_BINDING.try_with(|_| ()).is_err() {
            return Err(MonarrError::Policy(
                "the reserved movie requires its verified download".into(),
            ));
        }

        if !node_ids.is_empty() {
            let nodes = self.db.list_catalog_nodes(item_id).await?;
            if node_ids.len() != 1
                || !nodes.iter().any(|n| {
                    n.id == node_ids[0] && n.node_kind == monarr_core::CatalogNodeKind::Edition
                })
            {
                return Err(MonarrError::Policy(
                    "ambiguous movie edition mapping".into(),
                ));
            }
        }
        let source_stamp = self.catalog_source(item.kind, source_path).await?;
        let mediainfo_override = match mediainfo_override {
            Some(mi) => Some(mi),
            // A header-only fallback lacks stream data. Keep the canonical
            // parser's codec and dynamic-range hints in that case.
            None => self
                .probe_mediainfo_with_manager_admission(source_path)
                .await
                .ok()
                .filter(|mi| mi.probe_source != "container_header" || mi.video_codec.is_some()),
        };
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
        // Naming templates may propose a new folder. Keep the reviewed
        // movie directory fixed, retaining normal collision-safe naming.
        let dest_path =
            if pilot {
                item.root_path.join(dest_path.file_name().ok_or_else(|| {
                    MonarrError::Policy("movie naming produced no filename".into())
                })?)
            } else {
                dest_path
            };

        let profile = self
            .resolve_arr_quality_profile(item.kind, &item.quality_profile)
            .await;
        let mut details = MediaFileDetailsRow {
            media_file_id: String::new(),
            node_ids: node_ids.to_vec(),
            quality_json: json!(ctx.quality),
            custom_formats_json: json!(ctx.matched_cf_names),
            release_group: ctx.release_group.clone(),
            scene_name: ctx.scene_name.clone(),
            edition: ctx.edition.clone(),
            languages_json: json!(ctx.languages),
            original_file_path: Some(source_path.to_string_lossy().to_string()),
            updated_at: Utc::now(),
        };
        let covered = self
            .plan_replacements(&item, &details, &profile, ctx.custom_format_score)
            .await?;

        let dest_path = self
            .catalog_destination(&item, source_path, dest_path, source_info_hash.as_deref())
            .await?;
        let manual = source_info_hash.is_none();
        let (mf_id, outcome) = self
            .publish_video_import(
                &item,
                source_path,
                source_stamp,
                dest_path.clone(),
                source_info_hash,
                ctx.quality_label.clone(),
                ctx.custom_format_score,
            )
            .await?;
        let now = Utc::now();

        details.media_file_id = mf_id.clone();

        if let Some(ref mi) = ctx.mediainfo {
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
            self.db.save_verified_mediainfo(&mf_id, mi, &fp).await?;
        }
        self.db.upsert_media_file_details(&details).await?;

        recompute_movie_status(&self.db, &mut item, now).await?;

        // Keep downgrade checks above. A pilot must preserve earlier editions.
        let is_upgrade = if pilot {
            false
        } else {
            self.supersede_covered_files(&item, details, covered, &profile)
                .await?
        };
        if manual {
            self.finish_manual_import(&item, source_path, &mf_id)
                .await?;
        }
        let event = MonarrEvent::FileImported {
            catalog_item_id: item.id.clone(),
            kind: item.kind,
            source_path: source_path.to_path_buf(),
            dest_path: dest_path.clone(),
            hardlinked: outcome.hardlinked,
            media_file_id: Some(mf_id.clone()),
            is_upgrade,
            quality_label: Some(ctx.quality_label.clone()),
            release_group: ctx.release_group,
            custom_format_score: Some(ctx.custom_format_score),
            season: None,
            episode: None,
            at: now,
        };
        self.db.record_import_event(&event).await?;
        self.events.publish(event);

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
        if item.kind.is_restricted() {
            return Err(MonarrError::NotFound(format!(
                "catalog item '{item_id}' not found"
            )));
        }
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
            if !dry_run {
                self.finish_pending_rename(f, item.kind).await?;
            }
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
            let inspect_res = StorageEngine::inspect_file(&f.path);
            let mut hnr_locked = f.source_info_hash.as_ref().is_some_and(|h| {
                bindings
                    .iter()
                    .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
            });
            if !hnr_locked {
                if let Some(ref h) = f.source_info_hash {
                    if let Ok(global_b) = self.db.find_transfer_bindings_by_hash(h).await {
                        hnr_locked = global_b.iter().any(|b| b.hnr_protected);
                    }
                }
            }
            if !hnr_locked {
                if let Ok(ref id) = inspect_res {
                    if let Ok(siblings) = self.db.find_sibling_hashes_by_inode(id.dev, id.ino).await
                    {
                        for sib_hash in siblings {
                            if let Ok(sib_b) =
                                self.db.find_transfer_bindings_by_hash(&sib_hash).await
                            {
                                if sib_b.iter().any(|b| b.hnr_protected) {
                                    hnr_locked = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            let (nlink, inspect_failed) = match inspect_res {
                Ok(id) => (id.nlink, false),
                Err(_) => (0, true),
            };
            let verdict = build_safety_verdict(nlink, hnr_locked);
            let safe_to_rename =
                !inspect_failed && !hnr_locked && (verdict.safe_to_delete_file || nlink > 1);
            let same_fs = match (f.path.parent(), proposed.parent()) {
                (Some(a), Some(b)) => StorageEngine::same_filesystem(a, b).unwrap_or(false),
                _ => false,
            };
            let can_rename =
                !inspect_failed && proposed != f.path && (!hnr_locked && (nlink <= 1 || same_fs));
            let block_reason = if inspect_failed {
                Some("inspect_file_failed".to_string())
            } else if hnr_locked {
                Some("hnr_protected".to_string())
            } else if nlink > 1 && !same_fs {
                Some("cross_filesystem_seeding_hardlink".to_string())
            } else if !safe_to_rename {
                verdict.reasons.first().cloned()
            } else {
                None
            };

            let mut applied = false;
            let mut moved_sidecars = 0usize;
            if !dry_run && can_rename {
                moved_sidecars = self
                    .publish_video_rename(&item.id, &f.id, &f.path, &proposed)
                    .await?;
                sidecars_renamed += moved_sidecars;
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
                "sidecarsRenamed": moved_sidecars,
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

        let bindings = self.db.find_transfer_bindings_by_hash(info_hash).await?;
        let mut bound_items: HashSet<&str> = bindings
            .iter()
            .map(|b| b.catalog_item_id.as_str())
            .collect();
        if bound_items.len() > 1 {
            return Ok(MovieTransferFailedOutcome::default());
        }
        let resolved_item_id: Option<String> = if let Some(cid) = catalog_item_id {
            if let Some(&bound_cid) = bound_items.iter().next() {
                if bound_cid != cid {
                    return Ok(MovieTransferFailedOutcome::default());
                }
            }
            Some(cid.clone())
        } else {
            bound_items.drain().next().map(ToOwned::to_owned)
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
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "handle_movie_transfer_failed")?;

        let mut outcome = MovieTransferFailedOutcome {
            handled: true,
            catalog_item_id: Some(item.id.clone()),
            ..Default::default()
        };
        if !self.failed_search_root_available(&item).await {
            outcome.retry_skipped_reason = Some("library_root_unavailable".to_string());
            return Ok(outcome);
        }

        let now = Utc::now();
        let need_mark_bindings =
            (*should_blocklist || *already_blocklisted) && bindings.iter().any(|b| !b.blocklisted);
        let blocklist_entry =
            (*should_blocklist && !*already_blocklisted).then(|| BlocklistEntryRow {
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
            });
        outcome.retry_skipped_reason = if !*auto_retry {
            Some("auto_retry_disabled".into())
        } else if !item.monitored {
            Some("movie_unmonitored".into())
        } else if !RadarrDomain::can_search_missing_item(
            &item,
            &RadarrMovieMeta::from_catalog_item(&item),
            now,
        ) {
            Some("movie_not_available".into())
        } else if !self.torrent_repair_enabled(&item) {
            Some("automation_disabled_or_out_of_scope".into())
        } else {
            None
        };
        let (inserted, _, plan) = self
            .db
            .commit_catalog_failure(
                blocklist_entry,
                info_hash,
                &item.id,
                release_title,
                reason,
                need_mark_bindings,
                if outcome.retry_skipped_reason.is_none() {
                    vec![None]
                } else {
                    Vec::new()
                },
            )
            .await?;
        if inserted {
            outcome.blocklisted_inserted = true;
            self.events.publish(MonarrEvent::ReleaseBlocklisted {
                info_hash: info_hash.clone(),
                catalog_item_id: Some(item.id.clone()),
                release_title: release_title.clone(),
                reason: reason.clone(),
                at: now,
            });
        }
        outcome.retries_in_window = plan.used;
        if let Some(id) = plan.id {
            outcome.retry_triggered = Box::pin(self.run_torrent_repair(&id)).await?;
        } else if outcome.retry_skipped_reason.is_none() {
            outcome.retry_skipped_reason = Some(
                if plan.skipped_cap > 0 {
                    "retry_budget_exhausted"
                } else {
                    "duplicate_failed_transfer"
                }
                .to_string(),
            );
        }
        Ok(outcome)
    }

    /// Provision or 4K-upgrade a requested movie (shared by Discover, Import Lists, and Requests)
    /// without clobbering existing 1080p files when switching an existing movie to a 4K profile.
    #[cfg(feature = "movies")]
    pub async fn provision_requested_movie(
        &self,
        req: ProvisionMovieRequest,
    ) -> Result<ProvisionMovieOutcome> {
        self.provision_requested_movie_with_intent(req, IndexerSearchIntent::BacklogHunt)
            .await
    }

    #[cfg(feature = "movies")]
    pub async fn provision_requested_movie_with_intent(
        &self,
        req: ProvisionMovieRequest,
        search_intent: IndexerSearchIntent,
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
                    upgraded_profile = true;
                }
                if upgraded_profile || existing.metadata_json["allow_dual_version"] != true {
                    existing.metadata_json["allow_dual_version"] = json!(true);
                    existing.updated_at = Utc::now();
                    self.db.upsert_catalog_item(&existing).await?;
                }
            }
            let meta = RadarrMovieMeta::from_catalog_item(&existing);
            let available_now = RadarrDomain::can_search_missing_item(&existing, &meta, Utc::now());
            let search_triggered = if req.search_now && available_now && upgraded_profile {
                self.radarr_compat_search_movie_with_intent(&existing.id, search_intent)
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
        let mut item = match self.db.get_catalog_item(&catalog_item_id).await? {
            Some(it) => it,
            None => {
                let cid = added
                    .get("id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| MonarrError::NotFound(catalog_item_id.clone()))?;
                self.resolve_radarr_movie_item(cid).await?
            }
        };
        if req.is_4k {
            item.metadata_json["allow_dual_version"] = json!(true);
            item.updated_at = Utc::now();
            self.db.upsert_catalog_item(&item).await?;
        }
        let meta = RadarrMovieMeta::from_catalog_item(&item);
        let available_now = RadarrDomain::can_search_missing_item(&item, &meta, Utc::now());
        let search_triggered = if req.search_now && available_now {
            self.radarr_compat_search_movie_with_intent(&item.id, search_intent)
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
        let is_full_sweep = list_id.is_none();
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
            let backoff_key = format!("movie_import_list.backoff.{id}");
            let prev_failures: u32 = if let Some(val) = self.db.get_kv(&backoff_key).await? {
                let next_retry = val
                    .get("next_retry_after")
                    .and_then(Value::as_str)
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.with_timezone(&Utc));
                let failures = val
                    .get("failures")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or(0);
                if is_full_sweep && next_retry.is_some_and(|until| until > started_at) {
                    runs.push(json!({
                        "listId": id,
                        "name": name,
                        "provider": provider,
                        "fetched": 0,
                        "added": 0,
                        "excluded": 0,
                        "skippedBackoff": true,
                        "backoffUntil": next_retry.map(|dt| dt.to_rfc3339()),
                    }));
                    continue;
                }
                failures
            } else {
                0
            };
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
            self.db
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
                .await?;

            let mut add_errors = Vec::new();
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
                match self
                    .provision_requested_movie_with_intent(req, IndexerSearchIntent::BacklogHunt)
                    .await
                {
                    Ok(_) => {
                        owned_tmdb.insert(tid);
                        remaining_budget -= 1;
                        added_count += 1;
                    }
                    Err(err) => {
                        tracing::warn!(
                            list_id = %id,
                            tmdb_id = tid,
                            error = %err,
                            "movie import list item provisioning failed"
                        );
                        add_errors.push(format!("tmdb:{tid}: {err}"));
                    }
                }
            }
            if fetch_error.is_none() && !add_errors.is_empty() {
                fetch_error = Some(add_errors.join("; "));
            }

            let finished_at = Utc::now();
            if fetch_error.is_some() {
                let failures = prev_failures.saturating_add(1);
                let shift = failures.saturating_sub(1).min(5);
                let backoff_secs = 300i64.saturating_mul(1i64 << shift);
                let next_retry = finished_at + Duration::seconds(backoff_secs);
                self.db
                    .set_kv(
                        &backoff_key,
                        &json!({
                            "failures": failures,
                            "next_retry_after": next_retry.to_rfc3339(),
                            "last_error": fetch_error,
                        }),
                    )
                    .await?;
            } else if prev_failures > 0 {
                self.db.delete_kv(&backoff_key).await?;
            }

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
            self.db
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
                .await?;

            let mut run_obj = json!({
                "listId": id,
                "name": name,
                "provider": provider,
                "fetched": fetched_count,
                "added": added_count,
                "excluded": excluded_count,
                "failedAdds": add_errors.len(),
            });
            if !add_errors.is_empty() {
                run_obj["addErrors"] = json!(add_errors);
            }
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
            let (redacted_dl, candidate_json) = redact_release_candidate_json(&r.candidate);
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
                "downloadUrl": redacted_dl,
                "infoHash": r.candidate.info_hash,
                "protocol": r.candidate.protocol,
                "seeders": r.candidate.seeders,
                "leechers": r.candidate.leechers,
                "movieId": movie_compat_id,
                "candidate": candidate_json,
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
            policy_revision: None,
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
        let item = self
            .compat_queue_action(MediaKind::Movie, queue_id, remove_from_client, blocklist)
            .await?;
        let redownload_triggered = if skip_redownload {
            false
        } else {
            self.radarr_compat_search_movie(&item)
                .await?
                .get("grabbed")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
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
                    "safeToRename": row.get("safeToRename").and_then(Value::as_bool).unwrap_or(false),
                    "blockReason": row.get("blockReason").cloned().unwrap_or(Value::Null),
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
            let ih = TransferRouter::extract_info_hash_from_request(&req).unwrap();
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
    async fn movie_rss_delay_survives_reopen_and_rechecks_current_policy_and_feed() -> Result<()> {
        movie_rss_delay_fixture(&[MovieDelay::BetterFeed, MovieDelay::EmptyFeed]).await
    }

    #[tokio::test]
    async fn movie_rss_delay_age_rollover_serializes_concurrent_cycles() -> Result<()> {
        movie_rss_delay_fixture(&[MovieDelay::AgeRollover]).await
    }

    enum MovieDelay {
        BetterFeed,
        EmptyFeed,
        AgeRollover,
    }

    async fn movie_rss_delay_fixture(cases: &[MovieDelay]) -> Result<()> {
        let now = Utc::now();
        let feed = |resolution: &str, hash: &str| {
            format!(
                r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel><item>
            <title>Arrival.2016.{resolution}.WEB-DL.DDP5.1.H.264-GRP</title>
            <guid>{resolution}</guid><pubDate>{}</pubDate><link>magnet:?xt=urn:btih:{hash}</link>
            <enclosure url="magnet:?xt=urn:btih:{hash}" length="2500000000" type="application/x-bittorrent" />
            <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
            </item></channel></rss>"#,
                (now - Duration::minutes(10)).to_rfc2822()
            )
        };
        let low = "1111222233334444111122223333444411112222";
        let high = "5555666677778888555566667777888855556666";
        let key = "rss.pending.v1.movie";
        let vault = monarr_core::SecretVault::from_raw_key([42; 32]);
        for case in cases {
            let dir = tempdir()?;
            let path = dir.path().join("state.db");
            let current = Arc::new(Mutex::new(feed("720p", low)));
            let rss = current.clone();
            let app = Router::new().route(
                "/api",
                get(move || async move { rss.lock().unwrap().clone() }),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/api", listener.local_addr()?);
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let backend = Arc::new(MockMovieBackend {
                transfers: Mutex::new(Vec::new()),
                save_root: dir.path().join("downloads"),
            });
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;
            let reopen = || -> Result<(Database, MediaManager)> {
                let db = Database::open(&path)?;
                let events = EventBus::default();
                let mgr = MediaManager::new(
                    MediaConfig {
                        movie_root: dir.path().join("library"),
                        movie_automation_enabled: true,
                        ..Default::default()
                    },
                    ImportMode::Copy,
                    db.clone(),
                    StorageEngine::new(db.clone()),
                    IndexerHub::from_configs(
                        &[build_torznab_indexer(url.clone())],
                        db.clone(),
                        events.clone(),
                    )?,
                    router.clone(),
                    events,
                );
                mgr.set_pending_release_vault(vault.clone());
                Ok((db, mgr))
            };
            let (db, mgr) = reopen()?;
            db.upsert_catalog_item(&CatalogItem{
                id:"arrival".into(),kind:MediaKind::Movie,title:"Arrival".into(),year:Some(2016),external_id:Some("tt2543164".into()),
                monitored:true,quality_profile:"hd-1080p".into(),root_path:dir.path().join("library/Arrival (2016)"),status:"wanted".into(),
                metadata_json:json!({"tmdb_id":329865,"imdb_id":"tt2543164","minimum_availability":"released",
                    "digital_release":(now-Duration::days(30)).to_rfc3339(),"runtime":116}),
                created_at:now,updated_at:now,
            }).await?;
            let delay = |mins| monarr_db::DelayProfileRow {
                id: "wait".into(),
                name: "wait".into(),
                kind: MediaKind::Movie,
                order_index: 0,
                profile_json: json!(DelayProfile {
                    kind: MediaKind::Movie,
                    torrent_delay_mins: mins,
                    bypass_if_highest_quality: false,
                    ..Default::default()
                }),
                updated_at: now,
            };
            db.upsert_delay_profile(&delay(60)).await?;
            assert!(mgr
                .run_movie_rss_sync_cycle(Some(false))
                .await?
                .grabbed
                .is_empty());
            let stored = db.get_kv(key).await?.expect("retained minimum-age release");
            assert!(!stored.to_string().contains("magnet:"));
            drop((db, mgr));
            let (db, mgr) = reopen()?;
            if matches!(case, MovieDelay::AgeRollover) {
                *current.lock().unwrap() = "<rss><channel></channel></rss>".to_owned();
                assert_movie_delay_rollover(&db, &mgr, &backend, &vault, low).await?;
                server.abort();
                continue;
            }
            let better = matches!(case, MovieDelay::BetterFeed);
            *current.lock().unwrap() = feed("1080p", high);
            db.upsert_delay_profile(&delay(5)).await?;
            let preview = mgr.run_movie_rss_sync_cycle(Some(true)).await?;
            assert_eq!(preview.would_grab.len(), 1, "{preview:?}");
            assert!(preview.would_grab[0]["release_title"]
                .as_str()
                .unwrap()
                .contains("1080p"));
            assert_eq!(db.get_kv(key).await?, Some(stored));
            if !better {
                *current.lock().unwrap() = "<rss><channel></channel></rss>".to_owned();
            }
            let result = mgr.run_movie_rss_sync_cycle(Some(false)).await?;
            assert_eq!(result.grabbed.len(), 1, "{result:?}");
            assert_eq!(
                result.grabbed[0]["info_hash"],
                if better { high } else { low }
            );
            assert_eq!(backend.list_transfers().await?.len(), 1);
            server.abort();
        }
        Ok(())
    }

    async fn assert_movie_delay_rollover(
        db: &Database,
        mgr: &MediaManager,
        backend: &MockMovieBackend,
        vault: &monarr_core::SecretVault,
        hash: &str,
    ) -> Result<()> {
        let key = "rss.pending.v1.movie";
        let decrypt = |stored: Value| -> Result<Value> {
            let (bytes, nonce): (Vec<u8>, Vec<u8>) = serde_json::from_value(stored).unwrap();
            let raw = vault.open(key, &bytes, &nonce)?;
            Ok(serde_json::from_str(raw.expose_secret()).unwrap())
        };
        let mut held = decrypt(db.get_kv(key).await?.unwrap())?;
        assert_eq!(held.as_array().unwrap().len(), 1);
        assert_eq!(held[0]["item"], "arrival");
        let original_revision = held[0]["policy_revision"]
            .as_str()
            .expect("held release should record initial policy_revision")
            .to_string();
        assert!(!original_revision.is_empty());
        for eligible in [false, true] {
            if eligible {
                // Radarr reads UTC directly. Age this one persisted release by an
                // hour with its original lifetime and 60-minute policy intact.
                for path in ["/0/candidate/published_at", "/0/due", "/0/expires"] {
                    let stamp = held.pointer_mut(path).expect("held release timestamp");
                    let time: DateTime<Utc> = serde_json::from_value(stamp.clone()).unwrap();
                    *stamp = json!(time - Duration::hours(1));
                }
                db.set_kv(key, &json!(vault.seal(key, &held.to_string())?))
                    .await?;
                mgr.radarr_compat_custom_format_upsert(
                    &json!({
                        "name": "DDP5.1",
                        "includeCustomFormatWhenRenaming": false,
                        "specifications": [{
                            "name": "DDP5.1",
                            "implementation": "ReleaseTitleSpecification",
                            "negate": false,
                            "required": true,
                            "fields": [{ "name": "value", "value": "DDP5\\.1" }]
                        }]
                    }),
                    Some(50),
                )
                .await?;
                let mut profile = ArrQualityProfile::preset("hd-1080p", MediaKind::Movie);
                profile.format_scores.insert("50".into(), 150);
                profile.format_scores.insert("DDP5.1".into(), 150);
                db.upsert_quality_profile(&QualityProfileRow {
                    compat_id: 0,
                    id: "radarr:hd-1080p".into(),
                    name: "hd-1080p".into(),
                    kind: MediaKind::Movie,
                    source_app: Some("radarr".into()),
                    profile_json: serde_json::to_value(&profile).unwrap(),
                    updated_at: Utc::now(),
                })
                .await?;
            }
            let before = db.get_kv(key).await?;
            let preview = mgr.run_movie_rss_sync_cycle(Some(true)).await?;
            assert!(preview.dry_run && preview.errors.is_empty());
            assert_eq!(preview.rss_candidates, 0);
            assert_eq!(preview.matched_movies, 1);
            assert_eq!(preview.would_grab.len(), usize::from(eligible));
            if eligible {
                let rev = preview.would_grab[0]["policy_revision"]
                    .as_str()
                    .expect("would_grab should include policy_revision");
                assert_ne!(rev, original_revision);
                assert_eq!(preview.would_grab[0]["custom_format_score"], 150);
            }
            assert!(preview.grabbed.is_empty());
            assert_eq!(db.get_kv(key).await?, before);
            assert!(backend.list_transfers().await?.is_empty());
            assert!(db.torrent_attempts_for_hash(hash).await?.is_empty());
            assert!(db.list_all_transfer_bindings().await?.is_empty());

            let (a, b) = tokio::join!(
                mgr.run_movie_rss_sync_cycle(Some(false)),
                mgr.run_movie_rss_sync_cycle(Some(false))
            );
            let (a, b) = (a?, b?);
            assert!(a.errors.is_empty() && b.errors.is_empty(), "{a:?} {b:?}");
            assert_eq!(a.rss_candidates + b.rss_candidates, 0);
            let grabs: Vec<_> = a.grabbed.iter().chain(&b.grabbed).collect();
            assert_eq!(grabs.len(), usize::from(eligible), "{a:?} {b:?}");
            let remaining = decrypt(db.get_kv(key).await?.unwrap())?;
            if !eligible {
                assert_eq!(a.matched_movies + b.matched_movies, 2);
                assert!(
                    remaining == held,
                    "delayed reference changed before maturity"
                );
                assert!(backend.list_transfers().await?.is_empty());
                assert!(db.torrent_attempts_for_hash(hash).await?.is_empty());
                continue;
            }
            // The second cycle must find no work, even if the durable
            // submission fence could also prevent a duplicate request.
            assert_eq!(a.matched_movies + b.matched_movies, 1);
            let changed_revision = preview.would_grab[0]["policy_revision"]
                .as_str()
                .expect("would_grab should include policy_revision");
            assert_ne!(changed_revision, original_revision);
            assert_eq!(grabs[0]["info_hash"], hash);
            assert_eq!(
                grabs[0]["release_title"],
                preview.would_grab[0]["release_title"]
            );
            assert_eq!(grabs[0]["policy_revision"], changed_revision);
            assert_eq!(grabs[0]["custom_format_score"], 150);
            assert_eq!(remaining, json!([]));
            let transfers = backend.list_transfers().await?;
            let bindings = db.list_all_transfer_bindings().await?;
            let attempts = db.torrent_attempts_for_hash(hash).await?;
            assert_eq!((transfers.len(), bindings.len(), attempts.len()), (1, 1, 1));
            assert_eq!(bindings[0].catalog_item_id, "arrival");
            assert_eq!(
                bindings[0].grab_explanation["policy_revision"],
                changed_revision
            );
            assert_eq!(bindings[0].grab_cf_score, 150);
            assert_eq!(bindings[0].grab_explanation["custom_format_score"], 150);
            assert_eq!(attempts[0].job_id, bindings[0].id);
            assert_eq!(attempts[0].remote_id.as_ref(), Some(&transfers[0].id));
            assert!(transfers[0].tags.contains(&attempts[0].marker()));
        }
        Ok(())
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
      <link>magnet:?xt=urn:btih:1111222233334444111122223333444411112222</link>
      <enclosure url="magnet:?xt=urn:btih:1111222233334444111122223333444411112222" length="4500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="imdb" value="2543164" />
      <torznab:attr name="tmdbid" value="329865" />
    </item>
    <item>
      <title>Future.Film.2028.1080p.WEB-DL-GRP</title>
      <guid>m2</guid>
      <link>magnet:?xt=urn:btih:5555666677778888555566667777888855556666</link>
      <enclosure url="magnet:?xt=urn:btih:5555666677778888555566667777888855556666" length="4500000000" type="application/x-bittorrent" />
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
                "magnet:?xt=urn:btih:aaaa2222bbbb3333aaaa2222bbbb3333aaaa2222",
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
                "magnet:?xt=urn:btih:aaaa2222bbbb3333aaaa2222bbbb3333aaaa2222",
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
    async fn movie_rss_sync_config_withdrawn_during_search_refuses_grab() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempdir().unwrap();
        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP</title>
      <guid>m1</guid>
      <link>magnet:?xt=urn:btih:1111222233334444111122223333444411112222</link>
      <enclosure url="magnet:?xt=urn:btih:1111222233334444111122223333444411112222" length="4500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="imdb" value="2543164" />
      <torznab:attr name="tmdbid" value="329865" />
    </item>
  </channel>
</rss>"#;
        let gated = Arc::new(AtomicBool::new(false));
        let search_started = Arc::new(tokio::sync::Notify::new());
        let allow_response = Arc::new(tokio::sync::Notify::new());
        let app = Router::new().route(
            "/api",
            get({
                let gated = gated.clone();
                let search_started = search_started.clone();
                let allow_response = allow_response.clone();
                move || async move {
                    if !gated.swap(true, Ordering::SeqCst) {
                        search_started.notify_one();
                        allow_response.notified().await;
                    }
                    rss_xml
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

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
        let initial_cfg = MediaConfig {
            movie_root: movie_root.clone(),
            movie_automation_enabled: true,
            movie_automation_dry_run: false,
            movie_canary_item_ids: vec!["radarr:329865".into()],
            movie_download_category: "movies".into(),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            initial_cfg.clone(),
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

        let sync_task = tokio::spawn({
            let mgr = mgr.clone();
            async move { mgr.run_movie_rss_sync_cycle(None).await }
        });

        search_started.notified().await;
        let mut withdrawn_cfg = initial_cfg;
        withdrawn_cfg.movie_automation_enabled = false;
        withdrawn_cfg.movie_canary_item_ids.clear();
        mgr.update_media_config(withdrawn_cfg);
        allow_response.notify_one();

        let report = sync_task.await.unwrap().unwrap();
        assert!(!report.dry_run);
        assert!(report.grabbed.is_empty(), "{report:?}");
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert!(backend.list_transfers().await.unwrap().is_empty());
        assert!(db.list_all_transfer_bindings().await.unwrap().is_empty());
        server.abort();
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
                files: vec![monarr_core::TransferFile {
                    path: src_v1.clone(),
                    size_bytes: src_v1.metadata().unwrap().len(),
                    verified_bytes: src_v1.metadata().unwrap().len(),
                    progress: 1.0,
                    ..Default::default()
                }],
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

        // A matching title and category alone cannot take ownership.
        assert!(mgr
            .process_completed_transfer("cafe000011112222", &dl_v1)
            .await
            .unwrap()
            .is_empty());
        assert!(db.list_media_files(None).await.unwrap().is_empty());
        mgr.bind_transfer_files("cafe000011112222", "radarr:329865", vec![], vec![])
            .await
            .unwrap();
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
    async fn manual_import_preview_enforces_root_confinement_and_rejects_bdmv_symlinks() {
        let dir = tempdir().unwrap();
        let dl_root = dir.path().join("downloads");
        let movie_root = dir.path().join("Library/movies");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&dl_root).unwrap();
        std::fs::create_dir_all(&movie_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let outside_file = outside.join("secret.m2ts");
        std::fs::write(&outside_file, b"0123456789abcdef").unwrap();

        let bdmv_dir = dl_root.join("DiscMovie (2025)/BDMV");
        let stream_dir = bdmv_dir.join("STREAM");
        std::fs::create_dir_all(&stream_dir).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_file, stream_dir.join("00001.m2ts")).unwrap();
            std::os::unix::fs::symlink(&outside_file, bdmv_dir.join("index.bdmv")).unwrap();
        }
        let real_m2ts = stream_dir.join("00002.m2ts");
        std::fs::write(&real_m2ts, b"real").unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                ..Default::default()
            },
            ImportMode::Copy,
            db,
            storage,
            indexers,
            router,
            events,
        );
        mgr.set_storage_download_roots(vec![dl_root.clone()]);
        mgr.set_storage_media_roots(vec![movie_root]);

        // Outside configured roots, traversal, relative, and forbidden paths must fail closed.
        for bad in [
            outside.as_path(),
            Path::new("relative/inbox"),
            Path::new("/downloads/../etc"),
            Path::new("/etc"),
        ] {
            assert!(
                matches!(
                    mgr.manual_import_preview(bad, Some(MediaKind::Movie)).await,
                    Err(MonarrError::Policy(_))
                ),
                "expected Policy error for {}",
                bad.display()
            );
        }

        #[cfg(unix)]
        {
            let sym_inbox = dir.path().join("sym-inbox");
            std::os::unix::fs::symlink(&dl_root, &sym_inbox).unwrap();
            assert!(matches!(
                mgr.manual_import_preview(&sym_inbox, Some(MediaKind::Movie))
                    .await,
                Err(MonarrError::Policy(_))
            ));
        }

        // BDMV/STREAM walk skips symlinked .m2ts and picks only real files inside dl_root.
        let preview = mgr
            .manual_import_preview(&dl_root, Some(MediaKind::Movie))
            .await
            .unwrap();
        let arr = preview.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["path"], real_m2ts.to_string_lossy().as_ref());

        // Symlinked STREAM directory itself must be skipped cleanly.
        #[cfg(unix)]
        {
            let sym_bdmv = dl_root.join("SymDisc (2025)/BDMV");
            std::fs::create_dir_all(&sym_bdmv).unwrap();
            let outside_stream = outside.join("STREAM");
            std::fs::create_dir_all(&outside_stream).unwrap();
            std::fs::write(outside_stream.join("99999.m2ts"), b"escaped-stream").unwrap();
            std::os::unix::fs::symlink(&outside_stream, sym_bdmv.join("STREAM")).unwrap();

            let preview2 = mgr
                .manual_import_preview(&dl_root.join("SymDisc (2025)"), Some(MediaKind::Movie))
                .await
                .unwrap();
            assert!(preview2.as_array().unwrap().is_empty());
        }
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
                "downloadUrl": "magnet:?xt=urn:btih:bbbb111122223333bbbb111122223333bbbb1111",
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
            compat_id: 0,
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

        // No backup, unscoped rename or partial target may claim completion.
        for cmd in [
            "RefreshMonitoredDownloads",
            "CheckHealth",
            "MessagingCleanup",
            "Housekeeping",
            "Backup",
            "Backup",
            "CleanUpRecycleBin",
            "ApplicationUpdateCheck",
            "RescanMovie",
            "RenameFiles",
        ] {
            let res = mgr
                .arr_compat_command_execute("radarr", json!({ "name": cmd }))
                .await;
            assert!(
                matches!(res, Err(MonarrError::Parse(reason)) if reason.starts_with("unsupported"))
            );
        }
        for body in [
            json!({"name":"RenameMovie"}),
            json!({"name":"MoviesSearch", "movieIds":[]}),
            json!({"name":"RefreshMovie", "movieIds":[added["id"],"bad"]}),
        ] {
            assert!(matches!(
                mgr.arr_compat_command_execute("radarr", body).await,
                Err(MonarrError::Parse(_))
            ));
        }
        let failed = mgr.arr_compat_commands_list("radarr").await.unwrap();
        let failed = failed.as_array().unwrap();
        assert_eq!(failed.len(), 13);
        assert!(failed
            .iter()
            .all(|v| v["status"] == "failed" && v["result"] == "unsuccessful"));
        assert_eq!(
            failed
                .iter()
                .filter(|v| v["name"] == "Backup" && v["monarrResult"]["outcome"] == "unsupported")
                .count(),
            2
        );
        assert_eq!(failed[0]["monarrResult"]["outcome"], "invalid");
        let preview = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({
                    "name":"RenameMovie", "movieId":added["id"], "dryRun":true
                }),
            )
            .await
            .unwrap();
        assert_eq!(preview["status"], "preview");
        assert_eq!(preview["monarrResult"]["outcome"], "preview");
        assert!(matches!(mgr.arr_compat_command_execute("radarr", json!({
            "name":"RenameMovie", "movieId":added["id"]
        })).await, Err(MonarrError::Parse(reason)) if reason.starts_with("unsupported")));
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

    fn build_test_movie_manager(movie_root: PathBuf) -> (Database, MediaManager) {
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mgr = MediaManager::with_discovery(
            MediaConfig {
                movie_root: movie_root.clone(),
                ..Default::default()
            },
            ImportMode::Copy,
            vec![movie_root],
            Vec::new(),
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        (db, mgr)
    }

    fn heat(root_path: PathBuf) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: "radarr:949".into(),
            kind: MediaKind::Movie,
            title: "Heat".into(),
            year: Some(1995),
            external_id: Some("tmdb:949".into()),
            monitored: true,
            quality_profile: "hd-bluray-web".into(),
            root_path,
            status: "wanted".into(),
            metadata_json: json!({"tmdb_id": 949}),
            created_at: now,
            updated_at: now,
        }
    }

    async fn run_sql(db: &Database, sql: &'static str) -> Result<usize> {
        db.with_conn(move |c| {
            c.execute(sql, [])
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    #[tokio::test]
    async fn movie_import_keeps_edits_made_while_the_file_was_copied() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path().join("movies");
        let (db, mgr) = build_test_movie_manager(root.clone());
        let item = heat(root.join("Heat (1995)"));
        db.upsert_catalog_item(&item).await?;
        // The details row is written after the import read the movie and before it finishes.
        run_sql(
            &db,
            "CREATE TRIGGER user_edit AFTER INSERT ON media_file_details BEGIN
                 UPDATE catalog_items SET monitored = 0, quality_profile = 'uhd-remux',
                     metadata_json = json_set(metadata_json, '$.note', 'mine')
                 WHERE id = 'radarr:949';
             END",
        )
        .await?;
        let source = dir.path().join("Heat.1995.1080p.BluRay-GRP.mkv");
        std::fs::write(&source, b"movie")?;
        mgr.import_file_for_item(&item.id, &source, "Heat.1995.1080p.BluRay-GRP", None)
            .await?;
        let stored = db.get_catalog_item(&item.id).await?.unwrap();
        assert_eq!(stored.status, "available");
        assert!(!stored.monitored);
        assert_eq!(stored.quality_profile, "uhd-remux");
        assert_eq!(stored.metadata_json["note"], "mine");
        Ok(())
    }

    #[tokio::test]
    async fn discovery_keeps_a_held_movie_and_edits_made_during_the_scan() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path().join("movies");
        let folder = root.join("Heat (1995)");
        std::fs::create_dir_all(&folder)?;
        std::fs::write(folder.join("Heat.1995.1080p.BluRay.mkv"), b"movie")?;
        let (db, mgr) = build_test_movie_manager(root);
        mgr.discover_and_catalog(crate::DiscoverLibraryRequest::default())
            .await?;
        let found = db.list_catalog_items(Some(MediaKind::Movie)).await?;
        assert_eq!(found.len(), 1);
        let found_id = found[0].id.clone();
        assert!(found_id.starts_with("fs:"));

        // The user adds the same movie while a worker still holds a download of the
        // discovered one.
        db.upsert_catalog_item(&heat(PathBuf::new())).await?;
        let now = Utc::now();
        db.upsert_transfer_binding(&TransferBinding {
            id: "job".into(),
            info_hash: "ab".repeat(20),
            catalog_item_id: found_id.clone(),
            node_ids: Vec::new(),
            indexer_id: None,
            release_title: "Heat.1995.1080p.BluRay-GRP".into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::Downloading,
            hnr_protected: true,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await?;
        let leased = "UPDATE transfer_recovery SET lease_until_ms = 9000000000000000";
        assert_eq!(run_sql(&db, leased).await?, 1);
        mgr.discover_and_catalog(crate::DiscoverLibraryRequest::default())
            .await?;
        assert!(db.get_catalog_item(&found_id).await?.is_some());
        assert_eq!(
            db.list_transfer_bindings_for_item(&found_id).await?.len(),
            1
        );
        assert_eq!(db.list_media_files(Some(found_id.clone())).await?.len(), 1);
        let kept = db.get_catalog_item("radarr:949").await?.unwrap();
        assert!(kept.metadata_json.get("discovered_root").is_none());

        // Once the lease ends the two merge. The user turns monitoring off right after
        // the scan read the catalog.
        run_sql(&db, "UPDATE transfer_recovery SET lease_until_ms = 0").await?;
        run_sql(
            &db,
            "CREATE TRIGGER user_edit AFTER DELETE ON catalog_items BEGIN
                 UPDATE catalog_items SET monitored = 0, quality_profile = 'uhd-remux'
                 WHERE id = 'radarr:949';
             END",
        )
        .await?;
        mgr.discover_and_catalog(crate::DiscoverLibraryRequest::default())
            .await?;
        assert!(db.get_catalog_item(&found_id).await?.is_none());
        let merged = db.get_catalog_item("radarr:949").await?.unwrap();
        assert!(!merged.monitored);
        assert_eq!(merged.quality_profile, "uhd-remux");
        assert_eq!(merged.root_path, folder);
        assert!(merged.metadata_json.get("discovered_root").is_some());
        assert_eq!(
            db.list_transfer_bindings_for_item("radarr:949")
                .await?
                .len(),
            1
        );
        assert_eq!(
            db.list_media_files(Some("radarr:949".into())).await?.len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn metadata_edit_cannot_undo_a_change_made_after_the_item_was_read() -> Result<()> {
        let db = Database::open_in_memory()?;
        let read = heat("/movies/Heat (1995)".into());
        db.upsert_catalog_item(&read).await?;
        let mut user = read.clone();
        user.monitored = false;
        user.quality_profile = "uhd-remux".into();
        user.root_path = "/archive/Heat (1995)".into();
        user.status = "unmonitored".into();
        user.metadata_json["note"] = json!("mine");
        db.upsert_catalog_item(&user).await?;

        // Even an edit that puts the whole stale row back writes only the provider's columns.
        let (seen, changed) = db
            .edit_catalog_metadata("radarr:949", move |row| {
                let mut metadata = row.metadata_json.clone();
                metadata["overview"] = json!("Crew against cop.");
                *row = CatalogItem {
                    metadata_json: metadata,
                    ..read
                };
                true
            })
            .await?;
        assert!(changed);
        assert_eq!(seen.metadata_json["note"], "mine");
        let stored = db.get_catalog_item("radarr:949").await?.unwrap();
        assert!(!stored.monitored);
        assert_eq!(stored.quality_profile, "uhd-remux");
        assert_eq!(stored.root_path, user.root_path);
        assert_eq!(stored.status, "unmonitored");
        assert_eq!(stored.metadata_json["note"], "mine");
        assert_eq!(stored.metadata_json["overview"], "Crew against cop.");
        Ok(())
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
            compat_id: 0,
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

        let protected_path = moved_files[0].path.with_file_name("old.mkv");
        std::fs::write(&protected_path, b"torrent").unwrap();
        let mut protected = MediaFileEntry::discovered(
            &item_id,
            protected_path.clone(),
            &protected_path.metadata().unwrap(),
        );
        protected.source_info_hash = Some("cd".repeat(20));
        db.insert_media_file(&protected).await.unwrap();
        let compat = db
            .get_or_assign_compat_id("radarr", "file", &protected.id, None)
            .await
            .unwrap();
        assert!(mgr
            .movie_file_delete_strict(&protected.id, true)
            .await
            .is_err());
        let report = mgr.radarr_compat_movie_file_delete(compat).await.unwrap();
        assert_eq!(report["deleted"], false);
        assert!(report["reasons"].to_string().contains("5 other seeders"));
        assert_eq!(std::fs::read(&protected_path).unwrap(), b"torrent");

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
            compat_id: 0,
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
        let source_track = src_mkv.with_extension("en.srt");
        tokio::fs::write(&source_track, b"source subtitle")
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

        // Changing a library subtitle must not change the seed's companion.
        let sidecar = res.dest_path.with_extension("en.srt");
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"source subtitle");
        tokio::fs::write(&sidecar, b"1\n00:00:01,000 --> 00:00:02,000\nHi\n")
            .await
            .unwrap();
        assert_eq!(std::fs::read(&source_track).unwrap(), b"source subtitle");
        let mut naming2 = naming;
        naming2.standard_movie_format = "{Movie Title} ({Release Year}) - {Release Group}".into();
        db.upsert_naming_config(MediaKind::Movie, &serde_json::to_value(&naming2).unwrap())
            .await
            .unwrap();

        let preview = mgr
            .rename_movie_files_with_sidecars(&item.id, true)
            .await
            .unwrap();
        let next = PathBuf::from(preview["items"][0]["newPath"].as_str().unwrap());
        let next_track = next.with_extension("en.srt");
        std::fs::write(&next_track, b"foreign track").unwrap();
        assert!(mgr
            .rename_movie_files_with_sidecars(&item.id, false)
            .await
            .is_err());
        assert!(!next.exists());
        assert_eq!(std::fs::read(&next_track).unwrap(), b"foreign track");
        std::fs::remove_file(&next_track).unwrap();
        let seed = dl_root.join("seed.mkv");
        std::fs::hard_link(&res.dest_path, &seed).unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER interrupt_rename BEFORE UPDATE OF path ON media_files
             BEGIN SELECT RAISE(ABORT,'interrupted rename'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(mgr
            .rename_movie_files_with_sidecars(&item.id, false)
            .await
            .is_err());
        assert_eq!(
            db.get_media_file(&res.media_file_id)
                .await
                .unwrap()
                .unwrap()
                .path,
            res.dest_path
        );
        assert_eq!(
            std::fs::read(&res.dest_path).unwrap(),
            std::fs::read(&next).unwrap()
        );
        assert_eq!(
            std::fs::read(&sidecar).unwrap(),
            std::fs::read(&next_track).unwrap()
        );
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER interrupt_rename")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let original = next_track.with_extension("saved");
        std::fs::rename(&next_track, &original).unwrap();
        std::fs::copy(&original, &next_track).unwrap();
        assert!(mgr
            .rename_movie_files_with_sidecars(&item.id, false)
            .await
            .is_err());
        assert!(sidecar.exists() && res.dest_path.exists());
        std::fs::remove_file(&next_track).unwrap();
        std::fs::rename(original, &next_track).unwrap();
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
        assert!(!res.dest_path.exists());
        assert_eq!(std::fs::read(&seed).unwrap(), b"fake-mkv-payload");
        assert_eq!(
            StorageEngine::inspect_file(&seed).unwrap().ino,
            StorageEngine::inspect_file(&next).unwrap().ino
        );
        assert_eq!(
            db.verified_media_file(&res.media_file_id)
                .await
                .unwrap()
                .unwrap()
                .path,
            next
        );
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

        let preview = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({
                    "name": "DownloadedMoviesScan", "path": dl_root, "dryRun": true
                }),
            )
            .await
            .unwrap();
        assert_eq!(preview["status"], "preview");
        assert_eq!(preview["monarrResult"]["scan"].as_array().unwrap().len(), 1);
        assert!(db
            .list_media_files(Some("radarr:603".into()))
            .await
            .unwrap()
            .is_empty());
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
      <link>magnet:?xt=urn:btih:8888000011112222888800001111222288880000</link>
      <enclosure url="magnet:?xt=urn:btih:8888000011112222888800001111222288880000" length="5500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="30" />
      <torznab:attr name="tmdbid" value="329865" />
    </item>
    <item>
      <title>Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-ALT</title>
      <guid>m-alt</guid>
      <link>magnet:?xt=urn:btih:9999000011112222999900001111222299990000</link>
      <enclosure url="magnet:?xt=urn:btih:9999000011112222999900001111222299990000" length="4500000000" type="application/x-bittorrent" />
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
            info_hash: Some("deadbeefcafebabedeadbeefcafebabedeadbeef".into()),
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
                "downloadUrl": "magnet:?xt=urn:btih:deadbeefcafebabedeadbeefcafebabedeadbeef",
                "infoHash": "deadbeefcafebabedeadbeefcafebabedeadbeef",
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

        assert!(!mv_root.exists());
        assert!(!mv_root.join("Arrival (2016)").exists());
        let out_missing_root = mgr
            .handle_movie_transfer_failed(&fail_ev("hashfail1", false))
            .await
            .unwrap();
        assert!(out_missing_root.handled);
        assert_eq!(
            out_missing_root.catalog_item_id.as_deref(),
            Some("radarr:329865")
        );
        assert!(!out_missing_root.blocklisted_inserted);
        assert!(!out_missing_root.retry_triggered);
        assert_eq!(out_missing_root.retries_in_window, 0);
        assert_eq!(
            out_missing_root.retry_skipped_reason.as_deref(),
            Some("library_root_unavailable")
        );
        assert!(!mv_root.exists());
        assert_eq!(backend.transfers.lock().unwrap().len(), 0);
        let bl_before = db
            .list_blocklist_entries(Some("radarr:329865"))
            .await
            .unwrap();
        assert_eq!(bl_before.len(), 1);
        assert!(bl_before
            .iter()
            .all(|b| b.info_hash.as_deref() != Some("hashfail1")));
        assert!(db
            .find_transfer_bindings_by_hash("hashfail1")
            .await
            .unwrap()
            .is_empty());

        std::fs::create_dir_all(&mv_root).unwrap();
        assert!(!mv_root.join("Arrival (2016)").exists());

        let out1 = mgr
            .handle_movie_transfer_failed(&fail_ev("hashfail1", false))
            .await
            .unwrap();
        assert!(out1.blocklisted_inserted);
        assert!(out1.retry_triggered);
        assert_eq!(out1.retries_in_window, 1);
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);

        // Duplicate failure replay for the same hash within the window does not consume a second
        // retry or trigger another search.
        let out_dup = mgr
            .handle_movie_transfer_failed(&fail_ev("hashfail1", false))
            .await
            .unwrap();
        assert!(!out_dup.blocklisted_inserted);
        assert!(!out_dup.retry_triggered);
        assert_eq!(out_dup.retries_in_window, 1);
        assert_eq!(
            out_dup.retry_skipped_reason.as_deref(),
            Some("duplicate_failed_transfer")
        );
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);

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
        assert_eq!(backend.transfers.lock().unwrap().len(), 2);

        // Third failure within 24h is throttled by retry budget
        let out3 = mgr
            .handle_movie_transfer_failed(&fail_ev("hashfail3", true))
            .await
            .unwrap();
        assert!(!out3.retry_triggered);
        assert_eq!(out3.retries_in_window, 2);
        assert_eq!(
            out3.retry_skipped_reason.as_deref(),
            Some("retry_budget_exhausted")
        );
        assert_eq!(backend.transfers.lock().unwrap().len(), 2);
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
    async fn movie_transfer_failed_skips_ambiguous_and_mismatched_bindings() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("movies"),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        let now = Utc::now();
        for (id, title) in [("radarr:101", "Movie A"), ("radarr:102", "Movie B")] {
            db.upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind: MediaKind::Movie,
                title: title.into(),
                year: Some(2020),
                external_id: None,
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: dir.path().join("movies").join(title),
                status: "wanted".into(),
                metadata_json: json!({ "minimum_availability": "released" }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
        let shared_hash = "deadbeef00001111222233334444555566667777";
        for (bid, cid) in [("bind-a", "radarr:101"), ("bind-b", "radarr:102")] {
            db.upsert_transfer_binding(&TransferBinding {
                id: bid.into(),
                info_hash: shared_hash.into(),
                catalog_item_id: cid.into(),
                node_ids: Vec::new(),
                indexer_id: None,
                release_title: "Shared.Release.2020.1080p.WEB-DL".into(),
                grab_score: Some(100),
                grab_cf_score: 0,
                grab_explanation: json!({}),
                state: TransferBindingState::Downloading,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        // Absent catalog_item_id with multiple distinct bound items is ambiguous -> skipped.
        let ambig = mgr
            .handle_movie_transfer_failed(&MonarrEvent::TransferFailed {
                info_hash: shared_hash.into(),
                catalog_item_id: None,
                node_ids: Vec::new(),
                kind: Some(MediaKind::Movie),
                release_title: "Shared.Release.2020.1080p.WEB-DL".into(),
                category: Some("movies".into()),
                verdict: "corrupt".into(),
                reason: "crc_error".into(),
                should_blocklist: true,
                already_blocklisted: false,
                auto_retry: true,
                at: now,
            })
            .await
            .unwrap();
        assert!(!ambig.handled);
        assert!(!ambig.blocklisted_inserted);

        // Explicit catalog_item_id pointing to a different item than existing bindings -> skipped.
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:103".into(),
            kind: MediaKind::Movie,
            title: "Movie C".into(),
            year: Some(2020),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("movies/Movie C"),
            status: "wanted".into(),
            metadata_json: json!({ "minimum_availability": "released" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let mismatch = mgr
            .handle_movie_transfer_failed(&MonarrEvent::TransferFailed {
                info_hash: shared_hash.into(),
                catalog_item_id: Some("radarr:103".into()),
                node_ids: Vec::new(),
                kind: Some(MediaKind::Movie),
                release_title: "Shared.Release.2020.1080p.WEB-DL".into(),
                category: Some("movies".into()),
                verdict: "corrupt".into(),
                reason: "crc_error".into(),
                should_blocklist: true,
                already_blocklisted: false,
                auto_retry: true,
                at: now,
            })
            .await
            .unwrap();
        assert!(!mismatch.handled);
        assert!(!mismatch.blocklisted_inserted);

        // Explicit catalog_item_id matching one of two distinct bound items -> still skipped.
        let one_of_two = mgr
            .handle_movie_transfer_failed(&MonarrEvent::TransferFailed {
                info_hash: shared_hash.into(),
                catalog_item_id: Some("radarr:101".into()),
                node_ids: Vec::new(),
                kind: Some(MediaKind::Movie),
                release_title: "Shared.Release.2020.1080p.WEB-DL".into(),
                category: Some("movies".into()),
                verdict: "corrupt".into(),
                reason: "crc_error".into(),
                should_blocklist: true,
                already_blocklisted: false,
                auto_retry: true,
                at: now,
            })
            .await
            .unwrap();
        assert!(!one_of_two.handled);
        assert!(!one_of_two.blocklisted_inserted);
        assert!(!one_of_two.retry_triggered);

        let retained = db
            .find_transfer_bindings_by_hash(shared_hash)
            .await
            .unwrap();
        assert_eq!(retained.len(), 2);
        assert!(retained.iter().all(|b| {
            !b.blocklisted
                && b.blocklist_reason.is_none()
                && b.state == TransferBindingState::Downloading
        }));
        assert!(db.list_blocklist_entries(None).await.unwrap().is_empty());

        // MutationPolicy lock must fail closed before any blocklist effects.
        mgr.set_mutation_policy(MutationPolicy {
            lock_runtime_mutations: true,
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: false,
        });
        let policy_blocked = mgr
            .handle_movie_transfer_failed(&MonarrEvent::TransferFailed {
                info_hash: "uniquehash103".into(),
                catalog_item_id: Some("radarr:103".into()),
                node_ids: Vec::new(),
                kind: Some(MediaKind::Movie),
                release_title: "Movie.C.2020.1080p.WEB-DL".into(),
                category: Some("movies".into()),
                verdict: "corrupt".into(),
                reason: "crc_error".into(),
                should_blocklist: true,
                already_blocklisted: false,
                auto_retry: true,
                at: now,
            })
            .await;
        assert!(matches!(policy_blocked, Err(MonarrError::Policy(_))));
        assert!(db
            .list_blocklist_entries(Some("radarr:103"))
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn missing_movies_command_visits_the_full_wanted_snapshot_across_pages() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("movies"),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        let now = Utc::now();
        for id in 1..=27 {
            db.upsert_catalog_item(&CatalogItem {
                id: format!("radarr:{id}"),
                title: format!("Film {id}"),
                kind: MediaKind::Movie,
                year: Some(2020),
                monitored: id != 27,
                external_id: None,
                quality_profile: "default".into(),
                root_path: dir.path().join(format!("movies/{id}")),
                status: "wanted".into(),
                metadata_json: json!({"tmdb_id":id,"minimum_availability":"released",
                    "digital_release":(now - Duration::days(30)).to_rfc3339()}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
        let page = mgr.radarr_compat_wanted_paged(false, 2, 25).await.unwrap();
        assert_eq!(page["totalRecords"], 26);
        assert_eq!(page["records"].as_array().unwrap().len(), 1);
        let result = mgr
            .arr_compat_command_execute("radarr", json!({"name":"MissingMoviesSearch"}))
            .await
            .unwrap();
        let searches = result["monarrResult"]["results"].as_array().unwrap();
        assert_eq!(searches.len(), 26);
        assert!(searches.iter().all(|v| v["grabbed"] == false));
    }

    #[tokio::test]
    async fn movie_coverage_preserves_dual_bands_in_both_orders_and_holds_late_downgrades() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.db");
        // Each call opens the on-disk SQLite file again so held decisions and
        // file identities must come from durable rows, not process memory.
        let reopen = || {
            let db = Database::open(&path).unwrap();
            let events = EventBus::default();
            let mgr = MediaManager::new(
                MediaConfig {
                    movie_root: dir.path().join("movies"),
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
                TransferRouter::new(ExternalClientsConfig::default()),
                events,
            );
            (db, mgr)
        };
        let identities = |files: &[MediaFileEntry]| {
            let mut rows: Vec<_> = files
                .iter()
                .map(|f| (f.id.clone(), f.path.clone(), f.dev, f.ino, f.size_bytes))
                .collect();
            rows.sort();
            rows
        };
        for (name, order) in [("First", [1080, 2160]), ("Second", [2160, 1080])] {
            let (db, mgr) = reopen();
            let mut item = mgr
                .add_item(crate::AddCatalogRequest {
                    kind: MediaKind::Movie,
                    title: name.into(),
                    year: Some(2024),
                    external_id: None,
                    quality_profile: Some("uhd-remux".into()),
                    monitored: true,
                    root_path: None,
                })
                .await
                .unwrap();
            item.metadata_json["allow_dual_version"] = json!(true);
            db.upsert_catalog_item(&item).await.unwrap();
            let mut seeds = Vec::new();
            for px in order {
                let title = format!("{name}.2024.{px}p.WEB-DL");
                let source = dir.path().join(format!("{title}.mkv"));
                std::fs::write(&source, px.to_string()).unwrap();
                let imported = mgr
                    .import_file_for_item(&item.id, &source, &title, None)
                    .await
                    .unwrap();
                assert!(imported.hardlinked, "{title} must stay linked to its seed");
                seeds.push((px, source, imported.media_file_id));
            }
            let before = identities(&db.list_media_files(Some(item.id.clone())).await.unwrap());
            assert_eq!(before.len(), 2);
            drop((db, mgr));

            // The downgrade arrives after a restart and must be held by the
            // persisted band and identity of the matching active file.
            let (db, mgr) = reopen();
            let title = format!("{name}.2024.720p.WEB-DL");
            let late = dir.path().join(format!("{title}.mkv"));
            std::fs::write(&late, b"late").unwrap();
            assert!(
                matches!(mgr.import_file_for_item(&item.id, &late, &title, None).await,
                Err(MonarrError::Policy(reason)) if reason.contains("late downgrade"))
            );
            assert_eq!(std::fs::read(&late).unwrap(), b"late");
            assert_eq!(
                StorageEngine::inspect_file(&late).unwrap().nlink,
                1,
                "a held downgrade must not be linked into the library"
            );
            drop((db, mgr));

            let (db, _mgr) = reopen();
            let active = db.list_media_files(Some(item.id.clone())).await.unwrap();
            assert_eq!(active.len(), 2);
            assert_ne!(active[0].path, active[1].path);
            assert_eq!(identities(&active), before, "{name} rows changed");
            for (px, source, media_file_id) in &seeds {
                let file = active
                    .iter()
                    .find(|f| f.quality_label.contains(&px.to_string()))
                    .unwrap();
                assert_eq!(&file.id, media_file_id, "{name} {px}p band moved");
                assert_eq!(std::fs::read_to_string(&file.path).unwrap(), px.to_string());
                assert_eq!(
                    file.score, 0,
                    "quality rank must not count toward format points"
                );
                assert!(db.get_media_file_details(&file.id).await.unwrap().is_some());
                let disk = StorageEngine::inspect_file(&file.path).unwrap();
                assert_eq!(
                    (disk.dev, disk.ino, disk.size_bytes),
                    (file.dev, file.ino, file.size_bytes),
                    "{name} {px}p identity must match the stored row"
                );
                let seed = StorageEngine::inspect_file(source).unwrap();
                assert_eq!(
                    (seed.dev, seed.ino),
                    (disk.dev, disk.ino),
                    "{name} {px}p seed link must survive"
                );
                assert!(disk.nlink >= 2);
                assert_eq!(std::fs::read_to_string(source).unwrap(), px.to_string());
            }
        }
    }

    #[tokio::test]
    async fn movie_coverage_requires_matching_variant_policy_and_complete_sidecars() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("movies"),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        for case in [
            "Keep",
            "Language",
            "Edition",
            "MissingPolicy",
            "Subtitles",
            "Covered",
        ] {
            let mut item = mgr
                .add_item(crate::AddCatalogRequest {
                    kind: MediaKind::Movie,
                    title: case.into(),
                    year: Some(2024),
                    external_id: None,
                    quality_profile: Some("uhd-remux".into()),
                    monitored: true,
                    root_path: None,
                })
                .await?;
            if case == "Keep" {
                item.metadata_json["keep_existing"] = json!(true);
            }
            if case == "MissingPolicy" {
                item.quality_profile = "deleted-preset".into();
            }
            db.upsert_catalog_item(&item).await?;
            let title = format!("{case}.2024.1080p.WEB-DL");
            let source = dir.path().join(format!("{title}.mkv"));
            std::fs::write(&source, b"original")?;
            let old = mgr
                .import_file_for_item(&item.id, &source, &title, None)
                .await?;
            let mut details = db
                .get_media_file_details(&old.media_file_id)
                .await?
                .unwrap();
            match case {
                "Language" => details.languages_json = json!([monarr_scoring::Language::French]),
                "Edition" => details.edition = Some("Extended".to_string()),
                "Subtitles" => {
                    std::fs::write(old.dest_path.with_extension("es.srt"), b"original track")?
                }
                _ => {}
            }
            db.upsert_media_file_details(&details).await?;
            let title = format!("{case}.2024.2160p.WEB-DL");
            let incoming = dir.path().join(format!("{title}.mkv"));
            std::fs::write(&incoming, b"upgrade")?;
            let new = mgr
                .import_file_for_item(&item.id, &incoming, &title, None)
                .await?;
            let active = db.list_media_files(Some(item.id)).await?;
            assert!(active.iter().any(|f| f.id == new.media_file_id));
            assert_eq!(
                active.iter().any(|f| f.id == old.media_file_id),
                case != "Covered",
                "{case}"
            );
            assert_eq!(std::fs::read(&old.dest_path)?, b"original");
            if case == "Subtitles" {
                assert_eq!(
                    std::fs::read(old.dest_path.with_extension("es.srt"))?,
                    b"original track"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn movie_coverage_preserves_old_mapping_on_details_failure() {
        for mode in [ImportMode::Copy, ImportMode::Move] {
            manual_details_failure(mode).await;
        }
    }

    async fn manual_details_failure(mode: ImportMode) {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("movies"),
                ..Default::default()
            },
            mode,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events.clone(),
        );
        let item = mgr
            .add_item(crate::AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Fixture".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: Some("uhd-remux".into()),
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        let source = dir.path().join("Fixture.2024.1080p.WEB-DL.mkv");
        std::fs::write(&source, b"original").unwrap();
        let old = mgr
            .import_file_for_item(&item.id, &source, "Fixture.2024.1080p.WEB-DL", None)
            .await
            .unwrap();
        let mut rx = events.subscribe();
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_details BEFORE INSERT ON media_file_details
             BEGIN SELECT RAISE(ABORT, 'injected details failure'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let upgrade = dir.path().join("Fixture.2024.2160p.WEB-DL.mkv");
        std::fs::write(&upgrade, b"candidate").unwrap();
        assert!(matches!(mgr.import_file_for_item(
            &item.id, &upgrade, "Fixture.2024.2160p.WEB-DL", None
        ).await, Err(MonarrError::Database(reason)) if reason.contains("injected details failure")));
        assert_eq!(std::fs::read(&old.dest_path).unwrap(), b"original");
        assert!(db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap()
            .iter()
            .any(|f| f.id == old.media_file_id && f.path == old.dest_path));
        assert!(db
            .get_media_file_details(&old.media_file_id)
            .await
            .unwrap()
            .is_some());
        while let Ok(event) = rx.try_recv() {
            assert!(!matches!(
                event,
                MonarrEvent::FileImported { .. } | MonarrEvent::MediaFileDeleted { .. }
            ));
        }
        assert_eq!(std::fs::read(&upgrade).unwrap(), b"candidate");
        let staged = db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap()
            .into_iter()
            .find(|f| f.id != old.media_file_id)
            .unwrap();
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_details")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let retried = mgr
            .import_file_for_item(&item.id, &upgrade, "Fixture.2024.2160p.WEB-DL", None)
            .await
            .unwrap();
        assert_eq!(retried.media_file_id, staged.id);
        assert_eq!(retried.dest_path, staged.path);
        assert_eq!(std::fs::read(&retried.dest_path).unwrap(), b"candidate");
        assert_eq!(std::fs::read(&old.dest_path).unwrap(), b"original");
        assert_eq!(upgrade.exists(), mode == ImportMode::Copy);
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

        // A legacy row has no details or reliable inode. A real second import
        // must leave that original playable and visible alongside the UHD file.
        let uhd = dir.path().join("Blade.Runner.2049.2017.2160p.WEB-DL.mkv");
        tokio::fs::write(&uhd, b"2160p-bytes").await.unwrap();
        let added = mgr
            .import_movie_file_canonical(
                &upg.catalog_item_id,
                &uhd,
                "Blade.Runner.2049.2017.2160p.WEB-DL",
                None,
                None,
            )
            .await
            .unwrap();
        let active = db
            .list_media_files(Some(upg.catalog_item_id.clone()))
            .await
            .unwrap();
        assert_eq!(active.len(), 2);
        assert!(active
            .iter()
            .any(|f| f.id == "mf-1080" && f.path == existing_file));
        assert!(active
            .iter()
            .any(|f| f.id == added.media_file_id && f.path == added.dest_path));
        assert_ne!(added.dest_path, existing_file);
        assert_eq!(std::fs::read(&existing_file).unwrap(), b"1080p-bytes");
        assert_eq!(std::fs::read(&added.dest_path).unwrap(), b"2160p-bytes");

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

    #[tokio::test]
    async fn restricted_catalog_reads_match_absent_and_block_adult_scope() {
        let dir = tempdir().unwrap();
        let mv_root = dir.path().join("movies");
        let tv_root = dir.path().join("tv");
        let import_dir = dir.path().join("incoming");
        let restricted_sub = import_dir.join("xxx");
        std::fs::create_dir_all(&mv_root).unwrap();
        std::fs::create_dir_all(&tv_root).unwrap();
        std::fs::create_dir_all(&restricted_sub).unwrap();

        let pub_file = import_dir.join("Synthetic.Collision.2024.1080p.WEB-DL.mkv");
        let hidden_file = restricted_sub.join("Synthetic.Collision.2024.1080p.WEB-DL.mkv");
        std::fs::write(&pub_file, b"public-inert").unwrap();
        std::fs::write(&hidden_file, b"restricted-inert").unwrap();

        let now = Utc::now();
        let run_snapshot = |with_hidden: bool| {
            let hidden_root = dir.path().join("adult/Synthetic Collision (2024)");
            let mv_root = mv_root.clone();
            let tv_root = tv_root.clone();
            let import_dir = import_dir.clone();
            let restricted_sub = restricted_sub.clone();
            async move {
                let db = Database::open_in_memory().unwrap();
                let events = EventBus::default();
                let mgr = MediaManager::new(
                    MediaConfig {
                        movie_root: mv_root.clone(),
                        tv_root,
                        ..Default::default()
                    },
                    ImportMode::Copy,
                    db.clone(),
                    StorageEngine::new(db.clone()),
                    IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
                    TransferRouter::new(ExternalClientsConfig::default()),
                    events,
                );
                db.upsert_catalog_item(&CatalogItem {
                    id: "radarr:7001".into(),
                    kind: MediaKind::Movie,
                    title: "Synthetic Collision".into(),
                    year: Some(2024),
                    external_id: Some("tmdb:7001".into()),
                    monitored: true,
                    quality_profile: "HD-1080p".into(),
                    root_path: mv_root.join("Synthetic Collision (2024)"),
                    status: "wanted".into(),
                    metadata_json: json!({ "tmdb_id": 7001 }),
                    created_at: now,
                    updated_at: now,
                })
                .await
                .unwrap();

                let hidden_id = "adult:9001";
                let hidden_xxx_id = "xxx:9002";
                let hidden_compat_id = 9001_u64;
                db.insert_blocklist_entry(&BlocklistEntryRow {
                    id: "bl-public-1".into(),
                    catalog_item_id: Some("radarr:7001".into()),
                    node_ids: Vec::new(),
                    source_title: "Synthetic.Collision.2024.1080p.WEB-DL".into(),
                    info_hash: Some("1111222233334444555566667777888899990000".into()),
                    protocol: "torrent".into(),
                    indexer: Some("idx".into()),
                    quality_json: json!({}),
                    languages_json: json!([]),
                    message: Some("public".into()),
                    created_at: now,
                })
                .await
                .unwrap();
                if with_hidden {
                    // Seed legacy rows. Public catalog writes intentionally reject these kinds.
                    db.with_conn(move |conn| {
                        for (cid, kind) in [(hidden_id, "adult"), (hidden_xxx_id, "xxx")] {
                            conn.execute(
                                "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                                 VALUES (?1, ?2, 'Synthetic Collision', 2024, 'tmdb:7001', 1, 'HD-1080p', ?3, 'wanted', ?4, ?5, ?5)",
                                monarr_db::rusqlite::params![cid, kind, hidden_root.to_string_lossy(), json!({"tmdb_id":7001}).to_string(), now.to_rfc3339()],
                            ).map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                        Ok(())
                    }).await.unwrap();
                    db.get_or_assign_compat_id("radarr", "item", hidden_id, Some(hidden_compat_id))
                        .await
                        .unwrap();
                    for (bl_id, item_id, offset_secs) in
                        [("bl-adult-1", hidden_id, 1), ("bl-xxx-1", hidden_xxx_id, 2)]
                    {
                        db.insert_blocklist_entry(&BlocklistEntryRow {
                            id: bl_id.into(),
                            catalog_item_id: Some(item_id.into()),
                            node_ids: Vec::new(),
                            source_title: "Synthetic.Collision.2024.XXX.1080p.WEB-DL".into(),
                            info_hash: Some("abcdef1234567890abcdef1234567890abcdef12".into()),
                            protocol: "torrent".into(),
                            indexer: Some("idx".into()),
                            quality_json: json!({}),
                            languages_json: json!([]),
                            message: Some("hidden".into()),
                            created_at: now + Duration::seconds(offset_secs),
                        })
                        .await
                        .unwrap();
                    }
                }

                assert!(matches!(
                    mgr.arr_compat_root_folders(MediaKind::Adult).await,
                    Err(MonarrError::Policy(_))
                ));
                assert!(matches!(
                    mgr.arr_compat_quality_profiles(MediaKind::Adult).await,
                    Err(MonarrError::Policy(_))
                ));
                assert!(matches!(
                    mgr.arr_compat_quality_definitions(MediaKind::Adult).await,
                    Err(MonarrError::Policy(_))
                ));
                assert!(matches!(
                    mgr.arr_compat_custom_formats(MediaKind::Adult).await,
                    Err(MonarrError::Policy(_))
                ));
                assert!(matches!(
                    mgr.arr_compat_history_paged(MediaKind::Adult, 1, 20).await,
                    Err(MonarrError::Policy(_))
                ));
                assert!(matches!(
                    mgr.manual_import_preview(&import_dir, Some(MediaKind::Adult))
                        .await,
                    Err(MonarrError::Policy(_))
                ));
                assert!(matches!(
                    mgr.manual_import_preview(&restricted_sub, None).await,
                    Err(MonarrError::Policy(_))
                ));

                let list = mgr.radarr_compat_movie_list(None).await.unwrap();
                let lookup = mgr
                    .radarr_compat_lookup("Synthetic Collision", None, None)
                    .await
                    .unwrap();
                let blocklist = mgr.radarr_compat_blocklist(1, 20).await.unwrap();
                assert!(db
                    .get_blocklist_entry("bl-public-1")
                    .await
                    .unwrap()
                    .is_some());
                assert!(db
                    .get_blocklist_entry("bl-adult-1")
                    .await
                    .unwrap()
                    .is_none());
                assert!(db.get_blocklist_entry("bl-xxx-1").await.unwrap().is_none());
                assert!(db
                    .list_blocklist_entries(Some(hidden_id))
                    .await
                    .unwrap()
                    .is_empty());
                assert!(db
                    .list_blocklist_entries(Some(hidden_xxx_id))
                    .await
                    .unwrap()
                    .is_empty());
                assert_eq!(db.list_blocklist_entries(None).await.unwrap().len(), 1);

                let del_hidden_str = mgr
                    .radarr_compat_blocklist_delete("bl-adult-1")
                    .await
                    .unwrap();
                let del_hidden_num_err = mgr
                    .radarr_compat_blocklist_delete(
                        &deterministic_compat_id("bl-xxx-1", 700_000_000).to_string(),
                    )
                    .await
                    .unwrap_err()
                    .to_string();
                assert_eq!(db.delete_blocklist_entry("bl-adult-1").await.unwrap(), 0);
                assert_eq!(db.delete_blocklist_entry("bl-xxx-1").await.unwrap(), 0);
                if with_hidden {
                    let retained_hidden: i64 = db
                        .with_conn(|conn| {
                            conn.query_row(
                                "SELECT COUNT(*) FROM blocklist_entries WHERE id IN ('bl-adult-1', 'bl-xxx-1')",
                                [],
                                |r| r.get(0),
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))
                        })
                        .await
                        .unwrap();
                    assert_eq!(
                        retained_hidden, 2,
                        "hidden blocklist rows must not be deleted"
                    );
                }
                let del_public = mgr
                    .radarr_compat_blocklist_delete("bl-public-1")
                    .await
                    .unwrap();
                assert_eq!(del_public["deleted"], 1);
                let blocklist_after_delete = mgr.radarr_compat_blocklist(1, 20).await.unwrap();

                let preview = mgr.manual_import_preview(&import_dir, None).await.unwrap();
                let get_hidden_err = mgr
                    .radarr_compat_movie_get(hidden_compat_id)
                    .await
                    .unwrap_err()
                    .to_string();
                let rename_hidden_err = mgr
                    .rename_movie_files_with_sidecars(hidden_id, true)
                    .await
                    .unwrap_err()
                    .to_string();
                let refresh_hidden_err = mgr
                    .refresh_movie_metadata(Some(hidden_id))
                    .await
                    .unwrap_err()
                    .to_string();

                (
                    list,
                    lookup,
                    blocklist,
                    del_hidden_str,
                    del_hidden_num_err,
                    blocklist_after_delete,
                    preview,
                    get_hidden_err,
                    rename_hidden_err,
                    refresh_hidden_err,
                )
            }
        };

        let absent = run_snapshot(false).await;
        let present = run_snapshot(true).await;

        assert_eq!(present.0.as_array().unwrap().len(), 1);
        assert_eq!(
            present.0, absent.0,
            "movie list must not leak hidden record"
        );
        assert_eq!(present.1.as_array().unwrap().len(), 1);
        assert_eq!(present.1, absent.1, "lookup must not leak hidden record");
        assert_eq!(present.2["totalRecords"], 1);
        assert_eq!(present.2["records"][0]["monarrId"], "bl-public-1");
        assert_eq!(present.2, absent.2, "blocklist must not leak hidden record");
        assert_eq!(present.3["deleted"], 0);
        assert_eq!(
            present.3, absent.3,
            "hidden string delete must match absent"
        );
        assert_eq!(
            present.4, absent.4,
            "hidden numeric delete error must match absent"
        );
        assert_eq!(present.5["totalRecords"], 0);
        assert_eq!(
            present.5, absent.5,
            "post-delete blocklist must match absent"
        );
        assert_eq!(present.6.as_array().unwrap().len(), 1);
        assert_eq!(
            present.6, absent.6,
            "import preview must skip restricted subdir"
        );
        assert_eq!(present.7, absent.7, "compat get error must match absent");
        assert_eq!(
            present.8, absent.8,
            "rename preview error must match absent"
        );
        assert_eq!(present.9, absent.9, "refresh error must match absent");
    }

    #[tokio::test]
    async fn arr_compat_command_outcome_classification_prevents_false_success_and_preserves_sync_success(
    ) {
        // False-success payloads must never classify as completed/successful.
        let false_success_cases = [
            (json!({}), "failed", "unsuccessful", "failed"),
            (
                json!({"rss_sync":{"errors":1}}),
                "failed",
                "unsuccessful",
                "failed",
            ),
            (
                json!({"rss_sync":{"status":"unconfirmed"}}),
                "failed",
                "unsuccessful",
                "failed",
            ),
            (
                json!({"status":"completed","result":"unknown"}),
                "failed",
                "unsuccessful",
                "failed",
            ),
            (
                json!({"refreshed":[{"status":"completed"},{"status":"in_progress"}]}),
                "started",
                "in_progress",
                "in_progress",
            ),
            (json!({ "status": "queued" }), "queued", "queued", "queued"),
            (json!({ "queued": true }), "queued", "queued", "queued"),
            (
                json!({ "status": "in_progress" }),
                "started",
                "in_progress",
                "in_progress",
            ),
            (
                json!({ "status": "inProgress" }),
                "started",
                "in_progress",
                "in_progress",
            ),
            (
                json!({ "status": "started" }),
                "started",
                "in_progress",
                "in_progress",
            ),
            (
                json!({ "inProgress": true }),
                "started",
                "in_progress",
                "in_progress",
            ),
            (
                json!({ "status": "partial" }),
                "partial",
                "partial",
                "partial",
            ),
            (json!({ "partial": true }), "partial", "partial", "partial"),
            (
                json!({ "status": "completed", "outcome": "partial" }),
                "partial",
                "partial",
                "partial",
            ),
            (
                json!({ "status": "unsupported" }),
                "failed",
                "unsuccessful",
                "unsupported",
            ),
            (
                json!({ "unsupported": true }),
                "failed",
                "unsuccessful",
                "unsupported",
            ),
            (
                json!({ "errors": ["boom"] }),
                "failed",
                "unsuccessful",
                "failed",
            ),
            (
                json!({ "error": "boom" }),
                "failed",
                "unsuccessful",
                "failed",
            ),
            (
                json!({ "execute": { "imported": ["a.mkv"], "failed": ["b.mkv"] } }),
                "failed",
                "unsuccessful",
                "failed",
            ),
            (
                json!({ "status": "unexpected_state" }),
                "failed",
                "unsuccessful",
                "failed",
            ),
        ];
        for (payload, exp_status, exp_result, exp_outcome) in false_success_cases {
            let (status, result, _, outcome) = classify_arr_command_outcome(&payload);
            assert_ne!(status, "completed", "payload={payload}");
            assert_ne!(result, "successful", "payload={payload}");
            assert_eq!(
                (status, result, outcome),
                (exp_status, exp_result, exp_outcome),
                "payload={payload}"
            );
        }

        // Valid synchronous replies preserve completed/successful or preview classification.
        assert_eq!(
            classify_arr_command_outcome(&json!({
                "rss_sync": {
                    "dry_run": false,
                    "errors": {},
                    "skipped": [{ "reason": "not_yet_available" }]
                }
            })),
            ("completed", "successful", "Completed", "executed")
        );
        assert_eq!(
            classify_arr_command_outcome(&json!({
                "rss_sync": { "dry_run": true, "errors": {} }
            })),
            ("preview", "preview", "Preview only", "preview")
        );
        assert_eq!(
            classify_arr_command_outcome(&json!({ "grabbed": false })),
            ("completed", "successful", "Completed", "executed")
        );
        assert_eq!(
            classify_arr_command_outcome(&json!({
                "scan": [],
                "execute": { "imported": [], "failed": [] }
            })),
            ("completed", "successful", "Completed", "executed")
        );
        assert_eq!(
            classify_arr_command_outcome(&json!({
                "refreshed": [{ "id": "radarr:1", "errors": {} }]
            })),
            ("completed", "successful", "Completed", "executed")
        );

        // End-to-end command execution preserves synchronous success/preview and rejects unsupported.
        let dir = tempdir().unwrap();
        let mv_root = dir.path().join("movies");
        std::fs::create_dir_all(&mv_root).unwrap();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                // The default RSS configuration previews. This isolated manager
                // has no indexers and must exercise both execution and preview.
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                movie_root: mv_root.clone(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        let added = mgr
            .radarr_compat_movie_add(json!({
                "title": "Dune",
                "year": 2021,
                "tmdbId": 438631,
                "rootFolderPath": mv_root.to_string_lossy()
            }))
            .await
            .unwrap();

        let sync_ok = mgr
            .arr_compat_command_execute("radarr", json!({ "name": "RssSync" }))
            .await
            .unwrap();
        assert_eq!(sync_ok["status"], "completed");
        assert_eq!(sync_ok["result"], "successful");
        assert_eq!(sync_ok["monarrResult"]["outcome"], "executed");

        let preview_ok = mgr
            .arr_compat_command_execute("radarr", json!({ "name": "RssSync", "dryRun": true }))
            .await
            .unwrap();
        assert_eq!(preview_ok["status"], "preview");
        assert_eq!(preview_ok["result"], "preview");
        assert_eq!(preview_ok["monarrResult"]["outcome"], "preview");

        let search_ok = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "MoviesSearch", "movieId": added["id"] }),
            )
            .await
            .unwrap();
        assert_eq!(search_ok["status"], "completed");
        assert_eq!(search_ok["result"], "successful");
        assert_eq!(search_ok["monarrResult"]["outcome"], "executed");

        let err = mgr
            .arr_compat_command_execute("radarr", json!({ "name": "Backup" }))
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Parse(reason) if reason.starts_with("unsupported")));
        let list = mgr.arr_compat_commands_list("radarr").await.unwrap();
        let backup_row = list
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "Backup")
            .unwrap();
        assert_eq!(backup_row["status"], "failed");
        assert_eq!(backup_row["result"], "unsuccessful");
        assert_eq!(backup_row["monarrResult"]["outcome"], "unsupported");
    }

    #[tokio::test]
    async fn movie_rss_reservation_suppresses_pending_ambiguous_just_accepted_and_preserves_editions_upgrades_and_failed_retry(
    ) -> Result<()> {
        let dir = tempdir()?;
        let now = Utc::now();
        let make_rss = |items: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>{items}</channel>
</rss>"#
            )
        };
        let rss_item = |title: &str, hash: &str| {
            format!(
                r#"<item>
      <title>{title}</title>
      <guid>{hash}</guid>
      <pubDate>{}</pubDate>
      <link>magnet:?xt=urn:btih:{hash}</link>
      <enclosure url="magnet:?xt=urn:btih:{hash}" length="4500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="tmdbid" value="329865" />
    </item>"#,
                (now - Duration::minutes(10)).to_rfc2822()
            )
        };

        let std_2160p = "1111222233334444111122223333444411112222";
        let dir_cut_1080p = "2222333344445555222233334444555522223333";
        let pending_hash = "3333444455556666333344445555666633334444";
        let upgrade_1080p = "4444555566667777444455556666777744445555";
        let retry_1080p = "5555666677778888555566667777888855556666";

        let feed_state = Arc::new(Mutex::new(make_rss(&rss_item(
            "Arrival.2016.2160p.UHD.BluRay.REMUX-GRP",
            std_2160p,
        ))));
        let feed_srv = Arc::clone(&feed_state);
        let app = Router::new().route(
            "/api",
            get(move || async move { feed_srv.lock().unwrap().clone() }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/api", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let mut idx_cfg = build_torznab_indexer(url);
        idx_cfg.ignore_env_proxy = Some(true);
        let indexers = IndexerHub::from_configs(&[idx_cfg], db.clone(), events.clone())?;
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mv_root = dir.path().join("Library/movies");
        std::fs::create_dir_all(&mv_root)?;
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

        let item = CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "uhd-remux".into(),
            root_path: mv_root.join("Arrival (2016)"),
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
        };
        db.upsert_catalog_item(&item).await?;

        // 1. Ambiguous/pending P02 torrent_attempt (ended_at IS NULL, remote_id IS NULL)
        // suppresses duplicate standard-edition RSS, IRC, search, and push, even for higher quality.
        let pending_binding = TransferBinding {
            id: "job-pending-1".into(),
            info_hash: pending_hash.into(),
            catalog_item_id: item.id.clone(),
            node_ids: Vec::new(),
            indexer_id: Some("ptp".into()),
            release_title: "Arrival.2016.1080p.WEB-DL-OLD".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let attempt = db
            .reserve_torrent(
                TransferBackendKind::Qbittorrent,
                "mock-qbit-movies",
                Some("movies".into()),
                &pending_binding,
            )
            .await?;

        let rss_pending = mgr.run_movie_rss_sync_cycle(Some(false)).await?;
        assert!(rss_pending.grabbed.is_empty(), "{rss_pending:?}");
        assert!(mgr
            .handle_irc_announce_movie(
                "racer:catalog",
                "ptp",
                "Arrival.2016.2160p.UHD.BluRay.REMUX-IRC",
                &format!("magnet:?xt=urn:btih:{std_2160p}"),
                4_500_000_000,
                true,
                now,
            )
            .await?
            .is_none());
        let search_pending = mgr.radarr_compat_search_movie(&item.id).await?;
        assert_eq!(search_pending["grabbed"], false);
        assert_eq!(backend.list_transfers().await?.len(), 0);

        // 2. Other edition is NOT suppressed while standard edition is pending.
        *feed_state.lock().unwrap() = make_rss(&format!(
            "{}{}",
            rss_item("Arrival.2016.2160p.UHD.BluRay.REMUX-GRP", std_2160p),
            rss_item("Arrival.2016.Directors.Cut.1080p.WEB-DL-GRP", dir_cut_1080p),
        ));
        let rss_other_ed = mgr.run_movie_rss_sync_cycle(Some(false)).await?;
        assert_eq!(rss_other_ed.grabbed.len(), 1, "{rss_other_ed:?}");
        assert_eq!(rss_other_ed.grabbed[0]["info_hash"], dir_cut_1080p);
        assert_eq!(backend.list_transfers().await?.len(), 1);

        // Reject the pending attempt and blocklist the Director's Cut binding;
        // now a just-accepted (snatched) standard binding still suppresses duplicate standard RSS.
        assert!(db.reject_torrent(&attempt.reference()?).await?);
        db.mark_transfer_binding_blocklisted(dir_cut_1080p, "cleanup")
            .await?;
        let snatched_binding = TransferBinding {
            id: "job-snatched-1".into(),
            info_hash: pending_hash.into(),
            catalog_item_id: item.id.clone(),
            node_ids: Vec::new(),
            indexer_id: Some("ptp".into()),
            release_title: "Arrival.2016.720p.WEB-DL-SNATCHED".into(),
            grab_score: Some(50),
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        db.upsert_transfer_binding(&snatched_binding).await?;
        *feed_state.lock().unwrap() = make_rss(&rss_item(
            "Arrival.2016.2160p.UHD.BluRay.REMUX-GRP",
            std_2160p,
        ));
        let rss_snatched = mgr.run_movie_rss_sync_cycle(Some(false)).await?;
        assert!(rss_snatched.grabbed.is_empty(), "{rss_snatched:?}");

        // 3. Once imported (seeding + active 720p file), legitimate 1080p upgrade is NOT suppressed.
        let mut seeding_binding = snatched_binding.clone();
        seeding_binding.state = TransferBindingState::Seeding;
        db.upsert_transfer_binding(&seeding_binding).await?;
        let dl_720 = dir
            .path()
            .join("Downloads/Arrival.2016.720p.WEB-DL-SNATCHED.mkv");
        std::fs::create_dir_all(dl_720.parent().unwrap())?;
        std::fs::write(&dl_720, b"720p-payload")?;
        mgr.import_file_for_item(
            &item.id,
            &dl_720,
            "Arrival.2016.720p.WEB-DL-SNATCHED",
            Some(pending_hash.into()),
        )
        .await?;

        *feed_state.lock().unwrap() = make_rss(&rss_item(
            "Arrival.2016.1080p.WEB-DL-UPGRADE",
            upgrade_1080p,
        ));
        let rss_upgrade = mgr.run_movie_rss_sync_cycle(Some(false)).await?;
        assert_eq!(rss_upgrade.grabbed.len(), 1, "{rss_upgrade:?}");
        assert_eq!(rss_upgrade.grabbed[0]["info_hash"], upgrade_1080p);

        // 4. Bounded failed reacquisition: when the upgrade transfer fails & blocklists,
        // handle_movie_transfer_failed reacquires the next candidate.
        *feed_state.lock().unwrap() =
            make_rss(&rss_item("Arrival.2016.1080p.WEB-DL-RETRY", retry_1080p));
        let fail_out = mgr
            .handle_movie_transfer_failed(&MonarrEvent::TransferFailed {
                info_hash: upgrade_1080p.into(),
                catalog_item_id: Some(item.id.clone()),
                node_ids: Vec::new(),
                kind: Some(MediaKind::Movie),
                release_title: "Arrival.2016.1080p.WEB-DL-UPGRADE".into(),
                category: Some("movies".into()),
                verdict: "corrupt".into(),
                reason: "crc_error".into(),
                should_blocklist: true,
                already_blocklisted: false,
                auto_retry: true,
                at: now,
            })
            .await?;
        assert!(fail_out.retry_triggered, "{fail_out:?}");
        assert_eq!(fail_out.retry_skipped_reason, None);
        assert_eq!(fail_out.retries_in_window, 1);
        assert!(backend
            .list_transfers()
            .await?
            .iter()
            .any(|t| t.info_hash.eq_ignore_ascii_case(retry_1080p)));

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn movie_competing_dispatch_suppresses_duplicate_item_edition_grab() -> Result<()> {
        let dir = tempdir()?;
        let now = Utc::now();
        let rss_hash = "aaaa1111bbbb2222aaaa1111bbbb2222aaaa1111";
        let irc_hash = "cccc3333dddd4444cccc3333dddd4444cccc3333";
        let rss_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-RSS</title>
      <guid>rss-1</guid>
      <pubDate>{}</pubDate>
      <link>magnet:?xt=urn:btih:{rss_hash}</link>
      <enclosure url="magnet:?xt=urn:btih:{rss_hash}" length="4500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="tmdbid" value="329865" />
    </item>
  </channel>
</rss>"#,
            (now - Duration::minutes(10)).to_rfc2822()
        );
        let url = spawn_movie_torznab(Box::leak(rss_xml.into_boxed_str())).await;

        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let mut idx_cfg = build_torznab_indexer(url);
        idx_cfg.ignore_env_proxy = Some(true);
        let indexers = IndexerHub::from_configs(&[idx_cfg], db.clone(), events.clone())?;
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mv_root = dir.path().join("Library/movies");
        std::fs::create_dir_all(&mv_root)?;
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

        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "hd-1080p".into(),
            root_path: mv_root.join("Arrival (2016)"),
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
        .await?;

        let irc_magnet = format!("magnet:?xt=urn:btih:{irc_hash}");
        let (rss_res, irc_res) = tokio::join!(
            mgr.run_movie_rss_sync_cycle(Some(false)),
            mgr.handle_irc_announce_movie(
                "racer:catalog",
                "ptp",
                "Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-IRC",
                &irc_magnet,
                4_500_000_000,
                true,
                now,
            )
        );
        let rss_rep = rss_res?;
        let irc_grab = irc_res?;
        let total_grabs = rss_rep.grabbed.len() + usize::from(irc_grab.is_some());
        assert_eq!(
            total_grabs, 1,
            "competing RSS and IRC dispatches must produce exactly one grab: rss={rss_rep:?}, irc={irc_grab:?}"
        );
        assert_eq!(backend.list_transfers().await?.len(), 1);
        assert_eq!(
            db.list_transfer_bindings_for_item("radarr:329865")
                .await?
                .len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn movie_competing_release_push_and_irc_suppresses_duplicate_grab() -> Result<()> {
        let dir = tempdir()?;
        let now = Utc::now();
        let push_hash = "dddd1111eeee2222dddd1111eeee2222dddd1111";
        let irc_hash = "eeee3333ffff4444eeee3333ffff4444eeee3333";

        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mv_root = dir.path().join("Library/movies");
        std::fs::create_dir_all(&mv_root)?;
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

        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "hd-1080p".into(),
            root_path: mv_root.join("Arrival (2016)"),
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
        .await?;

        let irc_magnet = format!("magnet:?xt=urn:btih:{irc_hash}");
        let (push_res, irc_res) = tokio::join!(
            mgr.radarr_compat_release_push(json!({
                "title": "Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-PUSH",
                "downloadUrl": format!("magnet:?xt=urn:btih:{push_hash}"),
                "imdbId": "tt2543164",
                "tmdbId": 329865,
                "size": 4_500_000_000_u64,
                "seeders": 25,
                "protocol": "torrent"
            })),
            mgr.handle_irc_announce_movie(
                "racer:catalog",
                "ptp",
                "Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-IRC",
                &irc_magnet,
                4_500_000_000,
                true,
                now,
            )
        );
        let push_arr = push_res?;
        let push_grabbed = push_arr[0]["approved"].as_bool() == Some(true);
        let irc_grab = irc_res?;
        let total_grabs = usize::from(push_grabbed) + usize::from(irc_grab.is_some());
        assert_eq!(
            total_grabs, 1,
            "competing release_push and IRC dispatches must produce exactly one grab: push={push_arr:?}, irc={irc_grab:?}"
        );
        assert_eq!(backend.list_transfers().await?.len(), 1);
        assert_eq!(
            db.list_transfer_bindings_for_item("radarr:329865")
                .await?
                .len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn rescan_movie_command_and_video_item_preview_live_hold_and_rejections() {
        let dir = tempdir().unwrap();
        let mv_root = dir.path().join("movies");
        let tv_root = dir.path().join("tv");
        std::fs::create_dir_all(&mv_root).unwrap();
        std::fs::create_dir_all(&tv_root).unwrap();

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root.clone(),
                tv_root: tv_root.clone(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );

        assert!(command_preview(&json!({ "dryRun": true }), "rescanseries").unwrap());
        assert!(command_preview(&json!({ "preview": true }), "rescanmovie").unwrap());
        assert_eq!(
            classify_arr_command_outcome(&json!({
                "preview": true,
                "scanned": 1,
                "added": 1,
                "unchanged": 0,
                "held": 0
            })),
            ("preview", "preview", "Preview only", "preview")
        );

        let now = Utc::now();
        let arrival_dir = mv_root.join("Arrival (2016)");
        std::fs::create_dir_all(&arrival_dir).unwrap();
        let arrival_file = arrival_dir.join("Arrival (2016).mkv");
        std::fs::write(&arrival_file, b"arrival-video-v1").unwrap();

        let arrival = mgr
            .radarr_compat_movie_add(json!({
                "title": "Arrival",
                "year": 2016,
                "tmdbId": 329865,
                "rootFolderPath": mv_root.to_string_lossy()
            }))
            .await
            .unwrap();
        let arrival_id = arrival["id"].as_u64().unwrap();

        let dune_dir = mv_root.join("Dune (2021)");
        std::fs::create_dir_all(&dune_dir).unwrap();
        let dune = mgr
            .radarr_compat_movie_add(json!({
                "title": "Dune",
                "year": 2021,
                "tmdbId": 438631,
                "rootFolderPath": mv_root.to_string_lossy()
            }))
            .await
            .unwrap();
        let dune_id = dune["id"].as_u64().unwrap();

        // Broad, absent, or path-bearing RescanMovie requests are unsupported.
        for body in [
            json!({ "name": "RescanMovie" }),
            json!({ "name": "RescanMovie", "dryRun": true }),
            json!({ "name": "RescanMovie", "movieIds": [arrival_id, dune_id] }),
            json!({ "name": "RescanMovie", "movieId": arrival_id, "path": arrival_dir.to_string_lossy() }),
        ] {
            let err = mgr
                .arr_compat_command_execute("radarr", body)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Parse(ref msg) if msg.starts_with("unsupported")),
                "unexpected error: {err}"
            );
        }

        // Invalid movieId/movieIds combinations fail validation.
        for body in [
            json!({ "name": "RescanMovie", "movieId": 0 }),
            json!({ "name": "RescanMovie", "movieIds": [] }),
            json!({ "name": "RescanMovie", "movieId": arrival_id, "movieIds": [arrival_id] }),
        ] {
            assert!(matches!(
                mgr.arr_compat_command_execute("radarr", body).await,
                Err(MonarrError::Parse(_))
            ));
        }

        // Cross-domain Sonarr ID must not resolve in Radarr RescanMovie.
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:9001".into(),
            kind: MediaKind::Tv,
            title: "Other Show".into(),
            year: Some(2022),
            external_id: Some("tvdb:9001".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: tv_root.join("Other Show"),
            status: "wanted".into(),
            metadata_json: json!({ "tvdb_id": 9001 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.get_or_assign_compat_id("sonarr", "item", "sonarr:9001", Some(9001))
            .await
            .unwrap();
        assert!(matches!(
            mgr.arr_compat_command_execute(
                "radarr",
                json!({ "name": "RescanMovie", "movieId": 9001 })
            )
            .await,
            Err(MonarrError::NotFound(_))
        ));

        // Ambiguous preferred compat IDs must not fall back to an arbitrary first item.
        for suffix in ["a", "b"] {
            db.upsert_catalog_item(&CatalogItem {
                id: format!("custom-dup-{suffix}"),
                kind: MediaKind::Movie,
                title: format!("Dup {suffix}"),
                year: Some(2023),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: mv_root.join(format!("Dup {suffix} (2023)")),
                status: "wanted".into(),
                metadata_json: json!({ "radarr_id": 777777 }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
        assert!(matches!(
            mgr.arr_compat_command_execute(
                "radarr",
                json!({ "name": "RescanMovie", "movieId": 777777 })
            )
            .await,
            Err(MonarrError::Parse(_))
        ));

        // Preview never changes library.
        let preview = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "RescanMovie", "movieId": arrival_id, "dryRun": true }),
            )
            .await
            .unwrap();
        assert_eq!(preview["status"], "preview");
        assert_eq!(preview["result"], "preview");
        assert_eq!(preview["monarrResult"]["outcome"], "preview");
        assert_eq!(
            preview["monarrResult"]["scan"],
            json!({ "preview": true, "scanned": 1, "added": 1, "unchanged": 0, "held": 0 })
        );
        assert!(db
            .list_media_files(Some("radarr:329865".into()))
            .await
            .unwrap()
            .is_empty());

        // Live RescanMovie via movieIds registers the file.
        let live = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "RescanMovie", "movieIds": [arrival_id] }),
            )
            .await
            .unwrap();
        assert_eq!(live["status"], "completed");
        assert_eq!(live["result"], "successful");
        assert_eq!(live["monarrResult"]["outcome"], "executed");
        assert_eq!(
            live["monarrResult"]["scan"],
            json!({ "preview": false, "scanned": 1, "added": 1, "unchanged": 0, "held": 0 })
        );
        assert_eq!(
            db.list_media_files(Some("radarr:329865".into()))
                .await
                .unwrap()
                .len(),
            1
        );

        // Second live RescanMovie reports unchanged.
        let second = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "RescanMovie", "movieId": arrival_id }),
            )
            .await
            .unwrap();
        assert_eq!(
            second["monarrResult"]["scan"],
            json!({ "preview": false, "scanned": 1, "added": 0, "unchanged": 1, "held": 0 })
        );

        // Changed file bytes are reported as held in preview without mutating DB, then held on live scan.
        std::fs::write(&arrival_file, b"arrival-video-v2-changed-size").unwrap();
        let held_preview = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "RescanMovie", "movieId": arrival_id, "preview": true }),
            )
            .await
            .unwrap();
        assert_eq!(held_preview["status"], "preview");
        assert_eq!(
            held_preview["monarrResult"]["scan"],
            json!({ "preview": true, "scanned": 1, "added": 0, "unchanged": 0, "held": 1 })
        );
        assert_eq!(
            db.list_media_files(Some("radarr:329865".into()))
                .await
                .unwrap()
                .len(),
            1
        );

        let held_live = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "RescanMovie", "movieId": arrival_id }),
            )
            .await
            .unwrap();
        assert_eq!(
            held_live["monarrResult"]["scan"],
            json!({ "preview": false, "scanned": 1, "added": 0, "unchanged": 0, "held": 1 })
        );
        assert!(db
            .list_media_files(Some("radarr:329865".into()))
            .await
            .unwrap()
            .is_empty());

        // Direct rescan_video_item rejects root-level targets and unavailable storage.
        let mut bad_root_item = db.get_catalog_item("radarr:329865").await.unwrap().unwrap();
        bad_root_item.root_path = mv_root.clone();
        assert!(matches!(
            mgr.rescan_video_item(&bad_root_item, true).await,
            Err(MonarrError::Policy(_))
        ));

        let arrival_item = db.get_catalog_item("radarr:329865").await.unwrap().unwrap();
        let mut missing_cfg = mgr.media_cfg();
        missing_cfg.movie_root = dir.path().join("unmounted-movies");
        mgr.update_media_config(missing_cfg);
        assert!(matches!(
            mgr.rescan_video_item(&arrival_item, true).await,
            Err(MonarrError::Policy(_) | MonarrError::Storage(_))
        ));
    }

    #[tokio::test]
    async fn rescan_command_receipts_scrub_forbidden_paths_and_serialize_safely() {
        let dir = tempdir().unwrap();
        let mv_root = dir.path().join("movies");
        std::fs::create_dir_all(&mv_root).unwrap();

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root.clone(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );

        let arrival_dir = mv_root.join("Arrival (2016)");
        std::fs::create_dir_all(&arrival_dir).unwrap();
        let arrival = mgr
            .radarr_compat_movie_add(json!({
                "title": "Arrival",
                "year": 2016,
                "tmdbId": 329865,
                "rootFolderPath": mv_root.to_string_lossy()
            }))
            .await
            .unwrap();
        let arrival_id = arrival["id"].as_u64().unwrap();

        // Valid scoped preview persists allowlisted scope and dry-run flag.
        let preview = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "RescanMovie", "movieIds": [arrival_id], "preview": true }),
            )
            .await
            .unwrap();
        assert_eq!(preview["status"], "preview");
        assert_eq!(
            preview["body"],
            json!({ "name": "RescanMovie", "movieIds": [arrival_id], "preview": true })
        );

        // Malformed dryRun flag is parsed before unsupported path, and neither DB nor GET/list leaks forbidden fields.
        let malformed_err = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({
                    "name": "RescanMovie",
                    "movieId": arrival_id,
                    "path": "/etc/passwd",
                    "token": "secret-token",
                    "nested": { "secret": 1 },
                    "unknown": "drop-me",
                    "dryRun": "not-a-bool"
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            malformed_err,
            MonarrError::Parse(ref msg) if msg == "invalid dryRun flag"
        ));

        // Path-bearing RescanMovie without malformed flags is rejected as unsupported, and neither DB nor GET/list leaks forbidden fields.
        let path_err = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({
                    "name": "RescanMovie",
                    "movieId": arrival_id,
                    "path": "/etc/passwd",
                    "token": "secret-token",
                    "nested": { "secret": 1 },
                    "unknown": "drop-me"
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            path_err,
            MonarrError::Parse(ref msg) if msg == "unsupported radarr command 'RescanMovie'"
        ));

        let stored_rows = db.list_arr_commands("radarr", 10).await.unwrap();
        assert_eq!(stored_rows.len(), 3);
        let failed_rows: Vec<_> = stored_rows
            .iter()
            .filter(|r| r.status == "failed")
            .collect();
        assert_eq!(failed_rows.len(), 2);
        let listed = mgr.arr_compat_commands_list("radarr").await.unwrap();
        assert_eq!(listed.as_array().map(Vec::len), Some(3));
        assert!(!listed.to_string().contains("/etc/passwd"));
        assert!(!listed.to_string().contains("secret-token"));
        assert!(!listed.to_string().contains("not-a-bool"));
        assert!(!listed.to_string().contains("drop-me"));

        for rejected_row in failed_rows {
            assert_eq!(
                rejected_row.body_json,
                json!({ "name": "RescanMovie", "movieId": arrival_id })
            );
            let fetched = mgr
                .arr_compat_command_get("radarr", rejected_row.id)
                .await
                .unwrap();
            assert_eq!(fetched["status"], "failed");
            assert_eq!(fetched["result"], "unsuccessful");
            assert_eq!(
                fetched["body"],
                json!({ "name": "RescanMovie", "movieId": arrival_id })
            );
            assert!(!fetched.to_string().contains("/etc/passwd"));
            assert!(!fetched.to_string().contains("secret-token"));
            assert!(!fetched.to_string().contains("not-a-bool"));
            assert!(!fetched.to_string().contains("drop-me"));
        }

        // Older synthetic RescanSeries/RescanMovie rows are scrubbed at serialization too.
        let old_sonarr = db
            .insert_arr_command(
                "sonarr",
                "RescanSeries",
                &json!({
                    "name": "RescanSeries",
                    "seriesId": 42,
                    "seriesIds": [42, 43],
                    "dryRun": true,
                    "path": "/etc/shadow",
                    "token": "old-secret",
                    "nested": { "k": "v" }
                }),
            )
            .await
            .unwrap();
        db.finish_arr_command(
            old_sonarr.id,
            "failed",
            "unsuccessful",
            Some("unsupported sonarr command 'RescanSeries'"),
            &json!({ "error": "unsupported", "outcome": "unsupported" }),
        )
        .await
        .unwrap();

        let sonarr_list = mgr.arr_compat_commands_list("sonarr").await.unwrap();
        let sonarr_get = mgr
            .arr_compat_command_get("sonarr", old_sonarr.id)
            .await
            .unwrap();
        assert_eq!(sonarr_get["name"], "RescanSeries");
        assert_eq!(sonarr_get["status"], "failed");
        assert_eq!(
            sonarr_get["body"],
            json!({
                "name": "RescanSeries",
                "seriesId": 42,
                "seriesIds": [42, 43],
                "dryRun": true
            })
        );
        assert!(!sonarr_list.to_string().contains("/etc/shadow"));
        assert!(!sonarr_list.to_string().contains("old-secret"));

        // Unrelated commands that legitimately take paths are untouched.
        let scan_body = json!({ "name": "DownloadedMoviesScan", "path": "/downloads/ok" });
        assert_eq!(
            sanitize_arr_command_body("DownloadedMoviesScan", &scan_body),
            scan_body
        );
    }

    #[tokio::test]
    async fn rename_movie_command_requires_explicit_dry_run_false_and_enforces_guards() {
        let dir = tempdir().unwrap();
        let mv_root = dir.path().join("movies");
        let dl_root = dir.path().join("downloads");
        std::fs::create_dir_all(&mv_root).unwrap();
        std::fs::create_dir_all(&dl_root).unwrap();

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root.clone(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );

        let now = Utc::now();
        let added = mgr
            .radarr_compat_movie_add(json!({
                "title": "Arrival",
                "year": 2016,
                "tmdbId": 329865,
                "rootFolderPath": mv_root.to_string_lossy()
            }))
            .await
            .unwrap();
        let movie_id = added["id"].as_u64().unwrap();
        let item_id = "radarr:329865";

        let rel_title = "Arrival.2016.1080p.WEB-DL-NTb";
        let src_mkv = dl_root.join(format!("{rel_title}.mkv"));
        let src_srt = src_mkv.with_extension("en.srt");
        std::fs::write(&src_mkv, b"arrival-video-payload").unwrap();
        std::fs::write(&src_srt, b"arrival-subtitle-payload").unwrap();

        let hnr_hash = "deadbeef00001111222233334444555566667777";
        let mut hnr_binding = TransferBinding {
            id: "bind-hnr-1".into(),
            info_hash: hnr_hash.into(),
            catalog_item_id: item_id.into(),
            node_ids: Vec::new(),
            indexer_id: Some("ptp".into()),
            release_title: rel_title.into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::Seeding,
            hnr_protected: true,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        db.upsert_transfer_binding(&hnr_binding).await.unwrap();

        let imported = mgr
            .import_movie_file_canonical(item_id, &src_mkv, rel_title, Some(hnr_hash.into()), None)
            .await
            .unwrap();
        let orig_video = imported.dest_path.clone();
        let orig_sidecar = orig_video.with_extension("en.srt");
        assert!(orig_video.exists());
        assert!(orig_sidecar.exists());
        while rx.try_recv().is_ok() {}

        let mut naming = mgr.load_radarr_naming().await;
        naming.rename_movies = true;
        naming.standard_movie_format = "{Movie Title} ({Release Year}) - {Release Group}".into();
        db.upsert_naming_config(MediaKind::Movie, &serde_json::to_value(&naming).unwrap())
            .await
            .unwrap();

        // Dry run previews without touching files.
        let preview = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "RenameMovie", "movieId": movie_id, "dryRun": true }),
            )
            .await
            .unwrap();
        assert_eq!(preview["status"], "preview");
        assert_eq!(preview["result"], "preview");
        assert_eq!(preview["monarrResult"]["outcome"], "preview");
        let planned_path = PathBuf::from(
            preview["monarrResult"]["preview"][0]["items"][0]["proposed_path"]
                .as_str()
                .unwrap(),
        );
        assert_ne!(planned_path, orig_video);
        assert!(!planned_path.exists());
        assert!(orig_video.exists());
        assert!(orig_sidecar.exists());

        // Missing live confirmation (omitted dryRun, snake_case dry_run:false, or non-bool dryRun)
        // must remain held with zero writes.
        for body in [
            json!({ "name": "RenameMovie", "movieId": movie_id }),
            json!({ "name": "RenameMovie", "movieId": movie_id, "dry_run": false }),
        ] {
            let err = mgr
                .arr_compat_command_execute("radarr", body)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Parse(ref msg) if msg.starts_with("unsupported")),
                "unexpected error: {err}"
            );
        }
        assert!(matches!(
            mgr.arr_compat_command_execute(
                "radarr",
                json!({ "name": "RenameMovie", "movieId": movie_id, "dryRun": "false" }),
            )
            .await,
            Err(MonarrError::Parse(_))
        ));

        // Partial/selected file targets must be rejected even with dryRun:false.
        for body in [
            json!({ "name": "RenameMovie", "movieId": movie_id, "dryRun": false, "files": [1] }),
            json!({ "name": "RenameMovie", "movieId": movie_id, "dryRun": false, "fileIds": [1] }),
        ] {
            let err = mgr
                .arr_compat_command_execute("radarr", body)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Parse(ref msg) if msg.starts_with("unsupported")),
                "unexpected error: {err}"
            );
        }

        // Ambiguous compat IDs must fail closed.
        for suffix in ["a", "b"] {
            db.upsert_catalog_item(&CatalogItem {
                id: format!("custom-rename-dup-{suffix}"),
                kind: MediaKind::Movie,
                title: format!("Dup {suffix}"),
                year: Some(2023),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: mv_root.join(format!("Dup {suffix} (2023)")),
                status: "wanted".into(),
                metadata_json: json!({ "radarr_id": 888888 }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
        assert!(matches!(
            mgr.arr_compat_command_execute(
                "radarr",
                json!({ "name": "RenameMovie", "movieId": 888888, "dryRun": false }),
            )
            .await,
            Err(MonarrError::Parse(_))
        ));

        // MutationPolicy lock must block live RenameMovie before any file writes.
        mgr.set_mutation_policy(MutationPolicy {
            lock_runtime_mutations: true,
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: false,
        });
        assert!(matches!(
            mgr.arr_compat_command_execute(
                "radarr",
                json!({ "name": "RenameMovie", "movieId": movie_id, "dryRun": false }),
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        mgr.set_mutation_policy(MutationPolicy::default());

        // Safety verdict: HnR-protected file is held without renaming.
        let held = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "RenameMovie", "movieId": movie_id, "dryRun": false }),
            )
            .await
            .unwrap();
        assert_eq!(held["status"], "completed");
        assert_eq!(held["monarrResult"]["results"][0]["renamed"], 0);
        assert_eq!(
            held["monarrResult"]["results"][0]["items"][0]["safeToRename"],
            false
        );
        assert_eq!(
            held["monarrResult"]["results"][0]["items"][0]["blockReason"],
            "hnr_protected"
        );
        assert_eq!(
            held["monarrResult"]["results"][0]["items"][0]["applied"],
            false
        );
        assert!(orig_video.exists());
        assert!(orig_sidecar.exists());
        assert!(!planned_path.exists());

        // Release HnR lock -> conflicting destination video or sidecar fails closed without
        // clobbering pre-existing files, partially renaming, or leaving a stuck receipt.
        hnr_binding.hnr_protected = false;
        db.upsert_transfer_binding(&hnr_binding).await.unwrap();

        let new_sidecar = planned_path.with_extension("en.srt");
        let rename_receipt_key = format!("publication.rename.v1.{}", imported.media_file_id);

        let foreign_video_bytes = b"unrelated-preexisting-video";
        std::fs::write(&planned_path, foreign_video_bytes).unwrap();
        let video_collision = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "RenameMovie", "movieId": movie_id, "dryRun": false }),
            )
            .await;
        assert!(
            matches!(video_collision, Err(MonarrError::Storage(_))),
            "expected destination video collision to fail: {video_collision:?}"
        );
        assert_eq!(std::fs::read(&planned_path).unwrap(), foreign_video_bytes);
        assert!(!new_sidecar.exists());
        assert_eq!(
            std::fs::read(&orig_video).unwrap(),
            b"arrival-video-payload"
        );
        assert_eq!(
            std::fs::read(&orig_sidecar).unwrap(),
            b"arrival-subtitle-payload"
        );
        assert_eq!(
            db.verified_media_file(&imported.media_file_id)
                .await
                .unwrap()
                .unwrap()
                .path,
            orig_video
        );
        assert!(db.get_kv(&rename_receipt_key).await.unwrap().is_none());
        assert!(rx.try_recv().is_err());
        std::fs::remove_file(&planned_path).unwrap();

        let foreign_sidecar_bytes = b"unrelated-preexisting-sidecar";
        std::fs::write(&new_sidecar, foreign_sidecar_bytes).unwrap();
        let sidecar_collision = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "RenameMovie", "movieId": movie_id, "dryRun": false }),
            )
            .await;
        assert!(
            matches!(sidecar_collision, Err(MonarrError::Storage(_))),
            "expected destination sidecar collision to fail: {sidecar_collision:?}"
        );
        assert_eq!(std::fs::read(&new_sidecar).unwrap(), foreign_sidecar_bytes);
        assert!(!planned_path.exists());
        assert_eq!(
            std::fs::read(&orig_video).unwrap(),
            b"arrival-video-payload"
        );
        assert_eq!(
            std::fs::read(&orig_sidecar).unwrap(),
            b"arrival-subtitle-payload"
        );
        assert_eq!(
            db.verified_media_file(&imported.media_file_id)
                .await
                .unwrap()
                .unwrap()
                .path,
            orig_video
        );
        assert!(db.get_kv(&rename_receipt_key).await.unwrap().is_none());
        assert!(rx.try_recv().is_err());
        std::fs::remove_file(&new_sidecar).unwrap();

        // After resolving conflicts -> explicit dryRun:false executes guarded rename + sidecar recovery.
        let live = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "RenameMovie", "movieId": movie_id, "dryRun": false }),
            )
            .await
            .unwrap();
        assert_eq!(live["status"], "completed");
        assert_eq!(live["result"], "successful");
        assert_eq!(live["monarrResult"]["outcome"], "executed");
        assert_eq!(live["monarrResult"]["results"][0]["renamed"], 1);
        assert_eq!(live["monarrResult"]["results"][0]["sidecarsRenamed"], 1);
        assert_eq!(
            live["monarrResult"]["results"][0]["items"][0]["applied"],
            true
        );

        assert!(!orig_video.exists());
        assert!(!orig_sidecar.exists());
        assert_eq!(
            std::fs::read(&planned_path).unwrap(),
            b"arrival-video-payload"
        );
        assert_eq!(
            std::fs::read(&new_sidecar).unwrap(),
            b"arrival-subtitle-payload"
        );
        assert_eq!(
            db.verified_media_file(&imported.media_file_id)
                .await
                .unwrap()
                .unwrap()
                .path,
            planned_path
        );
        assert!(db.get_kv(&rename_receipt_key).await.unwrap().is_none());
        assert!(matches!(rx.try_recv(), Ok(MonarrEvent::FileRenamed { .. })));

        // Repeat explicit RenameMovie avoids duplicate rename or duplicate event.
        let repeat = mgr
            .arr_compat_command_execute(
                "radarr",
                json!({ "name": "RenameMovie", "movieId": movie_id, "dryRun": false }),
            )
            .await
            .unwrap();
        assert_eq!(repeat["status"], "completed");
        assert_eq!(repeat["monarrResult"]["results"][0]["renamed"], 0);
        assert_eq!(repeat["monarrResult"]["results"][0]["sidecarsRenamed"], 0);
        assert_eq!(
            repeat["monarrResult"]["results"][0]["items"][0]["applied"],
            false
        );
        assert!(rx.try_recv().is_err());
        assert!(planned_path.exists());
        assert!(new_sidecar.exists());
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn video_history_classifies_outcomes_filters_dates_and_projects_items() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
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
        let t0 = now - Duration::hours(4);
        let t1 = now - Duration::hours(3);
        let t2 = now - Duration::hours(2);
        let t3 = now - Duration::hours(1);

        // Seed two TV series and one Movie.
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: tv_root.join("Severance"),
            status: "wanted".into(),
            metadata_json: json!({
                "sonarr_id": 15,
                "tvdb_id": 371980,
                "root_folder_path": tv_root.to_string_lossy().to_string(),
            }),
            created_at: t0,
            updated_at: t0,
        })
        .await
        .unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:999999".into(),
            kind: MediaKind::Tv,
            title: "Other Show".into(),
            year: Some(2023),
            external_id: Some("tvdb:999999".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: tv_root.join("Other Show"),
            status: "wanted".into(),
            metadata_json: json!({
                "sonarr_id": 99,
                "tvdb_id": 999999,
                "root_folder_path": tv_root.to_string_lossy().to_string(),
            }),
            created_at: t0,
            updated_at: t0,
        })
        .await
        .unwrap();
        db.upsert_catalog_nodes_batch(&[
            monarr_core::CatalogNode {
                id: "sonarr:371980:s01e01".into(),
                catalog_item_id: "sonarr:371980".into(),
                parent_node_id: Some("sonarr:371980:s01".into()),
                node_kind: monarr_core::CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(1),
                title: "Good News About Hell".into(),
                monitored: true,
                air_or_release_at: Some(t0),
                status: monarr_core::NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({ "sonarr_episode_id": 101 }),
                created_at: t0,
                updated_at: t0,
            },
            monarr_core::CatalogNode {
                id: "sonarr:371980:s02e01".into(),
                catalog_item_id: "sonarr:371980".into(),
                parent_node_id: Some("sonarr:371980:s02".into()),
                node_kind: monarr_core::CatalogNodeKind::Episode,
                index_number: Some(2),
                secondary_index: Some(1),
                title: "Hello Ms Cobel".into(),
                monitored: true,
                air_or_release_at: Some(t1),
                status: monarr_core::NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({ "sonarr_episode_id": 201 }),
                created_at: t0,
                updated_at: t0,
            },
            monarr_core::CatalogNode {
                id: "sonarr:999999:s01e01".into(),
                catalog_item_id: "sonarr:999999".into(),
                parent_node_id: Some("sonarr:999999:s01".into()),
                node_kind: monarr_core::CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(1),
                title: "Foreign Pilot".into(),
                monitored: true,
                air_or_release_at: Some(t0),
                status: monarr_core::NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({ "sonarr_episode_id": 901 }),
                created_at: t0,
                updated_at: t0,
            },
        ])
        .await
        .unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tmdb:329865".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: movie_root.join("Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({
                "radarr_id": 42,
                "tmdb_id": 329865,
                "root_folder_path": movie_root.to_string_lossy().to_string(),
            }),
            created_at: t0,
            updated_at: t0,
        })
        .await
        .unwrap();

        // Insert TV history records covering snatched, imported, failed, blocklisted, and foreign node_id.
        for rec in [
            monarr_core::GrabHistoryRecord {
                id: "gh-tv-1".into(),
                indexer_id: "btn".into(),
                catalog_item_id: "sonarr:371980".into(),
                node_id: Some("sonarr:371980:s01e01".into()),
                info_hash: Some("aa11".into()),
                release_title: "Severance.S01E01.1080p.WEB-DL-GRP".into(),
                score: 100,
                outcome: "snatched".into(),
                reason: Some("internal-secret-reason".into()),
                created_at: t0,
            },
            monarr_core::GrabHistoryRecord {
                id: "gh-tv-2".into(),
                indexer_id: "btn".into(),
                catalog_item_id: "sonarr:371980".into(),
                node_id: Some("sonarr:371980:s02e01".into()),
                info_hash: Some("bb22".into()),
                release_title: "Severance.S02E01.1080p.WEB-DL-GRP".into(),
                score: 120,
                outcome: "failed".into(),
                reason: Some("bad-crc".into()),
                created_at: t1,
            },
            monarr_core::GrabHistoryRecord {
                id: "gh-tv-3".into(),
                indexer_id: "btn".into(),
                catalog_item_id: "sonarr:371980".into(),
                node_id: Some("sonarr:999999:s01e01".into()),
                info_hash: Some("cc33".into()),
                release_title: "Severance.S02E01.720p.WEB-DL-GRP".into(),
                score: 90,
                outcome: "blocklisted".into(),
                reason: Some("blocklisted-hash".into()),
                created_at: t2,
            },
            monarr_core::GrabHistoryRecord {
                id: "gh-tv-4".into(),
                indexer_id: "btn".into(),
                catalog_item_id: "sonarr:371980".into(),
                node_id: Some("sonarr:371980:s02e01".into()),
                info_hash: Some("dd44".into()),
                release_title: "Severance.S02E01.2160p.WEB-DL-GRP".into(),
                score: 200,
                outcome: "imported".into(),
                reason: None,
                created_at: t3,
            },
            monarr_core::GrabHistoryRecord {
                id: "gh-mv-1".into(),
                indexer_id: "ptp".into(),
                catalog_item_id: "radarr:329865".into(),
                node_id: None,
                info_hash: Some("ee55".into()),
                release_title: "Arrival.2016.1080p.BluRay-GRP".into(),
                score: 150,
                outcome: "failed".into(),
                reason: Some("private-reason".into()),
                created_at: t1,
            },
            monarr_core::GrabHistoryRecord {
                id: "gh-mv-2".into(),
                indexer_id: "ptp".into(),
                catalog_item_id: "radarr:329865".into(),
                node_id: None,
                info_hash: Some("ff66".into()),
                release_title: "Arrival.2016.2160p.UHD.BluRay-GRP".into(),
                score: 250,
                outcome: "imported".into(),
                reason: None,
                created_at: t3,
            },
        ] {
            db.insert_grab_history(&rec).await.unwrap();
        }

        // Shared arr_compat_history_paged must classify failed/blocklisted accurately and align episodeId.
        let paged_tv = mgr
            .arr_compat_history_paged(MediaKind::Tv, 1, 20)
            .await
            .unwrap();
        let paged_records = paged_tv["records"].as_array().unwrap();
        assert_eq!(paged_records.len(), 4);
        assert_eq!(paged_records[0]["eventType"], "downloadFolderImported");
        assert_eq!(paged_records[0]["episodeId"], 201);
        assert_eq!(paged_records[1]["eventType"], "downloadIgnored");
        assert_eq!(paged_records[2]["eventType"], "downloadFailed");
        assert_eq!(paged_records[3]["eventType"], "grabbed");
        assert_eq!(paged_records[3]["episodeId"], 101);
        assert!(paged_records[2].get("reason").is_none());

        // Native video_history for TV item with ascending=true, include_item=true, include_episode=true.
        let tv_hist = mgr
            .video_history(
                MediaKind::Tv,
                monarr_core::VideoHistoryQuery {
                    item_id: Some(15),
                    include_item: true,
                    include_episode: true,
                    ascending: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let tv_rows = tv_hist.as_array().unwrap();
        assert_eq!(tv_rows.len(), 4);
        assert_eq!(tv_rows[0]["eventType"], "grabbed");
        assert_eq!(tv_rows[0]["series"]["id"], 15);
        assert_eq!(tv_rows[0]["episode"]["id"], 101);
        assert_eq!(tv_rows[1]["eventType"], "downloadFailed");
        assert_eq!(tv_rows[2]["eventType"], "downloadIgnored");
        // Foreign node_id must never attach a foreign item's episode node.
        assert!(tv_rows[2].get("episode").is_none());
        assert_eq!(tv_rows[3]["eventType"], "downloadFolderImported");
        assert_eq!(tv_rows[3]["episode"]["id"], 201);

        // Season filter on TV item.
        let season1 = mgr
            .video_history(
                MediaKind::Tv,
                monarr_core::VideoHistoryQuery {
                    item_id: Some(15),
                    season: Some(1),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(season1.as_array().unwrap().len(), 1);
        assert_eq!(season1[0]["episodeId"], 101);

        // Since + event_type filter on Movie with include_item=true.
        let mv_hist = mgr
            .video_history(
                MediaKind::Movie,
                monarr_core::VideoHistoryQuery {
                    since: Some(t2),
                    event_type: Some("downloadFolderImported".into()),
                    include_item: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mv_rows = mv_hist.as_array().unwrap();
        assert_eq!(mv_rows.len(), 1);
        assert_eq!(mv_rows[0]["movieId"], 42);
        assert_eq!(mv_rows[0]["movie"]["id"], 42);
        assert_eq!(mv_rows[0]["eventType"], "downloadFolderImported");

        // Safety rejections.
        assert!(mgr
            .video_history(
                MediaKind::Music,
                monarr_core::VideoHistoryQuery {
                    since: Some(t0),
                    ..Default::default()
                }
            )
            .await
            .is_err());
        assert!(mgr
            .video_history(
                MediaKind::Music,
                monarr_core::VideoHistoryQuery {
                    item_id: Some(1),
                    ..Default::default()
                }
            )
            .await
            .is_err());
        assert!(mgr
            .video_history(MediaKind::Tv, monarr_core::VideoHistoryQuery::default())
            .await
            .is_err());
        assert!(mgr
            .video_history(
                MediaKind::Tv,
                monarr_core::VideoHistoryQuery {
                    item_id: Some(15),
                    since: Some(t0),
                    ..Default::default()
                }
            )
            .await
            .is_err());
        assert!(mgr
            .video_history(
                MediaKind::Movie,
                monarr_core::VideoHistoryQuery {
                    item_id: Some(42),
                    season: Some(1),
                    ..Default::default()
                }
            )
            .await
            .is_err());
        assert!(mgr
            .video_history(
                MediaKind::Movie,
                monarr_core::VideoHistoryQuery {
                    item_id: Some(42),
                    include_episode: true,
                    ..Default::default()
                }
            )
            .await
            .is_err());
        assert!(mgr
            .video_history(
                MediaKind::Movie,
                monarr_core::VideoHistoryQuery {
                    item_id: Some(42),
                    event_type: Some("episodeFileDeleted".into()),
                    ..Default::default()
                }
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn dual_version_movie_rss_sync_grabs_hd_when_uhd_on_disk_and_rejects_downgrade(
    ) -> Result<()> {
        let dir = tempdir()?;
        let now = Utc::now();
        let pub_date = (now - Duration::hours(2)).to_rfc2822();
        let rss_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Fixture.2024.1080p.WEB-DL.DDP5.1.H.264-NTb</title>
      <guid>rss-dual-1080</guid>
      <pubDate>{pub_date}</pubDate>
      <link>magnet:?xt=urn:btih:aaaa2222bbbb3333cccc4444dddd5555eeee6666</link>
      <enclosure url="magnet:?xt=urn:btih:aaaa2222bbbb3333cccc4444dddd5555eeee6666" length="4000000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="tmdbid" value="9902025" />
    </item>
  </channel>
</rss>"#
        );
        let url_hd = spawn_movie_torznab(Box::leak(rss_xml.into_boxed_str())).await;

        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let mut idx_cfg = build_torznab_indexer(url_hd);
        idx_cfg.ignore_env_proxy = Some(true);
        let indexers = IndexerHub::from_configs(&[idx_cfg], db.clone(), events.clone())?;
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend).await;

        let mv_root = dir.path().join("Library/movies");
        let item_dir = mv_root.join("Fixture (2024)");
        std::fs::create_dir_all(&item_dir)?;
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root,
                movie_automation_enabled: true,
                movie_automation_dry_run: true,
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

        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:9902025".into(),
            kind: MediaKind::Movie,
            title: "Fixture".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir.clone(),
            status: "available".into(),
            metadata_json: json!({
                "tmdb_id": 9902025,
                "allow_dual_version": true,
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
                "runtime": 115
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let uhd_path = item_dir.join("Fixture.2024.Bluray-2160p.mkv");
        std::fs::write(&uhd_path, b"uhd-bytes")?;
        let uhd_id = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-rss-uhd".into(),
                catalog_item_id: "radarr:9902025".into(),
                path: uhd_path,
                size_bytes: 20_000_000_000,
                dev: 1,
                ino: 201,
                quality_label: "Bluray-2160p".into(),
                score: 0,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: uhd_id,
            node_ids: Vec::new(),
            quality_json: serde_json::to_value(QualityModel {
                quality: ArrQuality::Bluray2160p,
                ..Default::default()
            })
            .unwrap(),
            custom_formats_json: json!([]),
            release_group: Some("NTb".into()),
            scene_name: None,
            edition: None,
            languages_json: json!(["English"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        // RSS sync approves 1080p HD candidate despite 2160p already existing on disk.
        let rep = mgr.run_movie_rss_sync_cycle(Some(true)).await?;
        assert_eq!(rep.would_grab.len(), 1);
        assert_eq!(
            rep.would_grab[0]["release_title"],
            "Fixture.2024.1080p.WEB-DL.DDP5.1.H.264-NTb"
        );

        // Once 1080p HD exists on disk, a 720p RSS candidate is rejected as a downgrade.
        let hd_path = item_dir.join("Fixture.2024.WEBDL-1080p.mkv");
        std::fs::write(&hd_path, b"hd-bytes")?;
        let hd_id = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-rss-hd".into(),
                catalog_item_id: "radarr:9902025".into(),
                path: hd_path,
                size_bytes: 4_000_000_000,
                dev: 1,
                ino: 202,
                quality_label: "WEBDL-1080p".into(),
                score: 0,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: hd_id,
            node_ids: Vec::new(),
            quality_json: serde_json::to_value(QualityModel {
                quality: ArrQuality::Webdl1080p,
                ..Default::default()
            })
            .unwrap(),
            custom_formats_json: json!([]),
            release_group: Some("NTb".into()),
            scene_name: None,
            edition: None,
            languages_json: json!(["English"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        let rss_720 = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Fixture.2024.720p.WEB-DL.DDP5.1.H.264-NTb</title>
      <guid>rss-dual-720</guid>
      <pubDate>{pub_date}</pubDate>
      <link>magnet:?xt=urn:btih:ffff2222bbbb3333cccc4444dddd5555eeee6666</link>
      <enclosure url="magnet:?xt=urn:btih:ffff2222bbbb3333cccc4444dddd5555eeee6666" length="2000000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="tmdbid" value="9902025" />
    </item>
  </channel>
</rss>"#
        );
        let url_720 = spawn_movie_torznab(Box::leak(rss_720.into_boxed_str())).await;
        let mut idx_720 = build_torznab_indexer(url_720);
        idx_720.ignore_env_proxy = Some(true);
        let events2 = EventBus::default();
        let mgr_720 = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("Library/movies"),
                movie_automation_enabled: true,
                movie_automation_dry_run: true,
                movie_download_category: "movies".into(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[idx_720], db.clone(), events2.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events2,
        );
        let rep_720 = mgr_720.run_movie_rss_sync_cycle(Some(true)).await?;
        assert!(
            rep_720.would_grab.is_empty(),
            "720p downgrade must be rejected once 1080p exists: {:?}",
            rep_720.would_grab
        );
        Ok(())
    }

    #[tokio::test]
    async fn radarr_compat_calendar_filtered_respects_unmonitored() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("movies"),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        let now = Utc::now();
        for (id, title, monitored, tmdb) in [
            ("radarr:101", "Monitored Movie", true, 101u64),
            ("radarr:102", "Unmonitored Movie", false, 102u64),
        ] {
            db.upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind: MediaKind::Movie,
                title: title.into(),
                year: Some(2026),
                external_id: None,
                monitored,
                quality_profile: "HD-1080p".into(),
                root_path: dir.path().join(format!("movies/{title}")),
                status: "wanted".into(),
                metadata_json: json!({
                    "tmdb_id": tmdb,
                    "minimum_availability": "released",
                    "digital_release": now.to_rfc3339(),
                }),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }
        let start = Some(now - Duration::days(1));
        let end = Some(now + Duration::days(1));
        let monitored_only = mgr
            .radarr_compat_calendar_filtered(start, end, false)
            .await?;
        assert_eq!(monitored_only.as_array().unwrap().len(), 1);
        assert_eq!(monitored_only[0]["title"], "Monitored Movie");

        let with_unmonitored = mgr
            .radarr_compat_calendar_filtered(start, end, true)
            .await?;
        assert_eq!(with_unmonitored.as_array().unwrap().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn radarr_compat_movie_file_update_batch_persists_across_reopen_enforces_atomicity_and_rejects_unsafe_mutations(
    ) -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("radarr_mf_update.db");
        let movie_root = dir.path().join("movies");
        let m1_dir = movie_root.join("Alpha (2024)");
        let m2_dir = movie_root.join("Beta (2025)");
        std::fs::create_dir_all(&m1_dir)?;
        std::fs::create_dir_all(&m2_dir)?;
        let f1_path = m1_dir.join("Alpha.2024.720p.WEB-DL-OLD.mkv");
        let f2_path = m2_dir.join("Beta.2025.720p.WEB-DL-OLD.mkv");
        let b1 = b"alpha-movie-payload-bytes";
        let b2 = b"beta-movie-payload-bytes-extra";
        std::fs::write(&f1_path, b1)?;
        std::fs::write(&f2_path, b2)?;
        let id1 = StorageEngine::inspect_file(&f1_path)?;
        let id2 = StorageEngine::inspect_file(&f2_path)?;

        let build_mgr = |db: Database| -> Result<MediaManager> {
            let events = EventBus::default();
            Ok(MediaManager::new(
                MediaConfig {
                    movie_root: movie_root.clone(),
                    ..Default::default()
                },
                ImportMode::Copy,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[], db, events.clone())?,
                TransferRouter::new(ExternalClientsConfig::default()),
                events,
            ))
        };

        let db = Database::open(&db_path)?;
        let mgr = build_mgr(db.clone())?;
        let now = Utc::now();

        for (cid, title, year, root_p, mf_id, path, disk, tmdb) in [
            (
                "radarr:801",
                "Alpha",
                2024,
                &m1_dir,
                "radarr:mf:8010",
                &f1_path,
                &id1,
                801u64,
            ),
            (
                "radarr:802",
                "Beta",
                2025,
                &m2_dir,
                "radarr:mf:8020",
                &f2_path,
                &id2,
                802u64,
            ),
        ] {
            db.upsert_catalog_item(&CatalogItem {
                id: cid.into(),
                kind: MediaKind::Movie,
                title: title.into(),
                year: Some(year),
                external_id: Some(format!("tmdb:{tmdb}")),
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: root_p.clone(),
                status: "available".into(),
                metadata_json: json!({ "tmdb_id": tmdb }),
                created_at: now,
                updated_at: now,
            })
            .await?;
            db.insert_media_file(&MediaFileEntry {
                id: mf_id.into(),
                catalog_item_id: cid.into(),
                path: path.clone(),
                size_bytes: disk.size_bytes,
                dev: disk.dev,
                ino: disk.ino,
                quality_label: "WEBDL-720p".into(),
                score: 0,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;
            db.upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: mf_id.into(),
                node_ids: vec![],
                quality_json: serde_json::to_value(QualityModel {
                    quality: ArrQuality::Webdl720p,
                    ..Default::default()
                })
                .unwrap(),
                custom_formats_json: json!([]),
                release_group: Some("OLD".into()),
                scene_name: Some(format!("{title}.{year}.720p.WEB-DL-OLD")),
                edition: None,
                languages_json: json!([{ "id": 1, "name": "English" }]),
                original_file_path: None,
                updated_at: now,
            })
            .await?;
        }

        let listed = mgr.radarr_compat_movie_files(None, None).await?;
        let listed = listed.as_array().unwrap();
        assert_eq!(listed.len(), 2);
        #[cfg(unix)]
        assert!(listed.iter().all(|file| file["monarrVerified"] == true));
        // Reject empty, duplicate, path/size/movieId tampering, and invalid quality/languages BEFORE any write.
        assert!(matches!(
            mgr.radarr_compat_movie_file_update_batch(vec![]).await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            mgr.radarr_compat_movie_file_update_batch(vec![
                (8010, json!({ "releaseGroup": "GRP1" })),
                (8010, json!({ "releaseGroup": "GRP2" })),
            ])
            .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            mgr.radarr_compat_movie_file_update_batch(vec![(
                8010,
                json!({ "path": "/tmp/evil.mkv", "releaseGroup": "NEWGRP" })
            )])
            .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            mgr.radarr_compat_movie_file_update_batch(vec![(
                8010,
                json!({ "size": 999999u64, "releaseGroup": "NEWGRP" })
            )])
            .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            mgr.radarr_compat_movie_file_update_batch(vec![(
                8010,
                json!({ "releaseGroup": "../bad/group" })
            )])
            .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            mgr.radarr_compat_movie_file_update_batch(vec![(
                8010,
                json!({ "quality": { "quality": { "id": 3, "name": "WEBDL-1080p" }, "revision": { "version": -1 } } })
            )])
            .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            mgr.radarr_compat_movie_file_update_batch(vec![(8010, json!({ "languages": [] }))])
                .await,
            Err(MonarrError::Parse(_))
        ));

        // Atomic batch failure: item 1 is valid, item 2 is missing -> item 1 MUST remain unchanged.
        assert!(matches!(
            mgr.radarr_compat_movie_file_update_batch(vec![
                (8010, json!({ "releaseGroup": "SHOULD_ROLLBACK" })),
                (999999, json!({ "releaseGroup": "MISSING" })),
            ])
            .await,
            Err(MonarrError::NotFound(_))
        ));
        let before_check = mgr
            .radarr_compat_movie_files(None, Some(vec![8010]))
            .await?;
        assert_eq!(before_check[0]["releaseGroup"], "OLD");

        // Single update (including full readback fields unchanged) succeeds.
        let single_out = mgr
            .radarr_compat_movie_file_update_batch(vec![(
                8010,
                json!({
                    "id": 8010,
                    "path": f1_path.to_string_lossy(),
                    "size": id1.size_bytes,
                    "quality": {
                        "quality": { "id": 7, "name": "Bluray-1080p" },
                        "revision": { "version": 2, "real": 0, "isRepack": true }
                    },
                    "languages": [{ "id": 2, "name": "French" }],
                    "releaseGroup": "DON",
                    "sceneName": "Alpha.2024.1080p.BluRay-DON",
                    "edition": "Director's Cut"
                }),
            )])
            .await?;
        assert_eq!(single_out.len(), 1);
        assert_eq!(single_out[0]["quality"]["quality"]["id"], 7);
        assert_eq!(single_out[0]["quality"]["revision"]["version"], 2);
        assert_eq!(single_out[0]["releaseGroup"], "DON");
        assert_eq!(single_out[0]["edition"], "Director's Cut");
        assert_eq!(single_out[0]["languages"][0]["name"], "French");

        // Bulk update across both files commits atomically.
        let bulk_out = mgr
            .radarr_compat_movie_file_update_batch(vec![
                (8010, json!({ "releaseGroup": "SPARKS" })),
                (
                    8020,
                    json!({
                        "quality": { "quality": { "id": 3, "name": "WEBDL-1080p" } },
                        "releaseGroup": "NTb",
                        "edition": "Extended"
                    }),
                ),
            ])
            .await?;
        assert_eq!(bulk_out.len(), 2);

        // Zero physical file moves or content changes.
        assert_eq!(std::fs::read(&f1_path)?, b1.as_slice());
        assert_eq!(std::fs::read(&f2_path)?, b2.as_slice());

        // Close and reopen SQLite Database -> updated metadata persists and reads back cleanly.
        drop(mgr);
        drop(db);
        let db2 = Database::open(&db_path)?;
        let mgr2 = build_mgr(db2)?;
        let readback = mgr2
            .radarr_compat_movie_files(None, Some(vec![8010, 8020]))
            .await?;
        let arr = readback.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        let r1 = arr.iter().find(|v| v["id"] == 8010).unwrap();
        let r2 = arr.iter().find(|v| v["id"] == 8020).unwrap();
        assert_eq!(r1["releaseGroup"], "SPARKS");
        assert_eq!(r1["quality"]["quality"]["id"], 7);
        assert_eq!(r1["edition"], "Director's Cut");
        assert_eq!(r1["languages"][0]["name"], "French");
        assert_eq!(r2["releaseGroup"], "NTb");
        assert_eq!(r2["quality"]["quality"]["id"], 3);
        assert_eq!(r2["edition"], "Extended");
        Ok(())
    }

    #[tokio::test]
    async fn lidarr_compat_track_file_update_batch_persists_across_reopen_enforces_atomicity_and_rejects_unsafe_mutations(
    ) -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("lidarr_tf_update.db");
        let music_root = dir.path().join("music");
        let artist_dir = music_root.join("Signal Band");
        std::fs::create_dir_all(&artist_dir)?;
        let t1_path = artist_dir.join("01 - Track One.flac");
        let t2_path = artist_dir.join("02 - Track Two.flac");
        std::fs::write(&t1_path, b"flac-track-one-bytes")?;
        std::fs::write(&t2_path, b"flac-track-two-bytes-longer")?;
        let id1 = StorageEngine::inspect_file(&t1_path)?;
        let id2 = StorageEngine::inspect_file(&t2_path)?;

        let build_mgr = |db: Database| -> Result<MediaManager> {
            let events = EventBus::default();
            Ok(MediaManager::new(
                MediaConfig {
                    music_root: music_root.clone(),
                    ..Default::default()
                },
                ImportMode::Copy,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[], db, events.clone())?,
                TransferRouter::new(ExternalClientsConfig::default()),
                events,
            ))
        };

        let db = Database::open(&db_path)?;
        let mgr = build_mgr(db.clone())?;
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "music:artist-1".into(),
            kind: MediaKind::Music,
            title: "Signal Band".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "Lossless".into(),
            root_path: artist_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        for (mf_id, path, disk) in [
            ("music:tf:1", &t1_path, &id1),
            ("music:tf:2", &t2_path, &id2),
        ] {
            db.insert_media_file(&MediaFileEntry {
                id: mf_id.into(),
                catalog_item_id: "music:artist-1".into(),
                path: path.clone(),
                size_bytes: disk.size_bytes,
                dev: disk.dev,
                ino: disk.ino,
                quality_label: "FLAC".into(),
                score: 0,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;
            db.upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: mf_id.into(),
                node_ids: vec![],
                quality_json: json!({
                    "quality": { "id": 6, "name": "FLAC" },
                    "revision": { "version": 1, "real": 0, "isRepack": false }
                }),
                custom_formats_json: json!([]),
                release_group: Some("ORIG".into()),
                scene_name: None,
                edition: None,
                languages_json: json!([]),
                original_file_path: None,
                updated_at: now,
            })
            .await?;
        }
        let cid1 = db
            .get_or_assign_compat_id("lidarr", "track_file", "music:tf:1", Some(101))
            .await?;
        let cid2 = db
            .get_or_assign_compat_id("lidarr", "track_file", "music:tf:2", Some(102))
            .await?;

        // Reject path/size/audioTags tampering fail-closed.
        assert!(matches!(
            mgr.lidarr_compat_track_file_update_batch(vec![(
                cid1,
                json!({ "path": "/tmp/other.flac" })
            )])
            .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            mgr.lidarr_compat_track_file_update_batch(vec![(
                cid1,
                json!({ "audioTags": { "title": "Tampered" } })
            )])
            .await,
            Err(MonarrError::Parse(_))
        ));

        // Atomic failure: valid cid1 + invalid cid2 leaves cid1 unchanged.
        assert!(matches!(
            mgr.lidarr_compat_track_file_update_batch(vec![
                (cid1, json!({ "releaseGroup": "SHOULD_NOT_SAVE" })),
                (cid2, json!({ "size": 12345u64 })),
            ])
            .await,
            Err(MonarrError::Parse(_))
        ));
        let det1_before = db
            .get_media_file_details("music:tf:1")
            .await?
            .expect("det1 exists");
        assert_eq!(det1_before.release_group.as_deref(), Some("ORIG"));

        // Valid atomic batch update.
        let updated = mgr
            .lidarr_compat_track_file_update_batch(vec![
                (
                    cid1,
                    json!({
                        "quality": {
                            "quality": { "id": 20, "name": "FLAC 24bit" },
                            "revision": { "version": 2, "real": 0, "isRepack": false }
                        },
                        "releaseGroup": "VINYL",
                        "sceneName": "Signal.Band-Album-24BIT-FLAC-VINYL"
                    }),
                ),
                (
                    cid2,
                    json!({
                        "quality": { "quality": { "id": 20, "name": "FLAC 24bit" } },
                        "releaseGroup": "VINYL"
                    }),
                ),
            ])
            .await?;
        assert_eq!(updated.len(), 2);
        assert_eq!(updated[0]["quality"]["quality"]["id"], 20);
        assert_eq!(updated[0]["releaseGroup"], "VINYL");
        assert!(t1_path.exists() && t2_path.exists());

        // Reopen SQLite Database and confirm durability.
        drop(mgr);
        drop(db);
        let db2 = Database::open(&db_path)?;
        let det1 = db2
            .get_media_file_details("music:tf:1")
            .await?
            .expect("det1 persisted");
        let det2 = db2
            .get_media_file_details("music:tf:2")
            .await?
            .expect("det2 persisted");
        assert_eq!(det1.release_group.as_deref(), Some("VINYL"));
        assert_eq!(det1.quality_json["quality"]["id"], 20);
        assert_eq!(
            det1.scene_name.as_deref(),
            Some("Signal.Band-Album-24BIT-FLAC-VINYL")
        );
        assert_eq!(det2.release_group.as_deref(), Some("VINYL"));
        assert_eq!(det2.quality_json["quality"]["id"], 20);
        Ok(())
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn w07_exit_movie_import_list_uses_backlog_intent_and_persists_backoff() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let idx_hits = Arc::new(AtomicUsize::new(0));
        let hits_r = Arc::clone(&idx_hits);
        let app = Router::new().route(
            "/api",
            get(move || {
                hits_r.fetch_add(1, Ordering::SeqCst);
                async { r#"<rss version="2.0"><channel></channel></rss>"# }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let mv_root = dir.path().join("movies");
        tokio::fs::create_dir_all(&mv_root).await.unwrap();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let idx_cfg = IndexerConfig {
            id: "w07-mv-idx".into(),
            name: "W07 Movie".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/api"),
            enabled: true,
            requests_per_minute: 600,
            burst: 20,
            priority: 1,
            categories: vec![2000],
            max_queries_per_hour: Some(3),
            interactive_reserve: Some(2),
            hunt_enabled: true,
            ..Default::default()
        };
        let indexers = IndexerHub::from_configs(&[idx_cfg], db.clone(), events.clone()).unwrap();
        // Warm 1 slot so only interactive_reserve=2 remains.
        let _ = indexers
            .search_with_intent(
                &SearchQuery {
                    text: Some("warmup".into()),
                    kind: Some(MediaKind::Movie),
                    categories: vec![2000],
                    ..Default::default()
                },
                IndexerSearchIntent::RssSync,
            )
            .await;
        assert_eq!(idx_hits.load(Ordering::SeqCst), 1);
        assert_eq!(indexers.remaining_hourly_quota("w07-mv-idx").await, Some(2));

        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers.clone(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );

        mgr.radarr_compat_import_list_upsert(
            &json!({
                "name": "W07 Inline Search List",
                "implementation": "TMDbListImport",
                "enabled": true,
                "enableAuto": true,
                "searchOnAdd": true,
                "qualityProfile": "HD-1080p",
                "rootFolderPath": mv_root.to_string_lossy(),
                "config": {
                    "items": [
                        { "tmdbId": 777001, "title": "Reserve Protected Movie", "year": 2020 }
                    ]
                }
            }),
            Some(1),
        )
        .await
        .unwrap();

        // Provision + searchOnAdd uses BacklogHunt -> yields cleanly before hitting indexers!
        let sync1 = mgr.sync_movie_import_lists(None).await.unwrap();
        assert_eq!(sync1["runs"][0]["added"], 1);
        assert_eq!(idx_hits.load(Ordering::SeqCst), 1);
        assert_eq!(indexers.remaining_hourly_quota("w07-mv-idx").await, Some(2));

        // Broken URL list persists backoff on automatic sweep while manual single-list still executes.
        let bad_up = mgr
            .radarr_compat_import_list_upsert(
                &json!({
                    "name": "Bad Remote List",
                    "implementation": "CustomListImport",
                    "enabled": true,
                    "enableAuto": false,
                    "searchOnAdd": false,
                    "qualityProfile": "HD-1080p",
                    "rootFolderPath": mv_root.to_string_lossy(),
                    "config": { "url": "http://127.0.0.1:9/bad.json" }
                }),
                None,
            )
            .await
            .unwrap();
        let bad_id = bad_up["id"].as_i64().unwrap().to_string();
        let _sync_bad = mgr.sync_movie_import_lists(None).await.unwrap();
        let sync_backoff = mgr.sync_movie_import_lists(None).await.unwrap();
        let runs_arr = sync_backoff["runs"].as_array().unwrap();
        let skipped_bad = runs_arr
            .iter()
            .find(|r| r["name"] == "Bad Remote List")
            .expect("bad list run present");
        assert_eq!(skipped_bad["skippedBackoff"], true);

        let manual = mgr.sync_movie_import_lists(Some(&bad_id)).await.unwrap();
        assert_ne!(manual["runs"][0]["skippedBackoff"], true);
    }

    #[test]
    fn mp_p0_05_redacts_tracker_passkeys_and_api_keys_from_candidate_json() {
        let mut extra = BTreeMap::new();
        extra.insert("api_key".into(), "EXTRA_API_KEY".into());
        extra.insert(
            "details".into(),
            "https://tracker.example/info?passkey=EXTRA_PASSKEY".into(),
        );
        let cand = ReleaseCandidate {
            id: "guid-1".into(),
            indexer_id: "idx-1".into(),
            indexer_name: "Mock".into(),
            title: "Dune.2021.1080p.BluRay-GRP".into(),
            download_url: "https://tracker.example/dl?passkey=SECRET123&apikey=KEY456".into(),
            info_hash: None,
            size_bytes: 1024,
            seeders: Some(5),
            leechers: Some(1),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![2000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra,
        };
        let (dl, val) = redact_release_candidate_json(&cand);
        let serialized =
            serde_json::to_string(&json!({ "downloadUrl": dl, "candidate": val })).unwrap();
        for secret in ["SECRET123", "KEY456", "EXTRA_API_KEY", "EXTRA_PASSKEY"] {
            assert!(
                !serialized.contains(secret),
                "leaked {secret} in {serialized}"
            );
        }
    }
}

#[cfg(any(test, feature = "movies"))]
fn redact_release_candidate_json(candidate: &ReleaseCandidate) -> (String, Value) {
    let redacted_dl = redact_embedded_urls(&candidate.download_url);
    let mut candidate_json = serde_json::to_value(candidate).unwrap_or(Value::Null);
    if let Some(obj) = candidate_json.as_object_mut() {
        obj.insert("download_url".to_string(), json!(redacted_dl));
        if let Some(Value::Object(extra)) = obj.get_mut("extra") {
            for (k, v) in extra.iter_mut() {
                let kl = k.to_ascii_lowercase();
                if kl.contains("passkey")
                    || kl.contains("api_key")
                    || kl.contains("apikey")
                    || kl.contains("token")
                    || kl.contains("secret")
                {
                    *v = json!("[REDACTED]");
                } else if let Some(s) = v.as_str() {
                    *v = json!(redact_embedded_urls(s));
                }
            }
        }
    }
    (redacted_dl, candidate_json)
}
