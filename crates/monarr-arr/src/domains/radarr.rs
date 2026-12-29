use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, ExternalIdRef,
    ExternalIdScheme, MediaInfoSummary, MediaKind, ModuleId, ReleaseCandidate, ReleaseGateStatus,
    SearchQuery,
};
use monarr_scoring::{
    build_radarr_movie_path, canonical_title_matches, compare_decisions_descending,
    evaluate_download_decision, evaluate_release, normalize_search_title, parse_movie_title,
    parse_release, ArrQualityProfile, ComparableDecision, CustomFormat, DecisionEvaluationInput,
    DelayProfile, DomainDecisionContext, DownloadDecision, ExistingMediaSnapshot, IndexerFlags,
    Language, ParsedMovieInfo, ProperDownloadTypes, QualityProfile, RadarrNamingConfig,
    RadarrRenameContext, ReleaseProfile,
};
use once_cell_or_std::re_mediainfo_tokens;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

mod once_cell_or_std {
    use super::*;

    pub(super) fn re_mediainfo_tokens() -> &'static Regex {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(r"\{([^{}]*MediaInfo[^{}]*)\}").unwrap())
    }

    pub(super) fn re_multipart() -> &'static Regex {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| {
            Regex::new(
                r"(?i)(?:^|[\s._\-\(\[])(cd|disc|disk|part|pt)\s*0*([1-9])(?:$|[\s._\-\)\]])",
            )
            .unwrap()
        })
    }
}

/// Canonical Radarr `MovieStatusType` re-exported from `monarr_core`.
pub type MovieStatusType = monarr_core::MovieAvailabilityStatus;

/// Radarr minimum availability enum supporting all Radarr v3/v5 wire values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MinimumAvailability {
    #[serde(alias = "tba", alias = "TBA")]
    Tba,
    #[serde(alias = "announced", alias = "Announced")]
    Announced,
    #[serde(alias = "inCinemas", alias = "in_cinemas", alias = "InCinemas")]
    InCinemas,
    #[default]
    #[serde(alias = "released", alias = "Released")]
    Released,
    #[serde(alias = "preDB", alias = "predb", alias = "PreDB", alias = "pre_db")]
    PreDb,
}

impl MinimumAvailability {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace(['-', '_'], "")
            .as_str()
        {
            "tba" => Some(Self::Tba),
            "announced" => Some(Self::Announced),
            "incinemas" => Some(Self::InCinemas),
            "released" => Some(Self::Released),
            "predb" => Some(Self::PreDb),
            _ => None,
        }
    }

    pub fn as_radarr_str(self) -> &'static str {
        match self {
            Self::Tba => "tba",
            Self::Announced => "announced",
            Self::InCinemas => "inCinemas",
            Self::Released => "released",
            Self::PreDb => "preDB",
        }
    }

    pub fn to_movie_status_type(self) -> MovieStatusType {
        match self {
            Self::Tba => MovieStatusType::Tba,
            Self::Announced => MovieStatusType::Announced,
            Self::InCinemas => MovieStatusType::InCinemas,
            Self::Released | Self::PreDb => MovieStatusType::Released,
        }
    }
}

/// Per-movie decision policy derived from `RadarrMovieMeta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovieDecisionPolicy {
    pub availability_delay_days: i64,
    pub allow_hardcoded_subs: bool,
    pub whitelisted_hardcoded_subs: Vec<String>,
}

/// Detected movie variant details (edition, multi-part, disc format, release group).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovieFileVariantInfo {
    pub edition: Option<String>,
    pub part_label: Option<String>,
    pub part_number: Option<u32>,
    pub disc_format: Option<String>,
    pub release_group: Option<String>,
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
    #[serde(default, deserialize_with = "deserialize_movie_status_type")]
    pub status: MovieStatusType,
    #[serde(
        default,
        alias = "minimumAvailability",
        deserialize_with = "deserialize_movie_status_type"
    )]
    pub minimum_availability: MovieStatusType,
    #[serde(default)]
    pub minimum_availability_raw: Option<String>,
    #[serde(default)]
    pub availability_delay_days: i64,
    #[serde(default, alias = "inCinemas")]
    pub in_cinemas: Option<DateTime<Utc>>,
    #[serde(default, alias = "digitalRelease")]
    pub digital_release: Option<DateTime<Utc>>,
    #[serde(default, alias = "physicalRelease")]
    pub physical_release: Option<DateTime<Utc>>,
    #[serde(default, alias = "runtime_mins", alias = "runtimeMins")]
    pub runtime: u32,
    #[serde(default)]
    pub certification: Option<String>,
    #[serde(default)]
    pub studio: Option<String>,
    #[serde(default)]
    pub studios: Vec<String>,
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
    #[serde(default, deserialize_with = "deserialize_opt_language")]
    pub original_language: Option<Language>,
    #[serde(default)]
    pub edition: Option<String>,
    #[serde(default)]
    pub release_group: Option<String>,
    #[serde(default)]
    pub allow_hardcoded_subs: bool,
    #[serde(default)]
    pub whitelisted_hardcoded_subs: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub vote_average: Option<f32>,
    #[serde(default)]
    pub vote_count: Option<u64>,
    #[serde(default)]
    pub popularity: Option<f32>,
}

