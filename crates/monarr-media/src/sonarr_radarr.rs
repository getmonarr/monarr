pub(crate) mod catalog_review;
#[cfg(test)]
mod catalog_search_tests;
#[cfg(feature = "tv")]
mod event_search;
mod integrity;
mod publication;

use crate::{build_safety_verdict, MediaManager};
use chrono::{DateTime, Duration, Utc};
#[cfg(feature = "movies")]
use monarr_arr::domains::radarr::{
    MovieStatusType, RadarrCandidateDecision, RadarrDomain, RadarrMovieMeta,
};
#[cfg(feature = "tv")]
use monarr_arr::domains::sonarr::{
    RenamePreviewItem, SeriesType, SonarrDomain, SonarrEpisodeMeta, SonarrSeriesMeta,
};
use monarr_core::config::ArrSourceConfig;
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, ExternalIdRef, ExternalIdScheme,
    IndexerSearchIntent, MediaKind, MonarrError, MonarrEvent, NodeStatus, ReleaseCandidate, Result,
    SearchQuery, TransferBackend,
};
use monarr_db::rusqlite::params;
#[cfg(feature = "movies")]
use monarr_db::WantedCutoffMovieRow;
use monarr_db::{
    BlocklistEntryRow, CustomFormatRow, Database, DelayProfileRow, ImportExclusionRow,
    MediaFileDetailsRow, MediaFileEntry, MovieCollectionRow, QualityDefinitionRow,
    QualityProfileRow, ReleaseProfileRow,
};
#[cfg(feature = "tv")]
use monarr_scoring::{
    build_sonarr_episode_path_with_mediainfo, normalize_search_title, SonarrRenameContext,
};
use monarr_scoring::{
    calculate_matching_custom_formats, custom_format_names_for_renaming,
    list_canonical_custom_formats, parse_episode_title, parse_movie_title,
    resolve_quality_profile_identifier, ArrQuality, ArrQualityProfile, CustomFormat,
    CustomFormatInput, DelayProfile, DownloadRejection, IndexerFlags, MediaInfoTokens,
    QualityDefinition, QualityModel, RadarrNamingConfig, ReleaseProfile, ReleaseType, Revision,
    SonarrNamingConfig, UpgradableSpecification,
};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;
use tracing::warn;
use uuid::Uuid;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InteractiveSearchRequest {
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub season: Option<i32>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub user_invoked: Option<bool>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub include_youtube: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YouTubeSearchCandidate {
    pub video_id: String,
    pub title: String,
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriber_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriber_text: Option<String>,
    pub duration_secs: Option<u64>,
    pub thumbnail_url: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractiveSearchResultItem {
    /// SHA-256 of the scoring rules supplied to the canonical evaluator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_revision: Option<String>,
    #[serde(skip)]
    explanation: Option<monarr_scoring::ScoreExplanation>,
    pub candidate: ReleaseCandidate,
    pub approved: bool,
    pub temporarily_rejected: bool,
    pub title_matched: bool,
    pub target_node_ids: Vec<String>,
    pub quality: QualityModel,
    pub quality_label: String,
    pub custom_format_score: i32,
    pub matched_custom_formats: Vec<(String, i32)>,
    pub rejections: Vec<DownloadRejection>,
}

impl InteractiveSearchResultItem {
    pub fn override_allowed(&self) -> bool {
        use monarr_scoring::DownloadRejectionReason::*;
        self.title_matched
            && !self.rejections.is_empty()
            && self.rejections.iter().all(|r| {
                matches!(
                    r.reason,
                    QualityNotWanted
                        | LanguageNotWanted
                        | QualityCutoffMet
                        | CustomFormatCutoffMet
                        | CustomFormatScoreNotImproved
                        | MinCustomFormatUpgradeNotMet
                        | BetterQualityExists
                        | BetterRevisionExists
                        | UpgradesNotAllowed
                )
            })
    }

    pub(crate) fn explanation(&self) -> Option<&monarr_scoring::ScoreExplanation> {
        self.explanation.as_ref()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractiveSearchReport {
    pub item: CatalogItem,
    pub queries: Vec<SearchQuery>,
    pub total_results: usize,
    pub approved_count: usize,
    pub results: Vec<InteractiveSearchResultItem>,
    pub errors: BTreeMap<String, String>,
    pub duration_ms: u64,
    #[serde(default)]
    pub queried_indexers: Vec<String>,
    #[serde(default)]
    pub active_indexer_count: usize,
    #[serde(default)]
    pub youtube_candidates: Vec<YouTubeSearchCandidate>,
}

/// Keep the exact pre-import mappings. A concurrent rescan must never cause a
/// different file, edition or episode set to be retired.
pub(crate) struct CoveredFile {
    file: MediaFileEntry,
    details: MediaFileDetailsRow,
}

pub(crate) fn verified_file(file: &MediaFileEntry) -> bool {
    file.size_bytes > 0
        && std::fs::symlink_metadata(&file.path).is_ok_and(|m| m.is_file())
        && StorageEngine::inspect_file(&file.path).is_ok_and(|id| {
            (id.dev, id.ino, id.size_bytes) == (file.dev, file.ino, file.size_bytes)
        })
}

fn same_languages(old: &Value, incoming: &Value) -> bool {
    use monarr_scoring::Language;
    let parse = |v: &Value| serde_json::from_value::<HashSet<Language>>(v.clone()).ok();
    matches!((parse(old), parse(incoming)), (Some(a), Some(b))
        if !a.is_empty() && a == b && !a.iter().any(|l| matches!(l,
            Language::Any | Language::Unknown | Language::Original | Language::Multi)))
}

/// Older local imports combined quality rank and format points. Recompute from
/// the saved format names where possible. Synced *arr rows already carry CF.
pub(crate) fn local_format_points(
    details: &MediaFileDetailsRow,
    profile: &ArrQualityProfile,
    formats: &[CustomFormat],
) -> Option<i32> {
    if details.original_file_path.is_none()
        || details.media_file_id.starts_with("sonarr:")
        || details.media_file_id.starts_with("radarr:")
    {
        return None;
    }
    details
        .custom_formats_json
        .as_array()?
        .iter()
        .try_fold(0_i32, |total, name| {
            let name = name.as_str()?;
            let mut matches = formats.iter().filter(|f| f.name == name);
            let first = matches.next()?;
            matches
                .next()
                .is_none()
                .then(|| total.saturating_add(profile.score_for_custom_format(first, None)))
        })
}

pub(crate) fn snapshot_rank(
    snapshot: &monarr_scoring::ExistingMediaSnapshot,
    profile: &ArrQualityProfile,
) -> (i32, Revision, i32) {
    (
        profile.get_index(snapshot.quality.quality, false).index,
        snapshot.quality.revision,
        snapshot.custom_format_score,
    )
}

#[cfg(feature = "movies")]
pub(crate) fn is_allow_dual_version(item: &CatalogItem) -> bool {
    item.metadata_json
        .get("allow_dual_version")
        .and_then(Value::as_bool)
        == Some(true)
}

#[cfg(feature = "movies")]
fn movie_file_snapshot(
    file: &MediaFileEntry,
    details: &[MediaFileDetailsRow],
    profile: &ArrQualityProfile,
    formats: &[CustomFormat],
) -> monarr_scoring::ExistingMediaSnapshot {
    let det = details.iter().find(|d| d.media_file_id == file.id);
    let parsed = parse_movie_title(&file.path.to_string_lossy());
    monarr_scoring::ExistingMediaSnapshot {
        quality: det
            .and_then(|d| serde_json::from_value(d.quality_json.clone()).ok())
            .unwrap_or(parsed.quality),
        custom_format_score: det
            .and_then(|d| local_format_points(d, profile, formats))
            .unwrap_or(file.score),
        release_group: det
            .and_then(|d| d.release_group.clone())
            .or(parsed.release_group),
    }
}

#[cfg(feature = "movies")]
pub(crate) fn best_movie_snapshot_for_band(
    files: &[MediaFileEntry],
    details: &[MediaFileDetailsRow],
    profile: &ArrQualityProfile,
    formats: &[CustomFormat],
    uhd_only: Option<bool>,
) -> Option<monarr_scoring::ExistingMediaSnapshot> {
    files
        .iter()
        .map(|file| movie_file_snapshot(file, details, profile, formats))
        .filter(|snap| match uhd_only {
            None => true,
            Some(want_uhd) => (snap.quality.quality.resolution_px() >= 2160) == want_uhd,
        })
        .max_by_key(|snap| snapshot_rank(snap, profile))
}

#[cfg(feature = "movies")]
pub(crate) fn best_movie_snapshot(
    files: &[MediaFileEntry],
    details: &[MediaFileDetailsRow],
    profile: &ArrQualityProfile,
    formats: &[CustomFormat],
) -> Option<monarr_scoring::ExistingMediaSnapshot> {
    best_movie_snapshot_for_band(files, details, profile, formats, None)
}

#[cfg(feature = "movies")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_movie_candidates_band_aware(
    item: &CatalogItem,
    candidates: &[ReleaseCandidate],
    files: &[MediaFileEntry],
    file_details: &[MediaFileDetailsRow],
    profile: &ArrQualityProfile,
    custom_formats: &[CustomFormat],
    delay_profile: &DelayProfile,
    release_profiles: &[ReleaseProfile],
    item_tags: &[String],
    blocklisted_hashes: &HashSet<String>,
    blocklisted_titles: &HashSet<String>,
    existing_queue: Vec<monarr_scoring::ExistingMediaSnapshot>,
    availability_delay_days: i64,
    allow_hardcoded_subs: bool,
    whitelisted_hardcoded_subs: &[String],
    user_invoked_search: bool,
) -> Vec<RadarrCandidateDecision> {
    if !is_allow_dual_version(item) {
        let existing_disk = best_movie_snapshot(files, file_details, profile, custom_formats);
        return RadarrDomain::evaluate_radarr_candidates(
            item,
            candidates,
            profile,
            custom_formats,
            delay_profile,
            release_profiles,
            item_tags,
            blocklisted_hashes,
            blocklisted_titles,
            existing_disk,
            existing_queue,
            availability_delay_days,
            allow_hardcoded_subs,
            whitelisted_hardcoded_subs,
            user_invoked_search,
        );
    }

    let mut hd_cands = Vec::new();
    let mut uhd_cands = Vec::new();
    for cand in candidates {
        if parse_movie_title(&cand.title)
            .quality
            .quality
            .resolution_px()
            >= 2160
        {
            uhd_cands.push(cand.clone());
        } else {
            hd_cands.push(cand.clone());
        }
    }

    let mut combined = Vec::with_capacity(candidates.len());
    for (want_uhd, band_cands) in [(false, hd_cands), (true, uhd_cands)] {
        if band_cands.is_empty() {
            continue;
        }
        let band_disk = best_movie_snapshot_for_band(
            files,
            file_details,
            profile,
            custom_formats,
            Some(want_uhd),
        );
        let band_queue: Vec<_> = existing_queue
            .iter()
            .filter(|q| (q.quality.quality.resolution_px() >= 2160) == want_uhd)
            .cloned()
            .collect();
        combined.extend(RadarrDomain::evaluate_radarr_candidates(
            item,
            &band_cands,
            profile,
            custom_formats,
            delay_profile,
            release_profiles,
            item_tags,
            blocklisted_hashes,
            blocklisted_titles,
            band_disk,
            band_queue,
            availability_delay_days,
            allow_hardcoded_subs,
            whitelisted_hardcoded_subs,
            user_invoked_search,
        ));
    }

    fn to_cmp<'a>(
        entry: &'a RadarrCandidateDecision,
        now: DateTime<Utc>,
    ) -> monarr_scoring::ComparableDecision<'a> {
        monarr_scoring::ComparableDecision {
            decision: &entry.decision,
            protocol: &entry.candidate.protocol,
            is_full_season: false,
            episode_count: 1,
            first_episode_number: 1,
            is_anime: false,
            indexer_priority: 25,
            seeders: entry.candidate.seeders.unwrap_or(0),
            peers: entry.candidate.leechers.unwrap_or(0),
            age_hours: entry
                .candidate
                .published_at
                .map(|p| (now - p).num_hours().max(0) as f64)
                .unwrap_or(48.0),
            size_bytes: entry.candidate.size_bytes,
            prefer_indexer_flags: true,
        }
    }
    let now = Utc::now();
    combined.sort_by(|a, b| {
        monarr_scoring::compare_decisions_descending(
            &to_cmp(a, now),
            &to_cmp(b, now),
            profile,
            delay_profile,
            monarr_scoring::ProperDownloadTypes::PreferAndUpgrade,
            true,
        )
    });
    combined
}

#[cfg(feature = "movies")]
pub(crate) fn movie_band_cutoff_unmet(
    profile: &ArrQualityProfile,
    qm: &QualityModel,
    is_hd_band: bool,
) -> bool {
    if !profile.upgrade_allowed || !is_hd_band {
        return UpgradableSpecification::quality_cutoff_not_met(profile, qm, None);
    }
    let cutoff_idx = profile.get_cutoff_index().index;
    let max_allowed_hd_idx = profile
        .items
        .iter()
        .filter(|it| it.allowed)
        .flat_map(|it| {
            it.quality
                .into_iter()
                .chain(it.items.iter().copied())
                .filter(|q| q.resolution_px() < 2160)
                .map(|q| profile.get_index(q, false).index)
        })
        .max();
    let effective_cutoff = max_allowed_hd_idx.map_or(cutoff_idx, |hd| cutoff_idx.min(hd));
    profile.get_index(qm.quality, false).index < effective_cutoff
}

#[cfg(feature = "movies")]
pub(crate) fn select_unmet_cutoff_movie_rows(
    rows: Vec<WantedCutoffMovieRow>,
    profiles: &[QualityProfileRow],
    qdefs: &[QualityDefinitionRow],
) -> Vec<(WantedCutoffMovieRow, QualityModel)> {
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<WantedCutoffMovieRow>> = HashMap::new();
    for row in rows {
        let id = row.item.id.clone();
        grouped
            .entry(id.clone())
            .or_insert_with(|| {
                order.push(id);
                Vec::new()
            })
            .push(row);
    }

    let mut out = Vec::new();
    for id in order {
        let Some(group) = grouped.remove(&id) else {
            continue;
        };
        let Some(first) = group.first() else {
            continue;
        };
        let profile = if !profiles.is_empty() {
            MediaManager::resolve_arr_quality_profile_from_rows(
                MediaKind::Movie,
                &first.item.quality_profile,
                profiles,
                qdefs,
            )
        } else {
            first
                .profile_json
                .as_ref()
                .and_then(|pj| {
                    ArrQualityProfile::from_canonical_or_legacy_json(
                        pj,
                        &first.item.quality_profile,
                        &first.item.quality_profile,
                        MediaKind::Movie,
                    )
                    .ok()
                })
                .unwrap_or_else(|| {
                    ArrQualityProfile::preset(&first.item.quality_profile, MediaKind::Movie)
                })
        };
        let dual = is_allow_dual_version(&first.item);
        let parsed_rows: Vec<(WantedCutoffMovieRow, QualityModel)> = group
            .into_iter()
            .map(|r| {
                let parsed = parse_movie_title(&r.media_file.path.to_string_lossy());
                let qm = r
                    .details
                    .as_ref()
                    .and_then(|d| {
                        serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok()
                    })
                    .unwrap_or(parsed.quality);
                (r, qm)
            })
            .collect();

        let rank_key = |(r, qm): &(WantedCutoffMovieRow, QualityModel)| {
            (
                profile.get_index(qm.quality, false).index,
                qm.revision,
                r.media_file.score,
            )
        };

        if !dual {
            if let Some((row, qm)) = parsed_rows.into_iter().max_by_key(rank_key) {
                if UpgradableSpecification::quality_cutoff_not_met(&profile, &qm, None) {
                    out.push((row, qm));
                }
            }
            continue;
        }

        let mut best_hd: Option<(WantedCutoffMovieRow, QualityModel)> = None;
        let mut best_uhd: Option<(WantedCutoffMovieRow, QualityModel)> = None;
        for entry in parsed_rows {
            let slot = if entry.1.quality.resolution_px() >= 2160 {
                &mut best_uhd
            } else {
                &mut best_hd
            };
            if slot
                .as_ref()
                .is_none_or(|cur| rank_key(&entry) > rank_key(cur))
            {
                *slot = Some(entry);
            }
        }
        let unmet_hd = best_hd
            .as_ref()
            .filter(|(_, qm)| movie_band_cutoff_unmet(&profile, qm, true))
            .cloned();
        let unmet_uhd = best_uhd
            .as_ref()
            .filter(|(_, qm)| movie_band_cutoff_unmet(&profile, qm, false))
            .cloned();
        let missing_uhd = if best_uhd.is_none() {
            best_hd.filter(|(_, qm)| {
                UpgradableSpecification::quality_cutoff_not_met(&profile, qm, None)
            })
        } else {
            None
        };
        if let Some(chosen) = unmet_hd.or(unmet_uhd).or(missing_uhd) {
            out.push(chosen);
        }
    }
    out
}

#[cfg(feature = "movies")]
pub(crate) fn movie_files_have_unmet_cutoff(
    item: &CatalogItem,
    files: &[MediaFileEntry],
    details: &[MediaFileDetailsRow],
    profile: &ArrQualityProfile,
) -> bool {
    if files.is_empty() || !profile.upgrade_allowed {
        return false;
    }
    let rows: Vec<WantedCutoffMovieRow> = files
        .iter()
        .map(|f| WantedCutoffMovieRow {
            item: item.clone(),
            media_file: f.clone(),
            details: details.iter().find(|d| d.media_file_id == f.id).cloned(),
            profile_json: serde_json::to_value(profile).ok(),
        })
        .collect();
    !select_unmet_cutoff_movie_rows(rows, &[], &[]).is_empty()
}

fn is_eligible_catalog_coverage_occurrence(
    item: &CatalogItem,
    nodes: &[CatalogNode],
    node: &CatalogNode,
) -> bool {
    node.catalog_item_id == item.id
        && node.monitored
        && monarr_db::CatalogCoverage::occurrence(item.kind, node)
        && !node
            .parent_node_id
            .as_ref()
            .is_some_and(|pid| nodes.iter().any(|p| p.id == *pid && !p.monitored))
}

pub(crate) fn resolve_catalog_coverage_target_node_ids(
    item: &CatalogItem,
    nodes: &[CatalogNode],
    selected_node_id: Option<&str>,
) -> Result<Vec<String>> {
    if let Some(nid) = selected_node_id {
        if nid.trim().is_empty() {
            return Err(MonarrError::Policy(
                "selected catalog node_id cannot be empty".into(),
            ));
        }
        return monarr_db::CatalogCoverage::acquisition_targets(item, nodes, nid);
    }
    let mut eligible = nodes
        .iter()
        .filter(|n| is_eligible_catalog_coverage_occurrence(item, nodes, n))
        .map(|n| n.id.clone());
    match (eligible.next(), eligible.next()) {
        (Some(only_id), None) => {
            monarr_db::CatalogCoverage::acquisition_targets(item, nodes, &only_id)
        }
        (None, _) => Err(MonarrError::Policy(
            "no eligible monitored catalog occurrence available for search".into(),
        )),
        (Some(_), Some(_)) => Err(MonarrError::Policy(
            "ambiguous catalog occurrence selection; specify node_id".into(),
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CatalogCandidateDedupKey {
    InfoHash(String),
    ReleaseId {
        indexer_id: String,
        protocol: String,
        id: String,
    },
    AnonymousTitle {
        indexer_id: String,
        protocol: String,
        title: String,
    },
}

fn catalog_candidate_dedup_key(candidate: &ReleaseCandidate) -> CatalogCandidateDedupKey {
    if let Some(info_hash) = candidate
        .info_hash
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        return CatalogCandidateDedupKey::InfoHash(info_hash.to_ascii_lowercase());
    }

    let indexer_id = candidate.indexer_id.trim().to_string();
    let protocol = candidate.protocol.trim().to_ascii_lowercase();
    let release_id = candidate.id.trim();
    if !release_id.is_empty() {
        return CatalogCandidateDedupKey::ReleaseId {
            indexer_id,
            protocol,
            id: release_id.to_string(),
        };
    }

    CatalogCandidateDedupKey::AnonymousTitle {
        indexer_id,
        protocol,
        title: candidate.title.clone(),
    }
}

impl MediaManager {
    pub fn resolve_arr_quality_profile_from_rows(
        kind: MediaKind,
        profile_name: &str,
        profiles: &[QualityProfileRow],
        def_rows: &[QualityDefinitionRow],
    ) -> ArrQualityProfile {
        let target = profile_name.trim().to_ascii_lowercase();
        let mut qp = if let Some(row) = profiles
            .iter()
            .find(|p| p.name.to_ascii_lowercase() == target || p.id.to_ascii_lowercase() == target)
        {
            ArrQualityProfile::from_canonical_or_legacy_json(
                &row.profile_json,
                &row.id,
                &row.name,
                kind,
            )
            .unwrap_or_else(|_| ArrQualityProfile::preset(profile_name, kind))
        } else {
            ArrQualityProfile::preset(profile_name, kind)
        };
        if !def_rows.is_empty() {
            let defs: Vec<QualityDefinition> = def_rows
                .iter()
                .cloned()
                .map(|r| quality_def_row_to_scoring(r, kind))
                .collect();
            qp.apply_quality_definitions(&defs);
        }
        qp
    }

    pub async fn resolve_arr_quality_profile(
        &self,
        kind: MediaKind,
        profile_name: &str,
    ) -> ArrQualityProfile {
        let mut qp = match resolve_quality_profile_identifier(&self.db, kind, profile_name).await {
            Ok(Some(row)) => row.profile,
            _ => ArrQualityProfile::preset(profile_name, kind),
        };
        let def_rows = self
            .db
            .list_quality_definitions(kind)
            .await
            .unwrap_or_default();
        if !def_rows.is_empty() {
            let defs: Vec<QualityDefinition> = def_rows
                .into_iter()
                .map(|r| quality_def_row_to_scoring(r, kind))
                .collect();
            qp.apply_quality_definitions(&defs);
        }
        qp
    }

    pub async fn load_custom_formats_for(&self, kind: MediaKind) -> Vec<CustomFormat> {
        if let Ok(rows) = list_canonical_custom_formats(&self.db, Some(kind)).await {
            return rows.into_iter().map(|r| r.to_custom_format()).collect();
        }
        self.db
            .list_custom_formats(Some(kind))
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|row| {
                let raw = json!({
                    "id": row.id,
                    "name": row.name,
                    "include_when_renaming": row.include_when_renaming,
                    "specifications": row.specs_json,
                });
                CustomFormat::from_canonical_or_arr_json(&raw, kind)
                    .ok()
                    .map(|c| c.format)
            })
            .collect()
    }

    pub async fn load_delay_profiles_for(&self, kind: MediaKind) -> Vec<DelayProfile> {
        self.db
            .with_conn(move |conn| monarr_scoring::load_delay_profiles_conn(conn, kind, false))
            .await
            .unwrap_or_default()
    }

    pub async fn load_release_profiles_for(&self, kind: MediaKind) -> Vec<ReleaseProfile> {
        self.db
            .with_conn(move |conn| monarr_scoring::load_release_profiles_conn(conn, kind, false))
            .await
            .unwrap_or_default()
    }

    pub async fn load_sonarr_naming(&self) -> SonarrNamingConfig {
        if let Ok(Some(v)) = self.db.get_naming_config(MediaKind::Tv).await {
            if let Ok(cfg) = serde_json::from_value::<SonarrNamingConfig>(v) {
                return cfg;
            }
        }
        SonarrNamingConfig::default()
    }

    pub async fn load_radarr_naming(&self) -> RadarrNamingConfig {
        if let Ok(Some(v)) = self.db.get_naming_config(MediaKind::Movie).await {
            if let Ok(cfg) = serde_json::from_value::<RadarrNamingConfig>(v) {
                return cfg;
            }
        }
        RadarrNamingConfig::default()
    }

    /// Re-read on dispatch. A queued click is never evidence that a title has aired.
    pub async fn ensure_search_released(
        &self,
        id: &str,
        node: Option<&str>,
        season: Option<i32>,
    ) -> Result<()> {
        let item = self.db.get_catalog_item(id).await?.ok_or_else(|| {
            MonarrError::NotFound("This title is no longer in the library".into())
        })?;
        let nodes = self.db.list_catalog_nodes(id).await?;
        Self::check_search_date(&item, &nodes, node, season, Utc::now())
    }

    fn check_search_date(
        item: &CatalogItem,
        nodes: &[CatalogNode],
        id: Option<&str>,
        season: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let waiting = |date: Option<DateTime<Utc>>| {
            MonarrError::Policy(match date {
                Some(d) if d > now => format!(
                    "Search is available after {}. No providers contacted.",
                    d.to_rfc3339()
                ),
                Some(_) => {
                    "Waiting for the configured release delay. No providers contacted.".into()
                }
                None => "Waiting for a confirmed release date. No providers contacted.".into(),
            })
        };
        match item.kind {
            #[cfg(feature = "movies")]
            MediaKind::Movie if item.status != "available" => {
                let meta = RadarrMovieMeta::from_catalog_item(item);
                if !RadarrDomain::can_search_missing_item(item, &meta, now) {
                    return Err(waiting(RadarrDomain::effective_release_date(&meta)));
                }
            }
            MediaKind::Tv => {
                let target = id
                    .map(|key| {
                        nodes.iter().find(|n| n.id == key).ok_or_else(|| {
                            MonarrError::NotFound("Episode or season no longer exists".into())
                        })
                    })
                    .transpose()?;
                if let Some(t) = target {
                    if season.is_some() && season != t.index_number {
                        return Err(MonarrError::Policy("Selected season changed".into()));
                    }
                    if !matches!(
                        t.node_kind,
                        CatalogNodeKind::Season | CatalogNodeKind::Special
                    ) {
                        if t.status == NodeStatus::Available
                            || t.air_or_release_at.is_some_and(|at| at <= now)
                        {
                            return Ok(());
                        }
                        return Err(waiting(t.air_or_release_at));
                    }
                }
                let group = target.and_then(|n| n.index_number).or(season);
                let mut first = None;
                for n in nodes.iter().filter(|n| {
                    n.node_kind == CatalogNodeKind::Episode
                        && (group.is_none() || n.index_number == group)
                }) {
                    if n.status == NodeStatus::Available
                        || n.air_or_release_at.is_some_and(|at| at <= now)
                    {
                        return Ok(());
                    }
                    if let Some(d) = n.air_or_release_at {
                        first = Some(first.map_or(d, |f: DateTime<Utc>| f.min(d)));
                    }
                }
                return Err(waiting(first));
            }
            _ => {}
        }
        Ok(())
    }

    /// One deliberate alternate lookup. A film listing cannot establish TV episode identity.
    pub async fn search_special_listing(
        &self,
        item: &CatalogItem,
        node: &CatalogNode,
        query: String,
    ) -> Result<Value> {
        if item.kind != MediaKind::Tv
            || node.catalog_item_id != item.id
            || node.node_kind != CatalogNodeKind::Episode
            || node.index_number != Some(0)
            || node.title.trim().is_empty()
        {
            return Err(MonarrError::Policy("Select a named special first.".into()));
        }
        Self::check_search_date(
            item,
            std::slice::from_ref(node),
            Some(&node.id),
            Some(0),
            Utc::now(),
        )?;
        let year = node.air_or_release_at.map(|d| d.format("%Y").to_string());
        let runtime = node
            .domain_meta
            .get("runtime")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0);
        let lookup = SearchQuery {
            text: Some(query.clone()),
            kind: Some(MediaKind::Movie),
            year: year.as_deref().and_then(|y| y.parse().ok()),
            ..Default::default()
        };
        let report = self
            .indexers
            .search_with_intent(&lookup, IndexerSearchIntent::Interactive)
            .await;
        let mut seen = HashSet::new();
        let possible: Vec<_> = report
            .results
            .into_iter()
            .filter(|c| seen.insert(catalog_candidate_dedup_key(c)))
            .take(30)
            .map(|c| json!({"title":c.title,"indexer":c.indexer_id,"size_bytes":c.size_bytes}))
            .collect();
        Ok(
            json!({"source":"special_title","query":query,"year":year,"runtime":runtime,"possible":possible,"queries":[lookup],
            "queried_indexers":report.queried_indexers,"errors":report.errors,"results":[]}),
        )
    }

    /// Deep Sonarr v4 / Radarr v5 interactive search using full Decision Engine & DownloadDecisionComparer.
    pub async fn interactive_search(
        &self,
        item_id: &str,
        req: InteractiveSearchRequest,
    ) -> Result<InteractiveSearchReport> {
        self.interactive_search_inner(item_id, req, None, IndexerSearchIntent::Interactive)
            .await
    }

    /// Backlog-only indexer search using `IndexerSearchIntent::BacklogHunt` and
    /// automation delay / temporary rejection semantics (never user-invoked).
    pub(crate) async fn backlog_search(
        &self,
        item_id: &str,
        mut req: InteractiveSearchRequest,
    ) -> Result<InteractiveSearchReport> {
        req.user_invoked = Some(false);
        self.interactive_search_inner(item_id, req, None, IndexerSearchIntent::BacklogHunt)
            .await
    }

    /// Re-run the same domain rules against current library and queue state,
    /// without issuing another external search or trusting a client verdict.
    pub async fn review_manual_grab(
        &self,
        item_id: &str,
        candidate: &ReleaseCandidate,
        profile: Option<String>,
        requested_nodes: Vec<String>,
        force: bool,
    ) -> Result<(Vec<String>, monarr_scoring::ScoreExplanation)> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        #[cfg(feature = "tv")]
        if item.kind == MediaKind::Tv && !requested_nodes.is_empty() {
            let nodes = self.db.list_catalog_nodes(item_id).await?;
            let targets_event = requested_nodes.iter().any(|nid| {
                nodes
                    .iter()
                    .any(|n| n.id == *nid && n.node_kind == CatalogNodeKind::Event)
            });
            if targets_event {
                if force {
                    return Err(MonarrError::Policy(
                        "force override is not allowed for sports event replay".into(),
                    ));
                }
                return self
                    .review_event_manual_grab(&item, &nodes, candidate, profile, &requested_nodes)
                    .await;
            }
        }
        let is_catalog_coverage = monarr_db::CatalogCoverage::supports(item.kind);
        let node_id = if is_catalog_coverage && !requested_nodes.is_empty() {
            let nodes = self.db.list_catalog_nodes(item_id).await?;
            Some(monarr_db::CatalogCoverage::acquisition_selector(
                &item,
                &nodes,
                &requested_nodes,
            )?)
        } else {
            None
        };
        let req = InteractiveSearchRequest {
            node_id,
            profile,
            ..Default::default()
        };
        let mut report = self
            .interactive_search_inner(
                item_id,
                req,
                Some(candidate),
                IndexerSearchIntent::Interactive,
            )
            .await?;
        let row = report
            .results
            .pop()
            .ok_or_else(|| MonarrError::Policy("release could not be evaluated".into()))?;
        let may_override = !is_catalog_coverage && force && row.override_allowed();
        if !row.title_matched || !(row.approved || may_override) {
            let reasons = row
                .rejections
                .iter()
                .map(|r| r.message.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(MonarrError::Policy(format!("release rejected: {reasons}")));
        }
        if report.item.kind == MediaKind::Tv && row.target_node_ids.is_empty() {
            return Err(MonarrError::Policy(
                "release does not resolve to a catalog episode".into(),
            ));
        }
        if is_catalog_coverage && row.target_node_ids.is_empty() {
            return Err(MonarrError::Policy(
                "catalog manual review requires at least one target node".into(),
            ));
        }
        let targets_mismatch = if is_catalog_coverage {
            requested_nodes != row.target_node_ids
        } else {
            requested_nodes.len() != row.target_node_ids.len()
                || requested_nodes.iter().collect::<HashSet<_>>()
                    != row.target_node_ids.iter().collect::<HashSet<_>>()
        };
        if !requested_nodes.is_empty() && targets_mismatch {
            return Err(MonarrError::Policy(
                "release does not match the requested catalog nodes".into(),
            ));
        }
        let explanation = row
            .explanation
            .ok_or_else(|| MonarrError::Internal("missing release evaluation".into()))?;
        Ok((row.target_node_ids, explanation))
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    async fn collect_interactive_search_candidates(
        &self,
        queries: &[SearchQuery],
        supplied: Option<&ReleaseCandidate>,
        intent: IndexerSearchIntent,
    ) -> (Vec<ReleaseCandidate>, BTreeMap<String, String>, Vec<String>) {
        let mut all_candidates: Vec<_> = supplied.into_iter().cloned().collect();
        let mut seen_keys = HashSet::new();
        let mut errors = BTreeMap::new();
        let mut queried_indexers = Vec::new();
        let mut seen_indexers = HashSet::new();
        let id_auth_ids = if supplied.is_none() && queries.len() > 1 {
            self.indexers.id_authoritative_indexer_ids().await
        } else {
            HashSet::new()
        };
        let mut skip_on_fallback = HashSet::new();
        for q in queries.iter().filter(|_| supplied.is_none()) {
            let is_text_fallback = q.tvdb_id.is_none()
                && q.imdb_id.is_none()
                && q.tmdb_id.is_none()
                && q.text.is_some();
            if !all_candidates.is_empty() && is_text_fallback {
                break;
            }
            let report = if is_text_fallback && !skip_on_fallback.is_empty() {
                self.indexers
                    .search_with_intent_excluding(q, intent, &skip_on_fallback)
                    .await
            } else {
                self.indexers.search_with_intent(q, intent).await
            };
            if !is_text_fallback {
                for (idx_id, msg) in &report.errors {
                    if catalog_review::is_transient_indexer_deferral_msg(msg) {
                        skip_on_fallback.insert(idx_id.clone());
                    }
                }
                for idx_id in &report.queried_indexers {
                    if id_auth_ids.contains(idx_id) {
                        skip_on_fallback.insert(idx_id.clone());
                    }
                }
            }
            errors.extend(report.errors);
            for idx_id in report.queried_indexers {
                if seen_indexers.insert(idx_id.clone()) {
                    queried_indexers.push(idx_id);
                }
            }
            for c in report.results {
                if seen_keys.insert(catalog_candidate_dedup_key(&c)) {
                    all_candidates.push(c);
                }
            }
        }
        (all_candidates, errors, queried_indexers)
    }

    pub(crate) async fn interactive_search_inner(
        &self,
        item_id: &str,
        req: InteractiveSearchRequest,
        supplied: Option<&ReleaseCandidate>,
        #[cfg_attr(not(any(feature = "tv", feature = "movies")), allow(unused_variables))]
        intent: IndexerSearchIntent,
    ) -> Result<InteractiveSearchReport> {
        self.search_with_incumbent(item_id, req, supplied, intent, None)
            .await
    }

    // Only a proven Cleanuperr source may be omitted from queue scoring.
    // Its release stays excluded, as do all blocklisted releases.
    pub(crate) async fn search_with_incumbent(
        &self,
        item_id: &str,
        req: InteractiveSearchRequest,
        supplied: Option<&ReleaseCandidate>,
        #[cfg_attr(not(any(feature = "tv", feature = "movies")), allow(unused_variables))]
        intent: IndexerSearchIntent,
        incumbent: Option<&str>,
    ) -> Result<InteractiveSearchReport> {
        let started = Instant::now();
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;

        #[cfg(any(feature = "tv", feature = "movies"))]
        let ids = self.db.list_external_ids(item_id).await?;
        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let nodes = self.db.list_catalog_nodes(item_id).await?;
        if supplied.is_none() {
            Self::check_search_date(
                &item,
                &nodes,
                req.node_id.as_deref(),
                req.season,
                Utc::now(),
            )?;
        }
        #[cfg(any(feature = "tv", feature = "movies"))]
        let item_tags = self.db.list_item_tags(item_id).await.unwrap_or_default();
        #[cfg(any(feature = "tv", feature = "movies"))]
        let profile_name = req.profile.as_deref().unwrap_or(&item.quality_profile);
        #[cfg(any(feature = "tv", feature = "movies"))]
        let profile = if intent == IndexerSearchIntent::Interactive {
            self.resolve_arr_quality_profile(item.kind, profile_name)
                .await
        } else {
            self.search_quality_profile(item.kind, profile_name).await?
        };
        #[cfg(any(feature = "tv", feature = "movies"))]
        let custom_formats = self.load_custom_formats_for(item.kind).await;
        #[cfg(any(feature = "tv", feature = "movies"))]
        let delay_profiles = self.load_delay_profiles_for(item.kind).await;
        #[cfg(any(feature = "tv", feature = "movies"))]
        let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();
        #[cfg(any(feature = "tv", feature = "movies"))]
        let release_profiles = self.load_release_profiles_for(item.kind).await;
        #[cfg(any(feature = "tv", feature = "movies"))]
        let user_invoked = match intent {
            IndexerSearchIntent::BacklogHunt | IndexerSearchIntent::CrossSeed => false,
            _ => req.user_invoked.unwrap_or(true),
        };

        let blocklist_rows = self.db.list_blocklist_entries(None).await?;
        let mut bindings = self.db.list_transfer_bindings_for_item(item_id).await?;
        let mut bl_hashes = HashSet::new();
        let mut bl_titles = HashSet::new();
        for b in &blocklist_rows {
            if let Some(ref ih) = b.info_hash {
                bl_hashes.insert(ih.to_ascii_lowercase());
            }
            bl_titles.insert(b.source_title.clone());
        }
        for tb in &bindings {
            if tb.blocklisted || incumbent == Some(tb.id.as_str()) {
                bl_hashes.insert(tb.info_hash.to_ascii_lowercase());
                bl_titles.insert(tb.release_title.clone());
            }
        }

        if let Some(id) = incumbent {
            bindings.retain(|b| b.id != id);
        }
        #[cfg(any(feature = "tv", feature = "movies"))]
        let files = self.db.list_media_files(Some(item_id.to_string())).await?;
        #[cfg(any(feature = "tv", feature = "movies"))]
        let file_details = self.db.list_media_file_details_for_item(item_id).await?;
        let active_indexer_count = self
            .indexers
            .list_status()
            .await
            .into_iter()
            .filter(|i| i.enabled)
            .count();
        #[cfg(any(feature = "tv", feature = "movies"))]
        let custom_query = req
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        match item.kind {
            #[cfg(feature = "tv")]
            MediaKind::Tv => {
                if let Some(node) = req
                    .node_id
                    .as_deref()
                    .and_then(|nid| nodes.iter().find(|n| n.id == nid))
                    .filter(|n| n.node_kind == CatalogNodeKind::Event)
                {
                    if req.season.is_some() {
                        return Err(MonarrError::Policy(
                            "cannot specify season when targeting a sports event node".into(),
                        ));
                    }
                    return self
                        .interactive_search_event(
                            item,
                            &nodes,
                            node,
                            req,
                            supplied,
                            active_indexer_count,
                            started,
                            intent,
                        )
                        .await;
                }

                let target_node = if let Some(ref nid) = req.node_id {
                    nodes.iter().find(|n| &n.id == nid)
                } else if let Some(s) = req.season {
                    nodes.iter().find(|n| {
                        matches!(
                            n.node_kind,
                            CatalogNodeKind::Season | CatalogNodeKind::Special
                        ) && n.index_number == Some(s)
                    })
                } else {
                    None
                };

                let tvdb_opt = ids
                    .iter()
                    .find(|e| e.scheme == ExternalIdScheme::Tvdb)
                    .and_then(|e| e.value.parse::<u64>().ok());
                let scene_mappings = self
                    .db
                    .list_scene_mappings(tvdb_opt)
                    .await
                    .unwrap_or_default();

                if (req.node_id.is_some() || req.season.is_some()) && target_node.is_none() {
                    return Err(MonarrError::NotFound(
                        "The selected season or episode no longer exists".into(),
                    ));
                }
                let mut queries = SonarrDomain::build_sonarr_search_queries(
                    &item,
                    target_node,
                    &ids,
                    &scene_mappings,
                );
                if let Some(cq) = custom_query.as_deref().filter(|q| {
                    !q.eq_ignore_ascii_case(&item.title)
                        && !target_node.is_some_and(|n| n.title.eq_ignore_ascii_case(q))
                }) {
                    // An explicit refinement replaces the broad search. Do not silently
                    // spend a second lookup or treat an episode label as another show.
                    let text = if cq.to_lowercase().starts_with(&item.title.to_lowercase()) {
                        cq.to_owned()
                    } else {
                        format!("{} {cq}", item.title)
                    };
                    queries = vec![SearchQuery {
                        text: Some(text),
                        kind: Some(MediaKind::Tv),
                        ..Default::default()
                    }];
                }
                let (all_candidates, errors, queried_indexers) = self
                    .collect_interactive_search_candidates(&queries, supplied, intent)
                    .await;

                let (existing_by_node, queue_by_node) = Self::build_tv_item_snapshots(
                    &item.id,
                    &files,
                    &file_details,
                    &bindings,
                    &profile,
                    &custom_formats,
                );

                let decisions = SonarrDomain::evaluate_sonarr_candidates(
                    &item,
                    &nodes,
                    target_node,
                    &all_candidates,
                    &profile,
                    &custom_formats,
                    &delay_profile,
                    &release_profiles,
                    &scene_mappings,
                    &item_tags,
                    &bl_hashes,
                    &bl_titles,
                    &existing_by_node,
                    &queue_by_node,
                    user_invoked,
                );
                let approved_count = decisions.iter().filter(|d| d.decision.approved).count();
                let results: Vec<InteractiveSearchResultItem> = decisions
                    .into_iter()
                    .map(|d| {
                        let qlabel = d.decision.quality.quality.title().to_string();
                        InteractiveSearchResultItem {
                            explanation: supplied.map(|c| {
                                crate::tv_automation::score_explanation_from_sonarr_decision(
                                    &c.title,
                                    &d.decision,
                                    &profile,
                                )
                            }),
                            policy_revision: d.decision.policy_revision,
                            candidate: d.candidate,
                            approved: d.decision.approved,
                            temporarily_rejected: d.decision.temporarily_rejected,
                            title_matched: d.title_matched,
                            target_node_ids: d.target_node_ids,
                            quality: d.decision.quality,
                            quality_label: qlabel,
                            custom_format_score: d.decision.custom_format_score,
                            matched_custom_formats: d.decision.matched_custom_formats,
                            rejections: d.decision.rejections,
                        }
                    })
                    .collect();

                Ok(InteractiveSearchReport {
                    item,
                    queries,
                    total_results: results.len(),
                    approved_count,
                    results,
                    errors,
                    duration_ms: started.elapsed().as_millis() as u64,
                    queried_indexers,
                    active_indexer_count,
                    youtube_candidates: Vec::new(),
                })
            }
            #[cfg(feature = "movies")]
            MediaKind::Movie => {
                let meta = RadarrMovieMeta::from_catalog_item(&item);
                let mut queries = RadarrDomain::build_radarr_search_queries(&item, &ids, &meta);
                if let Some(cq) = custom_query.filter(|q| !q.eq_ignore_ascii_case(&item.title)) {
                    queries.insert(
                        0,
                        SearchQuery {
                            text: Some(cq.clone()),
                            kind: Some(MediaKind::Movie),
                            ..Default::default()
                        },
                    );
                }
                let (all_candidates, errors, queried_indexers) = self
                    .collect_interactive_search_candidates(&queries, supplied, intent)
                    .await;

                let existing_queue: Vec<_> = bindings
                    .iter()
                    .filter(|tb| {
                        matches!(
                            tb.state,
                            monarr_core::TransferBindingState::Snatched
                                | monarr_core::TransferBindingState::Downloading
                                | monarr_core::TransferBindingState::PendingUnpack
                                | monarr_core::TransferBindingState::ReadyToImport
                        ) && !tb.blocklisted
                    })
                    .map(|tb| {
                        let p = parse_movie_title(&tb.release_title);
                        monarr_scoring::ExistingMediaSnapshot {
                            quality: p.quality,
                            custom_format_score: tb.grab_cf_score,
                            release_group: p.release_group,
                        }
                    })
                    .collect();

                let policy = RadarrDomain::movie_decision_policy(&meta);
                let decisions = evaluate_movie_candidates_band_aware(
                    &item,
                    &all_candidates,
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
                    user_invoked,
                );
                let approved_count = decisions.iter().filter(|d| d.decision.approved).count();
                let results: Vec<InteractiveSearchResultItem> = decisions
                    .into_iter()
                    .map(|d| {
                        let qlabel = d.decision.quality.quality.title().to_string();
                        InteractiveSearchResultItem {
                            explanation: supplied.map(|c| {
                                crate::domain_automation::score_explanation_from_radarr_decision(
                                    &c.title,
                                    &d.decision,
                                    &profile,
                                )
                            }),
                            policy_revision: d.decision.policy_revision,
                            candidate: d.candidate,
                            approved: d.decision.approved,
                            temporarily_rejected: d.decision.temporarily_rejected,
                            title_matched: d.title_matched,
                            target_node_ids: Vec::new(),
                            quality: d.decision.quality,
                            quality_label: qlabel,
                            custom_format_score: d.decision.custom_format_score,
                            matched_custom_formats: d.decision.matched_custom_formats,
                            rejections: d.decision.rejections,
                        }
                    })
                    .collect();

                Ok(InteractiveSearchReport {
                    item,
                    queries,
                    total_results: results.len(),
                    approved_count,
                    results,
                    errors,
                    duration_ms: started.elapsed().as_millis() as u64,
                    queried_indexers,
                    active_indexer_count,
                    youtube_candidates: Vec::new(),
                })
            }
            _ if monarr_db::CatalogCoverage::supports(item.kind) => {
                self.interactive_search_catalog_coverage_with_intent(
                    item,
                    &nodes,
                    req,
                    supplied,
                    active_indexer_count,
                    started,
                    intent,
                )
                .await
            }
            _ => {
                #[cfg(not(feature = "movies"))]
                if item.kind == MediaKind::Movie {
                    return Err(MonarrError::ModuleUnavailable("media-movies".into()));
                }
                #[cfg(not(feature = "tv"))]
                if item.kind == MediaKind::Tv {
                    return Err(MonarrError::ModuleUnavailable("media-tv".into()));
                }
                if supplied.is_some() {
                    return Err(MonarrError::Policy(
                        "manual review requires a TV or movie domain".into(),
                    ));
                }
                // Non-Sonarr/Radarr domain fallback via ranked search.
                let ranked = self
                    .search_and_rank_with_profile_and_intent(
                        item_id,
                        req.profile.as_deref(),
                        intent,
                    )
                    .await?;
                let results: Vec<InteractiveSearchResultItem> = ranked
                    .into_iter()
                    .map(|r| InteractiveSearchResultItem {
                        explanation: None,
                        policy_revision: r.evaluation.policy_revision,
                        candidate: r.candidate,
                        approved: r.evaluation.accepted,
                        temporarily_rejected: false,
                        title_matched: true,
                        target_node_ids: Vec::new(),
                        quality: r.evaluation.parsed.quality.unwrap_or_default(),
                        quality_label: r.evaluation.parsed.quality_label,
                        custom_format_score: r.evaluation.custom_format_score,
                        matched_custom_formats: r
                            .evaluation
                            .hits
                            .into_iter()
                            .map(|h| (h.name, h.score))
                            .collect(),
                        rejections: r
                            .evaluation
                            .reject_reasons
                            .into_iter()
                            .map(|m| {
                                DownloadRejection::permanent(
                                    monarr_scoring::DownloadRejectionReason::CustomFormatMinimumScore,
                                    m,
                                )
                            })
                            .collect(),
                    })
                    .collect();
                let approved_count = results.iter().filter(|r| r.approved).count();
                Ok(InteractiveSearchReport {
                    item,
                    queries: Vec::new(),
                    total_results: results.len(),
                    approved_count,
                    results,
                    errors: BTreeMap::new(),
                    duration_ms: started.elapsed().as_millis() as u64,
                    queried_indexers: Vec::new(),
                    active_indexer_count,
                    youtube_candidates: Vec::new(),
                })
            }
        }
    }

    #[cfg(feature = "tv")]
    pub async fn series_detail(&self, item_id: &str) -> Result<Value> {
        let item = self
            .db
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("series '{item_id}' not found")))?;
        if item.kind != MediaKind::Tv {
            return Err(MonarrError::Config(format!(
                "catalog item '{item_id}' is {}, not tv",
                item.kind.as_str()
            )));
        }
        let meta = SonarrSeriesMeta::from_catalog_item(&item);
        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let mut nodes = self.db.list_catalog_nodes(item_id).await?;
        let files = self.db.list_media_files(Some(item_id.to_string())).await?;
        let details = self.db.list_media_file_details_for_item(item_id).await?;
        let external_ids = self.db.list_external_ids(item_id).await?;
        let tags = self.db.list_item_tags(item_id).await.unwrap_or_default();
        let dated = self.dated_tv_aliases(&nodes).await?;
        let mut has_alias = false;
        for node in &mut nodes {
            if node.domain_meta[crate::dated_tv::KEY].as_str().is_none() {
                continue;
            }
            has_alias = true;
            if !dated.contains_key(&node.id)
                && node.status == NodeStatus::Available
                && node.domain_meta["episode_file_id"].is_null()
                && !details.iter().any(|d| d.node_ids.contains(&node.id))
            {
                // Match the calendar's treatment of an unavailable dated file
                // during the interval before the next reconciliation.
                node.status = NodeStatus::Missing;
                node.cutoff_met = false;
            }
        }
        let mut stats = SonarrDomain::compute_series_stats(&nodes, &files);
        if has_alias {
            stats.episode_file_count = stats.seasons.iter().map(|s| s.available_count).sum();
        }

        let mut season_rows = Vec::new();
        for s_node in nodes.iter().filter(|n| {
            matches!(
                n.node_kind,
                CatalogNodeKind::Season | CatalogNodeKind::Special
            )
        }) {
            let s_num = s_node.index_number.unwrap_or(0);
            let eps: Vec<Value> = nodes
                .iter()
                .filter(|n| {
                    n.node_kind == CatalogNodeKind::Episode && n.index_number == Some(s_num)
                })
                .map(|ep| {
                    let f_det = details.iter().find(|d| d.node_ids.contains(&ep.id));
                    let f_row = f_det
                        .and_then(|d| files.iter().find(|f| f.id == d.media_file_id))
                        .or_else(|| dated.get(&ep.id));
                    json!({
                        "node": ep,
                        "file": f_row,
                        "details": f_det,
                    })
                })
                .collect();
            let s_stats = stats.seasons.iter().find(|s| s.season_number == s_num);
            season_rows.push(json!({
                "season_number": s_num,
                "node": s_node,
                "stats": s_stats,
                "episodes": eps,
            }));
        }

        // Fallback if seasons exist only implicitly via episode nodes
        if season_rows.is_empty() && !nodes.is_empty() {
            let mut by_s: BTreeMap<i32, Vec<&CatalogNode>> = BTreeMap::new();
            for n in &nodes {
                by_s.entry(n.index_number.unwrap_or(1)).or_default().push(n);
            }
            for (s_num, eps) in by_s {
                let s_stats = stats.seasons.iter().find(|s| s.season_number == s_num);
                let ep_vals: Vec<Value> = eps
                    .into_iter()
                    .map(|ep| {
                        let f_det = details.iter().find(|d| d.node_ids.contains(&ep.id));
                        let f_row = f_det
                            .and_then(|d| files.iter().find(|f| f.id == d.media_file_id))
                            .or_else(|| dated.get(&ep.id));
                        json!({ "node": ep, "file": f_row, "details": f_det })
                    })
                    .collect();
                season_rows.push(json!({
                    "season_number": s_num,
                    "node": serde_json::Value::Null,
                    "stats": s_stats,
                    "episodes": ep_vals,
                }));
            }
        }

        Ok(json!({
            "item": item,
            "series_meta": meta,
            "stats": stats,
            "external_ids": external_ids,
            "tags": tags,
            "seasons": season_rows,
            "file_count": files.len(),
        }))
    }

    #[cfg(feature = "tv")]
    pub async fn apply_series_monitoring(&self, item_id: &str, monitor_str: &str) -> Result<Value> {
        let item = self
            .db
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("series '{item_id}' not found")))?;
        let meta = SonarrSeriesMeta::from_catalog_item(&item);
        let monitor = monarr_arr::domains::sonarr::MonitorType::parse(monitor_str);
        let mut nodes = self.db.list_catalog_nodes(item_id).await?;
        let now = Utc::now();
        SonarrDomain::apply_monitor_type(&mut nodes, monitor, meta.series_status, now);
        self.db.upsert_catalog_nodes_batch(&nodes).await?;
        let updated = nodes.len();
        let monitored_episodes = nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode && n.monitored)
            .count();
        Ok(json!({
            "item_id": item_id,
            "monitor": monitor,
            "nodes_updated": updated,
            "monitored_episodes": monitored_episodes,
        }))
    }

    pub async fn set_node_monitored(
        &self,
        item_id: &str,
        node_id: &str,
        monitored: bool,
    ) -> Result<CatalogNode> {
        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let nodes = self.db.list_catalog_nodes(item_id).await?;
        let mut target = nodes
            .into_iter()
            .find(|n| n.id == node_id)
            .ok_or_else(|| MonarrError::NotFound(format!("catalog node '{node_id}' not found")))?;
        target.monitored = monitored;
        if !monitored && target.status == NodeStatus::Wanted {
            target.status = NodeStatus::Unmonitored;
        } else if monitored && target.status == NodeStatus::Unmonitored {
            target.status = NodeStatus::Wanted;
        }
        target.updated_at = Utc::now();
        self.db.upsert_catalog_node(&target).await?;
        Ok(target)
    }

    #[cfg(feature = "movies")]
    pub async fn movie_detail(&self, item_id: &str) -> Result<Value> {
        let item = self
            .db
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("movie '{item_id}' not found")))?;
        if item.kind != MediaKind::Movie {
            return Err(MonarrError::Config(format!(
                "catalog item '{item_id}' is {}, not movie",
                item.kind.as_str()
            )));
        }
        let meta = RadarrMovieMeta::from_catalog_item(&item);
        let now = Utc::now();
        let available_now = RadarrDomain::is_movie_available_with_policy(&meta, now);
        let effective_release = RadarrDomain::effective_release_date(&meta);
        let files = self.db.list_media_files(Some(item_id.to_string())).await?;
        let details = self.db.list_media_file_details_for_item(item_id).await?;
        let external_ids = self.db.list_external_ids(item_id).await?;
        let tags = self.db.list_item_tags(item_id).await.unwrap_or_default();

        Ok(json!({
            "item": item,
            "movie_meta": meta,
            "available_now": available_now,
            "effective_release_date": effective_release,
            "external_ids": external_ids,
            "tags": tags,
            "files": files,
            "file_details": details,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn movie_update(
        &self,
        item_id: &str,
        monitored: Option<bool>,
        quality_profile_id: Option<i64>,
    ) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "movie_update")?;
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
        let mut changed = false;
        if let Some(mon) = monitored {
            if item.monitored != mon {
                item.monitored = mon;
                if !mon && item.status == "wanted" {
                    item.status = "unmonitored".to_string();
                } else if mon && item.status == "unmonitored" {
                    item.status = "wanted".to_string();
                }
                changed = true;
            }
        }
        if let Some(qp_id) = quality_profile_id {
            if qp_id <= 0 {
                return Err(MonarrError::Parse(format!(
                    "invalid quality_profile_id: {qp_id}"
                )));
            }
            let target_pid = qp_id as u64;
            let resolved_name = if let Ok(Some(row)) = resolve_quality_profile_identifier(
                &self.db,
                MediaKind::Movie,
                &target_pid.to_string(),
            )
            .await
            {
                row.name
            } else {
                let profiles = self
                    .db
                    .list_quality_profiles(Some(MediaKind::Movie))
                    .await?;
                profiles
                    .iter()
                    .find(|p| p.compat_id == target_pid)
                    .or_else(|| {
                        profiles.iter().find(|p| {
                            p.id == target_pid.to_string()
                                || p.profile_json.get("id").and_then(Value::as_u64)
                                    == Some(target_pid)
                        })
                    })
                    .map(|p| p.name.clone())
                    .ok_or_else(|| {
                        MonarrError::NotFound(format!("movie quality profile {qp_id} not found"))
                    })?
            };
            if item.quality_profile != resolved_name {
                item.quality_profile = resolved_name;
                changed = true;
            }
        }
        if changed {
            item.updated_at = Utc::now();
            self.db.upsert_catalog_item(&item).await?;
        }
        self.movie_detail(item_id).await
    }

    fn sort_wanted_records(records: &mut [Value]) {
        records.sort_by(|a, b| {
            let da = a
                .get("air_date")
                .or_else(|| a.get("release_date"))
                .and_then(Value::as_str);
            let db = b
                .get("air_date")
                .or_else(|| b.get("release_date"))
                .and_then(Value::as_str);
            // Reverse chronological: dated entries (newest first) before undated.
            db.cmp(&da)
                .then_with(|| {
                    let ta = a
                        .get("series_title")
                        .or_else(|| a.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let tb = b
                        .get("series_title")
                        .or_else(|| b.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    ta.cmp(tb)
                })
                .then_with(|| {
                    let sa = a.get("season").and_then(Value::as_i64).unwrap_or(0);
                    let sb = b.get("season").and_then(Value::as_i64).unwrap_or(0);
                    sb.cmp(&sa)
                })
                .then_with(|| {
                    let ea = a.get("episode").and_then(Value::as_i64).unwrap_or(0);
                    let eb = b.get("episode").and_then(Value::as_i64).unwrap_or(0);
                    eb.cmp(&ea)
                })
        });
    }

    fn sort_unreleased_records(records: &mut [Value]) {
        records.sort_by(|a, b| {
            let da = a
                .get("air_date")
                .or_else(|| a.get("release_date"))
                .and_then(Value::as_str);
            let db = b
                .get("air_date")
                .or_else(|| b.get("release_date"))
                .and_then(Value::as_str);
            // Soonest release date first; undated TBA items go at the end.
            match (da, db) {
                (Some(sa), Some(sb)) => sa.cmp(sb),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
            .then_with(|| {
                let ta = a
                    .get("series_title")
                    .or_else(|| a.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let tb = b
                    .get("series_title")
                    .or_else(|| b.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                ta.cmp(tb)
            })
            .then_with(|| {
                let sa = a.get("season").and_then(Value::as_i64).unwrap_or(0);
                let sb = b.get("season").and_then(Value::as_i64).unwrap_or(0);
                sa.cmp(&sb)
            })
            .then_with(|| {
                let ea = a.get("episode").and_then(Value::as_i64).unwrap_or(0);
                let eb = b.get("episode").and_then(Value::as_i64).unwrap_or(0);
                ea.cmp(&eb)
            })
        });
    }
    pub async fn list_wanted_missing(&self, kind: Option<MediaKind>) -> Result<Value> {
        let now = Utc::now();
        let mut records = Vec::new();
        if kind.is_none() || kind == Some(MediaKind::Tv) {
            let nodes = self.db.list_wanted_missing_tv_nodes().await?;
            for n in nodes {
                // Match upstream Sonarr Wanted -> Missing: exclude unscheduled TBA episodes.
                let Some(air_dt) = n.air_or_release_at else {
                    continue;
                };
                if air_dt > now {
                    continue;
                }
                records.push(json!({
                    "kind": "tv",
                    "catalog_item_id": n.catalog_item_id,
                    "series_title": n.series_title,
                    "node_id": n.node_id,
                    "season": n.season,
                    "episode": n.episode,
                    "title": n.title,
                    "air_date": n.air_or_release_at,
                    "availability_state": "missing_released",
                    "quality_profile": n.quality_profile,
                }));
            }
        }
        if kind.is_none() || kind == Some(MediaKind::Movie) {
            let movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
            for m in movies {
                if !m.monitored || m.status == "available" {
                    continue;
                }
                if m.metadata_json.get("source_app").and_then(Value::as_str) == Some("filesystem") {
                    continue;
                }
                #[cfg(feature = "movies")]
                let (gate_ok, release_date) = {
                    let meta = RadarrMovieMeta::from_catalog_item(&m);
                    (
                        RadarrDomain::can_search_missing_item(&m, &meta, now),
                        RadarrDomain::effective_release_date(&meta),
                    )
                };
                #[cfg(not(feature = "movies"))]
                let (gate_ok, release_date): (bool, Option<DateTime<Utc>>) = (false, None);
                if gate_ok {
                    records.push(json!({
                        "kind": "movie",
                        "catalog_item_id": m.id,
                        "title": m.title,
                        "year": m.year,
                        "release_date": release_date,
                        "availability_state": "missing_released",
                        "quality_profile": m.quality_profile,
                        "status": m.status,
                    }));
                }
            }
        }
        Self::sort_wanted_records(&mut records);
        Ok(json!({ "count": records.len(), "items": records }))
    }

    pub async fn list_wanted_unreleased(
        &self,
        kind: Option<MediaKind>,
        stage: Option<&str>,
    ) -> Result<Value> {
        let now = Utc::now();
        let stage_filter = stage
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let mut records = Vec::new();
        let mut in_cinemas_count = 0usize;
        let mut upcoming_count = 0usize;
        let mut tba_count = 0usize;

        if kind.is_none() || kind == Some(MediaKind::Tv) {
            let nodes = self.db.list_wanted_unreleased_tv_nodes().await?;
            for n in nodes {
                let (avail_state, avail_label) = match n.air_or_release_at {
                    None => {
                        tba_count += 1;
                        ("tba", "TBA · Unscheduled")
                    }
                    Some(air_dt) if air_dt > now => {
                        upcoming_count += 1;
                        ("upcoming", "Upcoming Episode")
                    }
                    Some(_) => continue,
                };
                if stage_filter.as_deref().is_some_and(|f| f != avail_state) {
                    continue;
                }
                records.push(json!({
                    "kind": "tv",
                    "catalog_item_id": n.catalog_item_id,
                    "series_title": n.series_title,
                    "node_id": n.node_id,
                    "season": n.season,
                    "episode": n.episode,
                    "title": n.title,
                    "air_date": n.air_or_release_at,
                    "availability_state": avail_state,
                    "availability_label": avail_label,
                    "quality_profile": n.quality_profile,
                }));
            }
        }

        if kind.is_none() || kind == Some(MediaKind::Movie) {
            let movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
            #[cfg(not(feature = "movies"))]
            let _ = (&movies, &mut in_cinemas_count);
            #[cfg(feature = "movies")]
            for m in movies {
                if !m.monitored || m.status == "available" {
                    continue;
                }
                if m.metadata_json.get("source_app").and_then(Value::as_str) == Some("filesystem") {
                    continue;
                }
                let meta = RadarrMovieMeta::from_catalog_item(&m);
                if RadarrDomain::can_search_missing_item(&m, &meta, now) {
                    continue;
                }
                let eff_release = RadarrDomain::effective_release_date(&meta);
                let has_digital_or_physical =
                    meta.digital_release.is_some() || meta.physical_release.is_some();
                let is_in_cinemas = meta.status == MovieStatusType::InCinemas
                    || meta.in_cinemas.is_some_and(|ic| ic <= now);
                let (avail_state, avail_label) = if is_in_cinemas {
                    in_cinemas_count += 1;
                    (
                        "in_cinemas",
                        if has_digital_or_physical {
                            "In Cinemas · Awaiting Digital"
                        } else {
                            "In Cinemas · No Digital Date"
                        },
                    )
                } else if eff_release.is_some() || meta.in_cinemas.is_some() {
                    upcoming_count += 1;
                    ("upcoming", "Announced · Unreleased")
                } else {
                    tba_count += 1;
                    ("tba", "TBA · Unscheduled")
                };

                if stage_filter.as_deref().is_some_and(|f| f != avail_state) {
                    continue;
                }
                let display_date = eff_release.or(meta.in_cinemas);
                records.push(json!({
                    "kind": "movie",
                    "catalog_item_id": m.id,
                    "title": m.title,
                    "year": m.year,
                    "release_date": display_date,
                    "in_cinemas": meta.in_cinemas,
                    "digital_release": meta.digital_release,
                    "physical_release": meta.physical_release,
                    "minimum_availability": format!("{:?}", meta.minimum_availability).to_lowercase(),
                    "availability_state": avail_state,
                    "availability_label": avail_label,
                    "quality_profile": m.quality_profile,
                }));
            }
        }

        Self::sort_unreleased_records(&mut records);
        Ok(json!({
            "count": records.len(),
            "stage_counts": {
                "in_cinemas": in_cinemas_count,
                "upcoming": upcoming_count,
                "tba": tba_count,
                "total": in_cinemas_count + upcoming_count + tba_count,
            },
            "items": records,
        }))
    }

    pub async fn list_wanted_cutoff(&self, kind: Option<MediaKind>) -> Result<Value> {
        let mut records = Vec::new();
        if kind.is_none() || kind == Some(MediaKind::Tv) {
            let nodes = self.db.list_wanted_cutoff_tv_nodes().await?;
            for n in nodes {
                records.push(json!({
                    "kind": "tv",
                    "catalog_item_id": n.catalog_item_id,
                    "series_title": n.series_title,
                    "node_id": n.node_id,
                    "season": n.season,
                    "episode": n.episode,
                    "title": n.title,
                    "air_date": n.air_or_release_at,
                    "current_quality": n.current_quality,
                    "current_score": n.current_score,
                    "quality_profile": n.quality_profile,
                }));
            }
        }
        if kind.is_none() || kind == Some(MediaKind::Movie) {
            #[cfg(feature = "movies")]
            {
                let rows = self.db.list_wanted_cutoff_movie_files().await?;
                let qdefs = self
                    .db
                    .list_quality_definitions(MediaKind::Movie)
                    .await
                    .unwrap_or_default();
                for (row, _) in select_unmet_cutoff_movie_rows(rows, &[], &qdefs) {
                    let m = row.item;
                    let f = row.media_file;
                    let release_date = RadarrDomain::effective_release_date(
                        &RadarrMovieMeta::from_catalog_item(&m),
                    );
                    records.push(json!({
                        "kind": "movie",
                        "catalog_item_id": m.id,
                        "title": m.title,
                        "year": m.year,
                        "release_date": release_date,
                        "current_quality": f.quality_label,
                        "current_score": f.score,
                        "quality_profile": m.quality_profile,
                    }));
                }
            }
            #[cfg(not(feature = "movies"))]
            {
                let rows = self.db.list_wanted_cutoff_movies().await?;
                for row in rows {
                    let m = row.item;
                    let f = row.media_file;
                    let profile = row
                        .profile_json
                        .and_then(|pj| {
                            ArrQualityProfile::from_canonical_or_legacy_json(
                                &pj,
                                &m.quality_profile,
                                &m.quality_profile,
                                MediaKind::Movie,
                            )
                            .ok()
                        })
                        .unwrap_or_else(|| {
                            ArrQualityProfile::preset(&m.quality_profile, MediaKind::Movie)
                        });
                    let parsed = parse_movie_title(&f.path.to_string_lossy());
                    let qm = row
                        .details
                        .as_ref()
                        .and_then(|d| {
                            serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok()
                        })
                        .unwrap_or(parsed.quality);
                    if UpgradableSpecification::quality_cutoff_not_met(&profile, &qm, None) {
                        records.push(json!({
                            "kind": "movie",
                            "catalog_item_id": m.id,
                            "title": m.title,
                            "year": m.year,
                            "release_date": Value::Null,
                            "current_quality": f.quality_label,
                            "current_score": f.score,
                            "quality_profile": m.quality_profile,
                        }));
                    }
                }
            }
        }
        Self::sort_wanted_records(&mut records);
        Ok(json!({ "count": records.len(), "items": records }))
    }

    pub async fn list_activity_queue(&self) -> Result<Value> {
        let restricted_hashes = self.db.restricted_transfer_hashes().await?;
        let bindings = self.db.list_all_transfer_bindings().await?;
        let items = self.db.list_catalog_items(None).await?;
        let live = self.transfers.list_transfers().await.unwrap_or_default();
        let item_map: HashMap<String, CatalogItem> =
            items.into_iter().map(|i| (i.id.clone(), i)).collect();

        let mut binding_map: HashMap<String, _> = HashMap::new();
        for b in bindings {
            binding_map.insert(b.info_hash.trim().to_ascii_lowercase(), b);
        }

        let mut queue = Vec::new();
        for t in live {
            let ih = t.info_hash.trim().to_ascii_lowercase();
            let ih_v2 = t
                .info_hash_v2
                .as_deref()
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty());
            if restricted_hashes.contains(&ih)
                || ih_v2
                    .as_ref()
                    .is_some_and(|h| restricted_hashes.contains(h))
            {
                continue;
            }
            let b = binding_map.get(&ih);
            let cat_item = b.and_then(|bnd| item_map.get(&bnd.catalog_item_id));
            let is_bound_or_downloading =
                b.is_some() || !matches!(t.state, monarr_core::TransferState::Seeding);
            if !is_bound_or_downloading {
                continue;
            }
            let parsed_ep = parse_episode_title(&t.name);
            let parsed_mv = parse_movie_title(&t.name);
            let q = if !parsed_ep.season_numbers.is_empty() {
                parsed_ep.quality
            } else {
                parsed_mv.quality
            };
            queue.push(json!({
                "info_hash": ih,
                "name": t.name,
                "backend": t.backend,
                "state": t.state,
                "progress": t.progress,
                "size_bytes": t.total_bytes,
                "tracker_domain": t.tracker_domain,
                "is_private": t.is_private,
                "quality": q,
                "quality_label": q.quality.title(),
                "binding": b,
                "catalog_item": cat_item.map(|i| json!({
                    "id": i.id,
                    "kind": i.kind,
                    "title": i.title,
                    "year": i.year,
                })),
            }));
        }
        Ok(json!({ "count": queue.len(), "items": queue }))
    }

    pub async fn get_calendar_events(
        &self,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        include_unmonitored: bool,
    ) -> Result<Value> {
        let now = Utc::now();
        let win_start = start.unwrap_or_else(|| now - Duration::days(14));
        let win_end = end.unwrap_or_else(|| now + Duration::days(45));

        let items = self.db.list_catalog_items(None).await?;
        let item_map: HashMap<String, CatalogItem> =
            items.iter().map(|i| (i.id.clone(), i.clone())).collect();
        let nodes = self
            .db
            .list_catalog_nodes_in_date_range(win_start, win_end)
            .await?;

        #[cfg(feature = "tv")]
        let (tv_series_compat_map, tv_files_by_id, tv_file_id_by_node_id) = {
            let has_tv_nodes = nodes.iter().any(|n| {
                item_map
                    .get(&n.catalog_item_id)
                    .is_some_and(|it| it.kind == MediaKind::Tv)
            });
            if has_tv_nodes {
                let compat_map = self
                    .db
                    .list_compat_id_map("sonarr", "item")
                    .await
                    .unwrap_or_default();
                let tv_files = self
                    .db
                    .list_media_files_for_kind(MediaKind::Tv)
                    .await
                    .unwrap_or_default();
                let files_by_id: HashMap<String, MediaFileEntry> =
                    tv_files.into_iter().map(|f| (f.id.clone(), f)).collect();
                let links_by_item = self
                    .db
                    .list_media_file_node_links_for_kind(MediaKind::Tv)
                    .await
                    .unwrap_or_default();
                let preferences = self.db.verified_episode_preferences(None).await?;
                let file_by_node: HashMap<String, String> =
                    crate::tv_automation::index_node_to_file_ids(
                        links_by_item
                            .values()
                            .flatten()
                            .map(|(fid, node_ids)| (fid.as_str(), node_ids.as_slice())),
                        &files_by_id,
                        &preferences,
                    )
                    .into_iter()
                    .map(|(node, file)| (node.to_owned(), file.to_owned()))
                    .collect();
                (compat_map, files_by_id, file_by_node)
            } else {
                (HashMap::new(), HashMap::new(), HashMap::new())
            }
        };

        #[cfg(feature = "tv")]
        let dated_files = self.dated_tv_aliases(&nodes).await?;
        #[cfg(feature = "tv")]
        let mut airings = HashMap::new();
        let mut events: Vec<(DateTime<Utc>, Value)> = Vec::new();
        for n in nodes {
            if !include_unmonitored && !n.monitored {
                continue;
            }
            let Some(air_dt) = n.air_or_release_at else {
                continue;
            };
            if let Some(item) = item_map.get(&n.catalog_item_id) {
                if item.kind.is_restricted() {
                    continue;
                }
                if !include_unmonitored && !item.monitored {
                    continue;
                }
                if item.kind == MediaKind::Tv && n.node_kind == CatalogNodeKind::Season {
                    continue;
                }
                if item.kind == MediaKind::Music && n.node_kind != CatalogNodeKind::Album {
                    continue;
                }
                let event_type = match item.kind {
                    MediaKind::Tv => "episode_air",
                    MediaKind::Music => "album_release",
                    MediaKind::Book | MediaKind::Audiobook => "book_release",
                    MediaKind::Comic | MediaKind::Manga => "issue_release",
                    _ => "release",
                };
                #[cfg(feature = "tv")]
                let (series_cid, ep_cid, ef_cid, has_file) = if item.kind == MediaKind::Tv {
                    let s_cid = tv_series_compat_map
                        .get(&item.id)
                        .copied()
                        .unwrap_or_else(|| crate::tv_automation::sonarr_compat_series_id(item));
                    let e_cid = crate::tv_automation::sonarr_compat_episode_id(&n);
                    let explicit = n
                        .domain_meta
                        .get("episode_file_id")
                        .and_then(Value::as_str)
                        .and_then(|id| tv_files_by_id.get(id));
                    let indexed = tv_file_id_by_node_id
                        .get(&n.id)
                        .and_then(|id| tv_files_by_id.get(id));
                    let mf_row = match (explicit, indexed) {
                        (Some(e), Some(i))
                            if (i.imported_at, i.score, i.id.as_str())
                                > (e.imported_at, e.score, e.id.as_str()) =>
                        {
                            Some(i)
                        }
                        (Some(e), _) => Some(e),
                        (None, i) => i,
                    };
                    let mf_row = mf_row.or_else(|| dated_files.get(&n.id));
                    let f_cid = mf_row
                        .map(crate::tv_automation::sonarr_compat_episode_file_id)
                        .unwrap_or(0);
                    let hf = mf_row.is_some()
                        || (n.status == NodeStatus::Available
                            && n.domain_meta.get("dated_tv_file_id").is_none());
                    (Some(s_cid), Some(e_cid), f_cid, hf)
                } else {
                    (None, None, 0, n.status == NodeStatus::Available)
                };
                #[cfg(not(feature = "tv"))]
                let (series_cid, ep_cid, ef_cid, has_file): (
                    Option<u64>,
                    Option<u64>,
                    u64,
                    bool,
                ) = (None, None, 0, n.status == NodeStatus::Available);

                let mut ev = json!({
                    "kind": item.kind,
                    "event_type": event_type,
                    "catalog_item_id": item.id,
                    "node_id": n.id,
                    "series_title": item.title,
                    "title": n.title,
                    "season": n.index_number,
                    "episode": n.secondary_index,
                    "monitored": n.monitored,
                    "has_file": has_file,
                    "cutoff_met": n.cutoff_met,
                    "status": n.status.as_str(),
                    "release_date": air_dt.format("%Y-%m-%d").to_string(),
                    "air_date_utc": air_dt,
                    "quality_profile": item.quality_profile,
                    "network": item.metadata_json.get("network").and_then(|v| v.as_str()),
                    "runtime": item.metadata_json.get("runtime").and_then(|v| v.as_u64()),
                    "series_status": item.metadata_json.get("series_status").and_then(|v| v.as_str()),
                    "source": "library",
                });
                if item.kind == MediaKind::Music {
                    ev["artist_name"] = json!(item.title);
                }
                if matches!(item.kind, MediaKind::Book | MediaKind::Audiobook) {
                    ev["author_name"] = json!(item.title);
                }
                if let Some(scid) = series_cid {
                    ev["series_compat_id"] = json!(scid);
                }
                if let Some(ecid) = ep_cid {
                    ev["episode_compat_id"] = json!(ecid);
                }
                if ef_cid > 0 {
                    ev["episode_file_compat_id"] = json!(ef_cid);
                }
                #[cfg(feature = "tv")]
                if item.kind == MediaKind::Tv && n.node_kind == CatalogNodeKind::Episode {
                    if !has_file && n.status == NodeStatus::Available {
                        // A removed or replaced dated video may be awaiting reconciliation.
                        ev["status"] = json!("missing");
                        ev["cutoff_met"] = json!(false);
                    }
                    // A filesystem discovery and a Sonarr import can describe the same
                    // airing. Keep both addressable by API clients. Only collapse cards
                    // when the series, provider episode, numbering and airtime agree.
                    if let (Some(series), Some(episode), Some(s), Some(e)) = (
                        item.metadata_json
                            .get("tvdb_id")
                            .and_then(Value::as_u64)
                            .filter(|id| *id > 0),
                        n.domain_meta
                            .get("tvmaze_episode_id")
                            .and_then(Value::as_u64)
                            .filter(|id| *id > 0),
                        n.index_number,
                        n.secondary_index,
                    ) {
                        airings
                            .entry((series, episode, s, e, air_dt))
                            .or_insert_with(Vec::new)
                            .push(events.len());
                    }
                }
                events.push((air_dt, ev));
            }
        }

        #[cfg(feature = "tv")]
        for group in airings.into_values().filter(|rows| rows.len() > 1) {
            let Some(primary) = group.iter().copied().max_by_key(|&idx| {
                let row = &events[idx].1;
                let id = row["catalog_item_id"].as_str().unwrap_or_default();
                (
                    row["monitored"] == true,
                    row["has_file"] == true,
                    !id.starts_with("fs:"),
                    id,
                )
            }) else {
                continue;
            };
            let primary_node = events[primary].1["node_id"].clone();
            for idx in group {
                if events[idx].1["catalog_item_id"] != events[primary].1["catalog_item_id"] {
                    events[idx].1["calendar_alias_of"] = primary_node.clone();
                }
            }
        }

        #[cfg(feature = "movies")]
        for m in items.into_iter().filter(|i| i.kind == MediaKind::Movie) {
            if !include_unmonitored && !m.monitored {
                continue;
            }
            let meta = RadarrMovieMeta::from_catalog_item(&m);
            for (label, dt_opt) in [
                ("in_cinemas", meta.in_cinemas),
                ("digital_release", meta.digital_release),
                ("physical_release", meta.physical_release),
            ] {
                if let Some(dt) = dt_opt {
                    if dt >= win_start && dt <= win_end {
                        events.push((
                            dt,
                            json!({
                                "kind": "movie",
                                "event_type": label,
                                "catalog_item_id": m.id,
                                "title": m.title,
                                "year": m.year,
                                "monitored": m.monitored,
                                "has_file": m.status == "available",
                                "status": m.status,
                                "release_date": dt.format("%Y-%m-%d").to_string(),
                                "air_date_utc": dt,
                                "quality_profile": m.quality_profile,
                                "studio": meta.studio.as_deref(),
                                "runtime": if meta.runtime > 0 { Some(meta.runtime) } else { None },
                                "minimum_availability": meta.minimum_availability,
                                "certification": meta.certification.as_deref(),
                                "source": "library",
                            }),
                        ));
                    }
                }
            }
        }

        events.sort_by_key(|(dt, _)| *dt);
        let out: Vec<Value> = events.into_iter().map(|(_, v)| v).collect();
        Ok(json!({
            "window_start": win_start,
            "window_end": win_end,
            "count": out.len(),
            "items": out,
        }))
    }

    /// Preview Sonarr / Radarr Organizer renames enforcing Tier-0B Inode & HnR safety.
    pub async fn preview_rename(&self, item_id: &str) -> Result<Value> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        let files = self.db.list_media_files(Some(item_id.to_string())).await?;
        let details = self.db.list_media_file_details_for_item(item_id).await?;
        let bindings = self.db.list_transfer_bindings_for_item(item_id).await?;
        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let nodes = self.db.list_catalog_nodes(item_id).await?;
        let tv_naming = self.load_sonarr_naming().await;
        let mv_naming = self.load_radarr_naming().await;
        let custom_formats = self.load_custom_formats_for(item.kind).await;

        #[cfg(feature = "tv")]
        let (tv_use_scene, scene_mappings) = if item.kind == MediaKind::Tv {
            let meta = SonarrSeriesMeta::from_catalog_item(&item);
            let tvdb_id = match meta.tvdb_id {
                Some(id) => Some(id),
                None => self
                    .db
                    .list_external_ids(item_id)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .find(|e| e.scheme == ExternalIdScheme::Tvdb)
                    .and_then(|e| e.value.parse::<u64>().ok()),
            };
            let sms = self
                .db
                .list_scene_mappings(tvdb_id)
                .await
                .unwrap_or_default();
            (meta.use_scene_numbering, sms)
        } else {
            (false, Vec::new())
        };

        let file_paths: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
        let nlinks: Vec<Result<u64>> = tokio::task::spawn_blocking(move || {
            file_paths
                .into_iter()
                .map(|p| StorageEngine::inspect_file(&p).map(|id| id.nlink))
                .collect()
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("preview_rename inspect task failed: {e}")))?;

        let mut previews: Vec<Value> = Vec::new();
        for (f, nlink_res) in files.into_iter().zip(nlinks) {
            let mut hnr_locked = false;
            if let Some(ref h) = f.source_info_hash {
                let norm = h.to_ascii_lowercase();
                hnr_locked = bindings
                    .iter()
                    .any(|b| b.info_hash.eq_ignore_ascii_case(&norm) && b.hnr_protected);
                if !hnr_locked {
                    if let Ok(global_bindings) = self.db.find_transfer_bindings_by_hash(&norm).await
                    {
                        hnr_locked = global_bindings.iter().any(|b| b.hnr_protected);
                    }
                }
            }
            let (safety, _inspect_err) = match nlink_res {
                Ok(nlink) => {
                    let links = if nlink == 2 && self.owns_prepared_link(&f).await? {
                        1
                    } else {
                        nlink
                    };
                    (build_safety_verdict(links, hnr_locked), None)
                }
                Err(e) => (
                    monarr_core::SafetyVerdict {
                        safe_to_delete_file: false,
                        safe_to_transcode_in_place: false,
                        hardlink_count: 0,
                        hnr_locked,
                        reasons: vec![format!("file inspection failed: {e}")],
                    },
                    Some(e),
                ),
            };
            let det = details.iter().find(|d| d.media_file_id == f.id);
            let release_hint = det
                .and_then(|d| d.scene_name.as_deref())
                .unwrap_or_else(|| f.path.to_str().unwrap_or(""));

            let rename_cf_names: Vec<String> = if custom_formats.is_empty() {
                det.and_then(|d| d.custom_formats_json.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                let parsed_q = det
                    .and_then(|d| {
                        serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok()
                    })
                    .unwrap_or_else(|| {
                        if item.kind == MediaKind::Movie {
                            parse_movie_title(release_hint).quality
                        } else {
                            parse_episode_title(release_hint).quality
                        }
                    });
                let parsed_ep = parse_episode_title(release_hint);
                let parsed_mv = parse_movie_title(release_hint);
                let cf_input = CustomFormatInput {
                    release_title: release_hint.to_string(),
                    release_group: det.and_then(|d| d.release_group.clone()).or_else(|| {
                        if item.kind == MediaKind::Movie {
                            parsed_mv.release_group.clone()
                        } else {
                            parsed_ep.release_group.clone()
                        }
                    }),
                    quality: parsed_q,
                    edition: det
                        .and_then(|d| d.edition.clone())
                        .or(parsed_mv.edition.clone()),
                    languages: if item.kind == MediaKind::Movie {
                        parsed_mv.languages
                    } else {
                        parsed_ep.languages
                    },
                    original_language: None,
                    indexer_flags: IndexerFlags::default(),
                    size_bytes: f.size_bytes,
                    release_type: if item.kind == MediaKind::Movie {
                        ReleaseType::Unknown
                    } else {
                        parsed_ep.release_type
                    },
                    year: parsed_mv.year,
                };
                let matched_cfs = calculate_matching_custom_formats(&custom_formats, &cf_input);
                custom_format_names_for_renaming(matched_cfs.iter().copied())
            };

            let mediainfo = match self.get_media_file_mediainfo(&f.id).await {
                Ok(Some((summary, _, _))) => Some(summary),
                _ if f.path.exists() => self
                    .probe_and_cache_mediainfo(&f.id, &item.id, item.kind, &f.path, None)
                    .await
                    .ok(),
                _ => None,
            };
            #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
            let mi_tokens = mediainfo.as_ref().map(MediaInfoTokens::from_summary);

            let proposed = match item.kind {
                #[cfg(feature = "tv")]
                MediaKind::Tv => {
                    let target_eps: Vec<CatalogNode> = det
                        .map(|d| {
                            nodes
                                .iter()
                                .filter(|n| d.node_ids.contains(&n.id))
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_else(|| {
                            let parsed = parse_episode_title(release_hint);
                            let ids = SonarrDomain::resolve_file_to_episodes(
                                &parsed,
                                &nodes,
                                &scene_mappings,
                                tv_use_scene,
                            );
                            nodes
                                .iter()
                                .filter(|n| ids.contains(&n.id))
                                .cloned()
                                .collect()
                        });
                    plan_sonarr_import_path_with_mediainfo(
                        &item,
                        &target_eps,
                        &f.path,
                        &tv_naming,
                        release_hint,
                        &rename_cf_names,
                        mi_tokens.as_ref(),
                    )
                }
                #[cfg(feature = "movies")]
                MediaKind::Movie => RadarrDomain::plan_radarr_import_path_with_mediainfo(
                    &item,
                    &f.path,
                    &mv_naming,
                    release_hint,
                    &rename_cf_names,
                    mediainfo.as_ref(),
                ),
                _ => {
                    let _ = (&tv_naming, &mv_naming, &nodes, &rename_cf_names, &mediainfo);
                    f.path.clone()
                }
            };

            let block_reason = if !safety.safe_to_delete_file {
                Some(safety.reasons.join("; "))
            } else {
                None
            };
            #[cfg(feature = "tv")]
            let row = serde_json::to_value(RenamePreviewItem {
                media_file_id: f.id,
                current_path: f.path,
                proposed_path: proposed,
                safe_to_rename: safety.safe_to_delete_file,
                block_reason,
            })
            .unwrap_or_else(|_| json!({}));
            #[cfg(not(feature = "tv"))]
            let row = json!({
                "media_file_id": f.id,
                "current_path": f.path,
                "proposed_path": proposed,
                "safe_to_rename": safety.safe_to_delete_file,
                "block_reason": block_reason,
            });
            previews.push(row);
        }
        // Fail closed on duplicate proposed destination paths so two files cannot collide.
        let mut prop_counts: HashMap<String, usize> = HashMap::new();
        for row in &previews {
            if let Some(p) = row
                .get("proposed_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                *prop_counts.entry(p.to_string()).or_default() += 1;
            }
        }
        for row in &mut previews {
            let collides = row
                .get("proposed_path")
                .and_then(Value::as_str)
                .is_some_and(|p| prop_counts.get(p).copied().unwrap_or(0) > 1);
            if collides {
                if let Some(obj) = row.as_object_mut() {
                    obj.insert("safe_to_rename".to_string(), json!(false));
                    let next_reason = match obj.get("block_reason").and_then(Value::as_str) {
                        Some(existing) if !existing.is_empty() => {
                            format!("{existing}; duplicate proposed destination path")
                        }
                        _ => "duplicate proposed destination path".to_string(),
                    };
                    obj.insert("block_reason".to_string(), json!(next_reason));
                }
            }
        }
        Ok(json!({
            "catalog_item_id": item_id,
            "count": previews.len(),
            "items": previews,
        }))
    }

    /// Apply Organizer renames (defaults `dry_run = true`; NEVER touches `nlink > 1` or HnR-locked inodes).
    pub async fn apply_rename(&self, item_id: &str, dry_run: bool) -> Result<Value> {
        if !dry_run {
            let item = self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
            self.ensure_domain_mutation_allowed(item.kind, "apply_rename")?;
        }
        let preview = self.preview_rename(item_id).await?;
        let items = preview
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut renamed = Vec::new();
        let mut skipped = Vec::new();
        for entry in items {
            let mf_id = entry
                .get("media_file_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let cur = PathBuf::from(
                entry
                    .get("current_path")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            let prop = PathBuf::from(
                entry
                    .get("proposed_path")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            let safe = entry
                .get("safe_to_rename")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !dry_run {
                if let Some(file) = self.db.get_media_file(&mf_id).await? {
                    if file.catalog_item_id != item_id {
                        return Err(MonarrError::Policy("rename owner changed".into()));
                    }
                    self.finish_pending_rename(
                        &file,
                        self.db
                            .get_catalog_item(item_id)
                            .await?
                            .ok_or_else(|| MonarrError::NotFound(item_id.into()))?
                            .kind,
                    )
                    .await?;
                }
            }
            if cur == prop || prop.as_os_str().is_empty() {
                skipped.push(json!({ "media_file_id": mf_id, "reason": "already normalized" }));
                continue;
            }
            if !safe {
                skipped.push(json!({
                    "media_file_id": mf_id,
                    "reason": entry.get("block_reason").cloned().unwrap_or_else(|| json!("unsafe inode")),
                }));
                continue;
            }
            if dry_run {
                renamed.push(json!({
                    "media_file_id": mf_id,
                    "from": cur,
                    "to": prop,
                    "dry_run": true,
                }));
                continue;
            }
            let sidecars_moved = match self
                .publish_video_rename(item_id, &mf_id, &cur, &prop)
                .await
            {
                Ok(n) => n,
                Err(e @ MonarrError::Policy(_)) => return Err(e),
                Err(e) => {
                    skipped.push(json!({
                        "media_file_id": mf_id,
                        "from": cur,
                        "to": prop,
                        "reason": format!("rename failed: {e}"),
                    }));
                    continue;
                }
            };
            self.events.publish(MonarrEvent::FileRenamed {
                catalog_item_id: item_id.to_string(),
                media_file_id: mf_id.clone(),
                old_path: cur.to_string_lossy().to_string(),
                new_path: prop.to_string_lossy().to_string(),
                at: Utc::now(),
            });
            renamed.push(json!({
                "media_file_id": mf_id,
                "from": cur,
                "to": prop,
                "sidecars_renamed": sidecars_moved,
                "dry_run": false,
            }));
        }
        Ok(json!({
            "catalog_item_id": item_id,
            "dry_run": dry_run,
            "renamed": renamed,
            "skipped": skipped,
        }))
    }

    // ---- Deep Sync Helpers (Read-Only *arr ingestion) ----

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn ingest_v3_arr_rules(
        &self,
        src: &ArrSourceConfig,
        kind: MediaKind,
        tag_map: &HashMap<u64, String>,
        quality_profiles: &Value,
        quality_definitions: &Value,
        custom_formats: &Value,
        delay_profiles: &Value,
        release_profiles: &Value,
        naming_cfg: &Value,
        blocklist: &Value,
    ) -> Result<()> {
        let now = Utc::now();
        let tags_batch: Vec<(String, String)> = tag_map
            .iter()
            .map(|(id_num, label)| (format!("{}:{id_num}", src.id), label.clone()))
            .collect();
        self.db.upsert_tags_batch(&tags_batch).await?;

        if let Some(arr) = quality_definitions.as_array() {
            let qd_batch: Vec<QualityDefinitionRow> = arr
                .iter()
                .filter_map(|qd_val| parse_quality_definition_v3(qd_val, kind, now))
                .collect();
            self.db.upsert_quality_definitions_batch(&qd_batch).await?;
        }

        let mut cf_name_map: HashMap<u64, String> = HashMap::new();
        let is_movie = kind == MediaKind::Movie;
        if let Some(arr) = custom_formats.as_array() {
            let mut cf_batch = Vec::with_capacity(arr.len());
            for cf_val in arr {
                if let (Some(id), Some(name)) = (
                    cf_val.get("id").and_then(Value::as_u64),
                    cf_val.get("name").and_then(Value::as_str),
                ) {
                    cf_name_map.insert(id, name.to_string());
                }
                if let Ok(ccf) = CustomFormat::from_canonical_or_arr_json(cf_val, kind) {
                    let cf = ccf.format;
                    let id = format!("{}:{}", src.id, cf.id);
                    cf_batch.push(CustomFormatRow {
                        id,
                        name: cf.name,
                        kind,
                        include_when_renaming: cf.include_when_renaming,
                        specs_json: serde_json::to_value(&cf.specifications).unwrap_or_default(),
                        updated_at: now,
                    });
                }
            }
            self.db.upsert_custom_formats_batch(&cf_batch).await?;
        }

        if let Some(arr) = quality_profiles.as_array() {
            let qp_batch: Vec<QualityProfileRow> = arr
                .iter()
                .filter_map(|qp_val| {
                    ArrQualityProfile::from_arr_v3_json(qp_val, kind, &cf_name_map, &src.id)
                        .or_else(|| {
                            let raw_id = qp_val
                                .get("id")
                                .and_then(Value::as_u64)
                                .map(|n| format!("{}:{n}", src.id))
                                .unwrap_or_default();
                            let raw_name = qp_val
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("Default");
                            ArrQualityProfile::from_canonical_or_legacy_json(
                                qp_val, &raw_id, raw_name, kind,
                            )
                            .ok()
                        })
                        .map(|qp| QualityProfileRow {
                            compat_id: 0,
                            id: qp.id.clone(),
                            name: qp.name.clone(),
                            kind,
                            source_app: Some(src.id.clone()),
                            profile_json: serde_json::to_value(&qp).unwrap_or_default(),
                            updated_at: now,
                        })
                })
                .collect();
            self.db.upsert_quality_profiles_batch(&qp_batch).await?;
        }

        if let Some(arr) = delay_profiles.as_array() {
            let dp_batch: Vec<DelayProfileRow> = arr
                .iter()
                .filter_map(|dp_val| {
                    DelayProfile::from_arr_v3_json(dp_val, kind, tag_map, &src.id).map(|dp| {
                        DelayProfileRow {
                            id: dp.id.clone(),
                            name: dp.name.clone(),
                            kind,
                            order_index: dp.order,
                            profile_json: serde_json::to_value(&dp).unwrap_or_default(),
                            updated_at: now,
                        }
                    })
                })
                .collect();
            self.db.upsert_delay_profiles_batch(&dp_batch).await?;
        }

        if let Some(arr) = release_profiles.as_array() {
            let rp_batch: Vec<ReleaseProfileRow> = arr
                .iter()
                .filter_map(|rp_val| {
                    ReleaseProfile::from_arr_v3_json(rp_val, kind, tag_map, &src.id).map(|rp| {
                        ReleaseProfileRow {
                            id: rp.id.clone(),
                            name: rp.name.clone(),
                            kind,
                            enabled: rp.enabled,
                            profile_json: serde_json::to_value(&rp).unwrap_or_default(),
                            updated_at: now,
                        }
                    })
                })
                .collect();
            self.db.upsert_release_profiles_batch(&rp_batch).await?;
        }

        if naming_cfg.is_object() {
            if is_movie {
                if let Some(nc) = RadarrNamingConfig::from_arr_v3_json(naming_cfg) {
                    self.db
                        .upsert_naming_config(kind, &serde_json::to_value(&nc).unwrap_or_default())
                        .await?;
                }
            } else if let Some(nc) = SonarrNamingConfig::from_arr_v3_json(naming_cfg) {
                self.db
                    .upsert_naming_config(kind, &serde_json::to_value(&nc).unwrap_or_default())
                    .await?;
            }
        }

        if let Some(records) = blocklist
            .get("records")
            .and_then(Value::as_array)
            .or_else(|| blocklist.as_array())
        {
            let mut bl_batch = Vec::with_capacity(records.len());
            for rec in records {
                let Some(title) = rec.get("sourceTitle").and_then(Value::as_str) else {
                    continue;
                };
                let bl_id = rec
                    .get("id")
                    .and_then(Value::as_u64)
                    .map(|n| format!("{}:bl:{n}", src.id))
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                bl_batch.push(BlocklistEntryRow {
                    id: bl_id,
                    catalog_item_id: None,
                    node_ids: Vec::new(),
                    source_title: title.to_string(),
                    info_hash: None,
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
            self.db.insert_blocklist_entries_batch(&bl_batch).await?;
        }
        Ok(())
    }

    /// Ingest pre-loaded offline Sonarr v3 series metadata, seasons, episodes, and episode files.
    ///
    /// Expected offline formats:
    /// - `tag_map`: upstream numeric tag ID -> tag label.
    /// - `series_rows` / `synced_items`: paired Sonarr v3 series objects (`id`, optional
    ///   `tvdbId`/`imdbId`/`tmdbId`/`tvMazeId`, `tags`, `seasons`) and their `CatalogItem`s.
    /// - `episodes_by_series`: keyed by upstream `series.id` (`u64`) -> Sonarr v3 episode objects
    ///   (`seasonNumber`, `episodeNumber`, `title`, `monitored`, `hasFile`, `episodeFileId`, `airDateUtc`).
    /// - `episode_files_by_series`: keyed by upstream `series.id` (`u64`) -> Sonarr v3 episodefile
    ///   objects (`id`, `path`/`relativePath`, `size`, `quality`, `customFormats`, `customFormatScore`).
    pub(crate) async fn sync_sonarr_series_deep(
        &self,
        tag_map: &HashMap<u64, String>,
        series_rows: &[Value],
        synced_items: &[CatalogItem],
        episodes_by_series: &HashMap<u64, Vec<Value>>,
        episode_files_by_series: &HashMap<u64, Vec<Value>>,
    ) -> Result<()> {
        let now = Utc::now();
        let mut all_ext_refs = Vec::new();
        let mut all_item_tags = Vec::new();

        for (row, item) in series_rows.iter().zip(synced_items.iter()) {
            if let Some(tvdb) = row.get("tvdbId").and_then(Value::as_u64) {
                all_ext_refs.push(ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Tvdb,
                    value: tvdb.to_string(),
                });
            }
            if let Some(imdb) = row
                .get("imdbId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                all_ext_refs.push(ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Imdb,
                    value: imdb.to_string(),
                });
            }
            if let Some(tmdb) = row.get("tmdbId").and_then(Value::as_u64).filter(|&v| v > 0) {
                all_ext_refs.push(ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Tmdb,
                    value: tmdb.to_string(),
                });
            }
            if let Some(maze) = row
                .get("tvMazeId")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
            {
                all_ext_refs.push(ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::TvMaze,
                    value: maze.to_string(),
                });
            }
            if let Some(tag_ids) = row.get("tags").and_then(Value::as_array) {
                let labels: Vec<String> = tag_ids
                    .iter()
                    .filter_map(|t| t.as_u64().and_then(|id| tag_map.get(&id).cloned()))
                    .collect();
                if !labels.is_empty() {
                    all_item_tags.push((item.id.clone(), labels));
                }
            }
        }
        self.db.upsert_external_ids_batch(&all_ext_refs).await?;
        self.db.set_items_tags_batch(&all_item_tags).await?;

        let tv_profiles = self
            .db
            .list_quality_profiles(Some(MediaKind::Tv))
            .await
            .unwrap_or_default();
        let tv_qdefs = self
            .db
            .list_quality_definitions(MediaKind::Tv)
            .await
            .unwrap_or_default();

        for (row, item) in series_rows.iter().zip(synced_items.iter()) {
            let arr_series_id = match row.get("id").and_then(Value::as_u64) {
                Some(id) if id > 0 => id,
                _ => continue,
            };

            let episodes_arr = episodes_by_series
                .get(&arr_series_id)
                .map(Vec::as_slice)
                .or_else(|| {
                    row.get("episodes")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                });
            let epfiles_arr = episode_files_by_series
                .get(&arr_series_id)
                .map(Vec::as_slice)
                .or_else(|| {
                    row.get("episodeFiles")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                });

            // Collect season + episode nodes for a single SQLite batch transaction per series
            let mut node_batch: Vec<CatalogNode> = Vec::new();
            if let Some(seasons) = row.get("seasons").and_then(Value::as_array) {
                for s in seasons {
                    let Some(s_num) = s.get("seasonNumber").and_then(Value::as_i64) else {
                        continue;
                    };
                    let mon = s.get("monitored").and_then(Value::as_bool).unwrap_or(true);
                    node_batch.push(CatalogNode {
                        id: format!("{}:s{s_num:02}", item.id),
                        catalog_item_id: item.id.clone(),
                        parent_node_id: None,
                        node_kind: if s_num == 0 {
                            CatalogNodeKind::Special
                        } else {
                            CatalogNodeKind::Season
                        },
                        index_number: Some(s_num as i32),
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
                    });
                }
            }

            // Index episode files first so episodes can link to them
            let arr_profile = Self::resolve_arr_quality_profile_from_rows(
                MediaKind::Tv,
                &item.quality_profile,
                &tv_profiles,
                &tv_qdefs,
            );
            let mut ep_file_map: HashMap<u64, String> = HashMap::new();
            let mut file_quality_map: HashMap<String, (QualityModel, i32)> = HashMap::new();
            let mut pending_details: HashMap<String, MediaFileDetailsRow> = HashMap::new();
            if let Some(files_arr) = epfiles_arr {
                let mut mf_entries = Vec::with_capacity(files_arr.len());
                let mut mf_meta = Vec::with_capacity(files_arr.len());
                for ef in files_arr {
                    let Some(ef_id) = ef.get("id").and_then(Value::as_u64) else {
                        continue;
                    };
                    let fpath = ef
                        .get("path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| {
                            let rel = ef.get("relativePath").and_then(Value::as_str).unwrap_or("");
                            item.root_path.join(rel)
                        });
                    if crate::has_parent_dir_component(&fpath)
                        || crate::is_restricted_catalog_path(&fpath)
                        || (!item.root_path.as_os_str().is_empty()
                            && !fpath.starts_with(&item.root_path))
                    {
                        warn!(
                            item_id = %item.id,
                            episode_file_id = ef_id,
                            "skipping out-of-root or restricted Sonarr episode file path during deep sync"
                        );
                        continue;
                    }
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
                    let mf_id = format!("sonarr:ef:{ef_id}");
                    let cf_score = ef
                        .get("customFormatScore")
                        .and_then(Value::as_i64)
                        .unwrap_or(0) as i32;
                    let sz = ef.get("size").and_then(Value::as_u64).unwrap_or(0);
                    let (dev, ino) = self
                        .resolve_sync_media_file_identity(item, &fpath, sz)
                        .await;
                    mf_entries.push(MediaFileEntry {
                        id: mf_id.clone(),
                        catalog_item_id: item.id.clone(),
                        path: fpath,
                        size_bytes: sz,
                        dev,
                        ino,
                        quality_label: qname,
                        score: cf_score,
                        source_info_hash: None,
                        imported_at: now,
                    });
                    let det = MediaFileDetailsRow {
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
                    mf_meta.push((ef_id, mf_id, qm, cf_score, det));
                }
                let persisted_map = self.db.insert_media_files_batch(&mf_entries).await?;
                {
                    for (ef_id, req_mf_id, qm, cf_score, mut det) in mf_meta {
                        if let Some(persisted_mf_id) = persisted_map.get(&req_mf_id) {
                            ep_file_map.insert(ef_id, persisted_mf_id.clone());
                            file_quality_map.insert(persisted_mf_id.clone(), (qm, cf_score));
                            det.media_file_id = persisted_mf_id.clone();
                            pending_details.insert(persisted_mf_id.clone(), det);
                        }
                    }
                }
            }

            let mut file_to_nodes: HashMap<String, Vec<String>> = HashMap::new();
            if let Some(eps_arr) = episodes_arr {
                for ep in eps_arr {
                    let s_num = ep.get("seasonNumber").and_then(Value::as_i64).unwrap_or(0) as i32;
                    let e_num = ep.get("episodeNumber").and_then(Value::as_i64).unwrap_or(0) as i32;
                    let mon = ep.get("monitored").and_then(Value::as_bool).unwrap_or(true);
                    let has_file = ep.get("hasFile").and_then(Value::as_bool).unwrap_or(false);
                    let ep_file_num = ep
                        .get("episodeFileId")
                        .and_then(Value::as_u64)
                        .filter(|&v| v > 0);
                    let mf_id_opt = ep_file_num.and_then(|id| ep_file_map.get(&id).cloned());
                    let node_id = format!("{}:s{s_num:02}e{e_num:02}", item.id);
                    if let Some(ref mf_id) = mf_id_opt {
                        file_to_nodes
                            .entry(mf_id.clone())
                            .or_default()
                            .push(node_id.clone());
                    }
                    let air_utc = ep
                        .get("airDateUtc")
                        .and_then(Value::as_str)
                        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                        .map(|d| d.with_timezone(&Utc));
                    let ep_meta = json!({
                        "sonarr_episode_id": ep.get("id").and_then(Value::as_u64),
                        "air_date": ep.get("airDate").and_then(Value::as_str),
                        "tvdb_id": ep.get("tvdbId").and_then(Value::as_u64),
                        "absolute_episode_number": ep.get("absoluteEpisodeNumber").and_then(Value::as_i64),
                        "scene_season_number": ep.get("sceneSeasonNumber").and_then(Value::as_i64),
                        "scene_episode_number": ep.get("sceneEpisodeNumber").and_then(Value::as_i64),
                        "scene_absolute_episode_number": ep.get("sceneAbsoluteEpisodeNumber").and_then(Value::as_i64),
                        "finale_type": ep.get("finaleType").and_then(Value::as_str),
                        "overview": ep.get("overview").and_then(Value::as_str),
                        "runtime": ep.get("runtime").and_then(Value::as_u64).unwrap_or(0),
                        "episode_file_id": mf_id_opt,
                    });
                    let cutoff_met = mf_id_opt
                        .as_ref()
                        .and_then(|id| file_quality_map.get(id))
                        .map(|(qm, _cf_score)| {
                            !UpgradableSpecification::quality_cutoff_not_met(&arr_profile, qm, None)
                        })
                        .unwrap_or(false);
                    node_batch.push(CatalogNode {
                        id: node_id,
                        catalog_item_id: item.id.clone(),
                        parent_node_id: Some(format!("{}:s{s_num:02}", item.id)),
                        node_kind: CatalogNodeKind::Episode,
                        index_number: Some(s_num),
                        secondary_index: Some(e_num),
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
                    });
                }
            }
            self.db.upsert_catalog_nodes_batch(&node_batch).await?;

            for (mf_id, nids) in file_to_nodes {
                if let Some(det) = pending_details.get_mut(&mf_id) {
                    det.node_ids = nids;
                }
            }
            if !pending_details.is_empty() {
                let details_batch: Vec<MediaFileDetailsRow> =
                    pending_details.into_values().collect();
                self.db
                    .upsert_media_file_details_batch(&details_batch)
                    .await?;
            }
        }
        Ok(())
    }

    /// Ingest pre-loaded offline Radarr v3 movie metadata, movie files, collections, and exclusions.
    ///
    /// Expected offline formats:
    /// - `src`: source config used only for its `id` prefix (no network calls).
    /// - `tag_map`: upstream numeric tag ID -> tag label.
    /// - `movie_rows` / `synced_items`: paired Radarr v3 movie objects (optional `tmdbId`, `imdbId`,
    ///   `tags`, `movieFile`) and their `CatalogItem`s.
    /// - `collections`: detached Radarr v3 collection objects (`tmdbId`, `title`, `monitored`,
    ///   `rootFolderPath`, `overview`).
    /// - `exclusions`: detached Radarr v3 exclusion objects (`tmdbId`, `movieTitle`, `movieYear`).
    pub(crate) async fn sync_radarr_movies_deep(
        &self,
        src: &ArrSourceConfig,
        tag_map: &HashMap<u64, String>,
        movie_rows: &[Value],
        synced_items: &[CatalogItem],
        collections: &[Value],
        exclusions: &[Value],
    ) -> Result<()> {
        let now = Utc::now();
        let mut ext_refs = Vec::new();
        let mut items_tags = Vec::new();
        let mut mf_entries = Vec::new();
        let mut pending_details = Vec::new();

        for (row, item) in movie_rows.iter().zip(synced_items.iter()) {
            if let Some(tmdb) = row.get("tmdbId").and_then(Value::as_u64) {
                ext_refs.push(ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Tmdb,
                    value: tmdb.to_string(),
                });
            }
            if let Some(imdb) = row
                .get("imdbId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                ext_refs.push(ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Imdb,
                    value: imdb.to_string(),
                });
            }
            if let Some(tag_ids) = row.get("tags").and_then(Value::as_array) {
                let labels: Vec<String> = tag_ids
                    .iter()
                    .filter_map(|t| t.as_u64().and_then(|id| tag_map.get(&id).cloned()))
                    .collect();
                if !labels.is_empty() {
                    items_tags.push((item.id.clone(), labels));
                }
            }
            if let Some(mf) = row.get("movieFile").filter(|v| v.is_object()) {
                let mf_num = mf.get("id").and_then(Value::as_u64).unwrap_or(0);
                let mf_id = format!("radarr:mf:{mf_num}:{}", item.id);
                let fpath = mf
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        let rel = mf.get("relativePath").and_then(Value::as_str).unwrap_or("");
                        item.root_path.join(rel)
                    });
                if crate::has_parent_dir_component(&fpath)
                    || crate::is_restricted_catalog_path(&fpath)
                    || (!item.root_path.as_os_str().is_empty()
                        && !fpath.starts_with(&item.root_path))
                {
                    warn!(
                        item_id = %item.id,
                        movie_file_id = mf_num,
                        "skipping out-of-root or restricted Radarr movie file path during deep sync"
                    );
                    continue;
                }
                let qid = mf
                    .pointer("/quality/quality/id")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let qname = mf
                    .pointer("/quality/quality/name")
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown")
                    .to_string();
                let qrev = Revision {
                    version: mf
                        .pointer("/quality/revision/version")
                        .and_then(Value::as_u64)
                        .unwrap_or(1) as u32,
                    real: mf
                        .pointer("/quality/revision/real")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32,
                    is_repack: mf
                        .pointer("/quality/revision/isRepack")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                let qm = QualityModel {
                    quality: ArrQuality::from_radarr_id(qid),
                    revision: qrev,
                };
                let sz = mf.get("size").and_then(Value::as_u64).unwrap_or(0);
                let (dev, ino) = self
                    .resolve_sync_media_file_identity(item, &fpath, sz)
                    .await;
                mf_entries.push(MediaFileEntry {
                    id: mf_id.clone(),
                    catalog_item_id: item.id.clone(),
                    path: fpath,
                    size_bytes: sz,
                    dev,
                    ino,
                    quality_label: qname,
                    score: mf
                        .get("customFormatScore")
                        .and_then(Value::as_i64)
                        .unwrap_or(0) as i32,
                    source_info_hash: None,
                    imported_at: now,
                });
                pending_details.push((
                    mf_id.clone(),
                    MediaFileDetailsRow {
                        media_file_id: mf_id,
                        node_ids: Vec::new(),
                        quality_json: serde_json::to_value(&qm).unwrap_or_default(),
                        custom_formats_json: mf
                            .get("customFormats")
                            .cloned()
                            .unwrap_or_else(|| json!([])),
                        release_group: mf
                            .get("releaseGroup")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        scene_name: mf
                            .get("sceneName")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        edition: mf
                            .get("edition")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned),
                        languages_json: mf.get("languages").cloned().unwrap_or_else(|| json!([])),
                        original_file_path: mf
                            .get("originalFilePath")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        updated_at: now,
                    },
                ));
            }
        }

        self.db.upsert_external_ids_batch(&ext_refs).await?;
        self.db.set_items_tags_batch(&items_tags).await?;
        if !mf_entries.is_empty() {
            let persisted_map = self.db.insert_media_files_batch(&mf_entries).await?;
            {
                let details_batch: Vec<MediaFileDetailsRow> = pending_details
                    .into_iter()
                    .filter_map(|(req_id, mut det)| {
                        persisted_map.get(&req_id).map(|pid| {
                            det.media_file_id = pid.clone();
                            det
                        })
                    })
                    .collect();
                self.db
                    .upsert_media_file_details_batch(&details_batch)
                    .await?;
            }
        }

        if !collections.is_empty() {
            let mut col_batch = Vec::with_capacity(collections.len());
            for c in collections {
                let Some(tmdb_id) = c.get("tmdbId").and_then(Value::as_u64) else {
                    continue;
                };
                let Some(title) = c.get("title").and_then(Value::as_str) else {
                    continue;
                };
                col_batch.push(MovieCollectionRow {
                    id: format!("{}:col:{tmdb_id}", src.id),
                    tmdb_id,
                    title: title.to_string(),
                    monitored: c.get("monitored").and_then(Value::as_bool).unwrap_or(false),
                    quality_profile: "default".into(),
                    root_path: c
                        .get("rootFolderPath")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    overview: c
                        .get("overview")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    updated_at: now,
                });
            }
            let _ = self.db.upsert_movie_collections_batch(&col_batch).await;
        }

        if !exclusions.is_empty() {
            let mut ex_batch = Vec::with_capacity(exclusions.len());
            for ex in exclusions {
                let Some(tmdb) = ex.get("tmdbId").and_then(Value::as_u64) else {
                    continue;
                };
                let title = ex
                    .get("movieTitle")
                    .and_then(Value::as_str)
                    .unwrap_or("Excluded Movie")
                    .to_string();
                ex_batch.push(ImportExclusionRow {
                    id: format!("{}:ex:{tmdb}", src.id),
                    kind: MediaKind::Movie,
                    external_id: tmdb.to_string(),
                    title,
                    year: ex
                        .get("movieYear")
                        .and_then(Value::as_u64)
                        .and_then(|y| u16::try_from(y).ok()),
                    created_at: now,
                });
            }
            let _ = self.db.upsert_import_exclusions_batch(&ex_batch).await;
        }
        Ok(())
    }

    /// Resolve `(dev, ino)` for a synced `*arr` media file only when it is a verified
    /// local regular file under `item.root_path` and a configured library root with
    /// an exact positive declared size. Absent, unmapped, size-mismatched, or escaped
    /// paths retain `(0, 0)` metadata-only references.
    async fn resolve_sync_media_file_identity(
        &self,
        item: &CatalogItem,
        file_path: &Path,
        declared_size: u64,
    ) -> (u64, u64) {
        if declared_size == 0
            || item.root_path.as_os_str().is_empty()
            || file_path.as_os_str().is_empty()
            || !has_safe_contained_rel(&item.root_path, file_path)
        {
            return (0, 0);
        }
        if self
            .validate_compat_media_paths(item.kind, &item.root_path, file_path)
            .await
            .is_err()
        {
            return (0, 0);
        }
        let root_path = item.root_path.clone();
        let file_path = file_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            inspect_verified_sync_file(&root_path, &file_path, declared_size)
        })
        .await
        .unwrap_or((0, 0))
    }

    /// Compare against the current library before touching the destination.
    /// Unknown mappings stay active. Overlap can block a downgrade, while only
    /// complete coverage can justify superseding a file.
    pub(crate) async fn plan_replacements(
        &self,
        item: &CatalogItem,
        incoming: &MediaFileDetailsRow,
        profile: &ArrQualityProfile,
        cf_score: i32,
    ) -> Result<Vec<CoveredFile>> {
        let mut covered = Vec::new();
        let next: QualityModel = serde_json::from_value(incoming.quality_json.clone())
            .map_err(|e| MonarrError::Parse(e.to_string()))?;
        let next_px = next.quality.resolution_px();
        if let Ok(Some(resolution)) = crate::STORAGE_IMPORT.try_with(|target| *target) {
            if next_px != resolution.px() || self.storage_resolution().await? != Some(resolution) {
                return Err(MonarrError::Policy(
                    "Storage replacement target changed".into(),
                ));
            }
            return Ok(covered);
        }
        if next_px == 0 || (item.kind == MediaKind::Tv && incoming.node_ids.is_empty()) {
            return Ok(covered);
        }
        // The storage workflow needs both copies visible until the separate
        // cleanup pass has verified the replacement and all seeding obligations.
        let storage = self.storage_resolution().await?;
        let protects = |key: &str| {
            item.metadata_json
                .get(key)
                .is_some_and(|v| v.as_bool() != Some(false))
        };
        let dual = item
            .metadata_json
            .get("allow_dual_version")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let keep = ["keep_original", "keep_existing", "keep_versions"]
            .iter()
            .any(|key| protects(key));
        let formats = self.load_custom_formats_for(item.kind).await;
        let mut details: HashMap<_, _> = self
            .db
            .list_media_file_details_for_item(&item.id)
            .await?
            .into_iter()
            .map(|d| (d.media_file_id.clone(), d))
            .collect();
        for file in self.db.list_media_files(Some(item.id.clone())).await? {
            let Some(old) = details.remove(&file.id) else {
                continue;
            };
            let overlaps = match item.kind {
                MediaKind::Movie => old.node_ids == incoming.node_ids,
                MediaKind::Tv => old.node_ids.iter().any(|id| incoming.node_ids.contains(id)),
                _ => false,
            };
            if !overlaps
                || old.edition != incoming.edition
                || !same_languages(&old.languages_json, &incoming.languages_json)
            {
                continue;
            }
            let Ok(current) = serde_json::from_value::<QualityModel>(old.quality_json.clone())
            else {
                continue;
            };
            let old_px = current.quality.resolution_px();
            if old_px == 0
                || (dual && (old_px >= 2160) != (next_px >= 2160))
                || !verified_file(&file)
            {
                continue;
            }
            if storage.is_some_and(|target| {
                next_px != old_px && (next_px == target.px() || old_px == target.px())
            }) {
                continue;
            }
            let rank = profile.compare_quality(next.quality, current.quality);
            if rank.is_lt()
                || (rank.is_eq() && next_px < old_px)
                || (next.quality == current.quality && next.revision < current.revision)
            {
                return Err(MonarrError::Policy(format!(
                    "late downgrade held, active file {} has better quality",
                    file.id
                )));
            }
            let known_points = local_format_points(&old, profile, &formats);
            let current_cf = known_points.unwrap_or(file.score);
            if current == next && cf_score < current_cf {
                return Err(MonarrError::Policy(format!(
                    "late downgrade held, active file {} has better custom formats",
                    file.id
                )));
            }
            let upgrade = UpgradableSpecification::is_upgradable_with_cf_cutoff(
                profile,
                monarr_scoring::ProperDownloadTypes::PreferAndUpgrade,
                &current,
                current_cf,
                &next,
                cf_score,
                profile.effective_disk_cutoff_format_score(&formats),
            );
            if !keep
                && known_points.is_some()
                && old
                    .edition
                    .as_deref()
                    .is_none_or(|edition| !edition.trim().is_empty())
                && profile.upgrade_allowed
                && profile.is_quality_allowed(next.quality)
                && cf_score >= profile.min_format_score
                && upgrade.is_ok()
                && old.node_ids.iter().all(|id| incoming.node_ids.contains(id))
                && !has_pending_sidecars(&file.path)
                && self
                    .db
                    .verified_media_file(&file.id)
                    .await?
                    .is_some_and(|v| {
                        (v.path, v.dev, v.ino) == (file.path.clone(), file.dev, file.ino)
                    })
            {
                covered.push(CoveredFile { file, details: old });
            }
        }
        Ok(covered)
    }

    /// Last fallible import step. Only change visibility. Physical retirement
    /// and sidecar moves need recoverable staging, including for unlinked files.
    pub(crate) async fn supersede_covered_files(
        &self,
        item: &CatalogItem,
        incoming: MediaFileDetailsRow,
        covered: Vec<CoveredFile>,
        planned_profile: &ArrQualityProfile,
    ) -> Result<bool> {
        if covered.is_empty() {
            return Ok(false);
        }
        let new = self
            .db
            .verified_media_file(&incoming.media_file_id)
            .await?
            .ok_or_else(|| MonarrError::Database("imported file mapping disappeared".into()))?;
        if !verified_file(&new) {
            return Err(MonarrError::Storage(
                "imported file identity changed".into(),
            ));
        }
        // Unknown or changed policy can keep both copies. It cannot make a
        // fallback quality profile into authorization to hide an old file.
        let registered =
            resolve_quality_profile_identifier(&self.db, item.kind, &item.quality_profile).await?;
        if registered.is_none()
            && !matches!(
                item.quality_profile.trim().to_ascii_lowercase().as_str(),
                "default" | "uhd-remux" | "2160p" | "uhd" | "hd-bluray-web" | "hd-1080p"
            )
        {
            return Ok(false);
        }
        let current = self
            .resolve_arr_quality_profile(item.kind, &item.quality_profile)
            .await;
        if json!(current) != json!(planned_profile) {
            return Ok(false);
        }
        let mut confirmed = Vec::new();
        for old in covered {
            if self
                .db
                .verified_media_file(&old.file.id)
                .await?
                .is_some_and(|f| {
                    f.catalog_item_id == item.id
                        && f.path == old.file.path
                        && f.dev == old.file.dev
                        && f.ino == old.file.ino
                })
            {
                confirmed.push(old);
            }
        }
        let item_id = item.id.clone();
        let profile = item.quality_profile.clone();
        let metadata = item.metadata_json.clone();
        let kind = item.kind.as_str();
        self.db
            .with_conn(move |conn| {
                let db_error = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let tx = conn.transaction().map_err(db_error)?;
                let active = |f: &MediaFileEntry, d: &MediaFileDetailsRow| {
                    tx.query_row(
                        "SELECT EXISTS (
                       SELECT 1 FROM media_files f
                       JOIN media_file_details d ON d.media_file_id = f.id
                       JOIN catalog_items c ON c.id = f.catalog_item_id
                       WHERE c.id = ?1 AND f.id = ?2 AND f.superseded = 0 AND f.path = ?3
                       AND f.dev = ?4 AND f.ino = ?5 AND f.size_bytes = ?6
                       AND d.node_ids_json = ?7 AND d.quality_json = ?8 AND d.edition IS ?9
                       AND d.languages_json = ?10 AND d.updated_at = ?11
                       AND f.score = ?12 AND d.custom_formats_json = ?13 AND c.kind = ?14)",
                        params![
                            item_id,
                            f.id,
                            f.path.to_string_lossy(),
                            f.dev as i64,
                            f.ino as i64,
                            f.size_bytes as i64,
                            json!(d.node_ids).to_string(),
                            d.quality_json.to_string(),
                            d.edition,
                            d.languages_json.to_string(),
                            d.updated_at.to_rfc3339(),
                            f.score,d.custom_formats_json.to_string(),kind
                        ],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(db_error)
                };
                if !verified_file(&new) || !active(&new, &incoming)? {
                    return Err(MonarrError::Policy(
                        "import mapping changed during upgrade".into(),
                    ));
                }
                // The copy can take minutes. A metadata refresh meanwhile is harmless, but
                // a new profile or keep rule leaves both copies in place.
                let (stored_profile, stored_meta) = tx
                    .query_row(
                        "SELECT quality_profile, metadata_json FROM catalog_items WHERE id = ?1",
                        params![item_id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .map_err(db_error)?;
                let stored_meta: Value = serde_json::from_str(&stored_meta)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if stored_profile != profile || replacement_rules(&stored_meta) != replacement_rules(&metadata)
                {
                    return Ok(false);
                }
                let mut changed = false;
                for old in confirmed {
                    if old.file.id != new.id
                        && old.file.path != new.path
                        && verified_file(&old.file)
                        && !has_pending_sidecars(&old.file.path)
                        && active(&old.file, &old.details)?
                        && !tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM media_file_details d, json_each(d.node_ids_json) j
                             LEFT JOIN catalog_nodes n ON n.id=j.value AND n.catalog_item_id=?2
                             WHERE d.media_file_id=?1 AND (n.id IS NULL OR
                               coalesce(json_extract(n.domain_meta_json,'$.keep_original'),0)<>0 OR
                               coalesce(json_extract(n.domain_meta_json,'$.keep_existing'),0)<>0 OR
                               coalesce(json_extract(n.domain_meta_json,'$.keep_versions'),0)<>0))",
                            params![old.file.id,item_id], |r|r.get::<_,bool>(0)).map_err(db_error)?
                        && !tx.query_row("SELECT EXISTS(SELECT 1 FROM subtitle_tracks WHERE media_file_id=?1)",
                            params![old.file.id],|r| r.get::<_,bool>(0)).map_err(db_error)?
                    {
                        changed |= tx
                            .execute(
                                "UPDATE media_files SET superseded = 1 WHERE id = ?1",
                                params![old.file.id],
                            )
                            .map_err(db_error)?
                            == 1;
                    }
                }
                if changed {
                    tx.execute("UPDATE import_effects SET is_upgrade=1 WHERE media_file_id=?1 AND state='reserved'",
                        params![new.id]).map_err(db_error)?;
                }
                tx.commit().map_err(db_error)?;
                Ok(changed)
            })
            .await
    }

    /// Map a single file path inside a completed download to target node IDs & import cleanly
    /// while preserving hardlinked/HnR-locked existing files on upgrade (Tier-0B invariant).
    pub(crate) async fn import_file_with_nodes_and_safety(
        &self,
        item_id: &str,
        source_path: &Path,
        release_title: &str,
        source_info_hash: Option<String>,
        explicit_node_ids: &[String],
    ) -> Result<crate::MediaImportResult> {
        let mut item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;

        if monarr_db::CatalogCoverage::supports(item.kind) {
            return self
                .import_catalog_occurrences(
                    item_id,
                    source_path,
                    release_title,
                    source_info_hash,
                    explicit_node_ids,
                )
                .await;
        }

        #[cfg(feature = "movies")]
        if item.kind == MediaKind::Movie {
            return Box::pin(self.import_movie_with_nodes(
                item_id,
                source_path,
                release_title,
                source_info_hash,
                None,
                explicit_node_ids,
            ))
            .await;
        }

        let (is_tv, is_movie) = (item.kind == MediaKind::Tv, item.kind == MediaKind::Movie);
        #[cfg(not(feature = "tv"))]
        if is_tv {
            return Err(MonarrError::ModuleUnavailable("media-tv".into()));
        }
        #[cfg(not(feature = "movies"))]
        if is_movie {
            return Err(MonarrError::ModuleUnavailable("media-movies".into()));
        }
        let _ = (is_tv, is_movie);

        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let nodes = self.db.list_catalog_nodes(item_id).await?;
        let profile = self
            .resolve_arr_quality_profile(item.kind, &item.quality_profile)
            .await;
        #[cfg(feature = "tv")]
        let custom_formats = self.load_custom_formats_for(item.kind).await;
        let source_stamp = self.catalog_source(item.kind, source_path).await?;
        let mediainfo = if item.kind == MediaKind::Tv {
            self.probe_mediainfo_with_manager_admission(source_path)
                .await
                .ok()
        } else {
            None
        };
        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let mi_tokens = mediainfo.as_ref().map(MediaInfoTokens::from_summary);

        #[cfg_attr(not(feature = "tv"), allow(unused_variables))]
        let (
            resolved_nodes,
            qm,
            cf_names,
            cf_score,
            release_group,
            edition,
            langs_json,
            planned_dest,
            season_ep_opt,
        ) = match item.kind {
            #[cfg(feature = "tv")]
            MediaKind::Tv => {
                let meta = SonarrSeriesMeta::from_catalog_item(&item);
                let tvdb_id = match meta.tvdb_id {
                    Some(id) => Some(id),
                    None => self
                        .db
                        .list_external_ids(item_id)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .find(|e| e.scheme == ExternalIdScheme::Tvdb)
                        .and_then(|e| e.value.parse::<u64>().ok()),
                };
                let scene_mappings = self
                    .db
                    .list_scene_mappings(tvdb_id)
                    .await
                    .unwrap_or_default();
                let parsed = parse_episode_title(release_title);
                let matched_ids = if explicit_node_ids.is_empty() {
                    SonarrDomain::resolve_file_to_episodes(
                        &parsed,
                        &nodes,
                        &scene_mappings,
                        meta.use_scene_numbering,
                    )
                } else {
                    // For a season pack with multiple files, narrow to the file's own episode(s) if possible
                    let by_file = SonarrDomain::resolve_file_to_episodes(
                        &parsed,
                        &nodes,
                        &scene_mappings,
                        meta.use_scene_numbering,
                    );
                    if by_file.is_empty() {
                        explicit_node_ids.to_vec()
                    } else if by_file.iter().all(|id| explicit_node_ids.contains(id)) {
                        by_file
                    } else {
                        return Err(MonarrError::Policy(
                            "parsed episode nodes exceed explicit transfer binding scope".into(),
                        ));
                    }
                };
                let target_eps: Vec<CatalogNode> = nodes
                    .iter()
                    .filter(|n| matched_ids.contains(&n.id))
                    .cloned()
                    .collect();
                let season_opt = target_eps
                    .first()
                    .and_then(|n| n.index_number)
                    .or_else(|| parsed.season_numbers.first().copied());
                let episode_opt = target_eps
                    .first()
                    .and_then(|n| n.secondary_index)
                    .or_else(|| parsed.episode_numbers.first().copied());
                let naming = self.load_sonarr_naming().await;
                let cf_input = CustomFormatInput {
                    release_title: release_title.to_string(),
                    release_group: parsed.release_group.clone(),
                    quality: parsed.quality.clone(),
                    edition: None,
                    languages: parsed.languages.clone(),
                    original_language: None,
                    indexer_flags: IndexerFlags::default(),
                    size_bytes: std::fs::metadata(source_path).map(|m| m.len()).unwrap_or(0),
                    release_type: parsed.release_type,
                    year: None,
                };
                let matched_cfs = calculate_matching_custom_formats(&custom_formats, &cf_input);
                let cf_score = profile.calculate_custom_format_score(&matched_cfs);
                let rename_cf_names = custom_format_names_for_renaming(matched_cfs.iter().copied());
                let dest = plan_sonarr_import_path_with_mediainfo(
                    &item,
                    &target_eps,
                    source_path,
                    &naming,
                    release_title,
                    &rename_cf_names,
                    mi_tokens.as_ref(),
                );
                (
                    matched_ids,
                    parsed.quality,
                    matched_cfs
                        .iter()
                        .map(|c| c.name.clone())
                        .collect::<Vec<_>>(),
                    cf_score,
                    parsed.release_group,
                    None,
                    serde_json::to_value(&parsed.languages).unwrap_or_default(),
                    Some(dest),
                    Some((season_opt, episode_opt)),
                )
            }
            _ => (
                explicit_node_ids.to_vec(),
                QualityModel::default(),
                Vec::<String>::new(),
                0,
                None::<String>,
                None::<String>,
                json!([]),
                None::<PathBuf>,
                None::<(Option<i32>, Option<i32>)>,
            ),
        };

        let mut details = MediaFileDetailsRow {
            media_file_id: String::new(),
            node_ids: resolved_nodes.clone(),
            quality_json: json!(qm),
            custom_formats_json: json!(cf_names),
            release_group,
            scene_name: Some(release_title.to_string()),
            edition,
            languages_json: langs_json,
            original_file_path: Some(source_path.to_string_lossy().to_string()),
            updated_at: Utc::now(),
        };
        let covered = self
            .plan_replacements(&item, &details, &profile, cf_score)
            .await?;

        let eval_override = (item.kind == MediaKind::Tv).then(|| {
            let mut parsed = monarr_scoring::parse_release(release_title);
            parsed.quality = Some(qm.clone());
            parsed.quality_label = qm.quality.title().to_string();
            let base_quality_score = profile
                .get_index(qm.quality, true)
                .index
                .saturating_mul(100);
            monarr_scoring::ScoreExplanation {
                policy_revision: None,
                parsed,
                profile: profile.name.clone(),
                accepted: true,
                meets_cutoff: !UpgradableSpecification::quality_cutoff_not_met(&profile, &qm, None),
                base_quality_score,
                custom_format_score: cf_score,
                total_score: base_quality_score.saturating_add(cf_score),
                hits: Vec::new(),
                reject_reasons: Vec::new(),
            }
        });
        // Execute atomic hardlink/copy import via core method using the computed destination path.
        let defer_tv_transfer = item.kind == MediaKind::Tv && source_info_hash.is_some();
        let res = if defer_tv_transfer {
            crate::DEFER_TRANSFER_FINISH
                .scope(
                    (),
                    self.import_file_core(
                        item_id,
                        source_path,
                        release_title,
                        source_info_hash.clone(),
                        planned_dest,
                        eval_override,
                        season_ep_opt,
                        mediainfo,
                        item.kind != MediaKind::Tv,
                        Some(source_stamp),
                    ),
                )
                .await?
        } else {
            self.import_file_core(
                item_id,
                source_path,
                release_title,
                source_info_hash.clone(),
                planned_dest,
                eval_override,
                season_ep_opt,
                mediainfo,
                item.kind != MediaKind::Tv,
                Some(source_stamp),
            )
            .await?
        };

        details.media_file_id = res.media_file_id.clone();
        self.db.upsert_media_file_details(&details).await?;

        // Update linked episode nodes status + accurate quality cutoff_met, then recompute TV item status!
        // The snapshots above can be minutes old, so write only the columns an import owns.
        let now = Utc::now();
        if !resolved_nodes.is_empty() {
            let cutoff_met = !UpgradableSpecification::quality_cutoff_not_met(&profile, &qm, None);
            let owner = item.id.clone();
            let ids = json!(resolved_nodes).to_string();
            self.db
                .with_conn(move |conn| {
                    conn.execute(
                        "UPDATE catalog_nodes
                         SET status = 'available', cutoff_met = ?3, updated_at = ?4
                         WHERE catalog_item_id = ?1 AND id IN (SELECT value FROM json_each(?2))
                           AND NOT EXISTS (SELECT 1 FROM catalog_items
                                           WHERE id = ?1 AND monarr_restricted_kind(kind))",
                        params![owner, ids, cutoff_met, now.to_rfc3339()],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await?;
        }
        #[cfg(feature = "tv")]
        if item.kind == MediaKind::Tv {
            let current = self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
            if current.quality_profile != item.quality_profile {
                // The verdict above came from the profile the import started with.
                monarr_scoring::refresh_tv_series_cutoffs(&self.db, item_id).await?;
            }
            item.monitored = current.monitored;
            let nodes = self.db.list_catalog_nodes(item_id).await?;
            let status = if nodes.is_empty() {
                "available"
            } else {
                SonarrDomain::compute_tv_item_status(&nodes, item.monitored, now)
            };
            item.status = status.to_string();
            item.updated_at = now;
            let owner = item.id.clone();
            self.db
                .with_conn(move |conn| {
                    Database::set_catalog_item_status_conn(conn, &owner, status, now)
                })
                .await?;
            let release_group = details.release_group.clone();
            let is_upgrade = self
                .supersede_covered_files(&item, details, covered, &profile)
                .await?;
            if source_info_hash.is_none() {
                self.finish_manual_import(&item, source_path, &res.media_file_id)
                    .await?;
            } else if let Some(ref hash) = source_info_hash {
                self.finish_transfer_import(&item, hash, source_path, &res.media_file_id)
                    .await?;
            }
            let (season, episode) = season_ep_opt.unwrap_or_default();
            let event = MonarrEvent::FileImported {
                catalog_item_id: item.id,
                kind: item.kind,
                source_path: source_path.to_path_buf(),
                dest_path: res.dest_path.clone(),
                hardlinked: res.hardlinked,
                media_file_id: Some(res.media_file_id.clone()),
                is_upgrade,
                quality_label: Some(res.quality_label.clone()),
                release_group,
                custom_format_score: Some(cf_score),
                season,
                episode,
                at: now,
            };
            self.db.record_import_event(&event).await?;
            self.events.publish(event);
        }
        Ok(res)
    }
}

#[cfg(feature = "tv")]
pub(crate) fn plan_sonarr_import_path_with_mediainfo(
    item: &CatalogItem,
    target_episodes: &[CatalogNode],
    source_path: &Path,
    naming: &SonarrNamingConfig,
    release_title: &str,
    custom_formats: &[String],
    mediainfo: Option<&MediaInfoTokens>,
) -> PathBuf {
    let meta = SonarrSeriesMeta::from_catalog_item(item);
    let parsed = parse_episode_title(release_title);
    let ext = source_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mkv");
    let season_number = target_episodes
        .first()
        .and_then(|n| n.index_number)
        .or_else(|| parsed.season_numbers.first().copied())
        .unwrap_or(1);
    let episode_numbers = if target_episodes.is_empty() {
        if parsed.episode_numbers.is_empty() {
            vec![1]
        } else {
            parsed.episode_numbers.clone()
        }
    } else {
        target_episodes
            .iter()
            .filter_map(|n| n.secondary_index)
            .collect()
    };
    let episode_title = target_episodes
        .first()
        .map(|n| n.title.clone())
        .unwrap_or_else(|| format!("Episode {}", episode_numbers.first().copied().unwrap_or(1)));
    let air_date = target_episodes
        .first()
        .and_then(SonarrDomain::episode_air_date)
        .map(|date| date.to_string())
        .or(parsed.air_date.clone());

    let base_root = item
        .metadata_json
        .get("root_folder_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let norm_title = normalize_search_title(&item.title);
            let tail_matches = item
                .root_path
                .file_name()
                .and_then(|f| f.to_str())
                .is_some_and(|f| {
                    !norm_title.is_empty() && normalize_search_title(f).starts_with(&norm_title)
                });
            if tail_matches {
                item.root_path
                    .parent()
                    .unwrap_or(&item.root_path)
                    .to_path_buf()
            } else {
                item.root_path.clone()
            }
        });
    let meta_abs: Vec<i32> = target_episodes
        .iter()
        .filter_map(|ep| SonarrEpisodeMeta::from_node(ep).absolute_episode_number)
        .collect();
    let absolute_numbers = if meta_abs.is_empty() {
        parsed.absolute_episode_numbers
    } else {
        meta_abs
    };
    build_sonarr_episode_path_with_mediainfo(
        &base_root,
        naming,
        &SonarrRenameContext {
            series_title: item.title.clone(),
            series_year: item.year,
            imdb_id: meta.imdb_id,
            tvdb_id: meta.tvdb_id,
            tmdb_id: meta.tmdb_id,
            season_number,
            episode_numbers,
            absolute_numbers,
            episode_title,
            air_date,
            is_daily: meta.series_type == SeriesType::Daily,
            is_anime: meta.series_type == SeriesType::Anime,
            flatten_season_folder: !meta.season_folder,
            quality: parsed.quality,
            release_group: parsed.release_group,
            custom_formats: custom_formats.to_vec(),
            original_filename: source_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string(),
        },
        mediainfo,
        ext,
    )
}

fn is_subtitle_sidecar_ext_for_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx" | "sup" | "smi"
            )
        })
}

