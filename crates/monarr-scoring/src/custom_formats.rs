use crate::parser::ReleaseType;
use crate::quality::{
    ArrQuality, IndexerFlags, Language, QualityModel, QualityModifier, QualitySource,
};
use monarr_core::MediaKind;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{LazyLock, Mutex};

/// Upstream Sonarr v4 & Radarr v5 Custom Format specification kinds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CustomFormatSpecKind {
    ReleaseTitle {
        pattern: String,
    },
    ReleaseGroup {
        pattern: String,
    },
    Edition {
        pattern: String,
    },
    Source {
        source: QualitySource,
    },
    Resolution {
        resolution: u32,
    },
    QualityModifier {
        modifier: QualityModifier,
    },
    Language {
        language: Language,
        #[serde(default)]
        except_language: bool,
    },
    IndexerFlag {
        flag: u32,
    },
    Size {
        min_gb: f64,
        max_gb: f64,
    },
    ReleaseType {
        release_type: ReleaseType,
    },
    Year {
        min: u16,
        max: u16,
    },
}

impl CustomFormatSpecKind {
    /// Upstream `t.GetType()` grouping key so OR-within-type / AND-across-types
    /// evaluates identically to `SpecificationMatchesGroup.cs`.
    pub fn type_key(&self) -> &'static str {
        match self {
            Self::ReleaseTitle { .. } => "ReleaseTitleSpecification",
            Self::ReleaseGroup { .. } => "ReleaseGroupSpecification",
            Self::Edition { .. } => "EditionSpecification",
            Self::Source { .. } => "SourceSpecification",
            Self::Resolution { .. } => "ResolutionSpecification",
            Self::QualityModifier { .. } => "QualityModifierSpecification",
            Self::Language { .. } => "LanguageSpecification",
            Self::IndexerFlag { .. } => "IndexerFlagSpecification",
            Self::Size { .. } => "SizeSpecification",
            Self::ReleaseType { .. } => "ReleaseTypeSpecification",
            Self::Year { .. } => "YearSpecification",
        }
    }
}

/// Single specification inside a `CustomFormat` matching `CustomFormatSpecificationBase.cs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomFormatSpecification {
    pub name: String,
    #[serde(default)]
    pub negate: bool,
    #[serde(default)]
    pub required: bool,
    pub spec: CustomFormatSpecKind,
}

impl CustomFormatSpecification {
    pub fn is_satisfied_by(&self, input: &CustomFormatInput) -> bool {
        if let CustomFormatSpecKind::Language {
            language,
            except_language,
        } = &self.spec
        {
            return eval_language_spec(input, *language, *except_language, self.negate);
        }
        let raw = self.is_satisfied_without_negate(input);
        if self.negate {
            !raw
        } else {
            raw
        }
    }

    fn is_satisfied_without_negate(&self, input: &CustomFormatInput) -> bool {
        match &self.spec {
            CustomFormatSpecKind::ReleaseTitle { pattern } => {
                ci_regex_is_match(pattern, &input.release_title)
            }
            CustomFormatSpecKind::ReleaseGroup { pattern } => input
                .release_group
                .as_deref()
                .is_some_and(|g| ci_regex_is_match(pattern, g)),
            CustomFormatSpecKind::Edition { pattern } => input
                .edition
                .as_deref()
                .is_some_and(|ed| ci_regex_is_match(pattern, ed)),
            CustomFormatSpecKind::Source { source } => {
                input.quality.quality.source() == *source
                    || (*source == QualitySource::BlurayRaw
                        && matches!(
                            input.quality.quality,
                            ArrQuality::Remux1080p | ArrQuality::Remux2160p
                        ))
            }
            CustomFormatSpecKind::Resolution { resolution } => {
                input.quality.quality.resolution_px() == *resolution
            }
            CustomFormatSpecKind::QualityModifier { modifier } => {
                input.quality.quality.modifier() == *modifier
            }
            CustomFormatSpecKind::Language {
                language,
                except_language,
            } => eval_language_spec(input, *language, *except_language, false),
            CustomFormatSpecKind::IndexerFlag { flag } => input.indexer_flags.has_flag(*flag),
            CustomFormatSpecKind::Size { min_gb, max_gb } => {
                let min_bytes = (*min_gb * 1_073_741_824.0) as u64;
                let max_bytes = (*max_gb * 1_073_741_824.0) as u64;
                let max_ok = *max_gb <= 0.0 || input.size_bytes <= max_bytes;
                input.size_bytes > min_bytes && max_ok
            }
            CustomFormatSpecKind::ReleaseType { release_type } => {
                input.release_type == *release_type
            }
            CustomFormatSpecKind::Year { min, max } => {
                input.year.is_some_and(|y| y >= *min && y <= *max)
            }
        }
    }
}

fn eval_language_spec(
    input: &CustomFormatInput,
    target: Language,
    except_language: bool,
    negate: bool,
) -> bool {
    if target == Language::Any {
        let raw = !except_language;
        return if negate { !raw } else { raw };
    }
    let fallback_lang = input
        .original_language
        .filter(|l| !matches!(l, Language::Unknown | Language::Original | Language::Any))
        .unwrap_or(Language::English);
    let eff_langs: Vec<Language> = if input.languages.is_empty() {
        vec![fallback_lang]
    } else {
        input.languages.clone()
    };
    let compared = if target == Language::Original {
        fallback_lang
    } else {
        target
    };
    let contains = eff_langs.contains(&compared);
    let any_other = eff_langs.iter().any(|l| *l != compared);
    match (negate, except_language) {
        (false, false) => contains,
        (false, true) => any_other,
        (true, false) => !contains,
        (true, true) => !any_other,
    }
}

pub const MAX_REGEX_CACHE_ENTRIES: usize = 512;
pub const MAX_REGEX_PATTERN_BYTES: usize = 4096;
pub const MAX_REGEX_COMPILED_SIZE_BYTES: usize = 256 * 1024;
pub const MAX_FANCY_REGEX_BACKTRACK_LIMIT: usize = 10_000;