fn parse_language_str(raw: &str) -> Option<Language> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return None;
    }
    match norm.as_str() {
        "en" | "eng" | "english" => Some(Language::English),
        "fr" | "fre" | "fra" | "french" => Some(Language::French),
        "es" | "spa" | "spanish" => Some(Language::Spanish),
        "de" | "ger" | "deu" | "german" => Some(Language::German),
        "it" | "ita" | "italian" => Some(Language::Italian),
        "da" | "dan" | "danish" => Some(Language::Danish),
        "nl" | "dut" | "nld" | "dutch" => Some(Language::Dutch),
        "ja" | "jpn" | "japanese" => Some(Language::Japanese),
        "is" | "ice" | "isl" | "icelandic" => Some(Language::Icelandic),
        "zh" | "chi" | "zho" | "chinese" => Some(Language::Chinese),
        "ru" | "rus" | "russian" => Some(Language::Russian),
        "pl" | "pol" | "polish" => Some(Language::Polish),
        "vi" | "vie" | "vietnamese" => Some(Language::Vietnamese),
        "sv" | "swe" | "swedish" => Some(Language::Swedish),
        "no" | "nor" | "norwegian" => Some(Language::Norwegian),
        "fi" | "fin" | "finnish" => Some(Language::Finnish),
        "tr" | "tur" | "turkish" => Some(Language::Turkish),
        "pt" | "por" | "portuguese" => Some(Language::Portuguese),
        "el" | "gre" | "ell" | "greek" => Some(Language::Greek),
        "ko" | "kor" | "korean" => Some(Language::Korean),
        "hu" | "hun" | "hungarian" => Some(Language::Hungarian),
        "he" | "heb" | "hebrew" => Some(Language::Hebrew),
        "lt" | "lit" | "lithuanian" => Some(Language::Lithuanian),
        "cs" | "cze" | "ces" | "czech" => Some(Language::Czech),
        "hi" | "hin" | "hindi" => Some(Language::Hindi),
        "ro" | "rum" | "ron" | "romanian" => Some(Language::Romanian),
        "th" | "tha" | "thai" => Some(Language::Thai),
        "bg" | "bul" | "bulgarian" => Some(Language::Bulgarian),
        "ar" | "ara" | "arabic" => Some(Language::Arabic),
        "uk" | "ukr" | "ukrainian" => Some(Language::Ukrainian),
        "fa" | "per" | "fas" | "persian" => Some(Language::Persian),
        "bn" | "ben" | "bengali" => Some(Language::Bengali),
        "sk" | "slo" | "slk" | "slovak" => Some(Language::Slovak),
        "lv" | "lav" | "latvian" => Some(Language::Latvian),
        "ca" | "cat" | "catalan" => Some(Language::Catalan),
        "hr" | "hrv" | "croatian" => Some(Language::Croatian),
        "sr" | "srp" | "serbian" => Some(Language::Serbian),
        "bs" | "bos" | "bosnian" => Some(Language::Bosnian),
        "et" | "est" | "estonian" => Some(Language::Estonian),
        "ta" | "tam" | "tamil" => Some(Language::Tamil),
        "id" | "ind" | "indonesian" => Some(Language::Indonesian),
        "te" | "tel" | "telugu" => Some(Language::Telugu),
        "mk" | "mac" | "mkd" | "macedonian" => Some(Language::Macedonian),
        "sl" | "slv" | "slovenian" => Some(Language::Slovenian),
        "ml" | "mal" | "malayalam" => Some(Language::Malayalam),
        "kn" | "kan" | "kannada" => Some(Language::Kannada),
        "sq" | "alb" | "sqi" | "albanian" => Some(Language::Albanian),
        "af" | "afr" | "afrikaans" => Some(Language::Afrikaans),
        "multi" => Some(Language::Multi),
        "original" => Some(Language::Original),
        "any" => Some(Language::Any),
        _ => None,
    }
}

fn deserialize_movie_status_type<'de, D>(deserializer: D) -> Result<MovieStatusType, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    let Some(v) = val else {
        return Ok(MovieStatusType::default());
    };
    if let Ok(st) = serde_json::from_value::<MovieStatusType>(v.clone()) {
        return Ok(st);
    }
    if let Some(s) = v.as_str() {
        if let Some(ma) = MinimumAvailability::parse(s) {
            return Ok(ma.to_movie_status_type());
        }
        return Ok(MovieStatusType::parse(s));
    }
    Ok(MovieStatusType::default())
}

fn deserialize_opt_language<'de, D>(deserializer: D) -> Result<Option<Language>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    let Some(v) = val else {
        return Ok(None);
    };
    if let Ok(lang) = serde_json::from_value::<Language>(v.clone()) {
        return Ok(Some(lang));
    }
    if let Some(s) = v.as_str() {
        return Ok(parse_language_str(s));
    }
    if let Some(name) = v.get("name").and_then(Value::as_str) {
        return Ok(parse_language_str(name));
    }
    if let Some(id) = v.get("id").and_then(Value::as_i64) {
        return Ok(i32::try_from(id).ok().map(Language::from_arr_id));
    }
    Ok(None)
}

pub fn normalize_whitelisted_subs(subs: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for s in subs {
        let norm = s.trim().to_ascii_lowercase();
        if !norm.is_empty() && seen.insert(norm.clone()) {
            out.push(norm);
            if out.len() >= 16 {
                break;
            }
        }
    }
    out
}

pub fn normalize_studios(studios: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for s in studios {
        let trimmed = s.trim().to_string();
        if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed);
            if out.len() >= 8 {
                break;
            }
        }
    }
    out
}