/// The item settings that decide whether an import may hide an older copy.
fn replacement_rules(metadata: &Value) -> [Option<&Value>; 4] {
    [
        "keep_original",
        "keep_existing",
        "keep_versions",
        "allow_dual_version",
    ]
    .map(|key| metadata.get(key))
}

fn has_pending_sidecars(video_path: &Path) -> bool {
    let (Some(stem), Some(parent)) = (
        video_path.file_stem().and_then(|s| s.to_str()),
        video_path.parent(),
    ) else {
        return true;
    };
    let Ok(mut rd) = std::fs::read_dir(parent) else {
        return true;
    };
    let prefix = format!("{stem}.");
    rd.any(|entry| match entry {
        Err(_) => true,
        Ok(entry) => {
            entry.path() != video_path && entry.file_name().to_string_lossy().starts_with(&prefix)
        }
    })
}

pub(crate) fn parse_quality_definition_v3(
    v: &Value,
    kind: MediaKind,
    now: DateTime<Utc>,
) -> Option<QualityDefinitionRow> {
    let quality_id = v
        .pointer("/quality/id")
        .and_then(Value::as_u64)
        .or_else(|| v.get("id").and_then(Value::as_u64))?;
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .or_else(|| v.pointer("/quality/name").and_then(Value::as_str))
        .unwrap_or("Unknown")
        .trim()
        .to_string();
    let min_size = v.get("minSize").and_then(Value::as_f64).unwrap_or(0.0);
    let max_size = v.get("maxSize").and_then(Value::as_f64).unwrap_or(0.0);
    let preferred_size = v
        .get("preferredSize")
        .and_then(Value::as_f64)
        .unwrap_or(95.0);
    Some(QualityDefinitionRow {
        kind,
        quality_id: u32::try_from(quality_id).ok()?,
        title,
        min_size,
        max_size,
        preferred_size,
        updated_at: now,
    })
}