static FANCY_REGEX_BACKTRACK_EXCEEDED_COUNT: AtomicU64 = AtomicU64::new(0);

/// Return how many times `fancy_regex` aborted due to exceeding `MAX_FANCY_REGEX_BACKTRACK_LIMIT`.
pub fn fancy_regex_backtrack_exceeded_count() -> u64 {
    FANCY_REGEX_BACKTRACK_EXCEEDED_COUNT.load(AtomicOrdering::Relaxed)
}

#[derive(Clone)]
enum CiRegex {
    Standard(Regex),
    Fancy(std::sync::Arc<fancy_regex::Regex>),
}

#[derive(Default)]
struct BoundedRegexCache {
    map: HashMap<String, Option<CiRegex>>,
    order: VecDeque<String>,
}

impl BoundedRegexCache {
    fn get(&self, pat: &str) -> Option<&Option<CiRegex>> {
        self.map.get(pat)
    }

    fn insert(&mut self, pat: String, compiled: Option<CiRegex>) {
        if !self.map.contains_key(&pat) {
            while self.map.len() >= MAX_REGEX_CACHE_ENTRIES {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                } else {
                    break;
                }
            }
            self.order.push_back(pat.clone());
        }
        self.map.insert(pat, compiled);
    }
}

static REGEX_CACHE: LazyLock<Mutex<BoundedRegexCache>> =
    LazyLock::new(|| Mutex::new(BoundedRegexCache::default()));

/// Return the current number of cached regex patterns (bounded at `MAX_REGEX_CACHE_ENTRIES`).
pub fn regex_cache_len() -> usize {
    REGEX_CACHE.lock().map(|g| g.map.len()).unwrap_or(0)
}

fn compile_ci_regex_checked(pat: &str) -> Result<CiRegex, String> {
    if pat.trim().is_empty() {
        return Err("regex pattern cannot be empty".to_string());
    }
    if pat.len() > MAX_REGEX_PATTERN_BYTES {
        return Err(format!(
            "regex pattern length {} exceeds {} byte limit",
            pat.len(),
            MAX_REGEX_PATTERN_BYTES
        ));
    }
    if let Ok(guard) = REGEX_CACHE.lock() {
        if let Some(cached) = guard.get(pat) {
            return cached
                .clone()
                .ok_or_else(|| "invalid or oversized regex pattern".to_string());
        }
    }
    let normalized = format!("(?i:{pat})");
    let compiled = RegexBuilder::new(&normalized)
        .size_limit(MAX_REGEX_COMPILED_SIZE_BYTES)
        .build()
        .or_else(|_| {
            RegexBuilder::new(pat)
                .size_limit(MAX_REGEX_COMPILED_SIZE_BYTES)
                .build()
        })
        .map(CiRegex::Standard)
        .ok()
        .or_else(|| {
            fancy_regex::RegexBuilder::new(&normalized)
                .backtrack_limit(MAX_FANCY_REGEX_BACKTRACK_LIMIT)
                .delegate_size_limit(MAX_REGEX_COMPILED_SIZE_BYTES)
                .build()
                .or_else(|_| {
                    fancy_regex::RegexBuilder::new(pat)
                        .backtrack_limit(MAX_FANCY_REGEX_BACKTRACK_LIMIT)
                        .delegate_size_limit(MAX_REGEX_COMPILED_SIZE_BYTES)
                        .build()
                })
                .map(|r| CiRegex::Fancy(std::sync::Arc::new(r)))
                .ok()
        });
    if let Ok(mut guard) = REGEX_CACHE.lock() {
        guard.insert(pat.to_string(), compiled.clone());
    }
    compiled.ok_or_else(|| format!("invalid or oversized regex pattern: '{pat}'"))
}

fn compile_ci_regex(pat: &str) -> Option<CiRegex> {
    compile_ci_regex_checked(pat).ok()
}

pub(crate) fn ci_regex_is_match(pat: &str, text: &str) -> bool {
    match compile_ci_regex(pat) {
        Some(CiRegex::Standard(re)) => re.is_match(text),
        Some(CiRegex::Fancy(re)) => match re.is_match(text) {
            Ok(matched) => matched,
            Err(fancy_regex::Error::RuntimeError(
                fancy_regex::RuntimeError::BacktrackLimitExceeded,
            )) => {
                FANCY_REGEX_BACKTRACK_EXCEEDED_COUNT.fetch_add(1, AtomicOrdering::Relaxed);
                tracing::warn!(
                    backtrack_limit = MAX_FANCY_REGEX_BACKTRACK_LIMIT,
                    pattern = pat,
                    "monarr-scoring: fancy_regex exceeded backtrack_limit"
                );
                false
            }
            Err(_) => false,
        },
        None => false,
    }
}

/// Complete Custom Format entity matching Sonarr v4 / Radarr v5 `CustomFormat`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomFormat {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub include_when_renaming: bool,
    pub specifications: Vec<CustomFormatSpecification>,
    #[serde(default)]
    pub default_score: Option<i32>,
}

impl CustomFormat {
    /// Returns `true` when this Custom Format requires a multi-episode pack
    /// `ReleaseType` (`SeasonPack` or `MultiSeasonPack`) that an individual
    /// episode file on disk (`SingleEpisode` or `Unknown`) can never match.
    pub fn is_pack_only_release_type(&self) -> bool {
        let rt_specs: Vec<(bool, bool, ReleaseType)> = self
            .specifications
            .iter()
            .filter_map(|s| match &s.spec {
                CustomFormatSpecKind::ReleaseType { release_type } => {
                    Some((s.required, s.negate, *release_type))
                }
                _ => None,
            })
            .collect();
        if rt_specs.is_empty() {
            return false;
        }
        let group_matches_rt = |rt: ReleaseType| -> bool {
            let any_required_failed = rt_specs.iter().any(|(req, negate, target)| {
                let raw = rt == *target;
                let ok = if *negate { !raw } else { raw };
                *req && !ok
            });
            let all_false = rt_specs.iter().all(|(_, negate, target)| {
                let raw = rt == *target;
                let ok = if *negate { !raw } else { raw };
                !ok
            });
            !(any_required_failed || all_false)
        };
        (group_matches_rt(ReleaseType::SeasonPack)
            || group_matches_rt(ReleaseType::MultiSeasonPack))
            && !group_matches_rt(ReleaseType::SingleEpisode)
            && !group_matches_rt(ReleaseType::Unknown)
    }
}