impl RadarrMovieMeta {
    pub fn from_catalog_item(item: &CatalogItem) -> Self {
        let mut normalized_json = item.metadata_json.clone();
        if let Some(obj) = normalized_json.as_object_mut() {
            // Strip alias duplicates so serde never rejects rows that persist both camelCase & snake_case.
            if obj.contains_key("minimum_availability") {
                obj.remove("minimumAvailability");
            }
            if obj.contains_key("runtime") {
                obj.remove("runtime_mins");
                obj.remove("runtimeMins");
            } else if obj.contains_key("runtime_mins") {
                obj.remove("runtimeMins");
            }
            if obj.contains_key("in_cinemas") {
                obj.remove("inCinemas");
            }
            if obj.contains_key("digital_release") {
                obj.remove("digitalRelease");
            }
            if obj.contains_key("physical_release") {
                obj.remove("physicalRelease");
            }
        }
        let mut meta = serde_json::from_value::<Self>(normalized_json).unwrap_or_else(|_| {
            let mut fallback = Self::default();
            let obj = &item.metadata_json;
            fallback.tmdb_id = obj.get("tmdb_id").and_then(Value::as_u64);
            fallback.imdb_id = obj
                .get("imdb_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            fallback.original_title = obj
                .get("original_title")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            fallback.runtime = obj
                .get("runtime")
                .or_else(|| obj.get("runtime_mins"))
                .or_else(|| obj.get("runtimeMins"))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            fallback.in_cinemas =
                parse_date_opt(obj.get("in_cinemas").or_else(|| obj.get("inCinemas")));
            fallback.digital_release = parse_date_opt(
                obj.get("digital_release")
                    .or_else(|| obj.get("digitalRelease")),
            );
            fallback.physical_release = parse_date_opt(
                obj.get("physical_release")
                    .or_else(|| obj.get("physicalRelease")),
            );
            fallback.certification = obj
                .get("certification")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            fallback.studio = obj
                .get("studio")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            fallback.overview = obj
                .get("overview")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            fallback.poster_url = obj
                .get("poster_url")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            fallback.fanart_url = obj
                .get("fanart_url")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            fallback.collection_tmdb_id = obj.get("collection_tmdb_id").and_then(Value::as_u64);
            fallback.collection_title = obj
                .get("collection_title")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            fallback.availability_delay_days = obj
                .get("availability_delay_days")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            fallback.allow_hardcoded_subs = obj
                .get("allow_hardcoded_subs")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            fallback.edition = obj
                .get("edition")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            fallback.release_group = obj
                .get("release_group")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            fallback
        });
        if meta.in_cinemas.is_none() {
            meta.in_cinemas = parse_date_opt(item.metadata_json.get("inCinemas"));
        }
        if meta.digital_release.is_none() {
            meta.digital_release = parse_date_opt(item.metadata_json.get("digitalRelease"));
        }
        if meta.physical_release.is_none() {
            meta.physical_release = parse_date_opt(item.metadata_json.get("physicalRelease"));
        }
        if let Some(raw_ma) = item
            .metadata_json
            .get("minimumAvailability")
            .or_else(|| item.metadata_json.get("minimum_availability"))
            .and_then(Value::as_str)
        {
            if let Some(parsed_ma) = MinimumAvailability::parse(raw_ma) {
                meta.minimum_availability = parsed_ma.to_movie_status_type();
                if meta.minimum_availability_raw.is_none() {
                    meta.minimum_availability_raw = Some(parsed_ma.as_radarr_str().to_string());
                }
            }
        }
        if meta.runtime == 0 {
            if let Some(rm) = item
                .metadata_json
                .get("runtime_mins")
                .or_else(|| item.metadata_json.get("runtimeMins"))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
            {
                meta.runtime = rm;
            }
        }
        if meta.collection_tmdb_id.is_none() {
            meta.collection_tmdb_id = item
                .metadata_json
                .pointer("/collection/tmdbId")
                .and_then(Value::as_u64);
        }
        if meta.collection_title.is_none() {
            meta.collection_title = item
                .metadata_json
                .pointer("/collection/title")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
        }
        meta.availability_delay_days = meta.availability_delay_days.clamp(-365, 365);
        meta.whitelisted_hardcoded_subs =
            normalize_whitelisted_subs(meta.whitelisted_hardcoded_subs);
        meta.studios = normalize_studios(meta.studios);
        if meta.studio.is_none() {
            meta.studio = meta.studios.first().cloned();
        } else if meta.studios.is_empty() {
            if let Some(ref st) = meta.studio {
                let trimmed = st.trim();
                if !trimmed.is_empty() {
                    meta.studios.push(trimmed.to_string());
                }
            }
        }
        meta
    }

    pub fn runtime_mins(&self) -> u32 {
        self.runtime
    }

    pub fn minimum_availability_radarr_str(&self) -> &'static str {
        if let Some(ref raw) = self.minimum_availability_raw {
            if let Some(parsed) = MinimumAvailability::parse(raw) {
                return parsed.as_radarr_str();
            }
        }
        match self.minimum_availability {
            MovieStatusType::Tba => "tba",
            MovieStatusType::Announced => "announced",
            MovieStatusType::InCinemas => "inCinemas",
            MovieStatusType::Released | MovieStatusType::Deleted => "released",
        }
    }

