use crate::parser::ReleaseType;
use crate::quality::{
    ArrQuality, IndexerFlags, Language, QualityModel, QualityModifier, QualitySource,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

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
                input.size_bytes > min_bytes && input.size_bytes <= max_bytes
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

#[derive(Clone)]
enum CiRegex {
    Standard(Regex),
    Fancy(std::sync::Arc<fancy_regex::Regex>),
}

static REGEX_CACHE: std::sync::LazyLock<
    std::sync::RwLock<std::collections::HashMap<String, Option<CiRegex>>>,
> = std::sync::LazyLock::new(|| std::sync::RwLock::new(std::collections::HashMap::new()));

fn compile_ci_regex(pat: &str) -> Option<CiRegex> {
    if let Ok(guard) = REGEX_CACHE.read() {
        if let Some(cached) = guard.get(pat) {
            return cached.clone();
        }
    }
    let normalized = if pat.starts_with("(?") {
        pat.to_string()
    } else {
        format!("(?i){pat}")
    };
    let compiled = Regex::new(&normalized)
        .or_else(|_| Regex::new(pat))
        .map(CiRegex::Standard)
        .ok()
        .or_else(|| {
            fancy_regex::Regex::new(&normalized)
                .or_else(|_| fancy_regex::Regex::new(pat))
                .map(|r| CiRegex::Fancy(std::sync::Arc::new(r)))
                .ok()
        });
    if let Ok(mut guard) = REGEX_CACHE.write() {
        guard.insert(pat.to_string(), compiled.clone());
    }
    compiled
}

fn ci_regex_is_match(pat: &str, text: &str) -> bool {
    match compile_ci_regex(pat) {
        Some(CiRegex::Standard(re)) => re.is_match(text),
        Some(CiRegex::Fancy(re)) => re.is_match(text).unwrap_or(false),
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
        let obj = val.as_object()?;
        let name = obj.get("name").and_then(Value::as_str)?.trim().to_string();
        if name.is_empty() {
            return None;
        }
        let id = obj
            .get("trash_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| obj.get("id").and_then(Value::as_u64).map(|n| n.to_string()))
            .unwrap_or_else(|| name.to_ascii_lowercase().replace(' ', "-"));
        let include_when_renaming = obj
            .get("includeCustomFormatWhenRenaming")
            .or_else(|| obj.get("include_when_renaming"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let default_score = obj
            .get("score")
            .and_then(Value::as_i64)
            .or_else(|| {
                obj.get("trash_scores")
                    .and_then(|t| t.get("default"))
                    .and_then(Value::as_i64)
            })
            .and_then(|n| i32::try_from(n).ok());

        let specs_arr = obj.get("specifications").and_then(Value::as_array)?;
        let mut specifications = Vec::new();
        for s in specs_arr {
            if let Some(parsed) = parse_single_spec(s, is_movie) {
                specifications.push(parsed);
            }
        }
        if specifications.is_empty() {
            return None;
        }
        Some(Self {
            id,
            name,
            include_when_renaming,
            specifications,
            default_score,
        })
    }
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

fn parse_single_spec(val: &Value, is_movie: bool) -> Option<CustomFormatSpecification> {
    let obj = val.as_object()?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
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
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            compile_ci_regex(&pat)?;
            CustomFormatSpecKind::ReleaseTitle { pattern: pat }
        }
        "releasegroupspecification" | "releasegroup" => {
            let pat = extract_field_value(fields, "value")
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            compile_ci_regex(&pat)?;
            CustomFormatSpecKind::ReleaseGroup { pattern: pat }
        }
        "editionspecification" | "edition" => {
            let pat = extract_field_value(fields, "value")
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            compile_ci_regex(&pat)?;
            CustomFormatSpecKind::Edition { pattern: pat }
        }
        "sourcespecification" | "source" => {
            let v = extract_field_value(fields, "value");
            let source = if let Some(s) = v.and_then(Value::as_str) {
                QualitySource::parse_arr_str(s)
            } else if is_movie {
                match value_as_u64(v)? {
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
                match value_as_u64(v)? {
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
            };
            CustomFormatSpecKind::Source { source }
        }
        "resolutionspecification" | "resolution" => {
            let res = value_as_u64(extract_field_value(fields, "value"))? as u32;
            CustomFormatSpecKind::Resolution { resolution: res }
        }
        "qualitymodifierspecification" | "qualitymodifier" => {
            let v = extract_field_value(fields, "value");
            let modifier = if let Some(s) = v.and_then(Value::as_str) {
                QualityModifier::parse_arr_str(s)
            } else {
                match value_as_u64(v)? {
                    1 => QualityModifier::Regional,
                    2 => QualityModifier::Screener,
                    3 => QualityModifier::RawHd,
                    4 => QualityModifier::BrDisk,
                    5 => QualityModifier::Remux,
                    _ => QualityModifier::None,
                }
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
                return None;
            };
            let except_language = extract_field_value(fields, "exceptLanguage")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            CustomFormatSpecKind::Language {
                language,
                except_language,
            }
        }
        "indexerflagspecification" | "indexerflag" => {
            let raw_flag = value_as_u64(extract_field_value(fields, "value"))? as u32;
            let flag = IndexerFlags::from_arr_flag_id(raw_flag, is_movie);
            CustomFormatSpecKind::IndexerFlag { flag }
        }
        "sizespecification" | "size" => {
            let min_gb = value_as_f64(extract_field_value(fields, "min")).unwrap_or(0.0);
            let max_gb = value_as_f64(extract_field_value(fields, "max")).unwrap_or(1000.0);
            CustomFormatSpecKind::Size { min_gb, max_gb }
        }
        "releasetypespecification" | "releasetype" => {
            let id = value_as_i64(extract_field_value(fields, "value"))? as i32;
            CustomFormatSpecKind::ReleaseType {
                release_type: ReleaseType::from_arr_id(id),
            }
        }
        "yearspecification" | "year" => {
            let min = value_as_u64(extract_field_value(fields, "min")).unwrap_or(1900) as u16;
            let max = value_as_u64(extract_field_value(fields, "max")).unwrap_or(2100) as u16;
            CustomFormatSpecKind::Year { min, max }
        }
        _ => return None,
    };

    Some(CustomFormatSpecification {
        name,
        negate,
        required,
        spec,
    })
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
}