fn default_managed_by_user() -> String {
    "user".to_string()
}

/// Canonical Custom Format with `0019` TRaSH identity, score sets, and ownership metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonicalCustomFormat {
    #[serde(flatten)]
    pub format: CustomFormat,
    #[serde(default)]
    pub trash_id: Option<String>,
    #[serde(default)]
    pub trash_scores: BTreeMap<String, i32>,
    #[serde(default = "default_managed_by_user")]
    pub managed_by: String,
}

impl CanonicalCustomFormat {
    /// Resolve the preferred TRaSH score for `score_set`, falling back to `"default"` then `default_score`.
    pub fn score_for_set(&self, score_set: Option<&str>) -> Option<i32> {
        score_set
            .and_then(|s| self.trash_scores.get(s))
            .or_else(|| self.trash_scores.get("default"))
            .copied()
            .or(self.format.default_score)
    }
}

/// Filter matched Custom Formats down to names flagged `include_when_renaming == true`.
pub fn custom_format_names_for_renaming<'a>(
    formats: impl IntoIterator<Item = &'a CustomFormat>,
) -> Vec<String> {
    formats
        .into_iter()
        .filter(|cf| cf.include_when_renaming)
        .map(|cf| cf.name.clone())
        .collect()
}

/// Evaluation input mirroring `CustomFormatInput` across both Sonarr and Radarr.
#[derive(Debug, Clone, Default)]
pub struct CustomFormatInput {
    pub release_title: String,
    pub release_group: Option<String>,
    pub quality: QualityModel,
    pub edition: Option<String>,
    pub languages: Vec<Language>,
    pub original_language: Option<Language>,
    pub indexer_flags: IndexerFlags,
    pub size_bytes: u64,
    pub release_type: ReleaseType,
    pub year: Option<u16>,
}

impl CustomFormat {
    /// Upstream `CustomFormatCalculationService` + `SpecificationMatchesGroup.DidMatch` logic:
    /// Specifications are grouped by implementation type.
    /// Within each group: NO required spec may fail AND AT LEAST ONE spec must match.
    /// Across all groups: EVERY type group must match.
    pub fn matches(&self, input: &CustomFormatInput) -> bool {
        if self.specifications.is_empty() {
            return false;
        }
        let mut by_type: BTreeMap<&'static str, Vec<(bool, bool)>> = BTreeMap::new();
        for spec in &self.specifications {
            let ok = spec.is_satisfied_by(input);
            by_type
                .entry(spec.spec.type_key())
                .or_default()
                .push((spec.required, ok));
        }
        by_type.values().all(|group| {
            let any_required_failed = group.iter().any(|(req, ok)| *req && !*ok);
            let all_false = group.iter().all(|(_, ok)| !*ok);
            !(any_required_failed || all_false)
        })
    }

    /// Parse a single Custom Format object from Sonarr v3/v4 API, Radarr v3/v5 API, or TRaSH JSON.
    pub fn from_arr_or_trash_json(val: &Value, is_movie: bool) -> Option<Self> {
        let kind = if is_movie {
            MediaKind::Movie
        } else {
            MediaKind::Tv
        };
        Self::from_canonical_or_arr_json(val, kind)
            .ok()
            .map(|c| c.format)
    }

    /// Normalize a canonical Monarr `CustomFormat` OR an ARR v3 / TRaSH Guides Custom Format JSON object.
    pub fn from_canonical_or_arr_json(
        val: &Value,
        kind: MediaKind,
    ) -> Result<CanonicalCustomFormat, String> {
        let obj = val
            .as_object()
            .ok_or_else(|| "custom format JSON must be an object".to_string())?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "custom format missing non-empty 'name'".to_string())?
            .to_string();

        let trash_id = obj
            .get("trash_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let id = obj
            .get("id")
            .and_then(|v| {
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .or_else(|| v.as_u64().map(|n| format!("arr:{n}")))
            })
            .or_else(|| {
                trash_id
                    .as_ref()
                    .map(|tid| format!("trash:{}:{tid}", kind.as_str()))
            })
            .unwrap_or_else(|| format!("cf:{}:{}", kind.as_str(), slugify_cf(&name)));

        let include_when_renaming = obj
            .get("include_when_renaming")
            .or_else(|| obj.get("includeCustomFormatWhenRenaming"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut trash_scores = BTreeMap::new();
        if let Some(ts_obj) = obj.get("trash_scores").and_then(Value::as_object) {
            for (k, v) in ts_obj {
                if let Some(score) = v.as_i64().and_then(|n| i32::try_from(n).ok()) {
                    trash_scores.insert(k.clone(), score);
                }
            }
        }

        let default_score = obj
            .get("default_score")
            .or_else(|| obj.get("score"))
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
            .or_else(|| trash_scores.get("default").copied());

        let managed_by = obj
            .get("managed_by")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                if trash_id.is_some() {
                    "trash".to_string()
                } else {
                    "user".to_string()
                }
            });

        let specs_val = obj
            .get("specifications")
            .or_else(|| obj.get("specs"))
            .ok_or_else(|| "custom format missing 'specifications' array".to_string())?;
        let specifications = Self::parse_specifications_canonical_or_arr(specs_val, kind)?;
        if specifications.is_empty() {
            return Err(format!(
                "custom format '{name}' must contain at least one valid specification"
            ));
        }

        Ok(CanonicalCustomFormat {
            format: Self {
                id,
                name,
                include_when_renaming,
                specifications,
                default_score,
            },
            trash_id,
            trash_scores,
            managed_by,
        })
    }