    pub fn apply_to_json(&self, obj: &mut serde_json::Map<String, Value>) {
        obj.insert(
            "minimum_availability".to_string(),
            json!(self.minimum_availability.as_str()),
        );
        obj.insert(
            "minimumAvailability".to_string(),
            json!(self.minimum_availability_radarr_str()),
        );
        obj.insert(
            "availability_delay_days".to_string(),
            json!(self.availability_delay_days.clamp(-365, 365)),
        );
        obj.insert(
            "allow_hardcoded_subs".to_string(),
            json!(self.allow_hardcoded_subs),
        );
        obj.insert(
            "whitelisted_hardcoded_subs".to_string(),
            json!(normalize_whitelisted_subs(
                self.whitelisted_hardcoded_subs.clone()
            )),
        );
        if let Some(ref ed) = self.edition {
            obj.insert("edition".to_string(), json!(ed));
        } else {
            obj.remove("edition");
        }
        if let Some(ref rg) = self.release_group {
            obj.insert("release_group".to_string(), json!(rg));
        } else {
            obj.remove("release_group");
        }
        if let Some(ref cert) = self.certification {
            obj.insert("certification".to_string(), json!(cert));
        }
        obj.insert("runtime".to_string(), json!(self.runtime));
        obj.insert("runtime_mins".to_string(), json!(self.runtime));
        if let Some(ic) = self.in_cinemas {
            obj.insert("in_cinemas".to_string(), json!(ic));
        }
        if let Some(dr) = self.digital_release {
            obj.insert("digital_release".to_string(), json!(dr));
        }
        if let Some(pr) = self.physical_release {
            obj.insert("physical_release".to_string(), json!(pr));
        }
        if let Some(ctid) = self.collection_tmdb_id {
            obj.insert("collection_tmdb_id".to_string(), json!(ctid));
        }
        if let Some(ref ct) = self.collection_title {
            obj.insert("collection_title".to_string(), json!(ct));
        }
        if !self.tags.is_empty() {
            obj.insert("tags".to_string(), json!(self.tags));
        }
        if !self.studios.is_empty() {
            obj.insert(
                "studios".to_string(),
                json!(normalize_studios(self.studios.clone())),
            );
        }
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
    /// Verbatim translation of `Radarr/Movies/Movie.cs::IsAvailable(int delay = 0)`,
    /// delegated to the shared `monarr_core::is_movie_available_dates` helper.
    pub fn is_movie_available(meta: &RadarrMovieMeta, delay_days: i64, now: DateTime<Utc>) -> bool {
        monarr_core::is_movie_available_dates(
            meta.minimum_availability,
            meta.in_cinemas,
            meta.digital_release,
            meta.physical_release,
            delay_days,
            now,
        )
    }

    pub fn effective_release_date(meta: &RadarrMovieMeta) -> Option<DateTime<Utc>> {
        monarr_core::effective_movie_release_date(
            meta.minimum_availability,
            meta.in_cinemas,
            meta.digital_release,
            meta.physical_release,
        )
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
            return a.eq_ignore_ascii_case(b);
        }
        if let (Some(a), Some(b)) = (cand_tmdb.or(parsed.tmdb_id), meta.tmdb_id) {
            return a == b;
        }
        let year_ok = match (item.year, parsed.year) {
            (Some(ey), Some(py)) => (ey as i32 - py as i32).abs() <= 1,
            _ => true,
        };
        if !year_ok {
            return false;
        }
        let mut alt_titles = Vec::new();
        if let Some(ref orig) = meta.original_title {
            alt_titles.push(orig.clone());
        }
        alt_titles.extend(meta.alternative_titles.iter().cloned());

        parsed
            .movie_titles
            .iter()
            .any(|pt| canonical_title_matches(pt, &item.title, &alt_titles))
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
        let cats = vec![2000, 2030, 2040, 2045, 2050, 2060];
        let mut queries = Vec::new();
        if imdb_id.is_some() || tmdb_id.is_some() {
            queries.push(SearchQuery {
                text: None,
                kind: Some(MediaKind::Movie),
                imdb_id,
                tmdb_id,
                categories: cats.clone(),
                ..Default::default()
            });
        }
        queries.push(SearchQuery {
            text: Some(text),
            kind: Some(MediaKind::Movie),
            categories: cats,
            ..Default::default()
        });
        queries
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

        let rules = monarr_scoring::DecisionRules::new(
            profile,
            custom_formats,
            delay_profile,
            release_profiles,
        );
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
                    || blocklisted_titles.contains(&cand.title)
                    || blocklisted_titles.contains(&cand.title.to_ascii_lowercase());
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
                    rules,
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

        let now = Utc::now();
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
                peers: a.candidate.leechers.unwrap_or(0) + a.candidate.seeders.unwrap_or(0),
                age_hours: a
                    .candidate
                    .published_at
                    .map(|p| (now - p).num_hours().max(0) as f64)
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
                peers: b.candidate.leechers.unwrap_or(0) + b.candidate.seeders.unwrap_or(0),
                age_hours: b
                    .candidate
                    .published_at
                    .map(|p| (now - p).num_hours().max(0) as f64)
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

    pub fn movie_decision_policy(meta: &RadarrMovieMeta) -> MovieDecisionPolicy {
        MovieDecisionPolicy {
            availability_delay_days: meta.availability_delay_days.clamp(-365, 365),
            allow_hardcoded_subs: meta.allow_hardcoded_subs,
            whitelisted_hardcoded_subs: normalize_whitelisted_subs(
                meta.whitelisted_hardcoded_subs.clone(),
            ),
        }
    }

    /// A missing-file lookup spends quota. Early availability preferences alone
    /// are insufficient evidence of release, even with a negative delay.
    pub fn can_search_missing(meta: &RadarrMovieMeta, now: DateTime<Utc>) -> bool {
        Self::effective_release_date(meta).is_some_and(|date| date <= now)
            && Self::is_movie_available_with_policy(meta, now)
    }

    /// Prior-year catalog entries added via *arr compat without release-date metadata
    /// (for example `Dune (2021)` with `tmdbId` only) are already released unless explicitly
    /// marked `TBA`, `Announced`, or `Deleted`.
    pub fn can_search_missing_item(
        item: &CatalogItem,
        meta: &RadarrMovieMeta,
        now: DateTime<Utc>,
    ) -> bool {
        if Self::can_search_missing(meta, now) {
            return true;
        }
        meta.in_cinemas.is_none()
            && meta.digital_release.is_none()
            && meta.physical_release.is_none()
            && !matches!(
                meta.status,
                MovieStatusType::Tba | MovieStatusType::Announced | MovieStatusType::Deleted
            )
            && item.year.is_some_and(|y| i32::from(y) < now.year())
    }

    pub fn is_movie_available_with_policy(meta: &RadarrMovieMeta, now: DateTime<Utc>) -> bool {
        Self::is_movie_available(meta, meta.availability_delay_days.clamp(-365, 365), now)
    }

    /// Filter matched Custom Formats to those with `include_when_renaming == true`,
    /// sorted deterministically by score descending then name ascending.
    pub fn filter_rename_custom_formats(
        matched: &[&CustomFormat],
        format_scores: &BTreeMap<String, i32>,
    ) -> Vec<String> {
        let mut eligible: Vec<(&CustomFormat, i32)> = matched
            .iter()
            .copied()
            .filter(|cf| cf.include_when_renaming)
            .map(|cf| {
                let score = format_scores
                    .get(&cf.id)
                    .or_else(|| format_scores.get(&cf.name))
                    .copied()
                    .or(cf.default_score)
                    .unwrap_or(0);
                (cf, score)
            })
            .collect();
        eligible.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.name.cmp(&b.0.name)));
        eligible
            .into_iter()
            .map(|(cf, _)| cf.name.clone())
            .collect()
    }

    /// Expand standard Radarr `{MediaInfo ...}` tokens in a naming template (preserving
    /// conditional affixes like `{[MediaInfo VideoDynamicRangeType]}` and collapsing absent tokens).
    pub fn resolve_mediainfo_tokens(
        template: &str,
        mediainfo: Option<&MediaInfoSummary>,
        is_3d: bool,
    ) -> String {
        if !template.contains("MediaInfo") && !template.contains("mediainfo") {
            return template.to_string();
        }
        static RE_SPLIT_PAIR: OnceLock<Regex> = OnceLock::new();
        static RE_BRACKET_SUFFIX: OnceLock<Regex> = OnceLock::new();
        let re_split_pair = RE_SPLIT_PAIR
            .get_or_init(|| Regex::new(r"\{\[([^}\]]+)\}\{([^{}\]]+)\]\}").expect("valid regex"));
        let re_bracket_suffix = RE_BRACKET_SUFFIX
            .get_or_init(|| Regex::new(r"\{\[([^}\]]+)\]([A-Za-z0-9]+)\}").expect("valid regex"));
        let step1 = re_split_pair
            .replace_all(template, |caps: &regex::Captures<'_>| {
                let k1 = caps[1].trim();
                let raw_k2 = &caps[2];
                let sep = if raw_k2.starts_with(char::is_whitespace) {
                    " "
                } else {
                    ""
                };
                let k2 = raw_k2.trim();
                let v1 = lookup_mediainfo_token_value(k1, mediainfo, is_3d);
                let v2 = lookup_mediainfo_token_value(k2, mediainfo, is_3d);
                match (v1.is_empty(), v2.is_empty()) {
                    (false, false) => format!("[{v1}{sep}{v2}]"),
                    (false, true) => format!("[{v1}]"),
                    (true, false) => format!("[{v2}]"),
                    (true, true) => String::new(),
                }
            })
            .into_owned();
        let step2 = re_bracket_suffix
            .replace_all(&step1, |caps: &regex::Captures<'_>| {
                let key = caps[1].trim();
                let suffix = &caps[2];
                let val = lookup_mediainfo_token_value(key, mediainfo, is_3d);
                if val.is_empty() {
                    String::new()
                } else if val
                    .to_ascii_lowercase()
                    .ends_with(&suffix.to_ascii_lowercase())
                {
                    format!("[{val}]")
                } else {
                    format!("[{val}{suffix}]")
                }
            })
            .into_owned();
        let mut out = String::with_capacity(step2.len() + 32);
        let mut last = 0usize;
        for cap in re_mediainfo_tokens().captures_iter(&step2) {
            let m = cap.get(0).unwrap();
            out.push_str(&step2[last..m.start()]);
            last = m.end();

            let raw_inner = cap.get(1).map(|c| c.as_str()).unwrap_or("");
            let (prefix, key_raw, suffix) = if raw_inner.starts_with('[')
                && raw_inner.ends_with(']')
                && raw_inner.len() >= 2
            {
                ("[", &raw_inner[1..raw_inner.len() - 1], "]")
            } else if raw_inner.starts_with('(') && raw_inner.ends_with(')') && raw_inner.len() >= 2
            {
                ("(", &raw_inner[1..raw_inner.len() - 1], ")")
            } else if let Some(rest) = raw_inner.strip_prefix('-') {
                ("-", rest.trim_start(), "")
            } else {
                ("", raw_inner.trim(), "")
            };

            let value = lookup_mediainfo_token_value(key_raw.trim(), mediainfo, is_3d);
            if !value.is_empty() {
                out.push_str(prefix);
                out.push_str(&value);
                out.push_str(suffix);
            }
        }
        out.push_str(&step2[last..]);
        out
    }

    pub fn inspect_movie_release_variants(
        path: &Path,
        release_title: Option<&str>,
    ) -> MovieFileVariantInfo {
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let hint = release_title
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(filename);
        let parsed = parse_movie_title(hint);

        let path_lower = path.to_string_lossy().to_ascii_lowercase();
        let ext_lower = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        let disc_format = if ext_lower == "iso" {
            Some("iso".to_string())
        } else if path_lower.contains("/bdmv/")
            || path_lower.contains("\\bdmv\\")
            || ext_lower == "bdmv"
            || ext_lower == "m2ts"
        {
            Some("bdmv".to_string())
        } else if path_lower.contains("/video_ts/")
            || path_lower.contains("\\video_ts\\")
            || ext_lower == "vob"
            || ext_lower == "ifo"
        {
            Some("dvd".to_string())
        } else {
            None
        };

        let mut part_label = None;
        let mut part_number = None;
        if let Some(cap) = once_cell_or_std::re_multipart()
            .captures(filename)
            .or_else(|| once_cell_or_std::re_multipart().captures(hint))
        {
            let kind = cap
                .get(1)
                .map(|m| m.as_str().to_ascii_lowercase())
                .unwrap_or_default();
            let num = cap.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
            if let Some(n) = num {
                let norm_kind = match kind.as_str() {
                    "cd" => "cd",
                    "disc" | "disk" => "disc",
                    _ => "part",
                };
                part_label = Some(format!("{norm_kind}{n}"));
                part_number = Some(n);
            }
        }

        MovieFileVariantInfo {
            edition: parsed.edition,
            part_label,
            part_number,
            disc_format,
            release_group: parsed.release_group,
        }
    }

    pub fn plan_radarr_import_path(
        item: &CatalogItem,
        source_path: &Path,
        naming: &RadarrNamingConfig,
        release_title: &str,
        custom_formats: &[String],
    ) -> PathBuf {
        Self::plan_radarr_import_path_with_mediainfo(
            item,
            source_path,
            naming,
            release_title,
            custom_formats,
            None,
        )
    }

    pub fn plan_radarr_import_path_with_mediainfo(
        item: &CatalogItem,
        source_path: &Path,
        naming: &RadarrNamingConfig,
        release_title: &str,
        custom_formats: &[String],
        mediainfo: Option<&MediaInfoSummary>,
    ) -> PathBuf {
        let meta = RadarrMovieMeta::from_catalog_item(item);
        let parsed = parse_movie_title(release_title);
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");
        let item_base_root = {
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
        };
        let base_root = item
            .metadata_json
            .get("root_folder_path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|cand| {
                cand.is_absolute() == item_base_root.is_absolute()
                    && !cand
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                    && (cand == &item_base_root || cand.starts_with(&item_base_root))
            })
            .unwrap_or(item_base_root);
        let mut effective_naming = naming.clone();
        effective_naming.standard_movie_format =
            Self::resolve_mediainfo_tokens(&naming.standard_movie_format, mediainfo, parsed.is_3d);
        effective_naming.movie_folder_format =
            Self::resolve_mediainfo_tokens(&naming.movie_folder_format, mediainfo, parsed.is_3d);

        let mut planned = build_radarr_movie_path(
            &base_root,
            &effective_naming,
            &RadarrRenameContext {
                movie_title: item.title.clone(),
                original_title: meta.original_title,
                release_year: item.year,
                imdb_id: meta.imdb_id,
                tmdb_id: meta.tmdb_id,
                edition: parsed.edition.or(meta.edition),
                certification: meta.certification,
                collection_title: meta.collection_title,
                quality: parsed.quality,
                release_group: parsed.release_group.or(meta.release_group),
                custom_formats: custom_formats.to_vec(),
                original_filename: source_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string(),
            },
            ext,
        );

        let variant = Self::inspect_movie_release_variants(source_path, Some(release_title));
        if let Some(part) = variant.part_label {
            if let (Some(parent), Some(stem)) = (
                planned.parent().map(Path::to_path_buf),
                planned.file_stem().and_then(|s| s.to_str()),
            ) {
                let part_lower = part.to_ascii_lowercase();
                if !stem.to_ascii_lowercase().contains(&part_lower) {
                    planned = parent.join(format!("{stem}.{part}.{ext}"));
                }
            }
        }
        planned
    }
}