pub(crate) fn quality_def_row_to_scoring(
    r: QualityDefinitionRow,
    kind: MediaKind,
) -> QualityDefinition {
    let q = match kind {
        MediaKind::Movie => ArrQuality::from_radarr_id(r.quality_id),
        _ => ArrQuality::from_sonarr_id(r.quality_id),
    };
    let quality = if q == ArrQuality::Unknown && !r.title.eq_ignore_ascii_case("unknown") {
        ArrQuality::from_name(&r.title)
    } else {
        q
    };
    QualityDefinition {
        quality,
        title: if r.title.is_empty() {
            quality.title().to_string()
        } else {
            r.title
        },
        weight: r.quality_id,
        min_size: Some(r.min_size),
        max_size: if r.max_size <= 0.0 {
            None
        } else {
            Some(r.max_size)
        },
        preferred_size: if r.preferred_size <= 0.0 {
            None
        } else {
            Some(r.preferred_size)
        },
        group_name: None,
    }
}

fn has_safe_contained_rel(root_path: &Path, file_path: &Path) -> bool {
    let Ok(rel) = file_path.strip_prefix(root_path) else {
        return false;
    };
    let mut saw_normal = false;
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(_) => saw_normal = true,
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => return false,
        }
    }
    saw_normal
}

fn inspect_verified_sync_file(
    root_path: &Path,
    file_path: &Path,
    declared_size: u64,
) -> (u64, u64) {
    let Ok(rel) = file_path.strip_prefix(root_path) else {
        return (0, 0);
    };
    let mut cur = root_path.to_path_buf();
    let mut parts = rel
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(p) => Some(p),
            _ => None,
        })
        .peekable();
    if parts.peek().is_none() {
        return (0, 0);
    }
    while let Some(part) = parts.next() {
        cur.push(part);
        let Ok(meta) = std::fs::symlink_metadata(&cur) else {
            return (0, 0);
        };
        if meta.file_type().is_symlink() {
            return (0, 0);
        }
        if parts.peek().is_some() {
            if !meta.is_dir() {
                return (0, 0);
            }
        } else if !meta.is_file() {
            return (0, 0);
        }
    }
    let (Ok(canon_root), Ok(canon_file)) = (
        std::fs::canonicalize(root_path),
        std::fs::canonicalize(file_path),
    ) else {
        return (0, 0);
    };
    if !canon_file.starts_with(&canon_root) || canon_file == canon_root {
        return (0, 0);
    }
    let Ok(id) = StorageEngine::inspect_file(file_path) else {
        return (0, 0);
    };
    if id.ino != 0 && id.size_bytes == declared_size {
        (id.dev, id.ino)
    } else {
        (0, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Json, Router};
    use monarr_clients::TransferRouter;
    use monarr_core::config::{ArrAppKind, ExternalClientsConfig, MediaConfig};
    use monarr_core::{EventBus, ImportMode, SecretString};
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use tempfile::tempdir;
    #[test]
    fn search_date_requires_evidence_for_the_selected_episode() {
        let now = DateTime::parse_from_rfc3339("2026-12-17T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let show = CatalogItem {
            id: "show".into(),
            kind: MediaKind::Tv,
            title: "Example".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: "/tmp/show".into(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let episode = CatalogNode {
            id: "special".into(),
            catalog_item_id: show.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(0),
            secondary_index: Some(1),
            title: "Special".into(),
            monitored: false,
            air_or_release_at: None,
            status: NodeStatus::Unmonitored,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let aired = CatalogNode {
            id: "regular".into(),
            index_number: Some(1),
            air_or_release_at: Some(now),
            ..episode.clone()
        };
        let mut nodes = vec![episode, aired];
        let check = |n: &[CatalogNode], id: Option<&str>, s: Option<i32>| {
            MediaManager::check_search_date(&show, n, id, s, now)
        };
        assert!(check(&nodes, Some("special"), None).is_err());
        nodes[0].air_or_release_at = Some(now + chrono::Duration::seconds(1));
        assert!(check(&nodes, Some("special"), None).is_err());
        assert!(check(&nodes, None, Some(0)).is_err());
        assert!(check(&nodes, None, Some(1)).is_ok());
        assert!(check(&nodes, Some("stale"), None).is_err());
        nodes[0].air_or_release_at = Some(now);
        assert!(check(&nodes, Some("special"), Some(0)).is_ok());
    }

    use tokio::net::TcpListener;

    fn test_manager(tv_root: PathBuf, movie_root: PathBuf) -> (MediaManager, Database) {
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let cfg = MediaConfig {
            tv_root,
            movie_root,
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );
        (mgr, db)
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn calendar_preserves_aliases_and_only_groups_identical_airings() -> Result<()> {
        let dir = tempdir().unwrap();
        let (manager, db) = test_manager(dir.path().join("tv"), dir.path().join("movies"));
        let now = Utc::now();
        // Same title and number alone must never hide a distinct broadcast.
        for (id, tvdb, episode, status) in [
            ("fs:tv:one", 1, 10, NodeStatus::Available),
            ("sonarr:one", 1, 10, NodeStatus::Wanted),
            ("sonarr:two", 2, 10, NodeStatus::Wanted),
            ("sonarr:three", 1, 11, NodeStatus::Wanted),
        ] {
            db.upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind: MediaKind::Tv,
                title: id.into(),
                year: None,
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().join(id),
                status: "wanted".into(),
                metadata_json: json!({"tvdb_id": tvdb}),
                created_at: now,
                updated_at: now,
            })
            .await?;
            db.upsert_catalog_nodes_batch(&[CatalogNode {
                id: format!("{id}:s07e11"),
                catalog_item_id: id.into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(7),
                secondary_index: Some(11),
                title: "Farm Animals".into(),
                monitored: true,
                air_or_release_at: Some(now),
                status,
                cutoff_met: false,
                domain_meta: json!({"tvmaze_episode_id": episode}),
                created_at: now,
                updated_at: now,
            }])
            .await?;
        }
        let cal = manager.get_calendar_events(None, None, false).await?;
        let events = cal["items"].as_array().unwrap();
        assert_eq!(events.len(), 4);
        let aliases: Vec<_> = events
            .iter()
            .filter(|ev| ev.get("calendar_alias_of").is_some())
            .collect();
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0]["node_id"], "sonarr:one:s07e11");
        assert_eq!(aliases[0]["calendar_alias_of"], "fs:tv:one:s07e11");
        Ok(())
    }

    #[tokio::test]
    async fn deep_sync_populates_verified_file_identity_and_keeps_zero_for_invalid_controls() {
        let dir = tempdir().unwrap();
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let outside_dir = dir.path().join("outside");
        let show_dir = tv_root.join("Severance");
        let season_dir = show_dir.join("Season 01");
        let movie_dir = movie_root.join("Arrival (2016)");
        let other_movie_dir = movie_root.join("Other (2020)");
        std::fs::create_dir_all(&season_dir).unwrap();
        std::fs::create_dir_all(&movie_dir).unwrap();
        std::fs::create_dir_all(&other_movie_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let ep_ok = season_dir.join("Severance - S01E01.mkv");
        let ep_wrong_size = season_dir.join("Severance - S01E02.mkv");
        let ep_absent = season_dir.join("Severance - S01E03.mkv");
        let ep_other_root = tv_root.join("OtherShow/Season 01/Other - S01E01.mkv");
        std::fs::create_dir_all(ep_other_root.parent().unwrap()).unwrap();
        std::fs::write(&ep_ok, b"valid-episode-bytes").unwrap();
        std::fs::write(&ep_wrong_size, b"wrong-size").unwrap();
        std::fs::write(&ep_other_root, b"other-show-bytes").unwrap();

        let mv_ok = movie_dir.join("Arrival (2016).mkv");
        let mv_outside = outside_dir.join("Escaped.mkv");
        std::fs::write(&mv_ok, b"arrival-movie-bytes").unwrap();
        std::fs::write(&mv_outside, b"escaped-movie-bytes").unwrap();

        #[cfg(unix)]
        let ep_symlink = {
            let link_path = season_dir.join("Severance - S01E04.mkv");
            std::os::unix::fs::symlink(&mv_outside, &link_path).unwrap();
            link_path
        };

        let ep_ok_id = StorageEngine::inspect_file(&ep_ok).unwrap();
        let mv_ok_id = StorageEngine::inspect_file(&mv_ok).unwrap();

        let mut epfiles_payload = vec![
            json!({
                "id": 101,
                "path": ep_ok.to_string_lossy(),
                "size": ep_ok_id.size_bytes,
                "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
            }),
            json!({
                "id": 102,
                "path": ep_wrong_size.to_string_lossy(),
                "size": 999999,
                "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
            }),
            json!({
                "id": 103,
                "path": ep_absent.to_string_lossy(),
                "size": 1234,
                "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
            }),
            json!({
                "id": 104,
                "path": ep_other_root.to_string_lossy(),
                "size": std::fs::metadata(&ep_other_root).unwrap().len(),
                "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
            }),
            json!({
                "id": 105,
                "relativePath": "../OtherShow/Season 01/Other - S01E01.mkv",
                "size": std::fs::metadata(&ep_other_root).unwrap().len(),
                "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
            }),
        ];
        #[cfg(unix)]
        epfiles_payload.push(json!({
            "id": 106,
            "path": ep_symlink.to_string_lossy(),
            "size": std::fs::metadata(&mv_outside).unwrap().len(),
            "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
        }));

        let (mgr, db) = test_manager(tv_root.clone(), movie_root.clone());
        let now = Utc::now();
        let tv_item = CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mv_item = CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tmdb:329865".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: movie_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let unconfigured_mv_item = CatalogItem {
            id: "radarr:999999".into(),
            kind: MediaKind::Movie,
            title: "Escaped".into(),
            year: Some(2020),
            external_id: Some("tmdb:999999".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: outside_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_items_batch(&[
            tv_item.clone(),
            mv_item.clone(),
            unconfigured_mv_item.clone(),
        ])
        .await
        .unwrap();

        let episodes_by_series = HashMap::from([(1_u64, Vec::new())]);
        let episode_files_by_series = HashMap::from([(1_u64, epfiles_payload)]);
        mgr.sync_sonarr_series_deep(
            &HashMap::new(),
            &[json!({ "id": 1, "tvdbId": 371980, "seasons": [] })],
            std::slice::from_ref(&tv_item),
            &episodes_by_series,
            &episode_files_by_series,
        )
        .await
        .unwrap();

        let radarr_src = ArrSourceConfig {
            id: "radarr-main".into(),
            name: "Radarr".into(),
            kind: ArrAppKind::Radarr,
            url: String::new(),
            api_key: SecretString::new(""),
            enabled: true,
            sync_indexers: false,
            sync_library: true,
        };
        mgr.sync_radarr_movies_deep(
            &radarr_src,
            &HashMap::new(),
            &[
                json!({
                    "id": 2,
                    "tmdbId": 329865,
                    "movieFile": {
                        "id": 201,
                        "path": mv_ok.to_string_lossy(),
                        "size": mv_ok_id.size_bytes,
                        "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
                    }
                }),
                json!({
                    "id": 3,
                    "tmdbId": 999999,
                    "movieFile": {
                        "id": 202,
                        "path": mv_outside.to_string_lossy(),
                        "size": std::fs::metadata(&mv_outside).unwrap().len(),
                        "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
                    }
                }),
            ],
            &[mv_item.clone(), unconfigured_mv_item.clone()],
            &[],
            &[],
        )
        .await
        .unwrap();

        let files = db.list_media_files(None).await.unwrap();
        let by_id = |id: &str| files.iter().find(|f| f.id == id).unwrap();

        let f_ep_ok = by_id("sonarr:ef:101");
        assert_eq!((f_ep_ok.dev, f_ep_ok.ino), (ep_ok_id.dev, ep_ok_id.ino));
        assert_ne!(f_ep_ok.ino, 0);

        for zero_id in ["sonarr:ef:102", "sonarr:ef:103"] {
            let f = by_id(zero_id);
            assert_eq!((f.dev, f.ino), (0, 0), "{zero_id} must remain (0, 0)");
        }
        // Out-of-root and parent-traversal paths are skipped during deep sync (MP-P2-23).
        for skipped_id in ["sonarr:ef:104", "sonarr:ef:105"] {
            assert!(
                files.iter().all(|f| f.id != skipped_id),
                "{skipped_id} must be skipped as out-of-root/traversal"
            );
        }
        // Out-of-root movie under its own configured outside_dir keeps (0, 0).
        let f_mv_out = by_id("radarr:mf:202:radarr:999999");
        assert_eq!((f_mv_out.dev, f_mv_out.ino), (0, 0));
        #[cfg(unix)]
        {
            let f_sym = by_id("sonarr:ef:106");
            assert_eq!((f_sym.dev, f_sym.ino), (0, 0));
        }

        let f_mv_ok = by_id("radarr:mf:201:radarr:329865");
        assert_eq!((f_mv_ok.dev, f_mv_ok.ino), (mv_ok_id.dev, mv_ok_id.ino));
        assert_ne!(f_mv_ok.ino, 0);
    }

    #[tokio::test]
    async fn offline_deep_sync_ingests_episodes_tags_collections_and_exclusions_without_http() {
        let dir = tempdir().unwrap();
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let show_dir = tv_root.join("Andor");
        let season_dir = show_dir.join("Season 01");
        let movie_dir = movie_root.join("Dune (2021)");
        std::fs::create_dir_all(&season_dir).unwrap();
        std::fs::create_dir_all(&movie_dir).unwrap();

        let ep_path = season_dir.join("Andor - S01E01.mkv");
        std::fs::write(&ep_path, b"andor-s01e01-bytes").unwrap();
        let ep_id = StorageEngine::inspect_file(&ep_path).unwrap();

        let (mgr, db) = test_manager(tv_root, movie_root);
        let now = Utc::now();
        let tv_item = CatalogItem {
            id: "sonarr:500".into(),
            kind: MediaKind::Tv,
            title: "Andor".into(),
            year: Some(2022),
            external_id: Some("tvdb:390432".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_dir,
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        let mv_item = CatalogItem {
            id: "radarr:438631".into(),
            kind: MediaKind::Movie,
            title: "Dune".into(),
            year: Some(2021),
            external_id: Some("tmdb:438631".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: movie_dir,
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_items_batch(&[tv_item.clone(), mv_item.clone()])
            .await
            .unwrap();

        let tag_map = HashMap::from([(10_u64, "hdr".to_string()), (20_u64, "sci-fi".to_string())]);
        let episodes_by_series = HashMap::from([(
            7_u64,
            vec![json!({
                "id": 9001,
                "seasonNumber": 1,
                "episodeNumber": 1,
                "title": "Kassa",
                "airDate": "2022-09-20",
                "airDateUtc": "2022-09-21T01:00:00Z",
                "monitored": true,
                "hasFile": true,
                "episodeFileId": 301
            })],
        )]);
        let episode_files_by_series = HashMap::from([(
            7_u64,
            vec![json!({
                "id": 301,
                "path": ep_path.to_string_lossy(),
                "size": ep_id.size_bytes,
                "quality": { "quality": { "id": 7, "name": "Bluray-1080p" } }
            })],
        )]);

        mgr.sync_sonarr_series_deep(
            &tag_map,
            &[json!({
                "id": 7,
                "tvdbId": 390432,
                "imdbId": "tt9253284",
                "tags": [10],
                "seasons": [{ "seasonNumber": 1, "monitored": true }]
            })],
            std::slice::from_ref(&tv_item),
            &episodes_by_series,
            &episode_files_by_series,
        )
        .await
        .unwrap();

        let tv_nodes = db.list_catalog_nodes(&tv_item.id).await.unwrap();
        assert!(tv_nodes.iter().any(|n| n.id == "sonarr:500:s01"));
        let ep_node = tv_nodes
            .iter()
            .find(|n| n.id == "sonarr:500:s01e01")
            .unwrap();
        assert_eq!(ep_node.status, NodeStatus::Available);
        assert_eq!(ep_node.domain_meta["air_date"], "2022-09-20");
        assert_eq!(db.list_item_tags(&tv_item.id).await.unwrap(), vec!["hdr"]);
        let tv_details = db
            .list_media_file_details_for_item(&tv_item.id)
            .await
            .unwrap();
        assert_eq!(tv_details.len(), 1);
        assert_eq!(tv_details[0].node_ids, vec!["sonarr:500:s01e01"]);

        let radarr_src = ArrSourceConfig {
            id: "radarr-offline".into(),
            name: "Radarr".into(),
            kind: ArrAppKind::Radarr,
            url: "http://legacy-unused.invalid:7878".into(),
            api_key: SecretString::new("legacy-unused-key"),
            enabled: true,
            sync_indexers: false,
            sync_library: true,
        };
        mgr.sync_radarr_movies_deep(
            &radarr_src,
            &tag_map,
            &[json!({
                "id": 12,
                "tmdbId": 438631,
                "imdbId": "tt1160419",
                "tags": [20]
            })],
            std::slice::from_ref(&mv_item),
            &[json!({
                "tmdbId": 726871,
                "title": "Dune Collection",
                "monitored": true,
                "rootFolderPath": "/movies"
            })],
            &[json!({
                "tmdbId": 999001,
                "movieTitle": "Excluded Film",
                "movieYear": 2020
            })],
        )
        .await
        .unwrap();

        assert_eq!(
            db.list_item_tags(&mv_item.id).await.unwrap(),
            vec!["sci-fi"]
        );
        let mv_ext = db.list_external_ids(&mv_item.id).await.unwrap();
        assert!(mv_ext
            .iter()
            .any(|e| e.scheme == ExternalIdScheme::Tmdb && e.value == "438631"));
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn movie_interactive_search_skips_text_fallback_after_id_hits_and_deduplicates_candidates(
    ) -> Result<()> {
        use monarr_core::config::{IndexerConfig, IndexerKind};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let dir = tempdir()?;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let pub_date = (Utc::now() - Duration::minutes(10)).to_rfc2822();
        let imax_hash = "5555666677778888555566667777888855556666";
        let body = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Arrival.2016.IMAX.1080p.WEB-DL.DDP5.1.H.264-GRP2</title>
                    <guid>rel-imax</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{imax_hash}</link>
                    <enclosure url="magnet:?xt=urn:btih:{imax_hash}" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                </item>
            </channel></rss>"#
        );

        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                let body = body.clone();
                async move { body }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let idx = IndexerConfig {
            id: "ptp".into(),
            name: "PTP".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/api"),
            api_key: Some(SecretString::new("ptp-key")),
            enabled: true,
            requests_per_minute: 120,
            burst: 30,
            categories: vec![2000],
            ignore_env_proxy: Some(true),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("movies"),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[idx], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "arrival".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("movies/Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 329865,
                "imdb_id": "tt2543164",
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
                "runtime": 116
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let report = mgr
            .interactive_search(
                "arrival",
                InteractiveSearchRequest {
                    user_invoked: Some(false),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(report.total_results, 1);
        assert_eq!(report.approved_count, 1);

        // The prefilled title adds no refinement. Keep ID-first lookup and
        // avoid spending a second request on the same title.
        let title_report = mgr
            .interactive_search(
                "arrival",
                InteractiveSearchRequest {
                    user_invoked: Some(false),
                    query: Some("Arrival".into()),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(title_report.total_results, 1);
        assert_eq!(title_report.approved_count, 1);

        // A distinct refinement still exercises text + ID deduplication.
        let custom_report = mgr
            .interactive_search(
                "arrival",
                InteractiveSearchRequest {
                    user_invoked: Some(false),
                    query: Some("Arrival IMAX".into()),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert_eq!(custom_report.total_results, 1);
        assert_eq!(custom_report.approved_count, 1);

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn list_activity_queue_filters_restricted_and_preserves_unlinked_and_fails_closed(
    ) -> Result<()> {
        use axum::http::StatusCode;
        use monarr_core::config::QbittorrentConfig;

        let dir = tempdir()?;
        let torrents_payload = json!([
            {
                "hash": "aabb112200000000000000000000000000000001",
                "name": "Visible.Movie.2024.1080p.WEB-DL.mkv",
                "state": "uploading",
                "progress": 1.0,
                "size": 1000,
                "category": "movies"
            },
            {
                "hash": "deadbeef00000000000000000000000000000002",
                "name": "Unlinked.Show.S01E01.1080p.WEB-DL.mkv",
                "state": "downloading",
                "progress": 0.5,
                "size": 2000,
                "category": "tv"
            },
            {
                "hash": "deadbeef00000000000000000000000000000003",
                "name": "Unlinked.Seeding.2024.1080p.mkv",
                "state": "uploading",
                "progress": 1.0,
                "size": 3000,
                "category": "movies"
            },
            {
                "hash": "  CCDD334400000000000000000000000000000004  ",
                "name": "Hidden.Adult.Release.2024.1080p.mkv",
                "state": "downloading",
                "progress": 0.4,
                "size": 4000,
                "category": "movies"
            },
            {
                "hash": "5566778800000000000000000000000000000005",
                "name": "Hidden.FileBinding.Release.S01E01.1080p.mkv",
                "state": "downloading",
                "progress": 0.6,
                "size": 5000,
                "category": "tv"
            },
            {
                "hash": "eeff556600000000000000000000000000000006",
                "name": "Orphan.Missing.Catalog.2024.1080p.mkv",
                "state": "downloading",
                "progress": 0.7,
                "size": 6000,
                "category": "movies"
            },
            {
                "hash": "778899aa00000000000000000000000000000007",
                "name": "Mixed.Visible.And.Hidden.2024.1080p.mkv",
                "state": "downloading",
                "progress": 0.8,
                "size": 7000,
                "category": "movies"
            }
        ]);

        let app = Router::new()
            .route(
                "/api/v2/sync/maindata",
                get(|| async { (StatusCode::NOT_FOUND, "") }),
            )
            .route(
                "/api/v2/torrents/info",
                get(move || {
                    let payload = torrents_payload.clone();
                    async move { Json(payload) }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mgr, db) = test_manager(dir.path().join("tv"), dir.path().join("movies"));
        mgr.transfers
            .replace_qbit_instances(vec![QbittorrentConfig {
                id: Some("qbit-test".into()),
                url: format!("http://{addr}"),
                username: String::new(),
                password: SecretString::new(""),
                ..Default::default()
            }])
            .await?;

        db.with_conn(|conn| {
            conn.execute_batch(
                "PRAGMA foreign_keys = OFF;
                 INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES ('movie-1','movie','Visible Movie','/movies/visible','now','now'),
                        ('adult-1','adult','Restricted Adult','/adult/one','now','now'),
                        ('xxx-1',' xxx ','Restricted XXX','/xxx/two','now','now');

                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,state,created_at,updated_at)
                 VALUES ('tb-vis','aabb112200000000000000000000000000000001','movie-1','Visible.Movie','snatched','now','now'),
                        ('tb-hid','  ccdd334400000000000000000000000000000004 ','adult-1','Hidden.Adult','snatched','now','now'),
                        ('tb-miss','eeff556600000000000000000000000000000006','missing-cat-id','Orphan.Binding','snatched','now','now'),
                        ('tb-multi-pub','778899aa00000000000000000000000000000007','movie-1','Mixed.Public','snatched','now','now'),
                        ('tb-multi-hid','778899aa00000000000000000000000000000007','adult-1','Mixed.Hidden','snatched','now','now');

                 INSERT INTO transfer_file_bindings(info_hash,file_index,relative_path,size_bytes,catalog_item_id,match_source,confidence,updated_at)
                 VALUES ('  5566778800000000000000000000000000000005 ',0,'xxx.mkv',5000,'xxx-1','exact',1.0,'now');
                 PRAGMA foreign_keys = ON;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

        let queue = mgr.list_activity_queue().await?;
        assert_eq!(queue["count"], 2);
        let hashes: Vec<&str> = queue["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["info_hash"].as_str())
            .collect();
        assert_eq!(
            hashes,
            vec![
                "aabb112200000000000000000000000000000001",
                "deadbeef00000000000000000000000000000002",
            ]
        );

        // Fail closed on DB errors rather than projecting unguarded live transfers.
        db.with_conn(|conn| {
            conn.execute_batch("DROP TABLE transfer_bindings;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
        assert!(mgr.list_activity_queue().await.is_err());

        server.abort();
        Ok(())
    }

    #[test]
    fn catalog_candidate_dedup_key_prioritizes_normalized_hash_then_scoped_id_then_anonymous_title()
    {
        let base_candidate =
            |id: &str, indexer_id: &str, protocol: &str, title: &str, info_hash: Option<&str>| {
                ReleaseCandidate {
                    id: id.to_string(),
                    indexer_id: indexer_id.to_string(),
                    indexer_name: indexer_id.to_string(),
                    title: title.to_string(),
                    download_url: format!("https://example.invalid/{id}"),
                    info_hash: info_hash.map(str::to_string),
                    size_bytes: 1_000,
                    seeders: Some(10),
                    leechers: Some(1),
                    is_freeleech: false,
                    download_volume_factor: 1.0,
                    upload_volume_factor: 1.0,
                    published_at: None,
                    categories: Vec::new(),
                    imdb_id: None,
                    tmdb_id: None,
                    tvdb_id: None,
                    protocol: protocol.to_string(),
                    extra: BTreeMap::new(),
                }
            };

        // Different stable IDs with equal title and no info_hash remain distinct.
        let id_1 = base_candidate("guid-1", "idx-a", "torrent", "Same.Title.1080p", None);
        let id_2 = base_candidate("guid-2", "idx-a", "torrent", "Same.Title.1080p", None);
        assert_ne!(
            catalog_candidate_dedup_key(&id_1),
            catalog_candidate_dedup_key(&id_2)
        );

        // True duplicate with same stable ID, indexer, and protocol collapses.
        let id_1_dup = base_candidate(
            " guid-1 ",
            " idx-a ",
            "TORRENT",
            "Same.Title.1080p",
            Some("  "),
        );
        assert_eq!(
            catalog_candidate_dedup_key(&id_1),
            catalog_candidate_dedup_key(&id_1_dup)
        );

        // Same stable ID across different indexers or protocols stays distinct.
        let id_1_other_idx = base_candidate("guid-1", "idx-b", "torrent", "Same.Title.1080p", None);
        let id_1_other_proto =
            base_candidate("guid-1", "idx-a", "usenet", "Same.Title.1080p", None);
        assert_ne!(
            catalog_candidate_dedup_key(&id_1),
            catalog_candidate_dedup_key(&id_1_other_idx)
        );
        assert_ne!(
            catalog_candidate_dedup_key(&id_1),
            catalog_candidate_dedup_key(&id_1_other_proto)
        );

        // Case-insensitive info_hash coalesces even across different IDs, indexers, and titles.
        let hash_lower = base_candidate(
            "guid-a",
            "idx-a",
            "torrent",
            "Title.One",
            Some("33333333333333333333333333333333333333aa"),
        );
        let hash_upper = base_candidate(
            "guid-b",
            "idx-b",
            "torrent",
            "Title.Two",
            Some("  33333333333333333333333333333333333333AA "),
        );
        assert_eq!(
            catalog_candidate_dedup_key(&hash_lower),
            catalog_candidate_dedup_key(&hash_upper)
        );

        // Empty IDs fall back to anonymous title scoped by indexer and protocol.
        let anon_1 = base_candidate(" ", "idx-a", "usenet", "Same.Title.1080p", None);
        let anon_1_dup = base_candidate("", "idx-a", "USENET", "Same.Title.1080p", None);
        let anon_2 = base_candidate("", "idx-a", "usenet", "Other.Title.1080p", None);
        assert_eq!(
            catalog_candidate_dedup_key(&anon_1),
            catalog_candidate_dedup_key(&anon_1_dup)
        );
        assert_ne!(
            catalog_candidate_dedup_key(&anon_1),
            catalog_candidate_dedup_key(&anon_2)
        );
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn movie_interactive_search_preserves_distinct_guids_with_same_title_and_collapses_duplicates(
    ) -> Result<()> {
        use monarr_core::config::{IndexerConfig, IndexerKind};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let dir = tempdir()?;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let pub_date = (Utc::now() - Duration::minutes(10)).to_rfc2822();
        let body = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP</title>
                    <guid>guid-1</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:1111111111111111111111111111111111111111</link>
                    <enclosure url="magnet:?xt=urn:btih:1111111111111111111111111111111111111111" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                </item>
                <item>
                    <title>Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP</title>
                    <guid>guid-1</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:1111111111111111111111111111111111111111</link>
                    <enclosure url="magnet:?xt=urn:btih:1111111111111111111111111111111111111111" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                </item>
                <item>
                    <title>Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP</title>
                    <guid>guid-2</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:2222222222222222222222222222222222222222</link>
                    <enclosure url="magnet:?xt=urn:btih:2222222222222222222222222222222222222222" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                </item>
                <item>
                    <title>Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP</title>
                    <guid>guid-hash-1</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:33333333333333333333333333333333333333aa</link>
                    <enclosure url="magnet:?xt=urn:btih:33333333333333333333333333333333333333aa" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                    <torznab:attr name="infohash" value="33333333333333333333333333333333333333aa"/>
                </item>
                <item>
                    <title>Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP</title>
                    <guid>guid-hash-2</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:4444444444444444444444444444444444444444</link>
                    <enclosure url="magnet:?xt=urn:btih:4444444444444444444444444444444444444444" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                    <torznab:attr name="infohash" value="33333333333333333333333333333333333333AA"/>
                </item>
            </channel></rss>"#
        );

        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                let body = body.clone();
                async move { body }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let idx = IndexerConfig {
            id: "ptp".into(),
            name: "PTP".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/api"),
            api_key: Some(SecretString::new("ptp-key")),
            enabled: true,
            requests_per_minute: 120,
            burst: 30,
            categories: vec![2000],
            ignore_env_proxy: Some(true),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("movies"),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[idx], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "arrival-dedup".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("movies/Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 329865,
                "imdb_id": "tt2543164",
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
                "runtime": 116
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let report = mgr
            .interactive_search(
                "arrival-dedup",
                InteractiveSearchRequest {
                    user_invoked: Some(false),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let urls: Vec<&str> = report
            .results
            .iter()
            .map(|r| r.candidate.download_url.as_str())
            .collect();
        assert_eq!(report.results.len(), 3);
        assert!(urls.contains(&"magnet:?xt=urn:btih:1111111111111111111111111111111111111111"));
        assert!(urls.contains(&"magnet:?xt=urn:btih:2222222222222222222222222222222222222222"));
        assert!(urls.contains(&"magnet:?xt=urn:btih:33333333333333333333333333333333333333aa"));
        assert!(!urls.contains(&"magnet:?xt=urn:btih:4444444444444444444444444444444444444444"));

        server.abort();
        Ok(())
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn movie_backlog_search_uses_backlog_intent_and_respects_delay_profiles() -> Result<()> {
        use monarr_core::config::{IndexerConfig, IndexerKind};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let dir = tempdir()?;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let pub_date = (Utc::now() - Duration::minutes(1)).to_rfc2822();
        let body = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP</title>
                    <guid>guid-backlog-1</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:5555555555555555555555555555555555555555</link>
                    <enclosure url="magnet:?xt=urn:btih:5555555555555555555555555555555555555555" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                </item>
            </channel></rss>"#
        );

        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                let body = body.clone();
                async move { body }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory()?;
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "arrival-backlog".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("movies/Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 329865,
                "imdb_id": "tt2543164",
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
                "runtime": 116
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let delay = DelayProfile {
            id: "movie-delay".into(),
            name: "Movie Delay".into(),
            kind: MediaKind::Movie,
            enable_usenet: true,
            enable_torrent: true,
            preferred_protocol: "torrent".into(),
            usenet_delay_mins: 60,
            torrent_delay_mins: 60,
            order: 1,
            bypass_if_highest_quality: false,
            bypass_if_above_custom_format_score: false,
            minimum_custom_format_score: 0,
            tags: Vec::new(),
        };
        db.upsert_delay_profiles_batch(&[DelayProfileRow {
            id: delay.id.clone(),
            name: delay.name.clone(),
            kind: MediaKind::Movie,
            order_index: delay.order,
            profile_json: serde_json::to_value(&delay).unwrap_or_default(),
            updated_at: now,
        }])
        .await?;

        let make_manager = |hunt_enabled: bool| -> Result<MediaManager> {
            let events = EventBus::default();
            let idx = IndexerConfig {
                id: "ptp".into(),
                name: "PTP".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}/api"),
                api_key: Some(SecretString::new("ptp-key")),
                enabled: true,
                hunt_enabled,
                requests_per_minute: 120,
                burst: 30,
                categories: vec![2000],
                ignore_env_proxy: Some(true),
                ..Default::default()
            };
            Ok(MediaManager::new(
                MediaConfig {
                    movie_root: dir.path().join("movies"),
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[idx], db.clone(), events.clone())?,
                TransferRouter::new(ExternalClientsConfig::default()),
                events,
            ))
        };

        // With hunt_enabled=false, interactive_search still queries and bypasses delay,
        // while backlog_search skips the indexer via BacklogHunt intent.
        let mgr_no_hunt = make_manager(false)?;
        let interactive_report = mgr_no_hunt
            .interactive_search("arrival-backlog", InteractiveSearchRequest::default())
            .await?;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(interactive_report.results.len(), 1);
        assert!(interactive_report.results[0].approved);
        assert!(!interactive_report.results[0].temporarily_rejected);

        let skipped_report = mgr_no_hunt
            .backlog_search("arrival-backlog", InteractiveSearchRequest::default())
            .await?;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(skipped_report.results.is_empty());
        assert!(skipped_report
            .errors
            .get("ptp")
            .is_some_and(|e| e.contains("backlog_hunt")));

        // With hunt_enabled=true, backlog_search queries with BacklogHunt and respects delay
        // profiles (temporarily_rejected=true), ignoring any user_invoked=Some(true) override.
        let mgr_hunt = make_manager(true)?;
        let backlog_report = mgr_hunt
            .backlog_search(
                "arrival-backlog",
                InteractiveSearchRequest {
                    user_invoked: Some(true),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(backlog_report.results.len(), 1);
        assert_eq!(backlog_report.approved_count, 0);
        assert!(!backlog_report.results[0].approved);
        assert!(backlog_report.results[0].temporarily_rejected);

        server.abort();
        Ok(())
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn dual_version_interactive_search_approves_hd_alongside_uhd_and_blocks_hd_downgrade(
    ) -> Result<()> {
        use monarr_core::config::{IndexerConfig, IndexerKind};

        let dir = tempdir()?;
        let pub_date = (Utc::now() - Duration::hours(2)).to_rfc2822();
        let body = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Fixture.2024.1080p.WEB-DL.DDP5.1.H.264-NTb</title>
                    <guid>guid-hd-1080p</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:1111111111111111111111111111111111111111</link>
                    <enclosure url="magnet:?xt=urn:btih:1111111111111111111111111111111111111111" length="4000000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="9902024"/>
                </item>
                <item>
                    <title>Fixture.2024.2160p.WEB-DL.DDP5.1.HEVC-NTb</title>
                    <guid>guid-uhd-2160p</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:2222222222222222222222222222222222222222</link>
                    <enclosure url="magnet:?xt=urn:btih:2222222222222222222222222222222222222222" length="12000000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="9902024"/>
                </item>
                <item>
                    <title>Fixture.2024.720p.WEB-DL.DDP5.1.H.264-NTb</title>
                    <guid>guid-hd-720p</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:3333333333333333333333333333333333333333</link>
                    <enclosure url="magnet:?xt=urn:btih:3333333333333333333333333333333333333333" length="2000000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="9902024"/>
                </item>
            </channel></rss>"#
        );

        let app = Router::new().route("/api", get(move || async move { body.clone() }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let idx = IndexerConfig {
            id: "ptp".into(),
            name: "PTP".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/api"),
            api_key: Some(SecretString::new("ptp-key")),
            enabled: true,
            requests_per_minute: 120,
            burst: 30,
            categories: vec![2000],
            ignore_env_proxy: Some(true),
            ..Default::default()
        };
        let movie_root = dir.path().join("movies");
        let item_dir = movie_root.join("Fixture (2024)");
        std::fs::create_dir_all(&item_dir)?;
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root,
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[idx], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "fixture-dual".into(),
            kind: MediaKind::Movie,
            title: "Fixture".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_dir.clone(),
            status: "available".into(),
            metadata_json: json!({
                "tmdb_id": 9902024,
                "allow_dual_version": true,
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
                "runtime": 110
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let uhd_path = item_dir.join("A-Fixture.2024.Bluray-2160p.mkv");
        std::fs::write(&uhd_path, b"uhd-bytes")?;
        let uhd_id = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-uhd".into(),
                catalog_item_id: "fixture-dual".into(),
                path: uhd_path,
                size_bytes: 20_000_000_000,
                dev: 1,
                ino: 101,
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
            scene_name: Some("Fixture.2024.2160p.BluRay-NTb".into()),
            edition: None,
            languages_json: json!(["English"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        // With 2160p on disk and no HD file yet, 1080p HD candidate is approved while
        // WEBDL-2160p is rejected against Bluray-2160p in the UHD band.
        let rep1 = mgr
            .interactive_search("fixture-dual", InteractiveSearchRequest::default())
            .await?;
        let r1080 = rep1
            .results
            .iter()
            .find(|r| r.candidate.title.contains("1080p"))
            .unwrap();
        let r2160 = rep1
            .results
            .iter()
            .find(|r| r.candidate.title.contains("2160p"))
            .unwrap();
        assert!(
            r1080.approved,
            "1080p should be approved: {:?}",
            r1080.rejections
        );
        assert!(
            !r2160.approved,
            "WEBDL-2160p should be rejected against Bluray-2160p"
        );

        // Once 1080p HD file is also on disk, a 720p HD downgrade must be rejected.
        let hd_path = item_dir.join("Z-Fixture.2024.WEBDL-1080p.mkv");
        std::fs::write(&hd_path, b"hd-bytes")?;
        let hd_id = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-hd".into(),
                catalog_item_id: "fixture-dual".into(),
                path: hd_path,
                size_bytes: 4_000_000_000,
                dev: 1,
                ino: 102,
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
            scene_name: Some("Fixture.2024.1080p.WEB-DL-NTb".into()),
            edition: None,
            languages_json: json!(["English"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        let rep2 = mgr
            .interactive_search("fixture-dual", InteractiveSearchRequest::default())
            .await?;
        let r720 = rep2
            .results
            .iter()
            .find(|r| r.candidate.title.contains("720p"))
            .unwrap();
        assert!(
            !r720.approved,
            "720p must be rejected as downgrade once 1080p exists"
        );

        // Verify list_wanted_cutoff still surfaces unmet HD band even when A-2160p sorts first.
        let wanted = mgr.list_wanted_cutoff(Some(MediaKind::Movie)).await?;
        assert_eq!(wanted["count"], 1);
        assert_eq!(wanted["items"][0]["current_quality"], "WEBDL-1080p");

        // Upgrade HD band to Remux-1080p (highest allowed HD in 'default') -> cutoff met across both bands.
        db.mark_media_file_superseded("mf-hd").await?;
        let hd_best_path = item_dir.join("Z-Fixture.2024.Remux-1080p.mkv");
        std::fs::write(&hd_best_path, b"hd-remux-bytes")?;
        let hd_best_id = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-hd-best".into(),
                catalog_item_id: "fixture-dual".into(),
                path: hd_best_path,
                size_bytes: 18_000_000_000,
                dev: 1,
                ino: 103,
                quality_label: "Remux-1080p".into(),
                score: 0,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: hd_best_id,
            node_ids: Vec::new(),
            quality_json: serde_json::to_value(QualityModel {
                quality: ArrQuality::Remux1080p,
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

        let wanted_after = mgr.list_wanted_cutoff(Some(MediaKind::Movie)).await?;
        assert_eq!(wanted_after["count"], 0);

        // Also verify uhd-remux dual-version movie with ONLY HD Webdl1080p on disk remains in
        // wanted/cutoff until a >=2160p copy fills the UHD slot, then clears once Remux2160p arrives.
        let uhd_item_dir = dir.path().join("movies/Harbor (2023)");
        std::fs::create_dir_all(&uhd_item_dir)?;
        db.upsert_catalog_item(&CatalogItem {
            id: "fixture-dual-uhd-remux".into(),
            kind: MediaKind::Movie,
            title: "Harbor".into(),
            year: Some(2023),
            external_id: None,
            monitored: true,
            quality_profile: "uhd-remux".into(),
            root_path: uhd_item_dir.clone(),
            status: "available".into(),
            metadata_json: json!({
                "tmdb_id": 9902029,
                "allow_dual_version": true,
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
                "runtime": 115
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        let only_hd_path = uhd_item_dir.join("Harbor (2023) [WEBDL-1080p].mkv");
        std::fs::write(&only_hd_path, b"only-hd")?;
        let only_hd_id = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-harbor-hd".into(),
                catalog_item_id: "fixture-dual-uhd-remux".into(),
                path: only_hd_path,
                size_bytes: 4_000_000_000,
                dev: 1,
                ino: 201,
                quality_label: "WEBDL-1080p".into(),
                score: 0,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: only_hd_id,
            node_ids: Vec::new(),
            quality_json: serde_json::to_value(QualityModel {
                quality: ArrQuality::Webdl1080p,
                ..Default::default()
            })
            .unwrap(),
            custom_formats_json: json!([]),
            release_group: Some("GRP".into()),
            scene_name: None,
            edition: None,
            languages_json: json!(["English"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;
        let wanted_only_hd = mgr.list_wanted_cutoff(Some(MediaKind::Movie)).await?;
        assert_eq!(wanted_only_hd["count"], 1);
        assert_eq!(
            wanted_only_hd["items"][0]["catalog_item_id"],
            "fixture-dual-uhd-remux"
        );

        let harbor_uhd_path = uhd_item_dir.join("Harbor (2023) [Remux-2160p].mkv");
        std::fs::write(&harbor_uhd_path, b"harbor-uhd")?;
        let harbor_uhd_id = db
            .insert_media_file(&MediaFileEntry {
                id: "mf-harbor-uhd".into(),
                catalog_item_id: "fixture-dual-uhd-remux".into(),
                path: harbor_uhd_path,
                size_bytes: 40_000_000_000,
                dev: 1,
                ino: 202,
                quality_label: "Remux-2160p".into(),
                score: 0,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: harbor_uhd_id,
            node_ids: Vec::new(),
            quality_json: serde_json::to_value(QualityModel {
                quality: ArrQuality::Remux2160p,
                ..Default::default()
            })
            .unwrap(),
            custom_formats_json: json!([]),
            release_group: Some("GRP".into()),
            scene_name: None,
            edition: None,
            languages_json: json!(["English"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;
        let wanted_both_tiers = mgr.list_wanted_cutoff(Some(MediaKind::Movie)).await?;
        assert_eq!(wanted_both_tiers["count"], 0);

        server.abort();
        Ok(())
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn interactive_search_skips_btn_text_fallback_after_id_miss() -> Result<()> {
        use axum::routing::post;
        use monarr_core::config::{IndexerConfig, IndexerKind};
        use std::sync::{Arc, Mutex};

        let seen_filters = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen_c = Arc::clone(&seen_filters);
        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<Value>| {
                let seen_c = Arc::clone(&seen_c);
                async move {
                    seen_c.lock().unwrap().push(body["params"][1].clone());
                    Json(json!({
                        "id": body["id"],
                        "result": { "results": 0 },
                        "error": null
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempdir().unwrap();
        let (mut mgr, db) = test_manager(dir.path().join("tv"), dir.path().join("movies"));
        let btn_cfg = IndexerConfig {
            id: "btn-rpc".into(),
            name: "BTN".into(),
            kind: IndexerKind::BtnJsonRpc,
            url,
            api_key: Some(SecretString::new("btn_test_secret_key")),
            enabled: true,
            requests_per_minute: 12,
            burst: 10,
            priority: 5,
            categories: vec![5000],
            max_queries_per_hour: Some(150),
            interactive_reserve: Some(30),
            hunt_enabled: true,
            ignore_env_proxy: Some(true),
            ..Default::default()
        };
        mgr.indexers = IndexerHub::from_configs(&[btn_cfg], db.clone(), EventBus::default())?;

        let now = Utc::now();
        let show = CatalogItem {
            id: "tv-miss".into(),
            kind: MediaKind::Tv,
            title: "Dexter: Resurrection".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("tv/Dexter Resurrection"),
            status: "wanted".into(),
            metadata_json: json!({ "tvdb_id": 456789 }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&show).await?;
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: show.id.clone(),
            scheme: ExternalIdScheme::Tvdb,
            value: "456789".into(),
        })
        .await?;
        db.upsert_catalog_node(&CatalogNode {
            id: "ep-s02e09".into(),
            catalog_item_id: show.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(9),
            title: "Credit Where Credit Is Due".into(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(1)),
            status: NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let report = mgr
            .interactive_search(
                &show.id,
                InteractiveSearchRequest {
                    node_id: Some("ep-s02e09".into()),
                    ..Default::default()
                },
            )
            .await?;

        assert!(report.results.is_empty());
        assert!(
            report.errors.is_empty(),
            "clean BTN ID miss must not produce rate-limit error: {:?}",
            report.errors
        );
        let filters = seen_filters.lock().unwrap().clone();
        assert!(
            filters.iter().all(|f| f.get("series").is_none()),
            "BTN must not receive text-fallback series query after ID lookup: {filters:?}"
        );
        assert_eq!(
            filters.len(),
            2,
            "expected exact ID query + series fallback only: {filters:?}"
        );

        server.abort();
        Ok(())
    }
}