    /// Parse either canonical `Vec<CustomFormatSpecification>` OR ARR/TRaSH `[{implementation, fields}]` JSON.
    pub fn parse_specifications_canonical_or_arr(
        val: &Value,
        kind: MediaKind,
    ) -> Result<Vec<CustomFormatSpecification>, String> {
        let arr = val
            .as_array()
            .ok_or_else(|| "custom format specifications must be a JSON array".to_string())?;
        if arr.is_empty() {
            return Err("custom format specifications array cannot be empty".to_string());
        }
        let is_movie = kind == MediaKind::Movie;
        let mut out = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            if item.get("spec").is_some() {
                let spec: CustomFormatSpecification = serde_json::from_value(item.clone())
                    .map_err(|e| format!("invalid canonical specification[{idx}]: {e}"))?;
                validate_specification(&spec)?;
                out.push(spec);
            } else {
                let spec = parse_single_spec_checked(item, is_movie)
                    .map_err(|e| format!("invalid ARR/TRaSH specification[{idx}]: {e}"))?;
                validate_specification(&spec)?;
                out.push(spec);
            }
        }
        Ok(out)
    }

    /// Serialize this canonical `CustomFormat` into Sonarr v4 / Radarr v5 `/api/v3/customformat` JSON.
    pub fn to_arr_v3_json(&self, compat_id: u64) -> Value {
        let kind = if self.id.starts_with("trash:tv:") || self.id.starts_with("sonarr:") {
            MediaKind::Tv
        } else {
            MediaKind::Movie
        };
        self.to_arr_v3_json_for_kind(compat_id, kind)
    }

    /// Serialize this canonical `CustomFormat` into Sonarr v4 / Radarr v5 `/api/v3/customformat` JSON for a specific `MediaKind`.
    pub fn to_arr_v3_json_for_kind(&self, compat_id: u64, kind: MediaKind) -> Value {
        let is_movie = kind == MediaKind::Movie;
        let specs: Vec<Value> = self
            .specifications
            .iter()
            .map(|spec| spec_to_arr_v3_json(spec, is_movie))
            .collect();
        json!({
            "id": compat_id,
            "name": self.name,
            "includeCustomFormatWhenRenaming": self.include_when_renaming,
            "specifications": specs,
        })
    }
}

fn slugify_cf(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = false;
    for ch in name.chars() {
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
        "custom".to_string()
    } else {
        out
    }
}