fn format_mediainfo_audio_codec(summary: &MediaInfoSummary) -> String {
    let base = summary
        .audio_codec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| match raw.to_ascii_lowercase().as_str() {
            "truehd" => "TrueHD".to_string(),
            "eac3" | "ec-3" => "EAC3".to_string(),
            "ac3" => "AC3".to_string(),
            "dts" => "DTS".to_string(),
            "aac" => "AAC".to_string(),
            "flac" => "FLAC".to_string(),
            "opus" => "Opus".to_string(),
            _ => raw.to_string(),
        })
        .unwrap_or_default();
    if base.is_empty() {
        return String::new();
    }
    if summary.audio_atmos && !base.to_ascii_lowercase().contains("atmos") {
        format!("{base} Atmos")
    } else if summary.audio_dts_x && !base.to_ascii_lowercase().contains("dts-x") {
        "DTS-X".to_string()
    } else {
        base.to_string()
    }
}

fn format_mediainfo_video_codec(summary: &MediaInfoSummary) -> String {
    summary
        .video_codec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| match raw.to_ascii_lowercase().as_str() {
            "hevc" | "h265" | "h.265" => "h265".to_string(),
            "h264" | "h.264" | "avc" => "h264".to_string(),
            "av1" => "AV1".to_string(),
            "vc1" | "vc-1" => "VC1".to_string(),
            "mpeg2video" | "mpeg2" => "MPEG2".to_string(),
            other => other.to_string(),
        })
        .unwrap_or_default()
}

