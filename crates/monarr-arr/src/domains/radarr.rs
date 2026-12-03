use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, ExternalIdRef,
    ExternalIdScheme, MediaKind, ModuleId, ReleaseCandidate, ReleaseGateStatus, SearchQuery,
};
use monarr_scoring::{
    build_radarr_movie_path, compare_decisions_descending, evaluate_download_decision,
    evaluate_release, normalize_search_title, parse_movie_title, parse_release, ArrQualityProfile,
    ComparableDecision, CustomFormat, DecisionEvaluationInput, DelayProfile, DomainDecisionContext,
    DownloadDecision, ExistingMediaSnapshot, IndexerFlags, Language, ParsedMovieInfo,
    ProperDownloadTypes, QualityProfile, RadarrNamingConfig, RadarrRenameContext, ReleaseProfile,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Upstream Radarr `MovieStatusType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovieStatusType {
    #[serde(alias = "Deleted")]
    Deleted,
    #[serde(alias = "TBA", alias = "Tba")]
    Tba,
    #[serde(alias = "Announced")]
    Announced,
    #[serde(alias = "inCinemas", alias = "in-cinemas", alias = "InCinemas")]
    InCinemas,
    #[default]
    #[serde(alias = "Released")]
    Released,
}

impl MovieStatusType {
    pub fn parse(s: &str) -> Self {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace(['-', '_'], "")
            .as_str()
        {
            "deleted" => Self::Deleted,
            "tba" => Self::Tba,
            "announced" => Self::Announced,
            "incinemas" => Self::InCinemas,
            _ => Self::Released,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Deleted => "deleted",
            Self::Tba => "tba",
            Self::Announced => "announced",
            Self::InCinemas => "in_cinemas",
            Self::Released => "released",
        }
    }
}

/// Typed Radarr movie metadata persisted in `CatalogItem.metadata_json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RadarrMovieMeta {
    #[serde(default)]
    pub tmdb_id: Option<u64>,
    #[serde(default)]
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub original_title: Option<String>,
    #[serde(default)]
    pub alternative_titles: Vec<String>,
    #[serde(default)]
    pub status: MovieStatusType,
    #[serde(default)]
    pub minimum_availability: MovieStatusType,
    #[serde(default)]
    pub in_cinemas: Option<DateTime<Utc>>,
    #[serde(default)]
    pub digital_release: Option<DateTime<Utc>>,
    #[serde(default)]
    pub physical_release: Option<DateTime<Utc>>,
    #[serde(default)]
    pub runtime: u32,
    #[serde(default)]
    pub certification: Option<String>,
    #[serde(default)]
    pub studio: Option<String>,
    #[serde(default)]
    pub overview: Option<String>,
    #[serde(default)]
    pub poster_url: Option<String>,
    #[serde(default)]
    pub fanart_url: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub collection_tmdb_id: Option<u64>,
    #[serde(default)]
    pub collection_title: Option<String>,
    #[serde(default)]
    pub original_language: Option<Language>,
}

impl RadarrMovieMeta {
    pub fn from_catalog_item(item: &CatalogItem) -> Self {
        let mut meta =
            serde_json::from_value::<Self>(item.metadata_json.clone()).unwrap_or_default();
        if meta.in_cinemas.is_none() {
            meta.in_cinemas = parse_date_opt(item.metadata_json.get("inCinemas"));
        }
        if meta.digital_release.is_none() {
            meta.digital_release = parse_date_opt(item.metadata_json.get("digitalRelease"));
        }
        if meta.physical_release.is_none() {
            meta.physical_release = parse_date_opt(item.metadata_json.get("physicalRelease"));
        }
        meta
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RadarrCandidateDecision {
    pub candidate: ReleaseCandidate,
    pub decision: DownloadDecision,
    pub title_matched: bool,
}

fn parse_date_opt(v: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    let s = v?.as_str()?;
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .ok()
                .and_then(|nd| nd.and_hms_opt(0, 0, 0))
                .map(|ndt| ndt.and_utc())
        })
}

pub struct RadarrDomain;

impl RadarrDomain {
    /// Verbatim translation of `Radarr/Movies/Movie.cs::IsAvailable(int delay = 0)`:
    /// - `TBA`/`Announced` -> always available
    /// - `InCinemas` -> `in_cinemas + delay` (or falls back like Released if unknown)
    /// - `Released` -> `min(digital_release, physical_release)` else `in_cinemas + 90 days`, plus `delay`.
    pub fn is_movie_available(meta: &RadarrMovieMeta, delay_days: i64, now: DateTime<Utc>) -> bool {
        if matches!(
            meta.minimum_availability,
            MovieStatusType::Tba | MovieStatusType::Announced
        ) {
            return true;
        }
        let min_date = if meta.minimum_availability == MovieStatusType::InCinemas {
            if let Some(ic) = meta.in_cinemas {
                ic
            } else {
                match (meta.physical_release, meta.digital_release) {
                    (Some(p), Some(d)) => p.min(d),
                    (Some(p), None) => p,
                    (None, Some(d)) => d,
                    (None, None) => return false,
                }
            }
        } else {
            match (meta.physical_release, meta.digital_release) {
                (Some(p), Some(d)) => p.min(d),
                (Some(p), None) => p,
                (None, Some(d)) => d,
                (None, None) => match meta.in_cinemas {
                    Some(ic) => ic + Duration::days(90),
                    None => return false,
                },
            }
        };
        now >= min_date + Duration::days(delay_days)
    }

    pub fn effective_release_date(meta: &RadarrMovieMeta) -> Option<DateTime<Utc>> {
        if matches!(
            meta.minimum_availability,
            MovieStatusType::Tba | MovieStatusType::Announced
        ) {
            return [meta.in_cinemas, meta.digital_release, meta.physical_release]
                .into_iter()
                .flatten()
                .min();
        }
        if meta.minimum_availability == MovieStatusType::InCinemas && meta.in_cinemas.is_some() {
            return meta.in_cinemas;
        }
        match (meta.digital_release, meta.physical_release) {
            (Some(d), Some(p)) => Some(d.min(p)),
            (Some(d), None) => Some(d),
            (None, Some(p)) => Some(p),
            (None, None) => meta.in_cinemas.map(|ic| ic + Duration::days(90)),
        }
    }

    /// Mirrors Radarr `ReleaseSearchService` / `MovieSpecification`: match by IMDb ID,
    /// TMDB ID, or cleaned title (+ original/alternative titles) with ±1 year tolerance.
    pub fn title_matches_movie(
        parsed: &ParsedMovieInfo,
        cand_imdb: Option<&str>,
        cand_tmdb: Option<u64>,
        item: &CatalogItem,
        meta: &RadarrMovieMeta,
    ) -> bool {
        if let (Some(a), Some(b)) = (
            cand_imdb.or(parsed.imdb_id.as_deref()),
            meta.imdb_id.as_deref(),
        ) {
            if a.eq_ignore_ascii_case(b) {
                return true;
            }
        }
        if let (Some(a), Some(b)) = (cand_tmdb.or(parsed.tmdb_id), meta.tmdb_id) {
            if a == b {
                return true;
            }
        }
        let year_ok = match (item.year, parsed.year) {
            (Some(ey), Some(py)) => (ey as i32 - py as i32).abs() <= 1,
            _ => true,
        };
        if !year_ok {
            return false;
        }
        let mut expected_titles = vec![normalize_search_title(&item.title)];
        if let Some(ref orig) = meta.original_title {
            expected_titles.push(normalize_search_title(orig));
        }
        for alt in &meta.alternative_titles {
            expected_titles.push(normalize_search_title(alt));
        }
        expected_titles.retain(|t| !t.is_empty());

        let parsed_titles: Vec<String> = parsed
            .movie_titles
            .iter()
            .map(|t| normalize_search_title(t))
            .filter(|t| !t.is_empty())
            .collect();
        parsed_titles.iter().any(|pt| {
            expected_titles
                .iter()
                .any(|et| pt == et || pt.contains(et) || et.contains(pt))
        })
    }

    pub fn build_radarr_search_queries(
        item: &CatalogItem,
        ids: &[ExternalIdRef],
        meta: &RadarrMovieMeta,
    ) -> Vec<SearchQuery> {
        let tmdb_id = ids
            .iter()
            .find(|e| e.scheme == ExternalIdScheme::Tmdb)
            .and_then(|e| e.value.parse::<u64>().ok())
            .or(meta.tmdb_id);
        let imdb_id = ids
            .iter()
            .find(|e| e.scheme == ExternalIdScheme::Imdb)
            .map(|e| e.value.clone())
            .or_else(|| meta.imdb_id.clone())
            .or_else(|| {
                item.external_id
                    .as_ref()
                    .filter(|s| s.starts_with("tt"))
                    .cloned()
            });
        let text = match item.year {
            Some(y) => format!("{} {y}", item.title),
            None => item.title.clone(),
        };
        vec![SearchQuery {
            text: Some(text),
            kind: Some(MediaKind::Movie),
            imdb_id,
            tmdb_id,
            categories: vec![2000, 2030, 2040, 2045, 2050, 2060],
            ..Default::default()
        }]
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_radarr_candidates(
        item: &CatalogItem,
        candidates: &[ReleaseCandidate],
        profile: &ArrQualityProfile,
        custom_formats: &[CustomFormat],
        delay_profile: &DelayProfile,
        release_profiles: &[ReleaseProfile],
        item_tags: &[String],
        blocklisted_hashes: &HashSet<String>,
        blocklisted_titles: &HashSet<String>,
        existing_disk: Option<ExistingMediaSnapshot>,
        existing_queue: Vec<ExistingMediaSnapshot>,
        availability_delay_days: i64,
        allow_hardcoded_subs: bool,
        whitelisted_hardcoded_subs: &[String],
        user_invoked_search: bool,
    ) -> Vec<RadarrCandidateDecision> {
        let meta = RadarrMovieMeta::from_catalog_item(item);
        let is_avail = Self::is_movie_available(&meta, availability_delay_days, Utc::now());
        let runtime_mins = if meta.runtime > 0 { meta.runtime } else { 110 };

        let mut out: Vec<RadarrCandidateDecision> = candidates
            .iter()
            .map(|cand| {
                let parsed = parse_movie_title(&cand.title);
                let title_matched = Self::title_matches_movie(
                    &parsed,
                    cand.imdb_id.as_deref(),
                    cand.tmdb_id,
                    item,
                    &meta,
                );
                let is_bl = cand
                    .info_hash
                    .as_ref()
                    .is_some_and(|h| blocklisted_hashes.contains(&h.to_ascii_lowercase()))
                    || blocklisted_titles.contains(&cand.title);
                let age_minutes = cand
                    .published_at
                    .map(|p| ((Utc::now() - p).num_minutes().max(0)) as f64)
                    .unwrap_or(10_000.0);
                let flags = IndexerFlags::from_torznab_factors(
                    cand.is_freeleech,
                    cand.download_volume_factor,
                    cand.upload_volume_factor,
                    &cand.extra,
                );

                let mut decision = evaluate_download_decision(&DecisionEvaluationInput {
                    release_title: cand.title.clone(),
                    protocol: cand.protocol.clone(),
                    size_bytes: cand.size_bytes,
                    seeders: cand.seeders,
                    peers: cand.leechers.map(|l| l + cand.seeders.unwrap_or(0)),
                    min_seeders: 0,
                    age_minutes,
                    indexer_id: cand.indexer_id.clone(),
                    indexer_priority: 25,
                    indexer_flags: flags,
                    blocklisted: is_bl,
                    user_invoked_search,
                    proper_preference: ProperDownloadTypes::PreferAndUpgrade,
                    profile,
                    custom_formats,
                    delay_profile,
                    release_profiles,
                    item_tags,
                    existing_disk: existing_disk.clone().into_iter().collect(),
                    existing_queue: existing_queue.clone(),
                    domain: DomainDecisionContext::Movie {
                        parsed: &parsed,
                        runtime_mins,
                        movie_is_available: is_avail,
                        availability_label: meta.minimum_availability.as_str(),
                        allow_hardcoded_subs,
                        whitelisted_hardcoded_subs: whitelisted_hardcoded_subs.to_vec(),
                        original_language: meta.original_language,
                    },
                });
                if !title_matched {
                    decision.approved = false;
                    decision
                        .rejections
                        .push(monarr_scoring::DownloadRejection::permanent(
                            monarr_scoring::DownloadRejectionReason::TitleMismatch,
                            format!(
                                "Release title '{}' does not match movie '{}'",
                                cand.title, item.title
                            ),
                        ));
                }
                RadarrCandidateDecision {
                    candidate: cand.clone(),
                    decision,
                    title_matched,
                }
            })
            .collect();

        out.sort_by(|a, b| {
            let ca = ComparableDecision {
                decision: &a.decision,
                protocol: &a.candidate.protocol,
                is_full_season: false,
                episode_count: 1,
                first_episode_number: 1,
                is_anime: false,
                indexer_priority: 25,
                seeders: a.candidate.seeders.unwrap_or(0),
                peers: a.candidate.leechers.unwrap_or(0),
                age_hours: a
                    .candidate
                    .published_at
                    .map(|p| (Utc::now() - p).num_hours().max(0) as f64)
                    .unwrap_or(48.0),
                size_bytes: a.candidate.size_bytes,
                prefer_indexer_flags: true,
            };
            let cb = ComparableDecision {
                decision: &b.decision,
                protocol: &b.candidate.protocol,
                is_full_season: false,
                episode_count: 1,
                first_episode_number: 1,
                is_anime: false,
                indexer_priority: 25,
                seeders: b.candidate.seeders.unwrap_or(0),
                peers: b.candidate.leechers.unwrap_or(0),
                age_hours: b
                    .candidate
                    .published_at
                    .map(|p| (Utc::now() - p).num_hours().max(0) as f64)
                    .unwrap_or(48.0),
                size_bytes: b.candidate.size_bytes,
                prefer_indexer_flags: true,
            };
            compare_decisions_descending(
                &ca,
                &cb,
                profile,
                delay_profile,
                ProperDownloadTypes::PreferAndUpgrade,
                true,
            )
        });
        out
    }

    pub fn plan_radarr_import_path(
        item: &CatalogItem,
        source_path: &Path,
        naming: &RadarrNamingConfig,
        release_title: &str,
        custom_formats: &[String],
    ) -> PathBuf {
        let meta = RadarrMovieMeta::from_catalog_item(item);
        let parsed = parse_movie_title(release_title);
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");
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
        build_radarr_movie_path(
            &base_root,
            naming,
            &RadarrRenameContext {
                movie_title: item.title.clone(),
                original_title: meta.original_title,
                release_year: item.year,
                imdb_id: meta.imdb_id,
                tmdb_id: meta.tmdb_id,
                edition: parsed.edition,
                certification: meta.certification,
                collection_title: meta.collection_title,
                quality: parsed.quality,
                release_group: parsed.release_group,
                custom_formats: custom_formats.to_vec(),
                original_filename: source_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string(),
            },
            ext,
        )
    }
}

impl ArrCatalogDomain for RadarrDomain {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaMovies)
            .expect("radarr metadata registered")
    }

    fn build_search_queries(
        &self,
        item: &CatalogItem,
        _node: Option<&CatalogNode>,
        ids: &[ExternalIdRef],
    ) -> Vec<SearchQuery> {
        let meta = RadarrMovieMeta::from_catalog_item(item);
        Self::build_radarr_search_queries(item, ids, &meta)
    }

    fn evaluate_candidate(
        &self,
        release_title: &str,
        profile: &str,
        _item: &CatalogItem,
    ) -> DomainScoreResult {
        let eval = evaluate_release(release_title, &QualityProfile::preset(profile));
        let mut reasons = eval.reject_reasons;
        if let Some(ref ed) = eval.parsed.edition {
            reasons.push(format!("edition detected: {ed}"));
        }
        for hit in eval.hits {
            reasons.push(format!("{}: {:+}", hit.name, hit.score));
        }
        DomainScoreResult {
            accepted: eval.accepted,
            total_score: eval.total_score,
            cutoff_met: eval.meets_cutoff,
            quality_label: eval.parsed.quality_label,
            reasons,
        }
    }

    fn plan_import_path(
        &self,
        item: &CatalogItem,
        _node: Option<&CatalogNode>,
        source_path: &Path,
        quality_label: &str,
    ) -> PathBuf {
        let safe_title = sanitize_path_segment(&item.title);
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");
        let parsed = source_path
            .file_name()
            .and_then(|f| f.to_str())
            .map(parse_release);
        let edition_suffix = parsed
            .and_then(|p| p.edition)
            .map(|e| format!(" {{edition-{e}}}"))
            .unwrap_or_default();
        let folder = match item.year {
            Some(y) => format!("{safe_title} ({y})"),
            None => safe_title,
        };
        item.root_path
            .join(&folder)
            .join(format!("{folder}{edition_suffix} [{quality_label}].{ext}"))
    }

    fn release_gate(&self, item: &CatalogItem, _node: Option<&CatalogNode>) -> ReleaseGateStatus {
        let meta = RadarrMovieMeta::from_catalog_item(item);
        let now = Utc::now();
        if Self::is_movie_available(&meta, 0, now) {
            return ReleaseGateStatus::Available;
        }
        ReleaseGateStatus::Unreleased {
            release_date: Self::effective_release_date(&meta),
            reason: format!(
                "minimum availability ({}) not yet met",
                meta.minimum_availability.as_str()
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radarr_minimum_availability_follows_exact_upstream_rules() {
        let now = Utc::now();
        let meta_tba = RadarrMovieMeta {
            minimum_availability: MovieStatusType::Announced,
            in_cinemas: Some(now + Duration::days(60)),
            ..Default::default()
        };
        assert!(RadarrDomain::is_movie_available(&meta_tba, 0, now));

        let meta_cinemas = RadarrMovieMeta {
            minimum_availability: MovieStatusType::InCinemas,
            in_cinemas: Some(now - Duration::days(3)),
            ..Default::default()
        };
        assert!(RadarrDomain::is_movie_available(&meta_cinemas, 0, now));
        assert!(!RadarrDomain::is_movie_available(&meta_cinemas, 7, now));

        // Released with only in_cinemas falls back to in_cinemas + 90 days!
        let meta_released_fallback = RadarrMovieMeta {
            minimum_availability: MovieStatusType::Released,
            in_cinemas: Some(now - Duration::days(30)),
            digital_release: None,
            physical_release: None,
            ..Default::default()
        };
        assert!(!RadarrDomain::is_movie_available(
            &meta_released_fallback,
            0,
            now
        ));

        let meta_released_old = RadarrMovieMeta {
            minimum_availability: MovieStatusType::Released,
            in_cinemas: Some(now - Duration::days(95)),
            ..Default::default()
        };
        assert!(RadarrDomain::is_movie_available(&meta_released_old, 0, now));
    }
}