fn validate_specification(spec: &CustomFormatSpecification) -> Result<(), String> {
    if spec.name.trim().is_empty() {
        return Err("specification name cannot be empty".to_string());
    }
    match &spec.spec {
        CustomFormatSpecKind::ReleaseTitle { pattern }
        | CustomFormatSpecKind::ReleaseGroup { pattern }
        | CustomFormatSpecKind::Edition { pattern } => {
            compile_ci_regex_checked(pattern)?;
        }
        CustomFormatSpecKind::Size { min_gb, max_gb } => {
            if !min_gb.is_finite() || !max_gb.is_finite() || *min_gb < 0.0 || *max_gb < 0.0 {
                return Err("size specification bounds must be finite non-negative numbers".into());
            }
            if *max_gb > 0.0 && min_gb > max_gb {
                return Err(format!(
                    "size specification min ({min_gb}) > max ({max_gb})"
                ));
            }
        }
        CustomFormatSpecKind::Year { min, max } => {
            if min > max {
                return Err(format!("year specification min ({min}) > max ({max})"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn spec_to_arr_v3_json(spec: &CustomFormatSpecification, is_movie: bool) -> Value {
    let implementation = spec.spec.type_key();
    let fields = match &spec.spec {
        CustomFormatSpecKind::ReleaseTitle { pattern }
        | CustomFormatSpecKind::ReleaseGroup { pattern }
        | CustomFormatSpecKind::Edition { pattern } => {
            vec![json!({ "name": "value", "value": pattern })]
        }
        CustomFormatSpecKind::Source { source } => {
            vec![json!({ "name": "value", "value": source.to_arr_id(is_movie) })]
        }
        CustomFormatSpecKind::Resolution { resolution } => {
            vec![json!({ "name": "value", "value": resolution })]
        }
        CustomFormatSpecKind::QualityModifier { modifier } => {
            vec![json!({ "name": "value", "value": modifier.to_arr_id() })]
        }
        CustomFormatSpecKind::Language {
            language,
            except_language,
        } => {
            vec![
                json!({ "name": "value", "value": language.to_arr_id() }),
                json!({ "name": "exceptLanguage", "value": except_language }),
            ]
        }
        CustomFormatSpecKind::IndexerFlag { flag } => {
            vec![json!({ "name": "value", "value": IndexerFlags::to_arr_flag_id(*flag, is_movie) })]
        }
        CustomFormatSpecKind::Size { min_gb, max_gb } => {
            vec![
                json!({ "name": "min", "value": min_gb }),
                json!({ "name": "max", "value": max_gb }),
            ]
        }
        CustomFormatSpecKind::ReleaseType { release_type } => {
            vec![json!({ "name": "value", "value": release_type.to_arr_id() })]
        }
        CustomFormatSpecKind::Year { min, max } => {
            vec![
                json!({ "name": "min", "value": min }),
                json!({ "name": "max", "value": max }),
            ]
        }
    };
    json!({
        "name": spec.name,
        "implementation": implementation,
        "implementationName": implementation,
        "negate": spec.negate,
        "required": spec.required,
        "fields": fields,
    })
}

/// Evaluate all configured `CustomFormat`s against `input`.
pub fn calculate_matching_custom_formats<'a>(
    formats: &'a [CustomFormat],
    input: &CustomFormatInput,
) -> Vec<&'a CustomFormat> {
    formats.iter().filter(|cf| cf.matches(input)).collect()
}

fn extract_field_value<'a>(fields: Option<&'a Value>, target_key: &str) -> Option<&'a Value> {
    let f = fields?;
    if let Some(obj) = f.as_object() {
        return obj.get(target_key);
    }
    if let Some(arr) = f.as_array() {
        for item in arr {
            if item
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case(target_key))
            {
                return item.get("value");
            }
        }
    }
    None
}

fn value_as_u64(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
}

fn value_as_i64(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
}

fn value_as_f64(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
}

fn parse_resolution_value(v: Option<&Value>) -> Option<u32> {
    if let Some(n) = value_as_u64(v) {
        return Some(n as u32);
    }
    let s = v?.as_str()?.trim().to_ascii_lowercase();
    let trimmed = s.trim_start_matches('r').trim_end_matches('p');
    trimmed.parse::<u32>().ok()
}

fn parse_single_spec_checked(
    val: &Value,
    is_movie: bool,
) -> Result<CustomFormatSpecification, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "specification must be a JSON object".to_string())?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Spec")
        .to_string();
    let impl_name = obj
        .get("implementation")
        .or_else(|| obj.get("implementationName"))
        .and_then(Value::as_str)
        .unwrap_or("ReleaseTitleSpecification");
    let negate = obj.get("negate").and_then(Value::as_bool).unwrap_or(false);
    let required = obj
        .get("required")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fields = obj.get("fields");

    let impl_l = impl_name.to_ascii_lowercase().replace(' ', "");
    let spec = match impl_l.as_str() {
        "releasetitlespecification" | "releasetitle" => {
            let pat = extract_field_value(fields, "value")
                .and_then(Value::as_str)
                .ok_or_else(|| "ReleaseTitleSpecification missing string 'value'".to_string())?
                .trim()
                .to_string();
            compile_ci_regex_checked(&pat)?;
            CustomFormatSpecKind::ReleaseTitle { pattern: pat }
        }
        "releasegroupspecification" | "releasegroup" => {
            let pat = extract_field_value(fields, "value")
                .and_then(Value::as_str)
                .ok_or_else(|| "ReleaseGroupSpecification missing string 'value'".to_string())?
                .trim()
                .to_string();
            compile_ci_regex_checked(&pat)?;
            CustomFormatSpecKind::ReleaseGroup { pattern: pat }
        }
        "editionspecification" | "edition" => {
            let pat = extract_field_value(fields, "value")
                .and_then(Value::as_str)
                .ok_or_else(|| "EditionSpecification missing string 'value'".to_string())?
                .trim()
                .to_string();
            compile_ci_regex_checked(&pat)?;
            CustomFormatSpecKind::Edition { pattern: pat }
        }
        "sourcespecification" | "source" => {
            let v = extract_field_value(fields, "value");
            let source = if let Some(n) = value_as_u64(v) {
                if is_movie {
                    match n {
                        0 => QualitySource::Unknown,
                        1 => QualitySource::Cam,
                        2 => QualitySource::Telesync,
                        3 => QualitySource::Telecine,
                        4 => QualitySource::Workprint,
                        5 => QualitySource::Dvd,
                        6 => QualitySource::Television,
                        7 => QualitySource::Web,
                        8 => QualitySource::WebRip,
                        9 => QualitySource::Bluray,
                        _ => QualitySource::Unknown,
                    }
                } else {
                    match n {
                        0 => QualitySource::Unknown,
                        1 => QualitySource::Television,
                        2 => QualitySource::TelevisionRaw,
                        3 => QualitySource::Web,
                        4 => QualitySource::WebRip,
                        5 => QualitySource::Dvd,
                        6 => QualitySource::Bluray,
                        7 => QualitySource::BlurayRaw,
                        8 => QualitySource::Workprint,
                        9 => QualitySource::Cam,
                        10 => QualitySource::Telesync,
                        11 => QualitySource::Telecine,
                        _ => QualitySource::Unknown,
                    }
                }
            } else if let Some(s) = v.and_then(Value::as_str) {
                QualitySource::parse_arr_str(s)
            } else {
                return Err("SourceSpecification missing numeric or string 'value'".to_string());
            };
            CustomFormatSpecKind::Source { source }
        }
        "resolutionspecification" | "resolution" => {
            let res = parse_resolution_value(extract_field_value(fields, "value"))
                .ok_or_else(|| "ResolutionSpecification missing 'value'".to_string())?;
            CustomFormatSpecKind::Resolution { resolution: res }
        }
        "qualitymodifierspecification" | "qualitymodifier" => {
            let v = extract_field_value(fields, "value");
            let modifier = if let Some(n) = value_as_u64(v) {
                match n {
                    1 => QualityModifier::Regional,
                    2 => QualityModifier::Screener,
                    3 => QualityModifier::RawHd,
                    4 => QualityModifier::BrDisk,
                    5 => QualityModifier::Remux,
                    _ => QualityModifier::None,
                }
            } else if let Some(s) = v.and_then(Value::as_str) {
                QualityModifier::parse_arr_str(s)
            } else {
                return Err("QualityModifierSpecification missing 'value'".to_string());
            };
            CustomFormatSpecKind::QualityModifier { modifier }
        }
        "languagespecification" | "language" => {
            let v = extract_field_value(fields, "value");
            let language = if let Some(id) = value_as_i64(v) {
                Language::from_arr_id(id as i32)
            } else if let Some(s) = v.and_then(Value::as_str) {
                Language::from_name(s)
            } else {
                return Err("LanguageSpecification missing 'value'".to_string());
            };
            let except_language = extract_field_value(fields, "exceptLanguage")
                .or_else(|| extract_field_value(fields, "except_language"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            CustomFormatSpecKind::Language {
                language,
                except_language,
            }
        }
        "indexerflagspecification" | "indexerflag" => {
            let v = extract_field_value(fields, "value");
            let flag = if let Some(raw_flag) = value_as_u64(v) {
                IndexerFlags::from_arr_flag_id(raw_flag as u32, is_movie)
            } else if let Some(s) = v.and_then(Value::as_str) {
                let parsed = IndexerFlags::parse_arr_str(s);
                if parsed == 0 {
                    return Err(format!("unknown IndexerFlagSpecification value '{s}'"));
                }
                parsed
            } else {
                return Err("IndexerFlagSpecification missing 'value'".to_string());
            };
            CustomFormatSpecKind::IndexerFlag { flag }
        }
        "sizespecification" | "size" => {
            let min_gb = value_as_f64(extract_field_value(fields, "min")).unwrap_or(0.0);
            let max_gb = value_as_f64(extract_field_value(fields, "max")).unwrap_or(1000.0);
            CustomFormatSpecKind::Size { min_gb, max_gb }
        }
        "releasetypespecification" | "releasetype" => {
            let v = extract_field_value(fields, "value");
            let release_type = if let Some(id) = value_as_i64(v) {
                ReleaseType::from_arr_id(id as i32)
            } else if let Some(s) = v.and_then(Value::as_str) {
                ReleaseType::parse_arr_str(s)
            } else {
                return Err("ReleaseTypeSpecification missing 'value'".to_string());
            };
            CustomFormatSpecKind::ReleaseType { release_type }
        }
        "yearspecification" | "year" => {
            let min = value_as_u64(extract_field_value(fields, "min")).unwrap_or(1900) as u16;
            let max = value_as_u64(extract_field_value(fields, "max")).unwrap_or(2100) as u16;
            CustomFormatSpecKind::Year { min, max }
        }
        other => return Err(format!("unsupported CF implementation '{other}'")),
    };

    Ok(CustomFormatSpecification {
        name,
        negate,
        required,
        spec,
    })
}

#[allow(dead_code)]
fn parse_single_spec(val: &Value, is_movie: bool) -> Option<CustomFormatSpecification> {
    parse_single_spec_checked(val, is_movie).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_movie_title;
    use serde_json::json;

    #[test]
    fn specification_matches_group_evaluates_multi_spec_trash_format() {
        // TRaSH "DV (WEBDL)": requires Source=WEB + DV title + NOT HDR title
        let val = json!({
            "trash_id": "9b27ab6498ec0f31a3353992e19434ca",
            "name": "DV (WEBDL)",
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
                    "fields": { "value": 3 }
                }
            ]
        });

        let cf = CustomFormat::from_arr_or_trash_json(&val, false).unwrap();
        let dv_web = parse_movie_title("Dune.2021.2160p.WEB-DL.DDP5.1.Atmos.DV.H265-GRP");
        let input_ok = CustomFormatInput {
            release_title: dv_web.release_title,
            release_group: dv_web.release_group,
            quality: dv_web.quality,
            edition: dv_web.edition,
            languages: dv_web.languages,
            original_language: None,
            indexer_flags: IndexerFlags::default(),
            size_bytes: 20_000_000_000,
            release_type: ReleaseType::Unknown,
            year: dv_web.year,
        };
        assert!(cf.matches(&input_ok));

        // DV + HDR10 hybrid should NOT match because Not HDR required spec fails!
        let dv_hdr = parse_movie_title("Dune.2021.2160p.WEB-DL.DDP5.1.Atmos.DV.HDR.H265-GRP");
        let input_bad = CustomFormatInput {
            release_title: dv_hdr.release_title,
            quality: dv_hdr.quality,
            languages: dv_hdr.languages,
            year: dv_hdr.year,
            ..Default::default()
        };
        assert!(!cf.matches(&input_bad));
    }

    #[test]
    fn lookaround_and_not_original_custom_formats_match_sonarr_trash() {
        // TRaSH "iT" with lookahead regex must NOT match AMZN WEB-DL, only iT WEB-DL
        let it_val = json!({
            "name": "iT",
            "score": 75,
            "specifications": [
                {
                    "name": "iTunes",
                    "implementation": "ReleaseTitleSpecification",
                    "negate": false,
                    "required": false,
                    "fields": [{ "name": "value", "value": "\\b(it|itunes)\\b(?=[ ._-]web[ ._-]?(dl|rip)\\b)" }]
                },
                {
                    "name": "WEBDL",
                    "implementation": "SourceSpecification",
                    "negate": false,
                    "required": false,
                    "fields": [{ "name": "value", "value": 3 }]
                }
            ]
        });
        let it_cf = CustomFormat::from_arr_or_trash_json(&it_val, false).unwrap();
        assert_eq!(it_cf.specifications.len(), 2);

        let not_orig_val = json!({
            "name": "Language: Not Original",
            "score": -10000,
            "specifications": [
                {
                    "name": "Not Original Language",
                    "implementation": "LanguageSpecification",
                    "negate": true,
                    "required": false,
                    "fields": [{ "name": "value", "value": -2 }, { "name": "exceptLanguage", "value": false }]
                }
            ]
        });
        let not_orig_cf = CustomFormat::from_arr_or_trash_json(&not_orig_val, false).unwrap();

        let amzn_en =
            parse_movie_title("Animal.Control.S05E08.720p.AMZN.WEB-DL.DDP5.1.H.264-Kitsune");
        let input_en = CustomFormatInput {
            release_title: amzn_en.release_title.clone(),
            release_group: amzn_en.release_group.clone(),
            quality: amzn_en.quality.clone(),
            languages: amzn_en.languages.clone(),
            original_language: None,
            ..Default::default()
        };
        assert!(!it_cf.matches(&input_en));
        assert!(!not_orig_cf.matches(&input_en));

        let fr = CustomFormatInput {
            release_title: "Animal.Control.S05E08.FRENCH.720p.WEB-DL-GRP".into(),
            languages: vec![Language::French],
            original_language: None,
            ..Default::default()
        };
        assert!(not_orig_cf.matches(&fr));
    }

    #[test]
    fn radarr_and_sonarr_source_ids_indexer_flags_and_language_any_work() {
        let radarr_web = json!({
            "name": "Radarr WEB",
            "specifications": [{
                "name": "WEB",
                "implementation": "SourceSpecification",
                "fields": { "value": 7 }
            }]
        });
        let r_cf = CustomFormat::from_arr_or_trash_json(&radarr_web, true).unwrap();
        let dune = parse_movie_title("Dune.2024.2160p.WEB-DL-GRP");
        assert!(r_cf.matches(&CustomFormatInput {
            release_title: dune.release_title.clone(),
            quality: dune.quality.clone(),
            languages: dune.languages.clone(),
            ..Default::default()
        }));

        let radarr_bluray = json!({
            "name": "Radarr Bluray Source matches Remux",
            "specifications": [{
                "name": "Bluray",
                "implementation": "SourceSpecification",
                "fields": { "value": 9 }
            }]
        });
        let rb_cf = CustomFormat::from_arr_or_trash_json(&radarr_bluray, true).unwrap();
        let remux = parse_movie_title("Dune.2024.2160p.UHD.BluRay.REMUX-GRP");
        assert!(rb_cf.matches(&CustomFormatInput {
            release_title: remux.release_title,
            quality: remux.quality,
            languages: remux.languages,
            ..Default::default()
        }));

        // Sonarr Internal flag (8) -> canonical G_INTERNAL (32); empty languages falls back cleanly
        let sonarr_flag = json!({
            "name": "Sonarr Internal + Any Lang",
            "specifications": [
                {
                    "name": "Internal",
                    "implementation": "IndexerFlagSpecification",
                    "fields": { "value": 8 }
                },
                {
                    "name": "Any",
                    "implementation": "LanguageSpecification",
                    "fields": { "value": -1 }
                }
            ]
        });
        let sf_cf = CustomFormat::from_arr_or_trash_json(&sonarr_flag, false).unwrap();
        assert!(sf_cf.matches(&CustomFormatInput {
            release_title: "Show.S01E01.1080p.WEB-DL".into(),
            indexer_flags: IndexerFlags::from_bitmask(IndexerFlags::G_INTERNAL),
            languages: Vec::new(),
            ..Default::default()
        }));
    }

    #[test]
    fn all_eleven_cf_specs_roundtrip_and_evaluate_negate_required() {
        let arr_json = json!({
            "trash_id": "11111111111111111111111111111111",
            "name": "Comprehensive Movie Spec",
            "includeCustomFormatWhenRenaming": true,
            "trash_scores": { "default": 450, "anime": 900 },
            "specifications": [
                { "name": "Title", "implementation": "ReleaseTitleSpecification", "negate": false, "required": true, "fields": { "value": "\\bIMAX\\b" } },
                { "name": "Not CAM", "implementation": "ReleaseTitleSpecification", "negate": true, "required": true, "fields": { "value": "\\bCAM\\b" } },
                { "name": "Group", "implementation": "ReleaseGroupSpecification", "negate": false, "required": true, "fields": { "value": "^FraMeSToR$" } },
                { "name": "Edition", "implementation": "EditionSpecification", "negate": false, "required": true, "fields": { "value": "IMAX" } },
                { "name": "Source Bluray", "implementation": "SourceSpecification", "negate": false, "required": true, "fields": { "value": 9 } },
                { "name": "Res 2160", "implementation": "ResolutionSpecification", "negate": false, "required": true, "fields": { "value": 2160 } },
                { "name": "Mod Remux", "implementation": "QualityModifierSpecification", "negate": false, "required": true, "fields": { "value": 5 } },
                { "name": "Lang English", "implementation": "LanguageSpecification", "negate": false, "required": true, "fields": [{ "name": "value", "value": 1 }, { "name": "exceptLanguage", "value": false }] },
                { "name": "Flag Freeleech", "implementation": "IndexerFlagSpecification", "negate": false, "required": true, "fields": { "value": 1 } },
                { "name": "Size 10-80", "implementation": "SizeSpecification", "negate": false, "required": true, "fields": { "min": 10.0, "max": 80.0 } },
                { "name": "Year 2020-2026", "implementation": "YearSpecification", "negate": false, "required": true, "fields": { "min": 2020, "max": 2026 } },
                { "name": "ReleaseType Unknown", "implementation": "ReleaseTypeSpecification", "negate": false, "required": true, "fields": { "value": 0 } }
            ]
        });

        let ccf = CustomFormat::from_canonical_or_arr_json(&arr_json, MediaKind::Movie).unwrap();
        assert_eq!(
            ccf.trash_id.as_deref(),
            Some("11111111111111111111111111111111")
        );
        assert_eq!(ccf.score_for_set(Some("anime")), Some(900));
        assert_eq!(ccf.score_for_set(None), Some(450));
        assert_eq!(ccf.format.specifications.len(), 12);

        let v3 = ccf.format.to_arr_v3_json_for_kind(42, MediaKind::Movie);
        let roundtrip = CustomFormat::from_canonical_or_arr_json(&v3, MediaKind::Movie).unwrap();
        assert_eq!(roundtrip.format.specifications, ccf.format.specifications);
        assert!(roundtrip.format.include_when_renaming);

        let good_input = CustomFormatInput {
            release_title: "Dune.Part.Two.2024.IMAX.2160p.UHD.BluRay.REMUX-FraMeSToR".into(),
            release_group: Some("FraMeSToR".into()),
            quality: QualityModel {
                quality: ArrQuality::Remux2160p,
                revision: crate::quality::Revision::default(),
            },
            edition: Some("IMAX".into()),
            languages: vec![Language::English],
            original_language: Some(Language::English),
            indexer_flags: IndexerFlags::from_bitmask(IndexerFlags::G_FREELEECH),
            size_bytes: 30 * 1_073_741_824,
            release_type: ReleaseType::Unknown,
            year: Some(2024),
        };
        assert!(ccf.format.matches(&good_input));

        // Failing size spec (too small) should fail the CF
        let too_small = CustomFormatInput {
            size_bytes: 2 * 1_073_741_824,
            ..good_input.clone()
        };
        assert!(!ccf.format.matches(&too_small));

        // Failing year spec should fail the CF
        let old_year = CustomFormatInput {
            year: Some(1999),
            ..good_input
        };
        assert!(!ccf.format.matches(&old_year));
    }

    #[test]
    fn invalid_regex_oversized_pattern_and_regex_cache_bound_are_enforced() {
        let bad_regex = json!({
            "name": "Bad Regex",
            "specifications": [{
                "name": "Broken",
                "implementation": "ReleaseTitleSpecification",
                "fields": { "value": "[unclosed" }
            }]
        });
        assert!(CustomFormat::from_canonical_or_arr_json(&bad_regex, MediaKind::Movie).is_err());

        let huge_pattern = "a".repeat(MAX_REGEX_PATTERN_BYTES + 1);
        let too_long = json!({
            "name": "Too Long",
            "specifications": [{
                "name": "Huge",
                "implementation": "ReleaseTitleSpecification",
                "fields": { "value": huge_pattern }
            }]
        });
        assert!(CustomFormat::from_canonical_or_arr_json(&too_long, MediaKind::Movie).is_err());

        let bad_size = json!({
            "name": "Bad Size",
            "specifications": [{
                "name": "Inverted",
                "implementation": "SizeSpecification",
                "fields": { "min": 50.0, "max": 10.0 }
            }]
        });
        assert!(CustomFormat::from_canonical_or_arr_json(&bad_size, MediaKind::Movie).is_err());

        for i in 0..(MAX_REGEX_CACHE_ENTRIES + 64) {
            let pat = format!("bounded_pattern_{i}");
            assert!(ci_regex_is_match(&pat, &format!("release_{pat}_test")));
        }
        assert!(regex_cache_len() <= MAX_REGEX_CACHE_ENTRIES);
    }

    #[test]
    fn fancy_regex_evil_backtracking_pattern_bounded_under_50ms() {
        // Lookahead forces compilation via fancy_regex while nested quantifiers trigger
        // catastrophic backtracking on an unmatched string.
        let evil_pattern = r"^(a+)+(?=[!])";
        let input = "a".repeat(48);
        let before_count = fancy_regex_backtrack_exceeded_count();
        let started = std::time::Instant::now();
        let matched = ci_regex_is_match(evil_pattern, &input);
        let elapsed = started.elapsed();

        assert!(!matched);
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "fancy_regex ReDoS guard took {elapsed:?} (expected < 50ms)"
        );
        assert!(
            fancy_regex_backtrack_exceeded_count() > before_count,
            "expected BacktrackLimitExceeded counter to increment"
        );
    }

    #[test]
    fn is_pack_only_release_type_classifies_specs_accurately() {
        let season_pack = CustomFormat {
            id: "sp".into(),
            name: "Season Pack".into(),
            include_when_renaming: false,
            default_score: None,
            specifications: vec![CustomFormatSpecification {
                name: "Season Pack".into(),
                negate: false,
                required: true,
                spec: CustomFormatSpecKind::ReleaseType {
                    release_type: ReleaseType::SeasonPack,
                },
            }],
        };
        assert!(season_pack.is_pack_only_release_type());

        let multi_pack = CustomFormat {
            id: "msp".into(),
            name: "Multi Season Pack".into(),
            include_when_renaming: false,
            default_score: None,
            specifications: vec![CustomFormatSpecification {
                name: "Multi".into(),
                negate: false,
                required: false,
                spec: CustomFormatSpecKind::ReleaseType {
                    release_type: ReleaseType::MultiSeasonPack,
                },
            }],
        };
        assert!(multi_pack.is_pack_only_release_type());

        let negated_pack = CustomFormat {
            id: "nsp".into(),
            name: "Not Season Pack".into(),
            include_when_renaming: false,
            default_score: None,
            specifications: vec![CustomFormatSpecification {
                name: "Not Season Pack".into(),
                negate: true,
                required: true,
                spec: CustomFormatSpecKind::ReleaseType {
                    release_type: ReleaseType::SeasonPack,
                },
            }],
        };
        assert!(!negated_pack.is_pack_only_release_type());

        let single_ep = CustomFormat {
            id: "se".into(),
            name: "Single Episode".into(),
            include_when_renaming: false,
            default_score: None,
            specifications: vec![CustomFormatSpecification {
                name: "Single Episode".into(),
                negate: false,
                required: true,
                spec: CustomFormatSpecKind::ReleaseType {
                    release_type: ReleaseType::SingleEpisode,
                },
            }],
        };
        assert!(!single_ep.is_pack_only_release_type());

        let compound_pack = CustomFormat {
            id: "csp".into(),
            name: "WEB Tier 01 Season Pack".into(),
            include_when_renaming: false,
            default_score: None,
            specifications: vec![
                CustomFormatSpecification {
                    name: "Season Pack".into(),
                    negate: false,
                    required: true,
                    spec: CustomFormatSpecKind::ReleaseType {
                        release_type: ReleaseType::SeasonPack,
                    },
                },
                CustomFormatSpecification {
                    name: "NTb".into(),
                    negate: false,
                    required: false,
                    spec: CustomFormatSpecKind::ReleaseGroup {
                        pattern: "^NTb$".into(),
                    },
                },
            ],
        };
        assert!(compound_pack.is_pack_only_release_type());

        let non_rt = CustomFormat {
            id: "web".into(),
            name: "WEB Tier 01".into(),
            include_when_renaming: false,
            default_score: None,
            specifications: vec![CustomFormatSpecification {
                name: "NTb".into(),
                negate: false,
                required: false,
                spec: CustomFormatSpecKind::ReleaseGroup {
                    pattern: "^NTb$".into(),
                },
            }],
        };
        assert!(!non_rt.is_pack_only_release_type());
    }

    #[test]
    fn as31_as32_size_max_zero_unlimited_and_non_capturing_group_ci() {
        let size_spec = CustomFormatSpecification {
            name: "Min 5GB".into(),
            negate: false,
            required: true,
            spec: CustomFormatSpecKind::Size {
                min_gb: 5.0,
                max_gb: 0.0,
            },
        };
        let input = CustomFormatInput {
            release_title: "Movie.2024.HDR.mkv".into(),
            release_group: None,
            quality: QualityModel::default(),
            edition: None,
            languages: vec![],
            original_language: None,
            indexer_flags: IndexerFlags::default(),
            size_bytes: 12 * 1_073_741_824,
            release_type: ReleaseType::Unknown,
            year: Some(2024),
        };
        assert!(size_spec.is_satisfied_by(&input));
        assert!(ci_regex_is_match(r"(?:^|\.)hdr", "Movie.2024.HDR.mkv"));
    }
}