fn lookup_mediainfo_token_value(
    key: &str,
    mediainfo: Option<&MediaInfoSummary>,
    is_3d: bool,
) -> String {
    let key_l = key.to_ascii_lowercase();
    if key_l == "mediainfo 3d" {
        return if is_3d {
            "3D".to_string()
        } else {
            String::new()
        };
    }
    let Some(mi) = mediainfo else {
        return String::new();
    };
    match key_l.as_str() {
        "mediainfo videocodec" => format_mediainfo_video_codec(mi),
        "mediainfo videobitdepth" => mi
            .video_bit_depth
            .map(|d| format!("{d}bit"))
            .unwrap_or_default(),
        "mediainfo videodynamicrange" => mi.video_dynamic_range.clone().unwrap_or_default(),
        "mediainfo videodynamicrangetype" => {
            mi.video_dynamic_range_type.clone().unwrap_or_default()
        }
        "mediainfo audiocodec" => format_mediainfo_audio_codec(mi),
        "mediainfo audiochannels" => mi.audio_channels.clone().unwrap_or_default(),
        "mediainfo audiolanguages" => mi
            .audio_languages
            .first()
            .map(|l| l.to_ascii_uppercase())
            .unwrap_or_default(),
        "mediainfo audiolanguagesall" => mi
            .audio_languages
            .iter()
            .map(|l| l.to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join(" "),
        "mediainfo subtitlelanguages" => mi
            .subtitle_languages
            .iter()
            .map(|l| l.to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join(" "),
        "mediainfo simple" => {
            let vc = format_mediainfo_video_codec(mi);
            let ac = format_mediainfo_audio_codec(mi);
            [vc, ac]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        }
        "mediainfo full" => {
            let vc = format_mediainfo_video_codec(mi);
            let hdr = mi.video_dynamic_range_type.clone().unwrap_or_default();
            let ac = format_mediainfo_audio_codec(mi);
            let ch = mi.audio_channels.clone().unwrap_or_default();
            let langs = if mi.audio_languages.is_empty() {
                String::new()
            } else {
                format!(
                    "[{}]",
                    mi.audio_languages
                        .iter()
                        .map(|l| l.to_ascii_uppercase())
                        .collect::<Vec<_>>()
                        .join("+")
                )
            };
            [vc, hdr, ac, ch, langs]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        }
        _ => String::new(),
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
        let safe_quality = sanitize_path_segment(quality_label);
        let ext_raw = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");
        let ext: String = ext_raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let safe_ext = if ext.is_empty() { "mkv" } else { ext.as_str() };
        let parsed = source_path
            .file_name()
            .and_then(|f| f.to_str())
            .map(parse_release);
        let edition_suffix = parsed
            .and_then(|p| p.edition)
            .map(|e| format!(" {{edition-{}}}", sanitize_path_segment(&e)))
            .unwrap_or_default();
        let folder = match item.year {
            Some(y) => format!("{safe_title} ({y})"),
            None => safe_title.clone(),
        };
        let norm_title = normalize_search_title(&item.title);
        let base_root = if item
            .root_path
            .file_name()
            .and_then(|f| f.to_str())
            .is_some_and(|f| {
                f == folder
                    || (!norm_title.is_empty()
                        && normalize_search_title(f).starts_with(&norm_title))
            }) {
            item.root_path.clone()
        } else {
            item.root_path.join(&folder)
        };
        let leaf = format!("{folder}{edition_suffix} [{safe_quality}].{safe_ext}");
        let candidate = base_root.join(&leaf);
        if !candidate
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
            && candidate.starts_with(&item.root_path)
        {
            candidate
        } else {
            item.root_path.join(leaf)
        }
    }

    fn release_gate(&self, item: &CatalogItem, _node: Option<&CatalogNode>) -> ReleaseGateStatus {
        let meta = RadarrMovieMeta::from_catalog_item(item);
        let now = Utc::now();
        if Self::is_movie_available_with_policy(&meta, now) {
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
    use chrono::Duration;
    use monarr_scoring::{CustomFormatSpecKind, CustomFormatSpecification};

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

        // Negative availability_delay_days allows earlier grabs when policy is wired
        let meta_early = RadarrMovieMeta {
            minimum_availability: MovieStatusType::Released,
            digital_release: Some(now + Duration::days(5)),
            availability_delay_days: -7,
            ..Default::default()
        };
        assert!(RadarrDomain::is_movie_available_with_policy(
            &meta_early,
            now
        ));

        // PreDB maps cleanly to Released gating semantics while preserving wire string
        assert_eq!(
            MinimumAvailability::parse("preDB"),
            Some(MinimumAvailability::PreDb)
        );
        assert_eq!(MinimumAvailability::PreDb.as_radarr_str(), "preDB");
        assert_eq!(
            MinimumAvailability::PreDb.to_movie_status_type(),
            MovieStatusType::Released
        );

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

        let item = CatalogItem {
            id: "radarr:1".into(),
            kind: MediaKind::Movie,
            title: "Dune".into(),
            year: Some(2021),
            external_id: Some("tt1160419".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/movies/Dune (2021)"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let queries = RadarrDomain::build_radarr_search_queries(
            &item,
            &[],
            &RadarrMovieMeta {
                imdb_id: Some("tt1160419".into()),
                tmdb_id: Some(438631),
                ..Default::default()
            },
        );
        assert_eq!(queries.len(), 2);
        assert!(queries[0].text.is_none());
        assert_eq!(queries[0].imdb_id.as_deref(), Some("tt1160419"));
        assert_eq!(queries[0].tmdb_id, Some(438631));
        assert_eq!(queries[1].text.as_deref(), Some("Dune 2021"));
        assert!(queries[1].imdb_id.is_none());
    }

    #[test]
    fn radarr_movie_meta_parses_extended_fields_and_caps_bounds() {
        let now = Utc::now();
        let mut subs = Vec::new();
        for i in 0..20 {
            subs.push(format!("  L{i} "));
        }
        let mut studios = Vec::new();
        for i in 0..12 {
            studios.push(format!("Studio {i}"));
        }
        let item = CatalogItem {
            id: "radarr:78".into(),
            kind: MediaKind::Movie,
            title: "Blade Runner".into(),
            year: Some(1982),
            external_id: Some("tt0083658".into()),
            monitored: true,
            quality_profile: "uhd-remux".into(),
            root_path: PathBuf::from("/movies/Blade Runner (1982)"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 78,
                "imdb_id": "tt0083658",
                "minimumAvailability": "preDB",
                "availability_delay_days": 999,
                "runtime_mins": 117,
                "certification": "R",
                "edition": "The Final Cut",
                "release_group": "FraMeSToR",
                "allow_hardcoded_subs": true,
                "whitelisted_hardcoded_subs": subs,
                "studios": studios,
                "tags": ["hdr", "4k"],
                "original_language": "en",
                "collection_tmdb_id": 422837,
                "collection_title": "Blade Runner Collection",
            }),
            created_at: now,
            updated_at: now,
        };
        let meta = RadarrMovieMeta::from_catalog_item(&item);
        assert_eq!(meta.minimum_availability, MovieStatusType::Released);
        assert_eq!(meta.minimum_availability_radarr_str(), "preDB");
        assert_eq!(meta.availability_delay_days, 365);
        assert_eq!(meta.runtime_mins(), 117);
        assert_eq!(meta.certification.as_deref(), Some("R"));
        assert_eq!(meta.edition.as_deref(), Some("The Final Cut"));
        assert_eq!(meta.release_group.as_deref(), Some("FraMeSToR"));
        assert!(meta.allow_hardcoded_subs);
        assert_eq!(meta.whitelisted_hardcoded_subs.len(), 16);
        assert_eq!(meta.whitelisted_hardcoded_subs[0], "l0");
        assert_eq!(meta.studios.len(), 8);
        assert_eq!(meta.studio.as_deref(), Some("Studio 0"));
        assert_eq!(meta.original_language, Some(Language::English));
        assert_eq!(meta.tags, vec!["hdr", "4k"]);
        assert_eq!(meta.collection_tmdb_id, Some(422837));
    }

    #[test]
    fn radarr_plan_import_path_handles_editions_cf_renaming_mediainfo_and_variants() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "radarr:335984".into(),
            kind: MediaKind::Movie,
            title: "Blade Runner 2049".into(),
            year: Some(2017),
            external_id: Some("tt1856101".into()),
            monitored: true,
            quality_profile: "uhd-remux".into(),
            root_path: PathBuf::from("/movies/Blade Runner 2049 (2017)"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 335984,
                "imdb_id": "tt1856101",
                "edition": "IMAX",
                "release_group": "DON",
            }),
            created_at: now,
            updated_at: now,
        };

        let cf_ren = CustomFormat {
            id: "cf-dv".into(),
            name: "DV HDR10".into(),
            include_when_renaming: true,
            specifications: vec![CustomFormatSpecification {
                name: "DV".into(),
                negate: false,
                required: true,
                spec: CustomFormatSpecKind::ReleaseTitle {
                    pattern: "DV".into(),
                },
            }],
            default_score: Some(500),
        };
        let cf_skip = CustomFormat {
            id: "cf-hq".into(),
            name: "HQ-Group".into(),
            include_when_renaming: false,
            specifications: vec![],
            default_score: Some(1000),
        };
        let scores = BTreeMap::from([("cf-dv".to_string(), 500), ("cf-hq".to_string(), 1000)]);
        let rename_cfs = RadarrDomain::filter_rename_custom_formats(&[&cf_ren, &cf_skip], &scores);
        assert_eq!(rename_cfs, vec!["DV HDR10".to_string()]);

        let naming = RadarrNamingConfig {
            standard_movie_format: "{Movie Title} ({Release Year}) {{edition-{Edition Tags}}} {[Custom Formats]} {[MediaInfo VideoDynamicRangeType]} {[MediaInfo AudioCodec]} {[Quality Full]}{-Release Group}".into(),
            ..Default::default()
        };
        let mi = MediaInfoSummary {
            video_codec: Some("hevc".into()),
            video_dynamic_range: Some("HDR".into()),
            video_dynamic_range_type: Some("DV HDR10".into()),
            audio_codec: Some("truehd".into()),
            audio_atmos: true,
            audio_channels: Some("7.1".into()),
            ..Default::default()
        };
        let dest = RadarrDomain::plan_radarr_import_path_with_mediainfo(
            &item,
            Path::new("/downloads/Blade.Runner.2049.2017.2160p.UHD.BluRay.REMUX-DON.mkv"),
            &naming,
            "Blade.Runner.2049.2017.2160p.UHD.BluRay.REMUX",
            &rename_cfs,
            Some(&mi),
        );
        let dest_s = dest.to_string_lossy();
        assert!(dest_s.contains("{edition-IMAX}"), "got {dest_s}");
        assert!(dest_s.contains("[DV HDR10]"), "got {dest_s}");
        assert!(dest_s.contains("[TrueHD Atmos]"), "got {dest_s}");
        assert!(dest_s.contains("-DON.mkv"), "got {dest_s}");

        // Without MediaInfo, tokens collapse cleanly
        let dest_no_mi = RadarrDomain::plan_radarr_import_path_with_mediainfo(
            &item,
            Path::new("/downloads/Blade.Runner.2049.2017.2160p.UHD.BluRay.REMUX.cd1.mkv"),
            &naming,
            "Blade.Runner.2049.2017.2160p.UHD.BluRay.REMUX",
            &rename_cfs,
            None,
        );
        let no_mi_s = dest_no_mi.to_string_lossy();
        assert!(!no_mi_s.contains("MediaInfo"), "got {no_mi_s}");
        assert!(no_mi_s.ends_with(".cd1.mkv"), "got {no_mi_s}");

        let iso_var = RadarrDomain::inspect_movie_release_variants(
            Path::new("/downloads/Movie.2020.Directors.Cut.COMPLETE.ISO/movie.iso"),
            None,
        );
        assert_eq!(iso_var.disc_format.as_deref(), Some("iso"));

        let bdmv_var = RadarrDomain::inspect_movie_release_variants(
            Path::new("/downloads/Movie.2020/BDMV/STREAM/00001.m2ts"),
            None,
        );
        assert_eq!(bdmv_var.disc_format.as_deref(), Some("bdmv"));
    }

    #[test]
    fn as05_radarr_ignores_out_of_root_metadata_and_sanitizes_quality_label() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "mv-sec".into(),
            kind: MediaKind::Movie,
            title: "Safe Film".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/movies/Safe Film (2024)"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({ "root_folder_path": "/etc" }),
            created_at: now,
            updated_at: now,
        };
        let planned = RadarrDomain::plan_radarr_import_path_with_mediainfo(
            &item,
            Path::new("/downloads/Safe.Film.2024.1080p.mkv"),
            &RadarrNamingConfig::default(),
            "Safe.Film.2024.1080p",
            &[],
            None,
        );
        assert!(planned.starts_with(Path::new("/movies")), "got {planned:?}");
        assert!(!planned.starts_with(Path::new("/etc")));

        let domain = RadarrDomain;
        let legacy = domain.plan_import_path(
            &item,
            None,
            Path::new("/downloads/Safe.Film.mkv"),
            "../../evil",
        );
        assert!(legacy.starts_with(&item.root_path), "got {legacy:?}");
        assert!(!legacy
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir)));
        assert!(!legacy
            .to_string_lossy()
            .contains("Safe Film (2024)/Safe Film (2024)/"));
    }

    #[test]
    fn as42_title_matches_movie_rejects_conflicting_ids() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "mv-dune-2021".into(),
            kind: MediaKind::Movie,
            title: "Dune".into(),
            year: Some(2021),
            external_id: Some("tmdb:438631".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/movies"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({ "tmdb_id": 438631, "imdb_id": "tt1160419" }),
            created_at: now,
            updated_at: now,
        };
        let meta = RadarrMovieMeta::from_catalog_item(&item);
        let parsed = parse_movie_title("Dune.2021.1080p.BluRay-GRP");
        assert!(!RadarrDomain::title_matches_movie(
            &parsed,
            None,
            Some(841),
            &item,
            &meta
        ));
        assert!(!RadarrDomain::title_matches_movie(
            &parsed,
            Some("tt0087182"),
            None,
            &item,
            &meta
        ));
        assert!(RadarrDomain::title_matches_movie(
            &parsed,
            None,
            Some(438631),
            &item,
            &meta
        ));
    }

    #[test]
    fn as36_expand_mediainfo_tokens_handles_split_pairs_and_avoids_x265_mislabel() {
        let mi = MediaInfoSummary {
            video_codec: Some("hevc".into()),
            video_bit_depth: Some(10),
            audio_codec: Some("truehd".into()),
            audio_atmos: true,
            audio_channels: Some("7.1".into()),
            ..Default::default()
        };
        let out = RadarrDomain::resolve_mediainfo_tokens(
            "{[MediaInfo VideoBitDepth]bit}{[MediaInfo AudioCodec}{ MediaInfo AudioChannels]}{[MediaInfo VideoCodec]}",
            Some(&mi),
            false,
        );
        assert_eq!(out, "[10bit][TrueHD Atmos 7.1][h265]");
    }
}
