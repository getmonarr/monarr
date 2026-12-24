pub mod rate_limit;
pub mod tmdb;

use crate::MediaManager;
use chrono::{Duration as ChronoDuration, Utc};
use monarr_core::{
    CatalogItem, ExternalIdRef, ExternalIdScheme, MediaKind, MonarrError, MonarrEvent, Result,
    SecretString,
};
use monarr_db::{CatalogArtworkRow, MetadataSyncStateRow, MovieCollectionRow};
use monarr_storage::artwork::{
    detect_sidecar_artwork, read_sidecar_bytes, validate_allowed_upstream_artwork_url, ArtworkKind,
    ArtworkStore, MAX_ARTWORK_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;
use tmdb::{ArtworkCandidateInfo, MetadataLookupCandidate, TmdbClient};

// Bind the signed preview to one file without putting private filesystem
// paths into the image URL. The resolver only considers discovered sidecars.
fn sidecar_selector(path: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("sidecar-{}", hex::encode(Sha256::digest(path.as_bytes())))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AddItemMetadataHints {
    #[serde(default)]
    pub tmdb_id: Option<u64>,
    #[serde(default)]
    pub tvdb_id: Option<u64>,
    #[serde(default)]
    pub tvmaze_id: Option<u64>,
    #[serde(default)]
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub poster_url: Option<String>,
    #[serde(default)]
    pub fanart_url: Option<String>,
    #[serde(default)]
    pub overview: Option<String>,
    #[serde(default, alias = "network", alias = "studio")]
    pub network_or_studio: Option<String>,
    #[serde(default)]
    pub feed_type: Option<String>,
    #[serde(default)]
    pub is_youtube: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataRefreshItemReport {
    pub catalog_item_id: String,
    pub title: String,
    pub kind: String,
    pub provider_used: Option<String>,
    pub updated: bool,
    pub poster_updated: bool,
    pub fanart_updated: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataBatchReport {
    pub processed: usize,
    pub updated: usize,
    pub failed: usize,
    pub skipped_deferred: bool,
    pub results: Vec<MetadataRefreshItemReport>,
    pub duration_ms: u64,
}

const SYNC_TAG_SYNCED: &str = "synced";
const SYNC_TAG_DEFERRED_TMDB_UNCONFIGURED: &str = "deferred:tmdb_unconfigured";
const SYNC_TAG_TERMINAL_UNMATCHED: &str = "terminal:unmatched";
const SYNC_TAG_TERMINAL_UNMATCHED_PREFIX: &str = "terminal:unmatched:";
const SYNC_TAG_RETRY_TRANSIENT: &str = "retry:transient";

/// Cooldown for items that cannot be enriched until TMDB is configured or external IDs change (7 days).
const UNCONFIGURED_COOLDOWN_SECS: i64 = 604_800;
const TERMINAL_MISS_COOLDOWN_SECS: i64 = 604_800;
/// Minimum retry delay when an explicit external ID returns HTTP 404 Not Found (24 hours).
const EXPLICIT_NOT_FOUND_MIN_BACKOFF_SECS: i64 = 86_400;

#[derive(Debug, Clone)]
enum MetadataSyncOutcome {
    Succeeded {
        deferred_tmdb_artwork: bool,
    },
    DeferredTmdbUnconfigured,
    TerminalMiss {
        ext_fingerprint: String,
    },
    TransientFailure {
        error: String,
        min_backoff_secs: Option<i64>,
    },
}

fn backoff_secs_for_failures(failure_count: i64) -> i64 {
    match failure_count {
        0 | 1 => 3600,
        2 => 21_600,
        3 => 86_400,
        _ => 604_800,
    }
}

fn parse_prefixed_u64(raw: Option<&str>, prefix: &str) -> Option<u64> {
    raw.map(str::trim)
        .and_then(|s| s.strip_prefix(prefix))
        .and_then(|rest| rest.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
}

/// Extract inline external IDs from `metadata_json` and `CatalogItem::external_id`.
fn parse_inline_external_ids(
    item: &CatalogItem,
) -> (Option<u64>, Option<u64>, Option<u64>, Option<String>) {
    let ext_raw = item.external_id.as_deref();
    let tmdb_id = item
        .metadata_json
        .get("tmdb_id")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .or_else(|| parse_prefixed_u64(ext_raw, "tmdb:"));
    let tvdb_id = item
        .metadata_json
        .get("tvdb_id")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .or_else(|| parse_prefixed_u64(ext_raw, "tvdb:"));
    let tvmaze_id = item
        .metadata_json
        .get("tvmaze_id")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .or_else(|| parse_prefixed_u64(ext_raw, "tvmaze:"));
    let imdb_id = item
        .metadata_json
        .get("imdb_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            ext_raw
                .map(str::trim)
                .and_then(|s| {
                    s.strip_prefix("imdb:")
                        .or_else(|| s.starts_with("tt").then_some(s))
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        });
    (tmdb_id, tvdb_id, tvmaze_id, imdb_id)
}

/// Resolve effective external IDs from `external_ids` rows with inline fallbacks.
pub(super) fn resolve_external_ids(
    item: &CatalogItem,
    ext_ids: &[ExternalIdRef],
) -> (Option<u64>, Option<u64>, Option<u64>, Option<String>) {
    let (inline_tmdb, inline_tvdb, inline_tvmaze, inline_imdb) = parse_inline_external_ids(item);
    let tmdb_id = ext_ids
        .iter()
        .find(|e| e.scheme == ExternalIdScheme::Tmdb)
        .and_then(|e| e.value.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .or(inline_tmdb);
    let tvdb_id = ext_ids
        .iter()
        .find(|e| e.scheme == ExternalIdScheme::Tvdb)
        .and_then(|e| e.value.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .or(inline_tvdb);
    let tvmaze_id = ext_ids
        .iter()
        .find(|e| e.scheme == ExternalIdScheme::TvMaze)
        .and_then(|e| e.value.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .or(inline_tvmaze);
    let imdb_id = ext_ids
        .iter()
        .find(|e| e.scheme == ExternalIdScheme::Imdb)
        .map(|e| e.value.trim().to_string())
        .filter(|s| !s.is_empty())
        .or(inline_imdb);
    (tmdb_id, tvdb_id, tvmaze_id, imdb_id)
}

// Provider namespaces are independent. A TVDB number cannot identify a TMDB record.
type LookupIds = Vec<(ExternalIdScheme, String)>;

// TMDB supplies a language code while TVMaze supplies a name.
fn lookup_language(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn lookup_ids(
    tmdb: Option<u64>,
    tvdb: Option<u64>,
    tvmaze: Option<u64>,
    imdb: Option<&str>,
) -> LookupIds {
    let mut ids = Vec::with_capacity(4);
    for (scheme, number) in [
        (ExternalIdScheme::Tmdb, tmdb),
        (ExternalIdScheme::Tvdb, tvdb),
        (ExternalIdScheme::TvMaze, tvmaze),
    ] {
        if let Some(id) = number.filter(|id| *id > 0) {
            ids.push((scheme, id.to_string()));
        }
    }
    if let Some(id) = imdb.map(str::trim).filter(|id| !id.is_empty()) {
        ids.push((ExternalIdScheme::Imdb, id.to_ascii_lowercase()));
    }
    ids
}

struct LookupEntry {
    id: String,
    title: String,
    year: Option<u16>,
    ids: LookupIds,
}

fn lookup_target<'a>(
    entries: &'a [LookupEntry],
    title: &str,
    year: Option<u16>,
    ids: &[(ExternalIdScheme, String)],
) -> Result<Option<&'a str>> {
    let normalized = crate::canonical_title_key(title);
    let year = year.or_else(|| crate::parse_title_and_year(title).1);
    let mut best = None;
    let mut best_score = 0;
    let mut ambiguous = false;
    for item in entries {
        let mut exact = false;
        let mut conflict = false;
        for (scheme, value) in ids {
            if let Some((_, existing)) = item.ids.iter().find(|(provider, _)| provider == scheme) {
                exact |= existing == value;
                conflict |= existing != value;
            }
        }
        if conflict {
            continue;
        }
        let score = if exact {
            3
        } else if normalized.is_empty() || item.title != normalized {
            continue;
        } else {
            match (item.year, year) {
                (Some(a), Some(b)) if a != b => continue,
                (Some(_), Some(_)) => 2,
                _ => 1,
            }
        };
        if score > best_score {
            best = Some(item.id.as_str());
            best_score = score;
            ambiguous = false;
        } else if score == best_score {
            ambiguous = true;
        }
    }
    if ambiguous {
        return Err(MonarrError::Policy(format!(
            "ambiguous catalog match for '{title}'"
        )));
    }
    Ok(best)
}

/// Build a canonical fingerprint of an item's known external IDs for terminal-miss invalidation.
fn item_external_id_fingerprint(item: &CatalogItem, ext_ids: &[ExternalIdRef]) -> String {
    let (tmdb_id, tvdb_id, tvmaze_id, imdb_id) = resolve_external_ids(item, ext_ids);
    let mut parts = Vec::new();
    if let Some(id) = tmdb_id {
        parts.push(format!("tmdb={id}"));
    }
    if let Some(id) = tvdb_id {
        parts.push(format!("tvdb={id}"));
    }
    if let Some(id) = tvmaze_id {
        parts.push(format!("tvmaze={id}"));
    }
    if let Some(id) = imdb_id {
        parts.push(format!("imdb={id}"));
    }
    if parts.is_empty() {
        if let Some(raw) = item
            .external_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("ext={raw}"));
        }
    }
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join("|")
    }
}

fn terminal_unmatched_fingerprint(etag: Option<&str>) -> Option<&str> {
    let tag = etag?.trim();
    if tag == SYNC_TAG_TERMINAL_UNMATCHED {
        Some("")
    } else {
        tag.strip_prefix(SYNC_TAG_TERMINAL_UNMATCHED_PREFIX)
    }
}

/// Determine whether poster, fanart, and overview are present across artwork rows and metadata JSON.
fn item_artwork_flags(
    item: &CatalogItem,
    has_poster_row: bool,
    has_fanart_row: bool,
) -> (bool, bool, bool) {
    let has_poster = has_poster_row
        || item
            .metadata_json
            .get("poster_url")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
    let has_fanart = has_fanart_row
        || item
            .metadata_json
            .get("fanart_url")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
    let has_overview = item
        .metadata_json
        .get("overview")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    (has_poster, has_fanart, has_overview)
}

/// Determine whether an item should currently be skipped by backfill retry/cooldown policy.
fn should_defer_sync_state(
    item: &CatalogItem,
    sync_state: Option<&MetadataSyncStateRow>,
    has_tmdb: bool,
    ext_ids: &[ExternalIdRef],
    now: chrono::DateTime<Utc>,
) -> bool {
    let Some(st) = sync_state else {
        return false;
    };
    if has_tmdb && st.etag.as_deref() == Some(SYNC_TAG_DEFERRED_TMDB_UNCONFIGURED) {
        return false;
    }
    if let Some(stored_fp) = terminal_unmatched_fingerprint(st.etag.as_deref()) {
        if item_external_id_fingerprint(item, ext_ids) != stored_fp {
            return false;
        }
    }
    let is_legacy_unclassified_miss = st.etag.is_none()
        && st.failure_count > 0
        && (!has_tmdb
            || st.last_error.as_deref().is_some_and(|e| {
                e.starts_with("no TMDB match found") || e.starts_with("unable to resolve TVMaze")
            }));
    if is_legacy_unclassified_miss {
        return false;
    }
    st.next_retry_at.is_some_and(|next_dt| next_dt > now)
}

/// Map a classified metadata sync outcome into the persisted `metadata_sync_state` row.
fn build_sync_state_row(
    item_id: &str,
    prev_sync: Option<&MetadataSyncStateRow>,
    provider_used: Option<&str>,
    updated_artwork_or_meta: bool,
    refresh_interval_secs: u64,
    now: chrono::DateTime<Utc>,
    outcome: &MetadataSyncOutcome,
) -> MetadataSyncStateRow {
    let prev_failures = prev_sync.map_or(0, |s| s.failure_count);
    let prev_provider = prev_sync.and_then(|s| s.provider_used.clone());
    match outcome {
        MetadataSyncOutcome::Succeeded {
            deferred_tmdb_artwork,
        } => {
            let (delay, tag) = if *deferred_tmdb_artwork {
                (
                    UNCONFIGURED_COOLDOWN_SECS,
                    SYNC_TAG_DEFERRED_TMDB_UNCONFIGURED,
                )
            } else {
                (refresh_interval_secs.max(3600) as i64, SYNC_TAG_SYNCED)
            };
            MetadataSyncStateRow {
                catalog_item_id: item_id.to_string(),
                provider_used: provider_used.map(ToOwned::to_owned),
                last_attempted_at: Some(now),
                last_succeeded_at: Some(now),
                next_retry_at: Some(now + ChronoDuration::seconds(delay)),
                failure_count: 0,
                last_error: None,
                etag: Some(tag.to_string()),
            }
        }
        MetadataSyncOutcome::DeferredTmdbUnconfigured => MetadataSyncStateRow {
            catalog_item_id: item_id.to_string(),
            provider_used: provider_used.map(ToOwned::to_owned).or(prev_provider),
            last_attempted_at: Some(now),
            last_succeeded_at: updated_artwork_or_meta.then_some(now),
            next_retry_at: Some(now + ChronoDuration::seconds(UNCONFIGURED_COOLDOWN_SECS)),
            failure_count: 0,
            last_error: None,
            etag: Some(SYNC_TAG_DEFERRED_TMDB_UNCONFIGURED.to_string()),
        },
        MetadataSyncOutcome::TerminalMiss { ext_fingerprint } => MetadataSyncStateRow {
            catalog_item_id: item_id.to_string(),
            provider_used: provider_used.map(ToOwned::to_owned).or(prev_provider),
            last_attempted_at: Some(now),
            last_succeeded_at: updated_artwork_or_meta.then_some(now),
            next_retry_at: Some(now + ChronoDuration::seconds(TERMINAL_MISS_COOLDOWN_SECS)),
            failure_count: 0,
            last_error: None,
            etag: Some(format!("{SYNC_TAG_TERMINAL_UNMATCHED}:{ext_fingerprint}")),
        },
        MetadataSyncOutcome::TransientFailure {
            error,
            min_backoff_secs,
        } => {
            let next_fails = prev_failures + 1;
            let delay = backoff_secs_for_failures(next_fails).max(min_backoff_secs.unwrap_or(0));
            MetadataSyncStateRow {
                catalog_item_id: item_id.to_string(),
                provider_used: prev_provider,
                last_attempted_at: Some(now),
                last_succeeded_at: None,
                next_retry_at: Some(now + ChronoDuration::seconds(delay)),
                failure_count: next_fails,
                last_error: Some(error.clone()),
                etag: Some(SYNC_TAG_RETRY_TRANSIENT.to_string()),
            }
        }
    }
}

/// Resolve a TMDB ID via `/find/{external_id}` while preserving transient transport/API errors.
async fn lookup_tmdb_by_external_id(
    tmdb: &TmdbClient,
    external_id: &str,
    external_source: &str,
    is_movie: bool,
    transient_error: &mut Option<String>,
) -> Option<u64> {
    match tmdb.find_by_external_id(external_id, external_source).await {
        Ok(found) => {
            if is_movie {
                found.movie_id
            } else {
                found.tv_id
            }
        }
        Err(err) if !matches!(err, MonarrError::NotFound(_)) => {
            if transient_error.is_none() {
                *transient_error = Some(err.to_string());
            }
            None
        }
        Err(_) => None,
    }
}

/// Select a unique TMDB ID from search hits using canonical title and year matching.
///
/// Rejects contradictory years, yearless hits for explicitly dated items, and ambiguous
/// multi-identity results, while treating duplicate hits with the same valid `tmdb_id` as a
/// single identity.
fn select_unique_tmdb_match(item: &CatalogItem, hits: &[MetadataLookupCandidate]) -> Option<u64> {
    let normalized = crate::canonical_title_key(&item.title);
    if normalized.is_empty() {
        return None;
    }
    let item_year = item
        .year
        .or_else(|| crate::parse_title_and_year(&item.title).1);

    let mut best: Option<u64> = None;
    for hit in hits {
        let Some(tid) = hit.tmdb_id.filter(|id| *id > 0) else {
            continue;
        };
        if crate::canonical_title_key(&hit.title) != normalized {
            continue;
        }
        let hit_year = hit
            .year
            .or_else(|| crate::parse_title_and_year(&hit.title).1);
        if item_year.is_some() && hit_year != item_year {
            continue;
        }
        match best {
            None => best = Some(tid),
            Some(prev) if prev == tid => {}
            Some(_) => return None,
        }
    }

    best
}

fn merge_str_if_empty(
    obj: &mut serde_json::Map<String, Value>,
    key: &str,
    val: Option<&str>,
) -> bool {
    let Some(v) = val.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let empty = obj
        .get(key)
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty());
    if empty {
        obj.insert(key.to_string(), json!(v));
        true
    } else {
        false
    }
}

fn merge_u64_if_missing(
    obj: &mut serde_json::Map<String, Value>,
    key: &str,
    val: Option<u64>,
) -> bool {
    let Some(v) = val.filter(|n| *n > 0) else {
        return false;
    };
    let missing = obj.get(key).and_then(Value::as_u64).unwrap_or(0) == 0;
    if missing {
        obj.insert(key.to_string(), json!(v));
        true
    } else {
        false
    }
}

/// Fill in only the movie fields that are still empty.
fn merge_tmdb_movie(item: &mut CatalogItem, det: &tmdb::TmdbMovieDetail) -> bool {
    let mut changed = false;
    if item.year.is_none() {
        if let Some(y) = det.year {
            item.year = Some(y);
            changed = true;
        }
    }
    if item.external_id.is_none() {
        item.external_id = Some(format!("tmdb:{}", det.tmdb_id));
        changed = true;
    }
    if let Some(obj) = item.metadata_json.as_object_mut() {
        changed |= merge_u64_if_missing(obj, "tmdb_id", Some(det.tmdb_id));
        changed |= merge_str_if_empty(obj, "imdb_id", det.imdb_id.as_deref());
        changed |= merge_str_if_empty(obj, "original_title", det.original_title.as_deref());
        changed |= merge_str_if_empty(obj, "overview", det.overview.as_deref());
        changed |= merge_str_if_empty(obj, "studio", det.studio.as_deref());
        changed |= merge_str_if_empty(obj, "certification", det.certification.as_deref());
        if obj.get("runtime").and_then(Value::as_u64).unwrap_or(0) == 0 && det.runtime > 0 {
            obj.insert("runtime".to_string(), json!(det.runtime));
            changed = true;
        }
        if !det.genres.is_empty()
            && obj
                .get("genres")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
        {
            obj.insert("genres".to_string(), json!(det.genres));
            changed = true;
        }
        if !det.alternative_titles.is_empty()
            && obj
                .get("alternative_titles")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
        {
            obj.insert(
                "alternative_titles".to_string(),
                json!(det.alternative_titles),
            );
            changed = true;
        }
        if obj.get("in_cinemas").is_none() {
            if let Some(dt) = det.in_cinemas {
                obj.insert("in_cinemas".to_string(), json!(dt));
                changed = true;
            }
        }
        if obj.get("digital_release").is_none() {
            if let Some(dt) = det.digital_release {
                obj.insert("digital_release".to_string(), json!(dt));
                changed = true;
            }
        }
        if obj.get("physical_release").is_none() {
            if let Some(dt) = det.physical_release {
                obj.insert("physical_release".to_string(), json!(dt));
                changed = true;
            }
        }
        if merge_str_if_empty(obj, "status", Some(&det.status)) {
            changed = true;
        }
        if let Some(cid) = det.collection_tmdb_id {
            changed |= merge_u64_if_missing(obj, "collection_tmdb_id", Some(cid));
            changed |= merge_str_if_empty(obj, "collection_title", det.collection_title.as_deref());
        }
        changed |= merge_str_if_empty(obj, "poster_url", det.poster_url.as_deref());
        changed |= merge_str_if_empty(obj, "fanart_url", det.fanart_url.as_deref());
    }
    changed
}

/// Fill in only the series fields that are still empty.
fn merge_tmdb_tv(item: &mut CatalogItem, det: &tmdb::TmdbTvDetail) -> bool {
    let mut changed = false;
    if item.year.is_none() {
        if let Some(y) = det.year {
            item.year = Some(y);
            changed = true;
        }
    }
    if let Some(obj) = item.metadata_json.as_object_mut() {
        changed |= merge_u64_if_missing(obj, "tmdb_id", Some(det.tmdb_id));
        changed |= merge_u64_if_missing(obj, "tvdb_id", det.tvdb_id);
        changed |= merge_str_if_empty(obj, "imdb_id", det.imdb_id.as_deref());
        changed |= merge_str_if_empty(obj, "overview", det.overview.as_deref());
        changed |= merge_str_if_empty(obj, "network", det.network.as_deref());
        changed |= merge_str_if_empty(obj, "certification", det.certification.as_deref());
        if obj.get("runtime").and_then(Value::as_u64).unwrap_or(0) == 0 && det.runtime > 0 {
            obj.insert("runtime".to_string(), json!(det.runtime));
            changed = true;
        }
        if !det.genres.is_empty()
            && obj
                .get("genres")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
        {
            obj.insert("genres".to_string(), json!(det.genres));
            changed = true;
        }
        changed |= merge_str_if_empty(obj, "poster_url", det.poster_url.as_deref());
        changed |= merge_str_if_empty(obj, "fanart_url", det.fanart_url.as_deref());
    }
    changed
}

fn is_strict_child_of_any_root(dir: &Path, allowed_roots: &[PathBuf]) -> bool {
    if allowed_roots.is_empty() || dir.parent().is_none() {
        return false;
    }
    let Ok(canon_dir) = std::fs::canonicalize(dir) else {
        return false;
    };
    if canon_dir.parent().is_none() {
        return false;
    }
    for root in allowed_roots {
        if let Ok(canon_root) = std::fs::canonicalize(root) {
            if canon_dir.starts_with(&canon_root) && canon_dir != canon_root {
                return true;
            }
        }
    }
    false
}

fn has_symlink_sidecar_candidate(dir: &Path, kind: &str) -> bool {
    let stems: &[&str] = match kind.trim().to_ascii_lowercase().as_str() {
        "fanart" | "backdrop" => &["fanart", "backdrop"],
        _ => &["poster", "folder"],
    };
    const EXTS: &[&str] = &["jpg", "jpeg", "png", "webp"];
    stems.iter().any(|stem| {
        EXTS.iter().any(|ext| {
            std::fs::symlink_metadata(dir.join(format!("{stem}.{ext}")))
                .is_ok_and(|m| m.file_type().is_symlink())
        })
    })
}

fn item_media_dirs(
    item: &CatalogItem,
    files: &[monarr_db::MediaFileEntry],
    allowed_roots: &[PathBuf],
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    for f in files {
        if let Some(parent) = f.path.parent() {
            if is_strict_child_of_any_root(parent, allowed_roots)
                && seen.insert(parent.to_path_buf())
            {
                dirs.push(parent.to_path_buf());
            }
            // For TV `Show/Season XX/ep.mkv`, also inspect the show folder above Season XX,
            // ONLY when it remains a strict descendant of a configured library root (never `/` or `/movies`).
            if let Some(grandparent) = parent.parent() {
                if grandparent != item.root_path
                    && is_strict_child_of_any_root(grandparent, allowed_roots)
                    && seen.insert(grandparent.to_path_buf())
                {
                    dirs.push(grandparent.to_path_buf());
                }
            }
        }
    }
    if item.root_path.is_dir()
        && is_strict_child_of_any_root(&item.root_path, allowed_roots)
        && seen.insert(item.root_path.clone())
    {
        dirs.push(item.root_path.clone());
    }
    dirs
}

fn validate_path_within_roots(path: &Path, roots: &[PathBuf]) -> Result<()> {
    if roots.is_empty() {
        return Err(MonarrError::Policy(
            "no confined library directories available for sidecar artwork".into(),
        ));
    }
    let meta = std::fs::symlink_metadata(path).map_err(|_| {
        MonarrError::NotFound(format!("sidecar '{}' does not exist", path.display()))
    })?;
    if meta.file_type().is_symlink() {
        return Err(MonarrError::Policy(
            "sidecar artwork symlink is not permitted".into(),
        ));
    }
    let canon = std::fs::canonicalize(path).map_err(|_| {
        MonarrError::NotFound(format!("sidecar '{}' does not exist", path.display()))
    })?;
    for root in roots {
        if let Ok(canon_root) = std::fs::canonicalize(root) {
            if canon.starts_with(&canon_root) && canon_root.parent().is_some() {
                return Ok(());
            }
        }
    }
    Err(MonarrError::Policy(
        "sidecar path escapes configured library directories".into(),
    ))
}

impl MediaManager {
    pub fn set_tmdb_api_key(&self, key: Option<SecretString>) {
        let clean = key.filter(|k| !k.expose_secret().trim().is_empty());
        {
            let mut g = self.tmdb_api_key.write().unwrap_or_else(|e| e.into_inner());
            *g = clean.clone();
        }
        let mut cfg = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        cfg.tmdb_api_key = clean;
    }

    pub fn has_tmdb_api_key(&self) -> bool {
        self.tmdb_api_key
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|k| !k.expose_secret().trim().is_empty())
            || self
                .media_cfg()
                .tmdb_api_key
                .as_ref()
                .is_some_and(|k| !k.expose_secret().trim().is_empty())
    }

    pub fn tmdb_client(&self) -> Option<TmdbClient> {
        let cfg = self.media_cfg();
        let key = self
            .tmdb_api_key
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .or_else(|| cfg.tmdb_api_key.clone())?;
        if key.expose_secret().trim().is_empty() {
            return None;
        }
        Some(TmdbClient::new(
            self.tmdb_http_client_for(cfg.tmdb_base_url.as_deref()),
            cfg.tmdb_base_url.as_deref(),
            key,
            Arc::clone(&self.tmdb_limiter),
        ))
    }

    pub async fn verify_tmdb_api_key(&self) -> Result<String> {
        let Some(client) = self.tmdb_client() else {
            return Err(MonarrError::Config(
                "TMDB API key is not configured (set secret `media.tmdb_api_key`)".into(),
            ));
        };
        client.verify_key().await
    }

    pub fn set_artwork_store(&self, store: Arc<ArtworkStore>) {
        let mut g = self
            .artwork_store
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *g = Some(store);
    }

    pub fn artwork_store(&self) -> Result<Arc<ArtworkStore>> {
        if let Some(existing) = self
            .artwork_store
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Ok(existing);
        }
        let dir = std::env::temp_dir().join(format!(
            "monarr-artwork-cache-{}",
            uuid::Uuid::new_v4().simple()
        ));
        if !dir.exists() {
            let _ = std::fs::create_dir_all(&dir);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        let mut ephemeral_key = [0u8; 32];
        ephemeral_key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        ephemeral_key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        let fallback = Arc::new(ArtworkStore::new(
            dir,
            self.media_cfg().artwork_cache_max_mb,
            &ephemeral_key,
        )?);
        let mut g = self
            .artwork_store
            .write()
            .unwrap_or_else(|e| e.into_inner());
        Ok(g.get_or_insert(fallback).clone())
    }

    pub fn set_stream_deferral_flag(&self, flag: Arc<AtomicBool>) {
        let mut g = self
            .stream_deferral_flag
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *g = Some(flag);
    }

    pub fn is_stream_deferred(&self) -> bool {
        self.stream_deferral_flag
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|f| f.load(std::sync::atomic::Ordering::SeqCst))
    }

    pub async fn metadata_status(&self) -> Result<Value> {
        let cfg = self.media_cfg();
        let coverage = self.db.metadata_coverage_stats().await?;
        let states = self
            .db
            .list_metadata_sync_states()
            .await
            .unwrap_or_default();
        let failed_count = states.iter().filter(|s| s.failure_count > 0).count();
        let deferred_count = states
            .iter()
            .filter(|s| s.etag.as_deref() == Some(SYNC_TAG_DEFERRED_TMDB_UNCONFIGURED))
            .count();
        let unmatched_count = states
            .iter()
            .filter(|s| terminal_unmatched_fingerprint(s.etag.as_deref()).is_some())
            .count();
        Ok(json!({
            "tmdb_configured": self.has_tmdb_api_key(),
            "tvmaze_enabled": true,
            "sidecar_read": cfg.artwork_sidecar_read,
            "sidecar_write": cfg.artwork_sidecar_write,
            "artwork_cache_max_mb": cfg.artwork_cache_max_mb,
            "backfill_enabled": cfg.metadata_backfill_enabled,
            "refresh_interval_secs": cfg.metadata_refresh_interval_secs,
            "stream_deferred": self.is_stream_deferred(),
            "coverage": coverage,
            "sync_state_count": states.len(),
            "sync_failed_count": failed_count,
            "sync_deferred_count": deferred_count,
            "sync_unmatched_count": unmatched_count,
        }))
    }

    async fn lookup_entries(&self, kind: MediaKind) -> Result<Vec<LookupEntry>> {
        let items = self.db.list_catalog_items(Some(kind)).await?;
        Ok(Self::lookup_entries_for(
            items,
            self.db.list_all_external_ids().await?,
        ))
    }

    fn lookup_entries_for(items: Vec<CatalogItem>, refs: Vec<ExternalIdRef>) -> Vec<LookupEntry> {
        let mut external = HashMap::<String, Vec<ExternalIdRef>>::new();
        for row in refs {
            external
                .entry(row.catalog_item_id.clone())
                .or_default()
                .push(row);
        }
        items
            .into_iter()
            .map(|item| {
                let refs = external
                    .get(&item.id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let (tmdb, tvdb, tvmaze, imdb) = resolve_external_ids(&item, refs);
                let mut ids = lookup_ids(tmdb, tvdb, tvmaze, imdb.as_deref());
                // Older unified search clients stored an unqualified numeric primary ID.
                if ids.is_empty() {
                    if let Some(id) = item
                        .external_id
                        .as_deref()
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .filter(|n| *n > 0)
                    {
                        let scheme = match item.kind {
                            MediaKind::Movie => Some(ExternalIdScheme::Tmdb),
                            MediaKind::Tv => Some(ExternalIdScheme::Tvdb),
                            _ => None,
                        };
                        if let Some(scheme) = scheme {
                            ids.push((scheme, id.to_string()));
                        }
                    }
                }
                LookupEntry {
                    id: item.id,
                    title: crate::canonical_title_key(&item.title),
                    year: item
                        .year
                        .or_else(|| crate::parse_title_and_year(&item.title).1),
                    ids,
                }
            })
            .collect()
    }

    /// Repeat the lookup at add time so stale search results cannot create duplicates.
    pub async fn lookup_catalog_target(
        &self,
        kind: MediaKind,
        title: &str,
        year: Option<u16>,
        hints: &AddItemMetadataHints,
    ) -> Result<Option<String>> {
        kind.ensure_public_catalog()?;
        let ids = lookup_ids(
            hints.tmdb_id,
            hints.tvdb_id,
            hints.tvmaze_id,
            hints.imdb_id.as_deref(),
        );
        let entries = self.lookup_entries(kind).await?;
        Ok(lookup_target(&entries, title, year, &ids)?.map(ToOwned::to_owned))
    }

    pub async fn metadata_lookup(
        &self,
        kind: MediaKind,
        query: &str,
        year: Option<i32>,
    ) -> Result<Value> {
        kind.ensure_public_catalog()?;
        let q = query.trim();
        if q.is_empty() {
            return Err(MonarrError::Parse("lookup query cannot be empty".into()));
        }
        let mut candidates: Vec<MetadataLookupCandidate> = Vec::new();
        let mut note: Option<String> = None;

        match kind {
            MediaKind::Movie => {
                if let Some(tmdb) = self.tmdb_client() {
                    candidates = tmdb.search_movie(q, year).await?;
                } else {
                    note = Some(
                        "Configure `media.tmdb_api_key` in Settings -> Vault to enable live TMDB movie search and artwork."
                            .to_string(),
                    );
                }
            }
            MediaKind::Tv => {
                // TV: combine TMDB (when key configured) and TVMaze (always available, zero key).
                let mut tmdb_hits = if let Some(tmdb) = self.tmdb_client() {
                    tmdb.search_tv(q, year).await.unwrap_or_default()
                } else {
                    Vec::new()
                };

                self.tvmaze_limiter.acquire().await;
                let tvmaze_hits = match self.lookup_tvmaze(q).await {
                    Ok(Value::Array(arr)) => arr
                        .into_iter()
                        .filter_map(|row| {
                            let show = row.get("show")?;
                            let mid = show.get("id").and_then(Value::as_u64)?;
                            let title =
                                show.get("name").and_then(Value::as_str)?.trim().to_string();
                            if title.is_empty() {
                                return None;
                            }
                            let yr = show
                                .get("premiered")
                                .and_then(Value::as_str)
                                .and_then(|s| s.get(..4))
                                .and_then(|s| s.parse::<u16>().ok());
                            if let Some(target_yr) = year {
                                if yr.map(i32::from) != Some(target_yr) {
                                    return None;
                                }
                            }
                            let tvdb_id =
                                show.pointer("/externals/thetvdb").and_then(Value::as_u64);
                            let imdb_id = show
                                .pointer("/externals/imdb")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned);
                            let poster_url = show
                                .pointer("/image/original")
                                .or_else(|| show.pointer("/image/medium"))
                                .and_then(Value::as_str)
                                .map(|s| s.replace("http://", "https://"));
                            let network = show
                                .pointer("/network/name")
                                .or_else(|| show.pointer("/webChannel/name"))
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned);
                            let overview = show
                                .get("summary")
                                .and_then(Value::as_str)
                                .map(strip_html_tags)
                                .filter(|s| !s.is_empty());
                            Some(MetadataLookupCandidate {
                                kind: "tv".to_string(),
                                title,
                                year: yr,
                                original_language: lookup_language(&show["language"]),
                                overview,
                                network_or_studio: network,
                                poster_url,
                                fanart_url: None,
                                provider: "tvmaze".to_string(),
                                tmdb_id: None,
                                tvdb_id,
                                tvmaze_id: Some(mid),
                                imdb_id,
                                in_library: false,
                                catalog_item_id: None,
                            })
                        })
                        .take(10)
                        .collect(),
                    _ => Vec::new(),
                };

                if tmdb_hits.is_empty() {
                    candidates = tvmaze_hits;
                } else {
                    // Enrich TMDB hits with matching TVMaze IDs/networks and append unmatched TVMaze hits.
                    for t in &mut tmdb_hits {
                        if let Some(m) = tvmaze_hits.iter().find(|mv| {
                            mv.title.eq_ignore_ascii_case(&t.title)
                                && (mv.year.is_none() || t.year.is_none() || mv.year == t.year)
                        }) {
                            t.tvmaze_id = m.tvmaze_id;
                            t.tvdb_id = t.tvdb_id.or(m.tvdb_id);
                            t.imdb_id = t.imdb_id.clone().or_else(|| m.imdb_id.clone());
                            if t.original_language.is_none() {
                                t.original_language = m.original_language.clone();
                            }
                            t.network_or_studio = t
                                .network_or_studio
                                .clone()
                                .or_else(|| m.network_or_studio.clone());
                            if t.poster_url.is_none() {
                                t.poster_url = m.poster_url.clone();
                            }
                        }
                    }
                    candidates = tmdb_hits;
                    for m in tvmaze_hits {
                        let already = candidates.iter().any(|c| {
                            c.title.eq_ignore_ascii_case(&m.title)
                                && (c.year.is_none() || m.year.is_none() || c.year == m.year)
                        });
                        if !already {
                            candidates.push(m);
                        }
                    }
                }
            }
            _ => {
                note = Some(format!(
                    "Live metadata provider lookup is not supported for '{}' catalogs.",
                    kind.as_str()
                ));
            }
        }

        if !candidates.is_empty() {
            let entries = self.lookup_entries(kind).await?;
            for c in &mut candidates {
                let ids = lookup_ids(c.tmdb_id, c.tvdb_id, c.tvmaze_id, c.imdb_id.as_deref());
                // An ambiguous hit has no safe detail-page target. Add checks again
                // and returns the policy error instead of silently picking one row.
                c.catalog_item_id = lookup_target(&entries, &c.title, c.year, &ids)
                    .ok()
                    .flatten()
                    .map(ToOwned::to_owned);
                c.in_library = c.catalog_item_id.is_some();
            }
        }

        Ok(json!({
            "kind": kind.as_str(),
            "query": q,
            "year": year,
            "tmdb_configured": self.has_tmdb_api_key(),
            "note": note,
            "candidates": candidates,
        }))
    }

    /// A search add targets an existing provider identity when possible.
    /// Keep network hydration outside the transaction and never replay it
    /// against a different user's existing catalog record.
    pub async fn add_search_item(
        &self,
        req: crate::AddCatalogRequest,
        hints: AddItemMetadataHints,
        bucket: Option<String>,
        expected: Option<String>,
    ) -> Result<(String, Option<String>, bool)> {
        let item = self.prepare_item_with_hints(req, &hints)?;
        let ids = lookup_ids(
            hints.tmdb_id,
            hints.tvdb_id,
            hints.tvmaze_id,
            hints.imdb_id.as_deref(),
        );
        let title = item.title.clone();
        let year = item.year;
        let existing = self
            .db
            .insert_search_item(&item, ids.clone(), bucket.clone(), move |items, refs| {
                let entries = Self::lookup_entries_for(items, refs);
                let matched = lookup_target(&entries, &title, year, &ids)?;
                if expected.as_deref().is_some_and(|id| matched != Some(id)) {
                    return Err(MonarrError::Policy(
                        "search result no longer matches the selected catalog item".into(),
                    ));
                }
                Ok(matched.map(ToOwned::to_owned))
            })
            .await?;
        if let Some((id, original_bucket)) = existing {
            return Ok((id, original_bucket, true));
        }
        let created = self.hydrate_new_item(item, hints).await?;
        Ok((created.id, bucket, false))
    }

    pub async fn add_item_with_hints(
        &self,
        req: crate::AddCatalogRequest,
        hints: AddItemMetadataHints,
    ) -> Result<CatalogItem> {
        let item = self.prepare_item_with_hints(req, &hints)?;
        let ids = lookup_ids(
            hints.tmdb_id,
            hints.tvdb_id,
            hints.tvmaze_id,
            hints.imdb_id.as_deref(),
        );
        let candidate = item.clone();
        self.db
            .insert_search_item(&item, ids.clone(), None, move |existing, ext_refs| {
                if let Some(dup) =
                    crate::find_duplicate_catalog_item_with_refs(&existing, &ext_refs, &candidate)
                {
                    return Err(crate::duplicate_catalog_item_error(&dup));
                }
                Ok(None)
            })
            .await?;
        self.hydrate_new_item(item, hints).await
    }

    fn prepare_item_with_hints(
        &self,
        mut req: crate::AddCatalogRequest,
        hints: &AddItemMetadataHints,
    ) -> Result<CatalogItem> {
        if req.external_id.is_none() {
            req.external_id = hints
                .tmdb_id
                .map(|id| format!("tmdb:{id}"))
                .or_else(|| hints.tvdb_id.map(|id| format!("tvdb:{id}")))
                .or_else(|| hints.tvmaze_id.map(|id| format!("tvmaze:{id}")))
                .or_else(|| hints.imdb_id.as_ref().map(|id| format!("imdb:{id}")));
        }

        let mut item = self.prepare_item(req)?;
        let is_movie = item.kind == MediaKind::Movie;
        let is_feed = item.kind == MediaKind::ChannelFeed;
        if let Some(obj) = item.metadata_json.as_object_mut() {
            merge_u64_if_missing(obj, "tmdb_id", hints.tmdb_id);
            merge_u64_if_missing(obj, "tvdb_id", hints.tvdb_id);
            merge_u64_if_missing(obj, "tvmaze_id", hints.tvmaze_id);
            merge_str_if_empty(obj, "imdb_id", hints.imdb_id.as_deref());
            merge_str_if_empty(obj, "poster_url", hints.poster_url.as_deref());
            merge_str_if_empty(obj, "fanart_url", hints.fanart_url.as_deref());
            merge_str_if_empty(obj, "overview", hints.overview.as_deref());
            let net_key = if is_movie { "studio" } else { "network" };
            merge_str_if_empty(obj, net_key, hints.network_or_studio.as_deref());
            merge_str_if_empty(obj, "feed_type", hints.feed_type.as_deref());
            let feed_is_yt = is_feed
                && obj
                    .get("feed_type")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("youtube"));
            let net_is_yt = hints
                .network_or_studio
                .as_deref()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("youtube"));
            if (hints.is_youtube == Some(true) || feed_is_yt || net_is_yt)
                && obj.get("is_youtube").and_then(Value::as_bool) != Some(true)
            {
                obj.insert("is_youtube".to_string(), json!(true));
            }
        }
        Ok(item)
    }

    async fn hydrate_new_item(
        &self,
        item: CatalogItem,
        hints: AddItemMetadataHints,
    ) -> Result<CatalogItem> {
        let now = Utc::now();
        if let Some(ref p) = hints.poster_url {
            let src = if hints.tmdb_id.is_some() {
                "tmdb"
            } else if hints.tvmaze_id.is_some() {
                "tvmaze"
            } else {
                "custom"
            };
            let _ = self
                .db
                .upsert_catalog_artwork(
                    &CatalogArtworkRow {
                        catalog_item_id: item.id.clone(),
                        kind: "poster".to_string(),
                        season_number: -1,
                        source: src.to_string(),
                        source_ref: p.clone(),
                        cache_key: Some(format!("{}:poster:-1:{src}", item.id)),
                        pinned: false,
                        width: None,
                        height: None,
                        etag: None,
                        updated_at: now,
                    },
                    true,
                )
                .await;
        }
        if let Some(ref f) = hints.fanart_url {
            let _ = self
                .db
                .upsert_catalog_artwork(
                    &CatalogArtworkRow {
                        catalog_item_id: item.id.clone(),
                        kind: "fanart".to_string(),
                        season_number: -1,
                        source: "tmdb".to_string(),
                        source_ref: f.clone(),
                        cache_key: Some(format!("{}:fanart:-1:tmdb", item.id)),
                        pinned: false,
                        width: None,
                        height: None,
                        etag: None,
                        updated_at: now,
                    },
                    true,
                )
                .await;
        }

        // Hydrate immediately if network/key hints are available; ignore transient errors on add.
        let _ = self.refresh_item_metadata(&item.id, true).await;
        Ok(self.db.get_catalog_item(&item.id).await?.unwrap_or(item))
    }

    pub async fn refresh_item_metadata(
        &self,
        item_id: &str,
        force: bool,
    ) -> Result<MetadataRefreshItemReport> {
        let mut item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;

        // Release labels distinguish editions on disk. They are not a
        // provider identity and must not trigger a title-only rematch.
        if item.kind == MediaKind::Tv
            && item.external_id.is_none()
            && item.metadata_json["local_release_title"].is_string()
        {
            return Ok(MetadataRefreshItemReport {
                catalog_item_id: item.id,
                title: item.title,
                kind: item.kind.as_str().into(),
                provider_used: None,
                updated: false,
                poster_updated: false,
                fanart_updated: false,
                error: Some(
                    "Link this local release to a series ID before refreshing metadata.".into(),
                ),
            });
        }
        let now = Utc::now();
        let prev_sync = self
            .db
            .get_metadata_sync_state(item_id)
            .await
            .unwrap_or(None);
        let tmdb_client = self.tmdb_client();
        let has_tmdb = tmdb_client.is_some();
        let ext_ids = self
            .db
            .list_external_ids(&item.id)
            .await
            .unwrap_or_default();
        if !force && should_defer_sync_state(&item, prev_sync.as_ref(), has_tmdb, &ext_ids, now) {
            return Ok(MetadataRefreshItemReport {
                catalog_item_id: item.id,
                title: item.title,
                kind: item.kind.as_str().to_string(),
                provider_used: prev_sync.and_then(|s| s.provider_used),
                updated: false,
                poster_updated: false,
                fanart_updated: false,
                error: Some("deferred by retry backoff".to_string()),
            });
        }

        let mut provider_used: Option<String> = None;
        let mut updated = false;
        let mut poster_updated = false;
        let mut fanart_updated = false;
        let mut transient_error: Option<String> = None;
        let mut explicit_id_not_found: Option<String> = None;
        let mut terminal_miss = false;

        let (mut tmdb_id, tvdb_id, tvmaze_id, imdb_id) = resolve_external_ids(&item, &ext_ids);
        #[cfg(not(feature = "tv"))]
        let _ = tvmaze_id;
        let had_explicit_tmdb_id = tmdb_id.is_some();

        match item.kind {
            MediaKind::Movie => {
                if let Some(ref tmdb) = tmdb_client {
                    if tmdb_id.is_none() {
                        if let Some(ref iid) = imdb_id {
                            tmdb_id = lookup_tmdb_by_external_id(
                                tmdb,
                                iid,
                                "imdb_id",
                                true,
                                &mut transient_error,
                            )
                            .await;
                        }
                    }
                    if tmdb_id.is_none() && transient_error.is_none() {
                        match tmdb
                            .search_movie(&item.title, item.year.map(i32::from))
                            .await
                        {
                            Ok(hits) => {
                                tmdb_id = select_unique_tmdb_match(&item, &hits);
                            }
                            Err(err) => {
                                transient_error = Some(err.to_string());
                            }
                        }
                    }

                    if let Some(tid) = tmdb_id {
                        match tmdb.movie_detail(tid).await {
                            Ok(det) => {
                                provider_used = Some("tmdb".to_string());
                                updated |= self.apply_tmdb_movie_detail(&mut item, &det).await?;
                                if det.poster_url.is_some() {
                                    poster_updated = true;
                                }
                                if det.fanart_url.is_some() {
                                    fanart_updated = true;
                                }
                            }
                            Err(err @ MonarrError::NotFound(_)) => {
                                if had_explicit_tmdb_id {
                                    explicit_id_not_found = Some(err.to_string());
                                } else {
                                    terminal_miss = true;
                                }
                            }
                            Err(err) => {
                                transient_error = Some(err.to_string());
                            }
                        }
                    } else if transient_error.is_none() {
                        terminal_miss = true;
                    }
                }
            }
            MediaKind::Tv => {
                #[cfg(feature = "tv")]
                {
                    let mut skip_tvmaze_for_unconfigured_fanart = false;
                    if !force && !has_tmdb && tvmaze_id.is_some() {
                        let existing_art = self
                            .db
                            .list_catalog_artwork_for_item(&item.id)
                            .await
                            .unwrap_or_default();
                        let has_poster_row = existing_art
                            .iter()
                            .any(|a| a.kind == "poster" && a.season_number == -1);
                        let has_fanart_row = existing_art
                            .iter()
                            .any(|a| a.kind == "fanart" && a.season_number == -1);
                        let (has_poster, _has_fanart, has_overview) =
                            item_artwork_flags(&item, has_poster_row, has_fanart_row);
                        // TVMaze never provides backdrop/fanart; avoid redundant polls when only TMDB fanart is missing.
                        skip_tvmaze_for_unconfigured_fanart = has_poster && has_overview;
                    }

                    if !skip_tvmaze_for_unconfigured_fanart {
                        self.tvmaze_limiter.acquire().await;
                        match self.refresh_single_tv_show_tvmaze(&item).await {
                            Ok(ep_cnt) => {
                                provider_used = Some("tvmaze".to_string());
                                updated |= ep_cnt > 0;
                                if let Ok(Some(fresh)) = self.db.get_catalog_item(&item.id).await {
                                    item = fresh;
                                }
                            }
                            Err(MonarrError::NotFound(_)) => {}
                            Err(err) => {
                                transient_error = Some(err.to_string());
                            }
                        }
                    }
                }

                if let Some(ref tmdb) = tmdb_client {
                    if tmdb_id.is_none() {
                        if let Some(tid) = tvdb_id {
                            tmdb_id = lookup_tmdb_by_external_id(
                                tmdb,
                                &tid.to_string(),
                                "tvdb_id",
                                false,
                                &mut transient_error,
                            )
                            .await;
                        }
                    }
                    if tmdb_id.is_none() && transient_error.is_none() {
                        if let Some(ref iid) = imdb_id {
                            tmdb_id = lookup_tmdb_by_external_id(
                                tmdb,
                                iid,
                                "imdb_id",
                                false,
                                &mut transient_error,
                            )
                            .await;
                        }
                    }
                    if tmdb_id.is_none() && transient_error.is_none() {
                        match tmdb.search_tv(&item.title, item.year.map(i32::from)).await {
                            Ok(hits) => {
                                tmdb_id = select_unique_tmdb_match(&item, &hits);
                            }
                            Err(err) => {
                                if transient_error.is_none() {
                                    transient_error = Some(err.to_string());
                                }
                            }
                        }
                    }
                    if let Some(tid) = tmdb_id {
                        match tmdb.tv_detail(tid).await {
                            Ok(det) => {
                                provider_used = Some(match provider_used {
                                    Some(_) => "tvmaze+tmdb".to_string(),
                                    None => "tmdb".to_string(),
                                });
                                updated |= self.apply_tmdb_tv_detail(&mut item, &det).await?;
                                if det.poster_url.is_some() {
                                    poster_updated = true;
                                }
                                if det.fanart_url.is_some() {
                                    fanart_updated = true;
                                }
                            }
                            Err(err @ MonarrError::NotFound(_)) => {
                                if provider_used.is_none() {
                                    if had_explicit_tmdb_id {
                                        explicit_id_not_found = Some(err.to_string());
                                    } else {
                                        terminal_miss = true;
                                    }
                                }
                            }
                            Err(err) => {
                                if provider_used.is_none() && transient_error.is_none() {
                                    transient_error = Some(err.to_string());
                                }
                            }
                        }
                    } else if provider_used.is_none() && transient_error.is_none() {
                        terminal_miss = true;
                    }
                }
            }
            _ => {}
        }

        // Fallback: sidecar files on disk (if readable), then Plex artwork if linked.
        if self.media_cfg().artwork_sidecar_read {
            let files = self
                .db
                .list_media_files(Some(item.id.clone()))
                .await
                .unwrap_or_default();
            let allowed_roots = self.configured_media_roots(item.kind);
            for dir in item_media_dirs(&item, &files, &allowed_roots) {
                for kind in ["poster", "fanart"] {
                    if self
                        .db
                        .get_catalog_artwork(&item.id, kind, -1)
                        .await
                        .unwrap_or(None)
                        .is_none()
                    {
                        if let Some(sidecar) = detect_sidecar_artwork(&dir, kind) {
                            let ok = self
                                .db
                                .upsert_catalog_artwork(
                                    &CatalogArtworkRow {
                                        catalog_item_id: item.id.clone(),
                                        kind: kind.to_string(),
                                        season_number: -1,
                                        source: "sidecar".to_string(),
                                        source_ref: sidecar.to_string_lossy().to_string(),
                                        cache_key: Some(format!("{}:{kind}:-1:sidecar", item.id)),
                                        pinned: false,
                                        width: None,
                                        height: None,
                                        etag: None,
                                        updated_at: Utc::now(),
                                    },
                                    true,
                                )
                                .await
                                .unwrap_or(false);
                            if ok {
                                updated = true;
                                if kind == "poster" {
                                    poster_updated = true;
                                } else {
                                    fanart_updated = true;
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Ok(Some(px)) = self.db.get_plex_item_for_catalog(&item.id).await {
            if let Some(ref thumb) = px.thumb_path.filter(|s| !s.is_empty()) {
                if self
                    .db
                    .get_catalog_artwork(&item.id, "poster", -1)
                    .await
                    .unwrap_or(None)
                    .is_none()
                {
                    let ok = self
                        .db
                        .upsert_catalog_artwork(
                            &CatalogArtworkRow {
                                catalog_item_id: item.id.clone(),
                                kind: "poster".to_string(),
                                season_number: -1,
                                source: "plex".to_string(),
                                source_ref: thumb.clone(),
                                cache_key: Some(format!("plex:{}:poster:{thumb}", px.rating_key)),
                                pinned: false,
                                width: None,
                                height: None,
                                etag: None,
                                updated_at: Utc::now(),
                            },
                            true,
                        )
                        .await
                        .unwrap_or(false);
                    if ok {
                        poster_updated = true;
                    }
                }
            }
            if let Some(ref art) = px.art_path.filter(|s| !s.is_empty()) {
                if self
                    .db
                    .get_catalog_artwork(&item.id, "fanart", -1)
                    .await
                    .unwrap_or(None)
                    .is_none()
                {
                    let ok = self
                        .db
                        .upsert_catalog_artwork(
                            &CatalogArtworkRow {
                                catalog_item_id: item.id.clone(),
                                kind: "fanart".to_string(),
                                season_number: -1,
                                source: "plex".to_string(),
                                source_ref: art.clone(),
                                cache_key: Some(format!("plex:{}:fanart:{art}", px.rating_key)),
                                pinned: false,
                                width: None,
                                height: None,
                                etag: None,
                                updated_at: Utc::now(),
                            },
                            true,
                        )
                        .await
                        .unwrap_or(false);
                    if ok {
                        fanart_updated = true;
                    }
                }
            }
        }

        let current_art = self
            .db
            .list_catalog_artwork_for_item(&item.id)
            .await
            .unwrap_or_default();
        let has_poster_row = current_art
            .iter()
            .any(|a| a.kind == "poster" && a.season_number == -1);
        let has_fanart_row = current_art
            .iter()
            .any(|a| a.kind == "fanart" && a.season_number == -1);
        let (has_poster, has_fanart, has_overview) =
            item_artwork_flags(&item, has_poster_row, has_fanart_row);
        let still_missing = !has_poster || !has_fanart || !has_overview;

        let outcome = if provider_used.is_some() {
            MetadataSyncOutcome::Succeeded {
                deferred_tmdb_artwork: !has_tmdb && still_missing,
            }
        } else if let Some(err) = transient_error {
            MetadataSyncOutcome::TransientFailure {
                error: err,
                min_backoff_secs: None,
            }
        } else if let Some(err) = explicit_id_not_found {
            MetadataSyncOutcome::TransientFailure {
                error: err,
                min_backoff_secs: Some(EXPLICIT_NOT_FOUND_MIN_BACKOFF_SECS),
            }
        } else if matches!(item.kind, MediaKind::Movie | MediaKind::Tv)
            && !has_tmdb
            && still_missing
        {
            MetadataSyncOutcome::DeferredTmdbUnconfigured
        } else if terminal_miss {
            let ext_after = self
                .db
                .list_external_ids(&item.id)
                .await
                .unwrap_or_else(|_| ext_ids.clone());
            MetadataSyncOutcome::TerminalMiss {
                ext_fingerprint: item_external_id_fingerprint(&item, &ext_after),
            }
        } else {
            MetadataSyncOutcome::Succeeded {
                deferred_tmdb_artwork: false,
            }
        };

        let report_error = match &outcome {
            MetadataSyncOutcome::TransientFailure { error, .. } => Some(error.clone()),
            _ => None,
        };
        let sync_row = build_sync_state_row(
            &item.id,
            prev_sync.as_ref(),
            provider_used.as_deref(),
            updated || poster_updated || fanart_updated,
            self.media_cfg().metadata_refresh_interval_secs,
            now,
            &outcome,
        );
        let _ = self.db.upsert_metadata_sync_state(&sync_row).await;
        if updated && item.kind == MediaKind::Tv && self.reconcile_tv_identities().await? > 0 {
            if let Some((_, canonical, _)) = self
                .db
                .tv_series_locations()
                .await?
                .into_iter()
                .find(|(id, _, _)| id == &item.id)
            {
                item.id = canonical;
            }
        }

        Ok(MetadataRefreshItemReport {
            catalog_item_id: item.id,
            title: item.title,
            kind: item.kind.as_str().to_string(),
            provider_used,
            updated,
            poster_updated,
            fanart_updated,
            error: report_error,
        })
    }

    async fn apply_tmdb_movie_detail(
        &self,
        item: &mut CatalogItem,
        det: &tmdb::TmdbMovieDetail,
    ) -> Result<bool> {
        let now = Utc::now();
        let fetched = det.clone();
        let (current, changed) = self
            .db
            .edit_catalog_metadata(&item.id, move |item| merge_tmdb_movie(item, &fetched))
            .await?;
        *item = current;

        let _ = self
            .db
            .upsert_external_id(&ExternalIdRef {
                catalog_item_id: item.id.clone(),
                scheme: ExternalIdScheme::Tmdb,
                value: det.tmdb_id.to_string(),
            })
            .await;
        if let Some(ref iid) = det.imdb_id {
            let _ = self
                .db
                .upsert_external_id(&ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Imdb,
                    value: iid.clone(),
                })
                .await;
        }
        if let (Some(cid), Some(ref ctitle)) = (det.collection_tmdb_id, &det.collection_title) {
            let _ = self
                .db
                .upsert_movie_collection(&MovieCollectionRow {
                    id: format!("tmdb-col:{cid}"),
                    tmdb_id: cid,
                    title: ctitle.clone(),
                    monitored: item.monitored,
                    quality_profile: item.quality_profile.clone(),
                    root_path: item.root_path.to_string_lossy().to_string(),
                    overview: None,
                    updated_at: now,
                })
                .await;
        }
        if let Some(ref p) = det.poster_url {
            let _ = self
                .db
                .upsert_catalog_artwork(
                    &CatalogArtworkRow {
                        catalog_item_id: item.id.clone(),
                        kind: "poster".to_string(),
                        season_number: -1,
                        source: "tmdb".to_string(),
                        source_ref: p.clone(),
                        cache_key: Some(format!("{}:poster:-1:tmdb", item.id)),
                        pinned: false,
                        width: None,
                        height: None,
                        etag: None,
                        updated_at: now,
                    },
                    true,
                )
                .await;
        }
        if let Some(ref f) = det.fanart_url {
            let _ = self
                .db
                .upsert_catalog_artwork(
                    &CatalogArtworkRow {
                        catalog_item_id: item.id.clone(),
                        kind: "fanart".to_string(),
                        season_number: -1,
                        source: "tmdb".to_string(),
                        source_ref: f.clone(),
                        cache_key: Some(format!("{}:fanart:-1:tmdb", item.id)),
                        pinned: false,
                        width: None,
                        height: None,
                        etag: None,
                        updated_at: now,
                    },
                    true,
                )
                .await;
        }
        Ok(changed)
    }

    async fn apply_tmdb_tv_detail(
        &self,
        item: &mut CatalogItem,
        det: &tmdb::TmdbTvDetail,
    ) -> Result<bool> {
        let now = Utc::now();
        let fetched = det.clone();
        let (current, changed) = self
            .db
            .edit_catalog_metadata(&item.id, move |item| merge_tmdb_tv(item, &fetched))
            .await?;
        *item = current;

        let _ = self
            .db
            .upsert_external_id(&ExternalIdRef {
                catalog_item_id: item.id.clone(),
                scheme: ExternalIdScheme::Tmdb,
                value: det.tmdb_id.to_string(),
            })
            .await;
        if let Some(tid) = det.tvdb_id {
            let _ = self
                .db
                .upsert_external_id(&ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Tvdb,
                    value: tid.to_string(),
                })
                .await;
        }
        if let Some(ref iid) = det.imdb_id {
            let _ = self
                .db
                .upsert_external_id(&ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Imdb,
                    value: iid.clone(),
                })
                .await;
        }
        if let Some(ref p) = det.poster_url {
            let _ = self
                .db
                .upsert_catalog_artwork(
                    &CatalogArtworkRow {
                        catalog_item_id: item.id.clone(),
                        kind: "poster".to_string(),
                        season_number: -1,
                        source: "tmdb".to_string(),
                        source_ref: p.clone(),
                        cache_key: Some(format!("{}:poster:-1:tmdb", item.id)),
                        pinned: false,
                        width: None,
                        height: None,
                        etag: None,
                        updated_at: now,
                    },
                    true,
                )
                .await;
        }
        if let Some(ref f) = det.fanart_url {
            let _ = self
                .db
                .upsert_catalog_artwork(
                    &CatalogArtworkRow {
                        catalog_item_id: item.id.clone(),
                        kind: "fanart".to_string(),
                        season_number: -1,
                        source: "tmdb".to_string(),
                        source_ref: f.clone(),
                        cache_key: Some(format!("{}:fanart:-1:tmdb", item.id)),
                        pinned: false,
                        width: None,
                        height: None,
                        etag: None,
                        updated_at: now,
                    },
                    true,
                )
                .await;
        }
        for sp in &det.seasons {
            if let Some(ref p) = sp.poster_url {
                let _ = self
                    .db
                    .upsert_catalog_artwork(
                        &CatalogArtworkRow {
                            catalog_item_id: item.id.clone(),
                            kind: "season_poster".to_string(),
                            season_number: sp.season_number,
                            source: "tmdb".to_string(),
                            source_ref: p.clone(),
                            cache_key: Some(format!(
                                "{}:season_poster:{}:tmdb",
                                item.id, sp.season_number
                            )),
                            pinned: false,
                            width: None,
                            height: None,
                            etag: None,
                            updated_at: now,
                        },
                        true,
                    )
                    .await;
            }
        }
        Ok(changed)
    }

    pub async fn refresh_library_metadata(
        &self,
        kind: Option<MediaKind>,
        missing_only: bool,
        force: bool,
        max_items: usize,
        respect_stream_deferral: bool,
    ) -> Result<MetadataBatchReport> {
        self.refresh_library_metadata_with_budget(
            kind,
            missing_only,
            force,
            max_items,
            respect_stream_deferral,
            None,
        )
        .await
    }

    pub async fn refresh_library_metadata_with_budget(
        &self,
        kind: Option<MediaKind>,
        missing_only: bool,
        force: bool,
        max_items: usize,
        respect_stream_deferral: bool,
        wall_budget: Option<std::time::Duration>,
    ) -> Result<MetadataBatchReport> {
        let start = Instant::now();
        if respect_stream_deferral && self.is_stream_deferred() {
            return Ok(MetadataBatchReport {
                processed: 0,
                updated: 0,
                failed: 0,
                skipped_deferred: true,
                results: Vec::new(),
                duration_ms: 0,
            });
        }

        let items = self.db.list_catalog_items(kind).await?;
        let artwork_rows = self.db.list_all_catalog_artwork().await.unwrap_or_default();
        let sync_rows = self
            .db
            .list_metadata_sync_states()
            .await
            .unwrap_or_default();
        let mut poster_set = HashSet::new();
        let mut fanart_set = HashSet::new();
        for a in artwork_rows {
            if a.kind == "poster" {
                poster_set.insert(a.catalog_item_id);
            } else if a.kind == "fanart" {
                fanart_set.insert(a.catalog_item_id);
            }
        }
        let sync_map: HashMap<String, MetadataSyncStateRow> = sync_rows
            .into_iter()
            .map(|r| (r.catalog_item_id.clone(), r))
            .collect();
        let has_tmdb = self.has_tmdb_api_key();
        let mut ext_ids_by_item: HashMap<String, Vec<ExternalIdRef>> = HashMap::new();
        if !force
            && sync_map
                .values()
                .any(|s| terminal_unmatched_fingerprint(s.etag.as_deref()).is_some())
        {
            for ext in self.db.list_all_external_ids().await.unwrap_or_default() {
                ext_ids_by_item
                    .entry(ext.catalog_item_id.clone())
                    .or_default()
                    .push(ext);
            }
        }

        let now = Utc::now();
        let mut candidates: Vec<(bool, bool, CatalogItem)> = Vec::new();
        for it in items {
            if !matches!(it.kind, MediaKind::Movie | MediaKind::Tv) {
                continue;
            }
            if !force {
                let item_ext_ids = ext_ids_by_item
                    .get(&it.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if should_defer_sync_state(&it, sync_map.get(&it.id), has_tmdb, item_ext_ids, now) {
                    continue;
                }
            }
            let (has_poster, has_fanart, has_overview) = item_artwork_flags(
                &it,
                poster_set.contains(&it.id),
                fanart_set.contains(&it.id),
            );
            let is_missing = !has_poster || !has_fanart || !has_overview;
            if missing_only && !is_missing {
                continue;
            }
            let never_attempted = !sync_map.contains_key(&it.id);
            candidates.push((!never_attempted, !is_missing, it));
        }

        candidates.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.updated_at.cmp(&b.2.updated_at))
        });

        let limit = max_items.max(1);
        let total_candidates = candidates.len();
        let mut results = Vec::new();
        let mut updated = 0usize;
        let mut failed = 0usize;

        for (_, _, it) in candidates.into_iter().take(limit) {
            if respect_stream_deferral && self.is_stream_deferred() {
                break;
            }
            if !results.is_empty() && wall_budget.is_some_and(|b| start.elapsed() >= b) {
                break;
            }
            let item_res = if wall_budget.is_some() {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(4),
                    self.refresh_item_metadata(&it.id, force),
                )
                .await
                {
                    Ok(r) => r,
                    Err(_) => Err(MonarrError::Network(format!(
                        "metadata refresh timed out for '{}'",
                        it.title
                    ))),
                }
            } else {
                self.refresh_item_metadata(&it.id, force).await
            };
            match item_res {
                Ok(rep) => {
                    if rep.updated || rep.poster_updated || rep.fanart_updated {
                        updated += 1;
                    }
                    if rep.error.is_some()
                        && !rep.updated
                        && !rep.poster_updated
                        && !rep.fanart_updated
                    {
                        failed += 1;
                    }
                    results.push(rep);
                }
                Err(err) => {
                    failed += 1;
                    results.push(MetadataRefreshItemReport {
                        catalog_item_id: it.id,
                        title: it.title,
                        kind: it.kind.as_str().to_string(),
                        provider_used: None,
                        updated: false,
                        poster_updated: false,
                        fanart_updated: false,
                        error: Some(err.to_string()),
                    });
                }
            }
        }

        let processed = results.len();
        let remaining = total_candidates.saturating_sub(processed);
        self.events.publish(MonarrEvent::MetadataBackfillUpdated {
            processed,
            updated,
            remaining,
            failed,
            at: Utc::now(),
        });

        Ok(MetadataBatchReport {
            processed,
            updated,
            failed,
            skipped_deferred: false,
            results,
            duration_ms: start.elapsed().as_millis() as u64,
        })
    }

    pub async fn artwork_candidates(&self, item_id: &str, kind_raw: &str) -> Result<Value> {
        let kind = ArtworkKind::parse(kind_raw, -1)?;
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        let store = self.artwork_store()?;
        let stored_rows = self.db.list_catalog_artwork_for_item(item_id).await?;
        let current_row = stored_rows
            .iter()
            .find(|r| r.kind == kind.as_str() && r.season_number == -1)
            .cloned();

        let mut out: Vec<ArtworkCandidateInfo> = Vec::new();
        let mut seen_refs: HashSet<(String, String)> = HashSet::new();

        if let Some(ref cur) = current_row {
            let preview = if cur.source == "sidecar" {
                store.sign_url_full(
                    item_id,
                    kind.as_str(),
                    -1,
                    Some(&sidecar_selector(&cur.source_ref)),
                )
            } else if cur.source == "plex" {
                store.sign_url_full(item_id, kind.as_str(), -1, Some(&cur.source))
            } else {
                cur.source_ref.clone()
            };
            seen_refs.insert((cur.source.clone(), cur.source_ref.clone()));
            out.push(ArtworkCandidateInfo {
                source: cur.source.clone(),
                kind: kind.as_str().to_string(),
                source_ref: cur.source_ref.clone(),
                preview_url: preview,
                width: cur.width,
                height: cur.height,
                vote_average: None,
                pinned: cur.pinned,
            });
        }

        // Local sidecar candidate
        if self.media_cfg().artwork_sidecar_read {
            let files = self
                .db
                .list_media_files(Some(item.id.clone()))
                .await
                .unwrap_or_default();
            let allowed_roots = self.configured_media_roots(item.kind);
            for dir in item_media_dirs(&item, &files, &allowed_roots) {
                if let Some(sc) = detect_sidecar_artwork(&dir, kind.as_str()) {
                    let sref = sc.to_string_lossy().to_string();
                    if seen_refs.insert(("sidecar".to_string(), sref.clone())) {
                        out.push(ArtworkCandidateInfo {
                            source: "sidecar".to_string(),
                            kind: kind.as_str().to_string(),
                            source_ref: sref.clone(),
                            preview_url: store.sign_url_full(
                                item_id,
                                kind.as_str(),
                                -1,
                                Some(&sidecar_selector(&sref)),
                            ),
                            width: None,
                            height: None,
                            vote_average: None,
                            pinned: false,
                        });
                    }
                }
            }
        }

        // Plex candidate
        if let Ok(Some(px)) = self.db.get_plex_item_for_catalog(item_id).await {
            let raw_path = if kind == ArtworkKind::Fanart {
                px.art_path.as_deref()
            } else {
                px.thumb_path.as_deref()
            }
            .filter(|s| !s.is_empty());
            if let Some(p) = raw_path {
                if seen_refs.insert(("plex".to_string(), p.to_string())) {
                    out.push(ArtworkCandidateInfo {
                        source: "plex".to_string(),
                        kind: kind.as_str().to_string(),
                        source_ref: p.to_string(),
                        preview_url: store.sign_url_full(item_id, kind.as_str(), -1, Some("plex")),
                        width: None,
                        height: None,
                        vote_average: None,
                        pinned: false,
                    });
                }
            }
        }

        // Metadata JSON URL fallback
        let meta_key = if kind == ArtworkKind::Fanart {
            "fanart_url"
        } else {
            "poster_url"
        };
        if let Some(u) = item
            .metadata_json
            .get(meta_key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.starts_with("https://"))
        {
            if seen_refs.insert(("arr_legacy".to_string(), u.to_string()))
                && !out.iter().any(|c| c.source_ref == u)
            {
                out.push(ArtworkCandidateInfo {
                    source: "arr_legacy".to_string(),
                    kind: kind.as_str().to_string(),
                    source_ref: u.to_string(),
                    preview_url: u.to_string(),
                    width: None,
                    height: None,
                    vote_average: None,
                    pinned: false,
                });
            }
        }

        let mut provider_error = false;
        // Live TMDB image list if key + tmdb_id present (movies and TV only).
        if matches!(item.kind, MediaKind::Movie | MediaKind::Tv) {
            let ext_ids = self.db.list_external_ids(item_id).await.unwrap_or_default();
            let tmdb_id = ext_ids
                .iter()
                .find(|e| e.scheme == ExternalIdScheme::Tmdb)
                .and_then(|e| e.value.parse::<u64>().ok())
                .or_else(|| item.metadata_json.get("tmdb_id").and_then(Value::as_u64));
            if let (Some(tmdb), Some(tid)) = (self.tmdb_client(), tmdb_id) {
                if let Ok((posters, fanarts)) =
                    tmdb.images(item.kind == MediaKind::Movie, tid).await
                {
                    let list = if kind == ArtworkKind::Fanart {
                        fanarts
                    } else {
                        posters
                    };
                    for cand in list {
                        if seen_refs.insert(("tmdb".to_string(), cand.source_ref.clone())) {
                            out.push(cand);
                        }
                    }
                } else {
                    provider_error = true;
                }
            }
        }

        Ok(json!({
            "item_id": item_id,
            "title": item.title,
            "kind": kind.as_str(),
            "provider_error": provider_error,
            "pinned": current_row.as_ref().is_some_and(|r| r.pinned),
            "candidates": out,
        }))
    }

    pub async fn artwork_pin(
        &self,
        item_id: &str,
        kind_raw: &str,
        source: &str,
        source_ref: &str,
        season: i32,
        unpin: bool,
    ) -> Result<Value> {
        let kind = ArtworkKind::parse(kind_raw, season)?;
        let season_eff = kind.season_number();
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;

        let store = self.artwork_store()?;
        if unpin {
            let changed = self
                .db
                .unpin_catalog_artwork(item_id, kind.as_str(), season_eff)
                .await?;
            return Ok(json!({
                "status": "unpinned",
                "item_id": item_id,
                "kind": kind.as_str(),
                "season": season_eff,
                "changed": changed,
            }));
        }

        let src_norm = source.trim().to_ascii_lowercase();
        let sref = source_ref.trim();
        if sref.is_empty() {
            return Err(MonarrError::Parse("source_ref cannot be empty".into()));
        }
        match src_norm.as_str() {
            "tmdb" | "tvmaze" | "arr_legacy" | "custom" => {
                let _ = validate_allowed_upstream_artwork_url(sref, None)?;
            }
            "sidecar" => {
                let cfg = self.media_cfg();
                if !cfg.artwork_sidecar_read {
                    return Err(MonarrError::Policy(
                        "local sidecar artwork reading is disabled".into(),
                    ));
                }
                let files = self
                    .db
                    .list_media_files(Some(item.id.clone()))
                    .await
                    .unwrap_or_default();
                let allowed_roots = self.configured_media_roots(item.kind);
                let roots = item_media_dirs(&item, &files, &allowed_roots);
                validate_path_within_roots(Path::new(sref), &roots)?;
                read_sidecar_bytes(Path::new(sref))?;
            }
            "plex" => {
                let current = self.db.get_plex_item_for_catalog(item_id).await?;
                let path = current.as_ref().and_then(|px| {
                    if kind == ArtworkKind::Fanart {
                        px.art_path.as_deref()
                    } else {
                        px.thumb_path.as_deref()
                    }
                });
                if path != Some(sref) {
                    return Err(MonarrError::Policy(
                        "Plex artwork changed. Reload the choices.".into(),
                    ));
                }
            }
            other => {
                return Err(MonarrError::Parse(format!(
                    "unsupported artwork source '{other}'"
                )));
            }
        }

        let cache_key = if src_norm == "plex" {
            format!(
                "plex-pinned:{item_id}:{}:{season_eff}:{sref}",
                kind.as_str()
            )
        } else {
            format!("{item_id}:{}:{season_eff}:{src_norm}:{sref}", kind.as_str())
        };
        store.remove_cached(&cache_key);

        let row = CatalogArtworkRow {
            catalog_item_id: item_id.to_string(),
            kind: kind.as_str().to_string(),
            season_number: season_eff,
            source: src_norm.clone(),
            source_ref: sref.to_string(),
            cache_key: Some(cache_key),
            pinned: true,
            width: None,
            height: None,
            etag: None,
            updated_at: Utc::now(),
        };
        self.db.upsert_catalog_artwork(&row, false).await?;

        let signed_url = store.sign_url_for(item_id, kind.as_str(), season_eff);
        if season_eff < 0
            && matches!(
                src_norm.as_str(),
                "tmdb" | "tvmaze" | "custom" | "arr_legacy"
            )
        {
            let key = if kind == ArtworkKind::Fanart {
                "fanart_url"
            } else {
                "poster_url"
            };
            let url = json!(sref);
            let _ = self
                .db
                .edit_catalog_metadata(item_id, move |item| {
                    let Some(obj) = item.metadata_json.as_object_mut() else {
                        return false;
                    };
                    obj.insert(key.to_string(), url);
                    true
                })
                .await;
        }

        Ok(json!({
            "status": "pinned",
            "item_id": item_id,
            "kind": kind.as_str(),
            "season": season_eff,
            "source": src_norm,
            "signed_url": signed_url,
        }))
    }

    pub async fn fetch_unified_artwork_bytes<F, Fut>(
        &self,
        item_id: &str,
        kind_raw: &str,
        season: i32,
        source_override: Option<&str>,
        prefer_plex: bool,
        plex_fetcher: F,
    ) -> Result<(Vec<u8>, String)>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<(Vec<u8>, String)>>,
    {
        let kind = ArtworkKind::parse(kind_raw, season)?;
        let season_eff = kind.season_number();
        let store = self.artwork_store()?;
        let src_ov = source_override
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        if src_ov.as_deref() == Some("plex") {
            return plex_fetcher().await;
        }

        if let Some(selector) = src_ov
            .as_deref()
            .filter(|src| *src == "sidecar" || src.starts_with("sidecar-"))
        {
            if !self.media_cfg().artwork_sidecar_read {
                return Err(MonarrError::Policy(
                    "local sidecar artwork reading is disabled".into(),
                ));
            }
            let files = self
                .db
                .list_media_files(Some(item.id.clone()))
                .await
                .unwrap_or_default();
            let allowed_roots = self.configured_media_roots(item.kind);
            for dir in item_media_dirs(&item, &files, &allowed_roots) {
                if let Some(sc) = detect_sidecar_artwork(&dir, kind.as_str()) {
                    if selector != "sidecar" && selector != sidecar_selector(&sc.to_string_lossy())
                    {
                        continue;
                    }
                    validate_path_within_roots(&sc, &[dir])?;
                    return read_sidecar_bytes(&sc);
                }
                if selector == "sidecar" && has_symlink_sidecar_candidate(&dir, kind.as_str()) {
                    return Err(MonarrError::Policy(
                        "refusing symlink sidecar artwork".into(),
                    ));
                }
            }
            return Err(MonarrError::NotFound(format!(
                "no local sidecar artwork for '{item_id}'"
            )));
        }

        let stored = self
            .db
            .get_catalog_artwork(item_id, kind.as_str(), season_eff)
            .await
            .unwrap_or(None);

        if let Some(ref row) = stored {
            if !row.pinned && prefer_plex && season_eff < 0 {
                if let Ok(px_res) = plex_fetcher().await {
                    return Ok(px_res);
                }
            }
            return self
                .fetch_from_artwork_source(
                    &store,
                    &item,
                    &row.source,
                    &row.source_ref,
                    kind,
                    row.cache_key.as_deref(),
                    plex_fetcher,
                )
                .await;
        }

        if prefer_plex && season_eff < 0 {
            if let Ok(px_res) = plex_fetcher().await {
                return Ok(px_res);
            }
        }

        let meta_key = if kind == ArtworkKind::Fanart {
            "fanart_url"
        } else {
            "poster_url"
        };
        if season_eff < 0 {
            if let Some(url) = item
                .metadata_json
                .get(meta_key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| s.starts_with("https://"))
            {
                let ckey = format!("{item_id}:{}:-1:meta:{url}", kind.as_str());
                return self.fetch_remote_artwork_cached(&store, &ckey, url).await;
            }
        }

        if season_eff < 0 && self.media_cfg().artwork_sidecar_read {
            let files = self
                .db
                .list_media_files(Some(item.id.clone()))
                .await
                .unwrap_or_default();
            let allowed_roots = self.configured_media_roots(item.kind);
            for dir in item_media_dirs(&item, &files, &allowed_roots) {
                if let Some(sc) = detect_sidecar_artwork(&dir, kind.as_str()) {
                    validate_path_within_roots(&sc, &[dir])?;
                    return read_sidecar_bytes(&sc);
                }
                if has_symlink_sidecar_candidate(&dir, kind.as_str()) {
                    return Err(MonarrError::Policy(
                        "refusing symlink sidecar artwork".into(),
                    ));
                }
            }
        }

        if season_eff < 0 {
            return plex_fetcher().await;
        }

        Err(MonarrError::NotFound(format!(
            "no {} artwork available for '{item_id}'",
            kind.as_str()
        )))
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_from_artwork_source<F, Fut>(
        &self,
        store: &Arc<ArtworkStore>,
        item: &CatalogItem,
        source: &str,
        source_ref: &str,
        kind: ArtworkKind,
        cache_key_opt: Option<&str>,
        plex_fetcher: F,
    ) -> Result<(Vec<u8>, String)>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<(Vec<u8>, String)>>,
    {
        match source {
            "plex" => plex_fetcher().await,
            "sidecar" => {
                let cfg = self.media_cfg();
                if !cfg.artwork_sidecar_read {
                    return Err(MonarrError::Policy(
                        "local sidecar artwork reading is disabled".into(),
                    ));
                }
                let files = self
                    .db
                    .list_media_files(Some(item.id.clone()))
                    .await
                    .unwrap_or_default();
                let allowed_roots = self.configured_media_roots(item.kind);
                let roots = item_media_dirs(item, &files, &allowed_roots);
                let p = Path::new(source_ref);
                validate_path_within_roots(p, &roots)?;
                read_sidecar_bytes(p)
            }
            _ => {
                let ckey = cache_key_opt.map(ToOwned::to_owned).unwrap_or_else(|| {
                    format!("{}:{}:{source}:{source_ref}", item.id, kind.as_str())
                });
                let res = self
                    .fetch_remote_artwork_cached(store, &ckey, source_ref)
                    .await;
                if let Ok((ref bytes, ref ct)) = res {
                    if self.media_cfg().artwork_sidecar_write {
                        let files = self
                            .db
                            .list_media_files(Some(item.id.clone()))
                            .await
                            .unwrap_or_default();
                        let allowed_roots = self.configured_media_roots(item.kind);
                        if let Some(dir) = item_media_dirs(item, &files, &allowed_roots)
                            .into_iter()
                            .next()
                        {
                            let _ = monarr_storage::artwork::write_sidecar_atomic(
                                &dir,
                                kind.as_str(),
                                bytes,
                                ct,
                            );
                        }
                    }
                }
                res
            }
        }
    }

    async fn fetch_remote_artwork_cached(
        &self,
        store: &Arc<ArtworkStore>,
        cache_key: &str,
        raw_url: &str,
    ) -> Result<(Vec<u8>, String)> {
        self.fetch_remote_artwork_cached_with_origin(store, cache_key, raw_url, None)
            .await
    }

    /// Fetch, cache, and magic-byte validate remote artwork (optionally permitting a test origin).
    async fn fetch_remote_artwork_cached_with_origin(
        &self,
        store: &Arc<ArtworkStore>,
        cache_key: &str,
        raw_url: &str,
        extra_allowed_origin: Option<&str>,
    ) -> Result<(Vec<u8>, String)> {
        let parsed = validate_allowed_upstream_artwork_url(raw_url, extra_allowed_origin)?;
        let use_public_ssrf_redirects = extra_allowed_origin.is_none();
        store
            .get_or_fetch(cache_key, || async move {
                let resp = if use_public_ssrf_redirects {
                    monarr_kernel::send_with_ssrf_redirects_with_policy(
                        monarr_kernel::HttpClientPool::shared(),
                        reqwest::Method::GET,
                        parsed.as_str(),
                        monarr_core::IpScopePolicy::PublicOnly,
                        false,
                        monarr_kernel::MAX_SSRF_REDIRECT_HOPS,
                        |req, _| req.timeout(std::time::Duration::from_secs(15)),
                    )
                    .await?
                } else {
                    monarr_kernel::HttpClientPool::shared()
                        .no_redirect_lan_safe()
                        .get(parsed)
                        .timeout(std::time::Duration::from_secs(15))
                        .send()
                        .await
                        .map_err(|e| {
                            MonarrError::Network(format!(
                                "artwork fetch failed: {}",
                                monarr_kernel::redact_error(&e)
                            ))
                        })?
                };
                if !resp.status().is_success() {
                    return Err(MonarrError::Network(format!(
                        "artwork host returned HTTP {}",
                        resp.status()
                    )));
                }
                let bytes = read_bounded_remote_artwork(resp).await?;
                let verified_ct = monarr_storage::artwork::validate_image_magic(&bytes)
                    .ok_or_else(|| {
                        MonarrError::Parse(
                            "remote artwork rejected: payload failed JPEG/PNG/WebP magic-byte verification (SVG/HTML blocked)"
                                .into(),
                        )
                    })?;
                Ok((bytes, verified_ct.to_string()))
            })
            .await
    }
}

async fn read_bounded_remote_artwork(mut resp: reqwest::Response) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > MAX_ARTWORK_BYTES as u64 {
            return Err(MonarrError::Parse(
                "remote artwork exceeds 10 MiB limit".into(),
            ));
        }
    }
    let initial_cap = resp
        .content_length()
        .map(|l| (l as usize).min(MAX_ARTWORK_BYTES))
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| MonarrError::Network(format!("artwork body read failed: {e}")))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_ARTWORK_BYTES {
            return Err(MonarrError::Parse(
                "remote artwork exceeds 10 MiB limit".into(),
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub(crate) fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AddCatalogRequest;
    use axum::{
        extract::{Path as AxumPath, Query},
        http::StatusCode,
        response::IntoResponse,
        routing::get,
        Json, Router,
    };
    use monarr_clients::TransferRouter;
    use monarr_core::config::MediaConfig;
    use monarr_core::{EventBus, ImportMode};
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    async fn mock_tmdb_server() -> String {
        let app = Router::new()
            .route(
                "/3/configuration",
                get(|| async { Json(json!({ "images": { "secure_base_url": "https://image.tmdb.org/t/p/" } })) }),
            )
            .route(
                "/3/search/movie",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let query = q.get("query").map(String::as_str).unwrap_or("");
                    if query.to_ascii_lowercase().contains("fail") {
                        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"status_message": "boom"}))).into_response();
                    }
                    Json(json!({
                        "results": [{
                            "id": 329865,
                            "title": "Arrival",
                            "release_date": "2016-11-11",
                            "original_language": "en",
                            "overview": "First contact linguistics.",
                            "poster_path": "/arrival-poster.jpg",
                            "backdrop_path": "/arrival-fanart.jpg"
                        }]
                    })).into_response()
                }),
            )
            .route(
                "/3/movie/{id}",
                get(|AxumPath(id): AxumPath<u64>| async move {
                    if id == 999999 {
                        return (StatusCode::NOT_FOUND, Json(json!({"status_message": "missing"}))).into_response();
                    }
                    Json(json!({
                        "id": id,
                        "title": "Arrival",
                        "original_title": "Arrival",
                        "release_date": "2016-11-11",
                        "overview": "A linguist works with the military to communicate with alien lifeforms.",
                        "runtime": 116,
                        "status": "Released",
                        "production_companies": [{"name": "Paramount Pictures"}],
                        "genres": [{"name": "Drama"}, {"name": "Science Fiction"}],
                        "belongs_to_collection": {"id": 9101, "name": "Arrival Collection"},
                        "poster_path": "/arrival-poster.jpg",
                        "backdrop_path": "/arrival-fanart.jpg",
                        "external_ids": {"imdb_id": "tt2543164"},
                        "release_dates": {
                            "results": [{
                                "iso_3166_1": "US",
                                "release_dates": [
                                    {"certification": "PG-13", "release_date": "2016-11-11T00:00:00Z", "type": 3},
                                    {"certification": "PG-13", "release_date": "2017-01-31T00:00:00Z", "type": 4},
                                    {"certification": "PG-13", "release_date": "2017-02-14T00:00:00Z", "type": 5}
                                ]
                            }]
                        },
                        "images": {
                            "posters": [
                                {"file_path": "/arrival-p1.jpg", "width": 500, "height": 750, "vote_average": 5.5},
                                {"file_path": "/arrival-p2.jpg", "width": 500, "height": 750, "vote_average": 4.9}
                            ],
                            "backdrops": [
                                {"file_path": "/arrival-b1.jpg", "width": 1920, "height": 1080, "vote_average": 6.0}
                            ]
                        }
                    })).into_response()
                }),
            )
            .route(
                "/3/find/{ext}",
                get(|| async {
                    Json(json!({
                        "movie_results": [{"id": 329865}],
                        "tv_results": [{"id": 95396}]
                    }))
                }),
            )
            .route(
                "/3/tv/{id}",
                get(|AxumPath(id): AxumPath<u64>| async move {
                    Json(json!({
                        "id": id,
                        "name": "Severance",
                        "first_air_date": "2022-02-18",
                        "overview": "Mark leads a team of office workers whose memories have been severed.",
                        "episode_run_time": [50],
                        "status": "Returning Series",
                        "networks": [{"name": "Apple TV+"}],
                        "genres": [{"name": "Drama"}, {"name": "Mystery"}],
                        "poster_path": "/sev-poster.jpg",
                        "backdrop_path": "/sev-fanart.jpg",
                        "external_ids": {"tvdb_id": 371980, "imdb_id": "tt11280740"},
                        "content_ratings": {"results": [{"iso_3166_1": "US", "rating": "TV-MA"}]},
                        "seasons": [{"season_number": 1, "poster_path": "/sev-s1.jpg"}],
                        "images": {
                            "posters": [{"file_path": "/sev-poster.jpg", "width": 500, "height": 750, "vote_average": 5.8}],
                            "backdrops": [{"file_path": "/sev-fanart.jpg", "width": 1920, "height": 1080, "vote_average": 5.9}]
                        }
                    }))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/3")
    }

    #[test]
    fn lookup_target_prefers_provider_identity_and_distinguishes_remakes() {
        let entries = vec![
            LookupEntry {
                id: "old".into(),
                title: "shared title".into(),
                year: Some(1990),
                ids: lookup_ids(Some(1), None, None, None),
            },
            LookupEntry {
                id: "new".into(),
                title: "shared title".into(),
                year: Some(2024),
                ids: lookup_ids(Some(2), Some(3), None, Some("tt123")),
            },
        ];
        let find = |title, year, ids: LookupIds| lookup_target(&entries, title, year, &ids);
        assert_eq!(
            find(
                "Shared Title",
                Some(1990),
                lookup_ids(None, Some(3), None, None)
            )
            .unwrap(),
            Some("new")
        );
        assert_eq!(
            find(
                "Alternate",
                None,
                lookup_ids(None, None, None, Some("TT123"))
            )
            .unwrap(),
            Some("new")
        );
        assert_eq!(
            find("Alternate", None, lookup_ids(None, Some(1), None, None)).unwrap(),
            None
        );
        assert_eq!(
            find("Shared Title (1990)", None, vec![]).unwrap(),
            Some("old")
        );
        assert_eq!(find("Shared Title", Some(2010), vec![]).unwrap(), None);
        assert_eq!(
            find(
                "Shared Title",
                Some(2024),
                lookup_ids(Some(9), None, None, None)
            )
            .unwrap(),
            None
        );
        assert!(find("Shared Title", None, vec![]).is_err());
    }

    #[tokio::test]
    async fn remakes_with_same_title_and_different_years_do_not_cross_wire_under_partial_refresh_or_lookup(
    ) {
        let app = Router::new()
            .route(
                "/3/search/movie",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let yr = q.get("year").map(String::as_str);
                    let mut results = Vec::new();
                    if yr.is_none() || yr == Some("2021") {
                        results.push(
                            json!({"id": 438631, "title": "Dune", "release_date": "2021-09-15"}),
                        );
                    }
                    if yr.is_none() || yr == Some("1984") {
                        results.push(
                            json!({"id": 841, "title": "Dune", "release_date": "1984-12-14"}),
                        );
                    }
                    Json(json!({ "results": results }))
                }),
            )
            .route(
                "/3/movie/{id}",
                get(|AxumPath(id): AxumPath<u64>| async move {
                    let (date, imdb) = match id {
                        841 => ("1984-12-14", "tt0087182"),
                        438631 => ("2021-09-15", "tt1160419"),
                        _ => return (StatusCode::NOT_FOUND, Json(json!({}))).into_response(),
                    };
                    Json(json!({
                        "id": id,
                        "title": "Dune",
                        "release_date": date,
                        "status": "Released",
                        "external_ids": { "imdb_id": imdb }
                    }))
                    .into_response()
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let (db, _events, mgr) = make_test_manager(dir.path(), format!("http://{addr}/3"));
        mgr.set_tmdb_api_key(Some(SecretString::new("tmdb-v3-test-key")));

        let add_dune = |year| AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Dune".to_string(),
            year: Some(year),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: None,
        };
        let dune_1984 = mgr.add_item(add_dune(1984)).await.unwrap();
        let dune_2021 = mgr.add_item(add_dune(2021)).await.unwrap();

        // Refreshing only the first film must leave the second without external IDs.
        mgr.refresh_item_metadata(&dune_1984.id, true)
            .await
            .unwrap();
        let got_1984 = db.get_catalog_item(&dune_1984.id).await.unwrap().unwrap();
        let got_2021 = db.get_catalog_item(&dune_2021.id).await.unwrap().unwrap();
        assert_eq!(got_1984.external_id.as_deref(), Some("tmdb:841"));
        assert_eq!(got_2021.external_id, None);

        // Yearless lookup should map each candidate to its own catalog item.
        let lookup = mgr
            .metadata_lookup(MediaKind::Movie, "Dune", None)
            .await
            .unwrap();
        let cands = lookup["candidates"].as_array().unwrap();
        assert_eq!(cands.len(), 2);
        let c_2021 = cands.iter().find(|c| c["tmdb_id"] == 438631).unwrap();
        let c_1984 = cands.iter().find(|c| c["tmdb_id"] == 841).unwrap();
        assert_eq!(c_2021["catalog_item_id"], dune_2021.id);
        assert_eq!(c_1984["catalog_item_id"], dune_1984.id);

        // An IMDb ID resolves the earlier film. The title alone remains ambiguous.
        let imdb_hints = AddItemMetadataHints {
            imdb_id: Some("tt0087182".to_string()),
            ..Default::default()
        };
        let by_imdb = mgr
            .lookup_catalog_target(MediaKind::Movie, "Dune", None, &imdb_hints)
            .await
            .unwrap();
        assert_eq!(by_imdb.as_deref(), Some(dune_1984.id.as_str()));
        let ambig = mgr
            .lookup_catalog_target(
                MediaKind::Movie,
                "Dune",
                None,
                &AddItemMetadataHints::default(),
            )
            .await
            .unwrap_err();
        assert!(matches!(ambig, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn metadata_refresh_never_guesses_an_ambiguous_remake() {
        let requests: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let reqs_search = Arc::clone(&requests);
        let reqs_detail = Arc::clone(&requests);

        let app = Router::new()
            .route(
                "/3/search/movie",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let reqs = Arc::clone(&reqs_search);
                    async move {
                        let yr = q.get("year").map(String::as_str).unwrap_or("");
                        reqs.lock()
                            .unwrap()
                            .push(format!("/3/search/movie?year={yr}"));
                        // Return a newer remake first so naive first-hit selection would misbind 1984.
                        Json(json!({
                            "results": [
                                {
                                    "id": 438631,
                                    "title": "Dune",
                                    "release_date": "2021-09-15",
                                    "overview": "Paul Atreides 2021.",
                                    "poster_path": "/dune-2021.jpg"
                                },
                                {
                                    "id": 841,
                                    "title": "Dune",
                                    "release_date": "1984-12-14",
                                    "overview": "Paul Atreides 1984.",
                                    "poster_path": "/dune-1984.jpg"
                                }
                            ]
                        }))
                    }
                }),
            )
            .route(
                "/3/movie/{id}",
                get(move |AxumPath(id): AxumPath<u64>| {
                    let reqs = Arc::clone(&reqs_detail);
                    async move {
                        reqs.lock().unwrap().push(format!("/3/movie/{id}"));
                        let (date, imdb) = match id {
                            841 => ("1984-12-14", "tt0087182"),
                            438631 => ("2021-09-15", "tt1160419"),
                            _ => return (StatusCode::NOT_FOUND, Json(json!({}))).into_response(),
                        };
                        Json(json!({
                            "id": id,
                            "title": "Dune",
                            "release_date": date,
                            "status": "Released",
                            "overview": format!("Detail {id}"),
                            "external_ids": { "imdb_id": imdb }
                        }))
                        .into_response()
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let (db, _events, mgr) = make_test_manager(dir.path(), format!("http://{addr}/3"));
        mgr.set_tmdb_api_key(Some(SecretString::new("tmdb-v3-test-key")));

        // 1. Unbound movie with year must prefer exact title + year over a wrong earlier hit.
        let dune_1984 = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Dune".to_string(),
                year: Some(1984),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        mgr.refresh_item_metadata(&dune_1984.id, true)
            .await
            .unwrap();
        let got_1984 = db.get_catalog_item(&dune_1984.id).await.unwrap().unwrap();
        assert_eq!(got_1984.external_id.as_deref(), Some("tmdb:841"));
        assert_eq!(
            got_1984
                .metadata_json
                .get("tmdb_id")
                .and_then(Value::as_u64),
            Some(841)
        );
        {
            let recorded = requests.lock().unwrap();
            assert!(recorded.contains(&"/3/search/movie?year=1984".to_string()));
            assert!(recorded.contains(&"/3/movie/841".to_string()));
            assert!(!recorded.contains(&"/3/movie/438631".to_string()));
        }

        // 2. Yearless same-title pair must not pick first, fetch detail, or write identity metadata.
        requests.lock().unwrap().clear();
        let mut ambiguous = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Dune".to_string(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        ambiguous.metadata_json = json!({
            "overview": "Operator curated summary",
            "operator_note": "keep",
            "excluded": true
        });
        db.upsert_catalog_item(&ambiguous).await.unwrap();
        mgr.artwork_pin(
            &ambiguous.id,
            "poster",
            "tmdb",
            "https://image.tmdb.org/t/p/w342/operator-pinned.jpg",
            -1,
            false,
        )
        .await
        .unwrap();

        let report = mgr
            .refresh_item_metadata(&ambiguous.id, true)
            .await
            .unwrap();
        assert!(!report.updated);
        assert_eq!(report.provider_used, None);

        let recorded_ambig = requests.lock().unwrap().clone();
        assert_eq!(recorded_ambig, vec!["/3/search/movie?year=".to_string()]);

        let got_ambig = db.get_catalog_item(&ambiguous.id).await.unwrap().unwrap();
        assert_eq!(got_ambig.external_id, None);
        assert_eq!(got_ambig.year, None);
        assert!(got_ambig.metadata_json.get("tmdb_id").is_none());
        assert!(got_ambig.metadata_json.get("imdb_id").is_none());
        assert!(db
            .list_external_ids(&ambiguous.id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(got_ambig.title, "Dune");
        assert_eq!(
            got_ambig.metadata_json["overview"],
            "Operator curated summary"
        );
        assert_eq!(got_ambig.metadata_json["operator_note"], "keep");
        assert_eq!(got_ambig.metadata_json["excluded"], true);

        let pinned_art = db
            .get_catalog_artwork(&ambiguous.id, "poster", -1)
            .await
            .unwrap()
            .unwrap();
        assert!(pinned_art.pinned);
        assert_eq!(
            pinned_art.source_ref,
            "https://image.tmdb.org/t/p/w342/operator-pinned.jpg"
        );
    }

    #[test]
    fn select_unique_tmdb_match_dedups_same_id_and_ignores_invalid_ids() {
        let now = Utc::now();
        let make_item = |kind, title: &str, year| CatalogItem {
            id: "item-1".to_string(),
            kind,
            title: title.to_string(),
            year,
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: PathBuf::from("/media/item"),
            status: "wanted".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let tmdb_hit = |kind: &str, title: &str, year, tmdb_id| MetadataLookupCandidate {
            kind: kind.to_string(),
            title: title.to_string(),
            year,
            original_language: None,
            overview: None,
            network_or_studio: None,
            poster_url: None,
            fanart_url: None,
            provider: "tmdb".to_string(),
            tmdb_id,
            tvdb_id: None,
            tvmaze_id: None,
            imdb_id: None,
            in_library: false,
            catalog_item_id: None,
        };

        let yearless_tv = make_item(MediaKind::Tv, "The Office", None);
        // Duplicate results carrying the same valid TMDB ID represent one identity.
        assert_eq!(
            select_unique_tmdb_match(
                &yearless_tv,
                &[
                    tmdb_hit("tv", "The Office", Some(2005), Some(2316)),
                    tmdb_hit("tv", "The Office", Some(2005), Some(2316)),
                ],
            ),
            Some(2316)
        );
        // Invalid IDs (None / 0) are ignored and cannot steal or poison a valid unique match.
        assert_eq!(
            select_unique_tmdb_match(
                &yearless_tv,
                &[
                    tmdb_hit("tv", "The Office", Some(2001), None),
                    tmdb_hit("tv", "The Office", Some(2001), Some(0)),
                    tmdb_hit("tv", "The Office", Some(2005), Some(2316)),
                ],
            ),
            Some(2316)
        );
        // Two distinct IDs with the same title and year remain ambiguous.
        let dated_movie = make_item(MediaKind::Movie, "Dune", Some(1984));
        assert_eq!(
            select_unique_tmdb_match(
                &dated_movie,
                &[
                    tmdb_hit("movie", "Dune", Some(1984), Some(841)),
                    tmdb_hit("movie", "Dune", Some(1984), Some(842)),
                ],
            ),
            None
        );
        // Contradictory remake year never cross-binds.
        assert_eq!(
            select_unique_tmdb_match(
                &dated_movie,
                &[tmdb_hit("movie", "Dune", Some(2021), Some(438631))],
            ),
            None
        );
        // Explicitly dated item never binds to a yearless search hit, even if it is the sole hit.
        assert_eq!(
            select_unique_tmdb_match(&dated_movie, &[tmdb_hit("movie", "Dune", None, Some(841))],),
            None
        );
    }

    #[tokio::test]
    async fn tv_metadata_refresh_disambiguates_remakes_and_skips_ambiguous_hits() {
        let requests: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let reqs_search = Arc::clone(&requests);
        let reqs_detail = Arc::clone(&requests);

        let app = Router::new()
            .route(
                "/3/search/tv",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let reqs = Arc::clone(&reqs_search);
                    async move {
                        let yr = q
                            .get("first_air_date_year")
                            .map(String::as_str)
                            .unwrap_or("");
                        reqs.lock().unwrap().push(format!("/3/search/tv?year={yr}"));
                        Json(json!({
                            "results": [
                                {
                                    "id": 2996,
                                    "name": "The Office",
                                    "first_air_date": "2001-07-09",
                                    "overview": "UK series."
                                },
                                {
                                    "id": 2316,
                                    "name": "The Office",
                                    "first_air_date": "2005-03-24",
                                    "overview": "US series."
                                }
                            ]
                        }))
                    }
                }),
            )
            .route(
                "/3/tv/{id}",
                get(move |AxumPath(id): AxumPath<u64>| {
                    let reqs = Arc::clone(&reqs_detail);
                    async move {
                        reqs.lock().unwrap().push(format!("/3/tv/{id}"));
                        let (date, tvdb, imdb) = match id {
                            2996 => ("2001-07-09", 78107, "tt0290978"),
                            2316 => ("2005-03-24", 73244, "tt0386676"),
                            _ => return (StatusCode::NOT_FOUND, Json(json!({}))).into_response(),
                        };
                        Json(json!({
                            "id": id,
                            "name": "The Office",
                            "first_air_date": date,
                            "status": "Ended",
                            "overview": format!("Detail {id}"),
                            "external_ids": { "tvdb_id": tvdb, "imdb_id": imdb },
                            "seasons": []
                        }))
                        .into_response()
                    }
                }),
            )
            .route("/search/shows", get(|| async { Json(json!([])) }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let (db, _events, mgr) = make_test_manager(dir.path(), format!("http://{addr}/3"));
        mgr.set_tmdb_api_key(Some(SecretString::new("tmdb-v3-test-key")));

        let office_us = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "The Office".to_string(),
                year: Some(2005),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        mgr.refresh_item_metadata(&office_us.id, true)
            .await
            .unwrap();
        let got_us = db.get_catalog_item(&office_us.id).await.unwrap().unwrap();
        assert_eq!(got_us.external_id, None);
        assert_eq!(
            got_us.metadata_json.get("tmdb_id").and_then(Value::as_u64),
            Some(2316)
        );
        assert_eq!(
            got_us.metadata_json.get("tvdb_id").and_then(Value::as_u64),
            Some(73244)
        );
        assert_eq!(
            got_us.metadata_json.get("imdb_id").and_then(Value::as_str),
            Some("tt0386676")
        );
        let us_ext_ids = db.list_external_ids(&office_us.id).await.unwrap();
        assert_eq!(us_ext_ids.len(), 3);
        assert!(us_ext_ids
            .iter()
            .any(|e| e.scheme == ExternalIdScheme::Tmdb && e.value == "2316"));
        assert!(us_ext_ids
            .iter()
            .any(|e| e.scheme == ExternalIdScheme::Tvdb && e.value == "73244"));
        assert!(us_ext_ids
            .iter()
            .any(|e| e.scheme == ExternalIdScheme::Imdb && e.value == "tt0386676"));
        {
            let recorded = requests.lock().unwrap();
            assert!(recorded.contains(&"/3/search/tv?year=2005".to_string()));
            assert!(recorded.contains(&"/3/tv/2316".to_string()));
            assert!(!recorded.contains(&"/3/tv/2996".to_string()));
        }

        requests.lock().unwrap().clear();
        let office_ambig = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "The Office".to_string(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        let report = mgr
            .refresh_item_metadata(&office_ambig.id, true)
            .await
            .unwrap();
        assert!(!report.updated);
        assert_eq!(report.provider_used, None);
        assert_eq!(
            *requests.lock().unwrap(),
            vec!["/3/search/tv?year=".to_string()]
        );
        let got_ambig = db
            .get_catalog_item(&office_ambig.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got_ambig.external_id, None);
        assert_eq!(got_ambig.year, None);
        assert!(got_ambig.metadata_json.get("tmdb_id").is_none());
        assert!(got_ambig.metadata_json.get("tvdb_id").is_none());
        assert!(got_ambig.metadata_json.get("imdb_id").is_none());
        assert!(db
            .list_external_ids(&office_ambig.id)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn native_tmdb_movie_lookup_add_pin_sidecar_and_backoff_work() {
        let tmdb_url = mock_tmdb_server().await;
        let dir = tempdir().unwrap();
        let movie_dir = dir.path().join("movies/Arrival (2016)");
        std::fs::create_dir_all(&movie_dir).unwrap();
        // Write valid JPEG magic bytes for local sidecar fanart test
        let sidecar_path = movie_dir.join("fanart.jpg");
        std::fs::write(&sidecar_path, [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A]).unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let transfers = TransferRouter::new(Default::default());
        let cfg = MediaConfig {
            tv_root: dir.path().join("tv"),
            movie_root: dir.path().join("movies"),
            tmdb_base_url: Some(tmdb_url),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            transfers,
            events,
        );
        mgr.set_tmdb_api_key(Some(SecretString::new("tmdb-v3-test-key")));
        let art_store =
            Arc::new(ArtworkStore::new(dir.path().join("art_cache"), 8, b"test-hmac").unwrap());
        mgr.set_artwork_store(art_store);

        assert_eq!(mgr.verify_tmdb_api_key().await.unwrap(), "TMDB Connected");

        // 1. Live movie lookup
        let lookup = mgr
            .metadata_lookup(MediaKind::Movie, "Arrival", Some(2016))
            .await
            .unwrap();
        let cands = lookup["candidates"].as_array().unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0]["tmdb_id"], 329865);
        assert_eq!(cands[0]["original_language"], "en");
        assert!(!cands[0]["in_library"].as_bool().unwrap());

        // 2. Add movie with TMDB hint -> hydrates full metadata, collection, external_ids, artwork rows
        let item = mgr
            .add_item_with_hints(
                AddCatalogRequest {
                    kind: MediaKind::Movie,
                    title: "Arrival".to_string(),
                    year: Some(2016),
                    external_id: None,
                    quality_profile: None,
                    monitored: true,
                    root_path: Some(movie_dir.clone()),
                },
                AddItemMetadataHints {
                    tmdb_id: Some(329865),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(item.metadata_json["studio"], "Paramount Pictures");
        assert_eq!(item.metadata_json["certification"], "PG-13");
        assert_eq!(item.metadata_json["collection_title"], "Arrival Collection");
        assert_eq!(
            item.metadata_json["poster_url"],
            "https://image.tmdb.org/t/p/w342/arrival-poster.jpg"
        );
        assert_eq!(
            item.metadata_json["fanart_url"],
            "https://image.tmdb.org/t/p/w1280/arrival-fanart.jpg"
        );

        let cols = db.list_movie_collections().await.unwrap();
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].title, "Arrival Collection");

        // 3. Re-lookup marks in_library = true
        let lookup2 = mgr
            .metadata_lookup(MediaKind::Movie, "Arrival", Some(2016))
            .await
            .unwrap();
        assert!(lookup2["candidates"][0]["in_library"].as_bool().unwrap());

        // 4. Artwork candidates + Pin custom poster & verify refresh doesn't overwrite pinned poster
        let art_list = mgr.artwork_candidates(&item.id, "poster").await.unwrap();
        assert!(!art_list["candidates"].as_array().unwrap().is_empty());

        let pin_res = mgr
            .artwork_pin(
                &item.id,
                "poster",
                "tmdb",
                "https://image.tmdb.org/t/p/w342/arrival-p2.jpg",
                -1,
                false,
            )
            .await
            .unwrap();
        assert_eq!(pin_res["status"], "pinned");

        mgr.refresh_item_metadata(&item.id, true).await.unwrap();
        let stored_art = db
            .get_catalog_artwork(&item.id, "poster", -1)
            .await
            .unwrap()
            .unwrap();
        assert!(stored_art.pinned);
        assert_eq!(
            stored_art.source_ref,
            "https://image.tmdb.org/t/p/w342/arrival-p2.jpg"
        );

        // 5. Fetch local sidecar fanart through unified artwork byte resolver + verify SSRF guard on pin
        let ssrf = mgr
            .artwork_pin(
                &item.id,
                "poster",
                "custom",
                "http://169.254.169.254/latest",
                -1,
                false,
            )
            .await;
        assert!(ssrf.is_err());

        mgr.artwork_pin(
            &item.id,
            "fanart",
            "sidecar",
            sidecar_path.to_str().unwrap(),
            -1,
            false,
        )
        .await
        .unwrap();
        let (bytes, ct) = mgr
            .fetch_unified_artwork_bytes(&item.id, "fanart", -1, None, false, || async {
                Err(MonarrError::NotFound("no plex".into()))
            })
            .await
            .unwrap();
        assert_eq!(ct, "image/jpeg");
        assert!(bytes.starts_with(&[0xFF, 0xD8, 0xFF]));

        // A signed preview must resolve exactly its own sidecar, even when another
        // file with the same name is already pinned on the item.
        let selector = sidecar_selector(sidecar_path.to_str().unwrap());
        let (preview, _) = mgr
            .fetch_unified_artwork_bytes(&item.id, "fanart", -1, Some(&selector), false, || async {
                Err(MonarrError::NotFound("no plex".into()))
            })
            .await
            .unwrap();
        assert_eq!(preview, bytes);
        let other = sidecar_selector("/another/movie/fanart.jpg");
        assert!(mgr
            .fetch_unified_artwork_bytes(&item.id, "fanart", -1, Some(&other), false, || async {
                Err(MonarrError::NotFound("no plex".into()))
            })
            .await
            .is_err());

        // 6. Failure exponential backoff in metadata_sync_state
        let bad = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Missing Fail Film".to_string(),
                year: Some(2099),
                external_id: Some("tmdb:999999".to_string()),
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        let mut bad_mut = bad.clone();
        bad_mut.metadata_json = json!({ "tmdb_id": 999999 });
        db.upsert_catalog_item(&bad_mut).await.unwrap();
        let rep = mgr.refresh_item_metadata(&bad.id, true).await.unwrap();
        assert!(rep.error.is_some());
        let st = db.get_metadata_sync_state(&bad.id).await.unwrap().unwrap();
        assert_eq!(st.failure_count, 1);
        assert!(st.next_retry_at.unwrap() > Utc::now());
    }

    #[tokio::test]
    async fn read_bounded_remote_artwork_streams_3_mib_and_aborts_over_10_mib() {
        use axum::http::header;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let ok_len = 3 * 1024 * 1024;
        let over_len = MAX_ARTWORK_BYTES + 4096;

        let app = Router::new().route(
            "/poster-3mib.jpg",
            get(move || async move {
                let mut payload = vec![0u8; ok_len];
                payload[0..4].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
                ([(header::CONTENT_TYPE, "image/jpeg")], payload)
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp_ok = http
            .get(format!("http://{addr}/poster-3mib.jpg"))
            .send()
            .await
            .unwrap();
        let got = read_bounded_remote_artwork(resp_ok).await.unwrap();
        assert_eq!(got.len(), ok_len);

        // Chunked stream without Content-Length to exercise incremental streaming cap.
        let chunked_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let chunked_addr = chunked_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = chunked_listener.accept().await {
                let mut req_buf = [0u8; 1024];
                let _ = sock.read(&mut req_buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nTransfer-Encoding: chunked\r\n\r\n",
                    )
                    .await;
                let half1 = over_len / 2;
                let half2 = over_len - half1;
                let _ = sock.write_all(format!("{half1:x}\r\n").as_bytes()).await;
                let _ = sock.write_all(&vec![0xFFu8; half1]).await;
                let _ = sock.write_all(b"\r\n").await;
                let _ = sock.write_all(format!("{half2:x}\r\n").as_bytes()).await;
                let _ = sock.write_all(&vec![0x00u8; half2]).await;
                let _ = sock.write_all(b"\r\n0\r\n\r\n").await;
                let _ = sock.flush().await;
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        });

        let resp_over = http
            .get(format!("http://{chunked_addr}/poster-over-10mib.jpg"))
            .send()
            .await
            .unwrap();
        let err = read_bounded_remote_artwork(resp_over).await.unwrap_err();
        assert!(
            err.to_string().contains("10 MiB limit"),
            "unexpected err: {err}"
        );
    }

    async fn mock_tmdb_backfill_server() -> String {
        let app = Router::new()
            .route(
                "/3/configuration",
                get(|| async { Json(json!({ "images": { "secure_base_url": "https://image.tmdb.org/t/p/" } })) }),
            )
            .route(
                "/3/find/{ext}",
                get(|| async {
                    Json(json!({
                        "movie_results": [],
                        "tv_results": []
                    }))
                }),
            )
            .route(
                "/3/search/movie",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let query = q.get("query").map(String::as_str).unwrap_or("");
                    if query.to_ascii_lowercase().contains("fail500") {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"status_message": "boom"})),
                        )
                            .into_response();
                    }
                    if query.to_ascii_lowercase().contains("unmatchable") {
                        return Json(json!({ "results": [] })).into_response();
                    }
                    Json(json!({
                        "results": [{
                            "id": 329865,
                            "title": "Arrival",
                            "release_date": "2016-11-11",
                            "overview": "First contact linguistics.",
                            "poster_path": "/arrival-poster.jpg",
                            "backdrop_path": "/arrival-fanart.jpg"
                        }]
                    }))
                    .into_response()
                }),
            )
            .route(
                "/3/search/tv",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let query = q.get("query").map(String::as_str).unwrap_or("");
                    if query.to_ascii_lowercase().contains("unmatchable") {
                        return Json(json!({ "results": [] })).into_response();
                    }
                    Json(json!({
                        "results": [{
                            "id": 95396,
                            "name": "Severance",
                            "first_air_date": "2022-02-18",
                            "overview": "Severed office workers.",
                            "poster_path": "/sev-poster.jpg",
                            "backdrop_path": "/sev-fanart.jpg"
                        }]
                    }))
                    .into_response()
                }),
            )
            .route(
                "/3/movie/{id}",
                get(|AxumPath(id): AxumPath<u64>| async move {
                    if id == 999_999 {
                        return (StatusCode::NOT_FOUND, Json(json!({"status_message": "missing"})))
                            .into_response();
                    }
                    Json(json!({
                        "id": id,
                        "title": "Arrival",
                        "release_date": "2016-11-11",
                        "overview": "First contact linguistics.",
                        "runtime": 116,
                        "status": "Released",
                        "poster_path": "/arrival-poster.jpg",
                        "backdrop_path": "/arrival-fanart.jpg",
                        "external_ids": {"imdb_id": "tt2543164"}
                    }))
                    .into_response()
                }),
            )
            .route(
                "/3/tv/{id}",
                get(|AxumPath(id): AxumPath<u64>| async move {
                    Json(json!({
                        "id": id,
                        "name": "Severance",
                        "first_air_date": "2022-02-18",
                        "overview": "Mark leads a team of office workers whose memories have been severed.",
                        "episode_run_time": [50],
                        "status": "Returning Series",
                        "networks": [{"name": "Apple TV+"}],
                        "genres": [{"name": "Drama"}],
                        "poster_path": "/sev-poster.jpg",
                        "backdrop_path": "/sev-fanart.jpg",
                        "external_ids": {"tvdb_id": 371980, "imdb_id": "tt11280740"},
                        "seasons": []
                    }))
                    .into_response()
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/3")
    }

    fn make_test_manager(dir: &Path, tmdb_url: String) -> (Database, EventBus, MediaManager) {
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let transfers = TransferRouter::new(Default::default());
        let tvmaze_base = tmdb_url
            .trim_end_matches('/')
            .strip_suffix("/3")
            .unwrap_or_else(|| tmdb_url.trim_end_matches('/'))
            .to_string();
        let cfg = MediaConfig {
            tv_root: dir.join("tv"),
            movie_root: dir.join("movies"),
            tmdb_base_url: Some(tmdb_url),
            artwork_sidecar_read: false,
            ..Default::default()
        };
        let mut mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            transfers,
            events.clone(),
        );
        mgr.tvmaze_test_base = Some(tvmaze_base);
        (db, events, mgr)
    }

    #[tokio::test]
    async fn unconfigured_tmdb_defers_movies_and_tmdb_only_tv_artwork_without_failures() {
        let tmdb_url = mock_tmdb_backfill_server().await;
        let dir = tempdir().unwrap();
        let (db, events, mgr) = make_test_manager(dir.path(), tmdb_url);
        assert!(!mgr.has_tmdb_api_key());

        let movie = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Arrival".to_string(),
                year: Some(2016),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();

        // TV show already enriched by TVMaze (poster + overview + tvmaze_id), missing only TMDB fanart.
        let mut tv = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "Severance".to_string(),
                year: Some(2022),
                external_id: Some("tmdb:95396".to_string()),
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        tv.metadata_json = json!({
            "tvmaze_id": 44933,
            "tmdb_id": 95396,
            "poster_url": "https://static.tvmaze.com/uploads/images/original_untouched/1/1.jpg",
            "overview": "Severed workers."
        });
        db.upsert_catalog_item(&tv).await.unwrap();

        // Legacy failed sync row from before F-011 classification while TMDB is unconfigured.
        let mut tv_legacy = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "Legacy Deferred Show".to_string(),
                year: Some(2020),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        tv_legacy.metadata_json = json!({
            "tvmaze_id": 88888,
            "poster_url": "https://static.tvmaze.com/uploads/images/original_untouched/2/2.jpg",
            "overview": "Existing summary."
        });
        db.upsert_catalog_item(&tv_legacy).await.unwrap();
        db.upsert_metadata_sync_state(&MetadataSyncStateRow {
            catalog_item_id: tv_legacy.id.clone(),
            provider_used: None,
            last_attempted_at: Some(Utc::now() - ChronoDuration::hours(1)),
            last_succeeded_at: None,
            next_retry_at: Some(Utc::now() + ChronoDuration::hours(5)),
            failure_count: 2,
            last_error: Some("unable to resolve TVMaze, TMDB, or TVDB episodes".to_string()),
            etag: None,
        })
        .await
        .unwrap();

        let mut rx = events.subscribe();
        let batch1 = mgr
            .refresh_library_metadata(None, true, false, 25, false)
            .await
            .unwrap();
        assert_eq!(batch1.processed, 3);
        assert_eq!(batch1.failed, 0);
        assert_eq!(batch1.updated, 0);

        let ev = rx.try_recv().unwrap();
        match ev {
            MonarrEvent::MetadataBackfillUpdated {
                processed, failed, ..
            } => {
                assert_eq!(processed, 3);
                assert_eq!(failed, 0);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let status = mgr.metadata_status().await.unwrap();
        assert_eq!(status["tmdb_configured"], false);
        assert_eq!(status["sync_failed_count"], 0);
        assert_eq!(status["sync_deferred_count"], 3);
        assert_eq!(status["coverage"]["due_backfill_count"], 0);

        for id in [&movie.id, &tv.id, &tv_legacy.id] {
            let st = db.get_metadata_sync_state(id).await.unwrap().unwrap();
            assert_eq!(st.failure_count, 0);
            assert_eq!(st.last_error, None);
            assert_eq!(
                st.etag.as_deref(),
                Some(SYNC_TAG_DEFERRED_TMDB_UNCONFIGURED)
            );
            assert!(st.next_retry_at.unwrap() > Utc::now() + ChronoDuration::days(6));
        }

        // Subsequent backfill (simulating restart) must process 0 items and emit 0 failures.
        let batch2 = mgr
            .refresh_library_metadata(None, true, false, 25, false)
            .await
            .unwrap();
        assert_eq!(batch2.processed, 0);
        assert_eq!(batch2.failed, 0);

        // Once TMDB key is configured, previously deferred items immediately become due and enrich.
        mgr.set_tmdb_api_key(Some(SecretString::new("tmdb-v3-test-key")));
        assert!(mgr.has_tmdb_api_key());

        let batch3 = mgr
            .refresh_library_metadata(Some(MediaKind::Movie), true, false, 25, false)
            .await
            .unwrap();
        assert_eq!(batch3.processed, 1);
        assert_eq!(batch3.updated, 1);
        assert_eq!(batch3.failed, 0);

        let mov_st = db
            .get_metadata_sync_state(&movie.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mov_st.etag.as_deref(), Some(SYNC_TAG_SYNCED));
        assert_eq!(mov_st.failure_count, 0);
    }

    #[tokio::test]
    async fn terminal_miss_records_long_cooldown_and_zero_failures_until_external_id_changes() {
        let tmdb_url = mock_tmdb_backfill_server().await;
        let dir = tempdir().unwrap();
        let (db, _events, mgr) = make_test_manager(dir.path(), tmdb_url);
        mgr.set_tmdb_api_key(Some(SecretString::new("tmdb-v3-test-key")));

        let no_ext = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Unmatchable Missing ID".to_string(),
                year: Some(1999),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();

        let mut stale_imdb = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Unmatchable Stale IMDB".to_string(),
                year: Some(2001),
                external_id: Some("imdb:tt9999999".to_string()),
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        stale_imdb.metadata_json = json!({ "imdb_id": "tt9999999" });
        db.upsert_catalog_item(&stale_imdb).await.unwrap();

        let legacy_miss = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Unmatchable Legacy".to_string(),
                year: Some(2005),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        db.upsert_metadata_sync_state(&MetadataSyncStateRow {
            catalog_item_id: legacy_miss.id.clone(),
            provider_used: None,
            last_attempted_at: Some(Utc::now() - ChronoDuration::hours(1)),
            last_succeeded_at: None,
            next_retry_at: Some(Utc::now() + ChronoDuration::hours(5)),
            failure_count: 2,
            last_error: Some("no TMDB match found for movie 'Unmatchable Legacy'".to_string()),
            etag: None,
        })
        .await
        .unwrap();

        let transient = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Fail500 Transient".to_string(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();

        let batch1 = mgr
            .refresh_library_metadata(Some(MediaKind::Movie), true, false, 25, false)
            .await
            .unwrap();
        assert_eq!(batch1.processed, 4);
        assert_eq!(batch1.updated, 0);
        // Only the HTTP 500 transient error counts as a failure; terminal misses do not.
        assert_eq!(batch1.failed, 1);

        let status = mgr.metadata_status().await.unwrap();
        assert_eq!(status["sync_failed_count"], 1);
        assert_eq!(status["sync_unmatched_count"], 3);
        assert_eq!(status["coverage"]["due_backfill_count"], 0);

        for id in [&no_ext.id, &stale_imdb.id, &legacy_miss.id] {
            let st = db.get_metadata_sync_state(id).await.unwrap().unwrap();
            assert_eq!(st.failure_count, 0);
            assert_eq!(st.last_error, None);
            assert!(terminal_unmatched_fingerprint(st.etag.as_deref()).is_some());
            assert!(st.next_retry_at.unwrap() > Utc::now() + ChronoDuration::days(6));
        }

        let tr_st = db
            .get_metadata_sync_state(&transient.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tr_st.failure_count, 1);
        assert_eq!(tr_st.etag.as_deref(), Some(SYNC_TAG_RETRY_TRANSIENT));

        // Restart / next periodic run must process 0 items and emit 0 failures.
        let batch2 = mgr
            .refresh_library_metadata(Some(MediaKind::Movie), true, false, 25, false)
            .await
            .unwrap();
        assert_eq!(batch2.processed, 0);
        assert_eq!(batch2.failed, 0);

        // Once a valid external ID is added to a terminal-miss item, it wakes up and resolves.
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: no_ext.id.clone(),
            scheme: ExternalIdScheme::Tmdb,
            value: "329865".to_string(),
        })
        .await
        .unwrap();

        let batch3 = mgr
            .refresh_library_metadata(Some(MediaKind::Movie), true, false, 25, false)
            .await
            .unwrap();
        assert_eq!(batch3.processed, 1);
        assert_eq!(batch3.updated, 1);
        assert_eq!(batch3.failed, 0);

        let resolved_st = db
            .get_metadata_sync_state(&no_ext.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved_st.etag.as_deref(), Some(SYNC_TAG_SYNCED));
        assert_eq!(resolved_st.failure_count, 0);
    }

    #[test]
    fn sync_classification_helpers_track_fingerprints_and_tv_not_found_state() {
        let now = Utc::now();
        let tv_item = CatalogItem {
            id: "tv-unmatched-1".to_string(),
            kind: MediaKind::Tv,
            title: "Missing Show".to_string(),
            year: Some(2020),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: PathBuf::from("/tv/Missing Show"),
            status: "wanted".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let fp_none = item_external_id_fingerprint(&tv_item, &[]);
        assert_eq!(fp_none, "none");

        let miss_row = build_sync_state_row(
            &tv_item.id,
            None,
            None,
            false,
            86_400,
            now,
            &MetadataSyncOutcome::TerminalMiss {
                ext_fingerprint: fp_none,
            },
        );
        assert_eq!(miss_row.failure_count, 0);
        assert_eq!(miss_row.etag.as_deref(), Some("terminal:unmatched:none"));
        assert!(should_defer_sync_state(
            &tv_item,
            Some(&miss_row),
            true,
            &[],
            now
        ));

        // Adding a TVDB external ID changes the fingerprint and wakes the item from cooldown.
        let ext = vec![ExternalIdRef {
            catalog_item_id: tv_item.id.clone(),
            scheme: ExternalIdScheme::Tvdb,
            value: "371980".to_string(),
        }];
        assert!(!should_defer_sync_state(
            &tv_item,
            Some(&miss_row),
            true,
            &ext,
            now
        ));

        // Explicit 404 on a provided ID keeps >= 24h backoff rather than 1h fail-looping.
        let explicit_404_row = build_sync_state_row(
            &tv_item.id,
            None,
            None,
            false,
            86_400,
            now,
            &MetadataSyncOutcome::TransientFailure {
                error: "TMDB resource not found".to_string(),
                min_backoff_secs: Some(EXPLICIT_NOT_FOUND_MIN_BACKOFF_SECS),
            },
        );
        assert_eq!(explicit_404_row.failure_count, 1);
        assert!(
            explicit_404_row.next_retry_at.unwrap()
                >= now + ChronoDuration::seconds(EXPLICIT_NOT_FOUND_MIN_BACKOFF_SECS - 5)
        );
    }

    #[tokio::test]
    async fn fetch_remote_artwork_cached_rejects_svg_spoofed_as_jpeg() {
        use axum::http::header;

        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(Default::default());
        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db,
            storage,
            indexers,
            router,
            events,
        );
        let store =
            Arc::new(ArtworkStore::new(dir.path().join("art_cache"), 8, b"test-hmac").unwrap());

        let app = Router::new()
            .route(
                "/evil.jpg",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "image/jpeg")],
                        b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>"
                            .to_vec(),
                    )
                }),
            )
            .route(
                "/evil-html.jpg",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "image/png")],
                        b"<html><body>xss</body></html>".to_vec(),
                    )
                }),
            )
            .route(
                "/real-png.jpg",
                get(|| async {
                    let png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
                    ([(header::CONTENT_TYPE, "image/jpeg")], png)
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let origin = format!("http://{addr}");
        assert!(
            mgr.fetch_remote_artwork_cached(
                &store,
                "k-unlisted",
                &format!("{origin}/real-png.jpg")
            )
            .await
            .is_err(),
            "non-allowlisted origin must be rejected when extra_allowed_origin is None"
        );

        let err_svg = mgr
            .fetch_remote_artwork_cached_with_origin(
                &store,
                "k-svg",
                &format!("{origin}/evil.jpg"),
                Some(&origin),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_svg, MonarrError::Parse(_)),
            "SVG spoofed as image/jpeg must be rejected, got {err_svg}"
        );
        assert!(store.read_cached("k-svg").is_none());

        let err_html = mgr
            .fetch_remote_artwork_cached_with_origin(
                &store,
                "k-html",
                &format!("{origin}/evil-html.jpg"),
                Some(&origin),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_html, MonarrError::Parse(_)),
            "HTML spoofed as image/png must be rejected, got {err_html}"
        );
        assert!(store.read_cached("k-html").is_none());

        let (bytes, ct) = mgr
            .fetch_remote_artwork_cached_with_origin(
                &store,
                "k-png",
                &format!("{origin}/real-png.jpg"),
                Some(&origin),
            )
            .await
            .unwrap();
        assert_eq!(ct, "image/png");
        assert!(bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]));
    }

    #[tokio::test]
    async fn unsupported_catalog_metadata_lookup_never_queries_tv_providers() {
        let requests: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let reqs_tv_search = Arc::clone(&requests);
        let reqs_tvmaze = Arc::clone(&requests);
        let reqs_fallback = Arc::clone(&requests);

        let app = Router::new()
            .route(
                "/3/search/tv",
                get(move || {
                    let reqs = Arc::clone(&reqs_tv_search);
                    async move {
                        reqs.lock().unwrap().push("/3/search/tv".to_string());
                        Json(json!({
                            "results": [{
                                "id": 95396,
                                "name": "Severance",
                                "original_language": "en",
                                "first_air_date": "2022-02-18"
                            }, {
                                "id": 12345,
                                "name": "Another Show",
                                "original_language": " ",
                                "first_air_date": "2022-04-01"
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/search/shows",
                get(move || {
                    let reqs = Arc::clone(&reqs_tvmaze);
                    async move {
                        reqs.lock().unwrap().push("/search/shows".to_string());
                        Json(json!([{
                            "show": {
                                "id": 44933,
                                "name": "Severance",
                                "language": "English",
                                "premiered": "2022-02-18"
                            }
                        }, {
                            "show": {
                                "id": 54321,
                                "name": "Another Show",
                                "language": "French",
                                "premiered": "2022-04-01"
                            }
                        }]))
                    }
                }),
            )
            .fallback(move |uri: axum::http::Uri| {
                let reqs = Arc::clone(&reqs_fallback);
                async move {
                    reqs.lock().unwrap().push(uri.path().to_string());
                    Json(json!({}))
                }
            });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let (db, _events, mgr) = make_test_manager(dir.path(), format!("http://{addr}/3"));
        mgr.set_tmdb_api_key(Some(SecretString::new("tmdb-v3-test-key")));

        for kind in [
            MediaKind::Music,
            MediaKind::Book,
            MediaKind::Audiobook,
            MediaKind::Comic,
            MediaKind::Manga,
            MediaKind::ChannelFeed,
        ] {
            let res = mgr
                .metadata_lookup(kind, "Dune", None)
                .await
                .expect("unsupported kind lookup should return empty local response");
            assert_eq!(res["kind"], kind.as_str());
            assert!(
                res["candidates"].as_array().unwrap().is_empty(),
                "expected no TV/movie provider candidates for {kind:?}"
            );
            assert!(
                res["note"].as_str().is_some_and(|s| !s.is_empty()),
                "expected explanatory note for {kind:?}"
            );
        }

        // Local catalog lookup and artwork_candidates for non-video items must not touch TV providers.
        let mut book = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Book,
                title: "Dune".to_string(),
                year: Some(1965),
                external_id: Some("12345".to_string()),
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        book.metadata_json = json!({ "tmdb_id": 95396 });
        db.upsert_catalog_item(&book).await.unwrap();

        let local_match = mgr
            .lookup_catalog_target(
                MediaKind::Book,
                "Dune",
                Some(1965),
                &AddItemMetadataHints::default(),
            )
            .await
            .unwrap();
        assert_eq!(local_match.as_deref(), Some(book.id.as_str()));

        let art = mgr.artwork_candidates(&book.id, "poster").await.unwrap();
        assert!(art["candidates"].as_array().unwrap().is_empty());

        assert!(
            requests.lock().unwrap().is_empty(),
            "expected zero provider HTTP requests for unsupported catalogs, got: {:?}",
            *requests.lock().unwrap()
        );

        // Existing TV behavior remains intact.
        let tv_res = mgr
            .metadata_lookup(MediaKind::Tv, "Severance", Some(2022))
            .await
            .unwrap();
        assert_eq!(tv_res["candidates"][0]["original_language"], "en");
        assert_eq!(tv_res["candidates"][1]["original_language"], "French");
        let tv_reqs = requests.lock().unwrap().clone();
        assert!(tv_reqs.contains(&"/3/search/tv".to_string()));
        assert!(tv_reqs.contains(&"/search/shows".to_string()));
    }

    #[tokio::test]
    async fn lookup_tvmaze_honors_loopback_test_base_and_rejects_non_loopback() {
        let queries: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&queries);

        let app = Router::new().route(
            "/search/shows",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let seen = Arc::clone(&seen);
                async move {
                    seen.lock()
                        .unwrap()
                        .push(q.get("q").cloned().unwrap_or_default());
                    Json(json!([{
                        "show": {
                            "id": 44933,
                            "name": "Severance",
                            "premiered": "2022-02-18"
                        }
                    }]))
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let (_db, _events, mut mgr) = make_test_manager(dir.path(), format!("http://{addr}/3"));
        mgr.tvmaze_test_base = Some(format!("http://{addr}/"));

        let res = mgr.lookup_tvmaze("Severance").await.unwrap();
        assert_eq!(res[0]["show"]["id"], 44933);
        assert_eq!(queries.lock().unwrap().as_slice(), ["Severance"]);

        mgr.tvmaze_test_base = Some("https://api.tvmaze.com".to_string());
        let err = mgr.lookup_tvmaze("Severance").await.unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "non-loopback tvmaze_test_base must be rejected, got {err}"
        );
    }

    #[tokio::test]
    async fn mp_p0_04_artwork_confinement_blocks_parent_root_and_symlink_escape() {
        let dir = tempdir().unwrap();
        let movies_root = dir.path().join("movies");
        std::fs::create_dir_all(&movies_root).unwrap();
        let outside_png = dir.path().join("outside.png");
        std::fs::write(&outside_png, b"\x89PNG\r\n\x1a\nfake").unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let transfers = TransferRouter::new(Default::default());
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                movie_root: movies_root.clone(),
                tmdb_base_url: Some("https://api.themoviedb.org/3".into()),
                artwork_sidecar_read: true,
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            transfers,
            events,
        );
        let now = Utc::now();
        let flat_movie = CatalogItem {
            id: "mv-flat".into(),
            kind: MediaKind::Movie,
            title: "Flat Film".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: movies_root.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&flat_movie).await.unwrap();
        let flat_file = movies_root.join("Flat Film.mkv");
        std::fs::write(&flat_file, b"video").unwrap();
        db.insert_media_file(&monarr_db::MediaFileEntry {
            id: "mf-flat".into(),
            catalog_item_id: flat_movie.id.clone(),
            path: flat_file,
            size_bytes: 5,
            dev: 1,
            ino: 1001,
            quality_label: "WEB-DL 1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        let files = db
            .list_media_files(Some(flat_movie.id.clone()))
            .await
            .unwrap();
        assert!(
            item_media_dirs(&flat_movie, &files, std::slice::from_ref(&movies_root)).is_empty(),
            "flat movie in shared root must not expose shared root or parent/grandparent"
        );
        let pin_err = mgr
            .artwork_pin(
                &flat_movie.id,
                "poster",
                "sidecar",
                outside_png.to_str().unwrap(),
                -1,
                false,
            )
            .await
            .unwrap_err();
        assert!(matches!(pin_err, MonarrError::Policy(_)), "got {pin_err}");

        #[cfg(unix)]
        {
            let nested = movies_root.join("Nested Film (2024)");
            std::fs::create_dir_all(&nested).unwrap();
            let nested_movie = CatalogItem {
                id: "mv-nested".into(),
                root_path: nested.clone(),
                ..flat_movie.clone()
            };
            db.upsert_catalog_item(&nested_movie).await.unwrap();
            std::os::unix::fs::symlink(&outside_png, nested.join("poster.png")).unwrap();
            let fetch_err = mgr
                .fetch_unified_artwork_bytes(
                    &nested_movie.id,
                    "poster",
                    -1,
                    None,
                    false,
                    || async { Err(MonarrError::NotFound("no plex".into())) },
                )
                .await
                .unwrap_err();
            assert!(
                matches!(fetch_err, MonarrError::Policy(_)),
                "expected Policy for symlink sidecar, got {fetch_err}"
            );
        }
    }

    #[tokio::test]
    async fn wave0_add_item_with_hints_deduplicates_via_external_id_refs() {
        let dir = tempdir().unwrap();
        let (db, _events, mgr) =
            make_test_manager(dir.path(), "https://api.themoviedb.org/3".into());
        let first = mgr
            .add_item(crate::AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Dune".into(),
                year: Some(2021),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await
            .unwrap();
        db.upsert_external_id(&monarr_core::ExternalIdRef {
            catalog_item_id: first.id.clone(),
            scheme: monarr_core::ExternalIdScheme::Tmdb,
            value: "438631".into(),
        })
        .await
        .unwrap();
        let dup_err = mgr
            .add_item_with_hints(
                crate::AddCatalogRequest {
                    kind: MediaKind::Movie,
                    title: "Dune: Part One".into(),
                    year: Some(2021),
                    external_id: Some("tmdb:438631".into()),
                    quality_profile: None,
                    monitored: true,
                    root_path: None,
                },
                AddItemMetadataHints {
                    tmdb_id: Some(438631),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(dup_err, MonarrError::Policy(_)),
            "expected duplicate Policy error, got {dup_err}"
        );
    }
}
