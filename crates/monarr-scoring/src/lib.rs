mod library_resolution;
pub use library_resolution::library_resolution;
pub mod btn_taxonomy;
mod catalog;
pub mod custom_formats;
pub mod decision;
pub mod organizer;
pub mod parser;
pub mod profiles;
pub mod quality;
pub mod trash_sync;

pub use btn_taxonomy::{
    canonical_btn_group, canonical_btn_web_source, check_btn_forbidden_group, classify_btn_group,
    classify_btn_web_source, is_btn_disallowed_format, BtnForbiddenGroupVerdict, BtnOrigin,
    BtnWebSourcePolicy, BTN_APPROVED_WEB_SOURCES, BTN_FORBIDDEN_GROUPS_UNCONDITIONAL,
    BTN_INTERNAL_GROUPS,
};

pub use custom_formats::{
    calculate_matching_custom_formats, custom_format_names_for_renaming,
    fancy_regex_backtrack_exceeded_count, regex_cache_len, CanonicalCustomFormat, CustomFormat,
    CustomFormatInput, CustomFormatSpecKind, CustomFormatSpecification,
    MAX_FANCY_REGEX_BACKTRACK_LIMIT, MAX_REGEX_CACHE_ENTRIES, MAX_REGEX_COMPILED_SIZE_BYTES,
    MAX_REGEX_PATTERN_BYTES,
};
pub use decision::{
    compare_decisions_descending, evaluate_download_decision, score_explanation_from_decision,
    score_explanation_from_decision_with_profile, ComparableDecision, DecisionEvaluationInput,
    DecisionRules, DomainDecisionContext, DownloadDecision, DownloadRejection,
    DownloadRejectionReason, ExistingMediaSnapshot, RejectionType, UpgradableSpecification,
};
pub use organizer::{
    build_audiobook_path, build_book_path, build_feed_entry_path, build_illustrated_path,
    build_music_track_path, build_radarr_movie_path, build_radarr_movie_path_with_mediainfo,
    build_sonarr_episode_path, build_sonarr_episode_path_with_mediainfo, clean_filename_segment,
    media_kind_capability, AudiobookNamingConfig, AudiobookRenameContext, BookNamingConfig,
    BookRenameContext, ColonReplacementFormat, FeedNamingConfig, FeedRenameContext,
    IllustratedNamingConfig, IllustratedRenameContext, MediaInfoTokens, MediaKindCapability,
    MultiEpisodeStyle, MusicNamingConfig, MusicRenameContext, RadarrNamingConfig,
    RadarrRenameContext, SonarrNamingConfig, SonarrRenameContext, TrashRadarrNamingPreset,
    TrashSonarrNamingPreset, MEDIA_KIND_CAPABILITIES,
};
pub use parser::{
    canonical_title_matches, has_token, is_hashed_or_obfuscated_title, is_sample_filename,
    normalize_search_title, parse_episode_title, parse_languages, parse_movie_edition,
    parse_movie_title, parse_quality, parse_release_group, stated_episodes, ParsedEpisodeInfo,
    ParsedMovieInfo, ReleaseType,
};
pub use profiles::{
    compare_quality_and_revision, ArrQualityProfile, DelayProfile, MediaKindDefaultWrapper,
    QualityIndex, QualityProfileItem, ReleaseProfile,
};
pub use quality::{
    ArrQuality, IndexerFlags, Language, ProperDownloadTypes, QualityDefinition, QualityModel,
    QualityModifier, QualitySource, Revision,
};
pub use trash_sync::{
    apply_policy_sync_tx, apply_profile_bundle_extended, builtin_trash_custom_formats,
    builtin_trash_naming_json, builtin_trash_quality_definitions, check_quality_profile_in_use,
    compat_row_id, delete_custom_format_tx, delete_policy_sync_config, delete_quality_profile_tx,
    evaluate_candidate_canonical, evaluate_catalog_candidate,
    evaluate_catalog_candidate_with_invocation, find_custom_format_by_trash_id,
    find_quality_profile_by_trash_id, get_canonical_policy_sync_state, get_policy_sync_config,
    is_hex64, kind_policy_revision_snapshot, list_canonical_custom_formats,
    list_canonical_policy_sync_states, list_canonical_quality_profiles, list_policy_sync_configs,
    load_delay_profiles_conn, load_item_tags_conn, load_release_profiles_conn,
    next_policy_review_id, parse_trash_quality_sizes_json, policy_revision_for_kind,
    refresh_tv_series_cutoffs, refresh_tv_series_cutoffs_conn, repair_canonical_scoring_rows,
    resolve_quality_profile_identifier, rollback_policy_revision, table_exists,
    upsert_canonical_custom_format, upsert_canonical_policy_sync_state,
    upsert_canonical_quality_profile, upsert_policy_sync_config, BundleExtendedApply,
    CanonicalCustomFormatRow, CanonicalPolicySnapshot, CanonicalPolicySyncStateRow,
    CanonicalQualityProfileRow, CustomFormatDeleteResult, PolicySyncApplyBatch,
    PolicySyncApplyStats, PolicySyncConfigRow, QualityProfileDeleteResult, QualityProfileUsage,
    ScoringRepairReport, UnrepresentableField,
};

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex, OnceLock};

struct BoundedExactRegexCache {
    map: HashMap<String, Option<Regex>>,
    order: VecDeque<String>,
}

impl Default for BoundedExactRegexCache {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl BoundedExactRegexCache {
    fn get_or_compile(&mut self, pat: &str) -> Option<Regex> {
        if let Some(cached) = self.map.get(pat) {
            return cached.clone();
        }
        let compiled = Regex::new(pat).ok();
        while self.map.len() >= MAX_REGEX_CACHE_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(pat.to_string());
        self.map.insert(pat.to_string(), compiled.clone());
        compiled
    }
}

static EXACT_REGEX_CACHE: LazyLock<Mutex<BoundedExactRegexCache>> =
    LazyLock::new(|| Mutex::new(BoundedExactRegexCache::default()));

fn cached_exact_regex(pat: &str) -> Option<Regex> {
    if let Ok(mut guard) = EXACT_REGEX_CACHE.lock() {
        return guard.get_or_compile(pat);
    }
    Regex::new(pat).ok()
}

#[cfg(test)]
fn exact_regex_cache_len() -> usize {
    EXACT_REGEX_CACHE.lock().map(|g| g.map.len()).unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Unknown,
    R480p,
    R576p,
    R720p,
    R1080p,
    R2160p,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaSource {
    Unknown,
    Cam,
    Dvd,
    Hdtv,
    WebRip,
    WebDl,
    BluRay,
    Remux,
    Cd,
    Vinyl,
    WebAudio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    Unknown,
    Xvid,
    H264,
    Hevc,
    Av1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HdrFormat {
    Sdr,
    Hdr10,
    Hdr10Plus,
    DolbyVision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFormat {
    Unknown,
    Aac,
    Mp3320,
    Ac3,
    Ddp,
    DdpAtmos,
    Dts,
    DtsHdHra,
    DtsHdMa,
    TrueHd,
    TrueHdAtmos,
    Lpcm,
    Flac,
    Flac24,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedRelease {
    pub raw_title: String,
    pub clean_title: String,
    pub year: Option<u16>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub is_season_pack: bool,
    pub resolution: Resolution,
    pub source: MediaSource,
    pub video_codec: VideoCodec,
    pub hdr: HdrFormat,
    pub audio: AudioFormat,
    pub release_group: Option<String>,
    pub is_proper: bool,
    pub is_repack: bool,
    pub is_lossless_audio: bool,
    pub quality_label: String,
    #[serde(default)]
    pub edition: Option<String>,
    #[serde(default)]
    pub format_tag: Option<String>,
    #[serde(default)]
    pub episodes: Vec<u32>,
    #[serde(default)]
    pub absolute_episodes: Vec<u32>,
    #[serde(default)]
    pub air_date: Option<String>,
    #[serde(default)]
    pub quality: Option<QualityModel>,
    #[serde(default)]
    pub languages: Vec<Language>,
    #[serde(default)]
    pub hardcoded_subs: Option<String>,
    #[serde(default)]
    pub release_type: ReleaseType,
    #[serde(default)]
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub tmdb_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomFormatRule {
    pub name: String,
    pub pattern: String,
    pub score: i32,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub banned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityProfile {
    pub name: String,
    pub min_score: i32,
    pub cutoff_score: i32,
    pub allowed_resolutions: Vec<Resolution>,
    pub custom_formats: Vec<CustomFormatRule>,
}

impl QualityProfile {
    pub fn preset(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "uhd-remux" | "2160p" => Self {
                name: "uhd-remux".into(),
                min_score: 500,
                cutoff_score: 2500,
                allowed_resolutions: vec![Resolution::R2160p, Resolution::R1080p],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "REMUX".into(),
                        pattern: r"(?i)\bremux\b".into(),
                        score: 800,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "Dolby Vision".into(),
                        pattern: r"(?i)\b(dv|dovi|dolby[\.\s-]?vision)\b".into(),
                        score: 400,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "TrueHD Atmos".into(),
                        pattern: r"(?i)truehd.*atmos|atmos.*truehd".into(),
                        score: 350,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "CAM/TS Ban".into(),
                        pattern: r"(?i)\b(cam|hdcam|telesync|hdts|ts)\b".into(),
                        score: -10000,
                        required: false,
                        banned: true,
                    },
                ],
            },
            "lossless-flac" | "music" => Self {
                name: "lossless-flac".into(),
                min_score: 200,
                cutoff_score: 1200,
                allowed_resolutions: vec![Resolution::Unknown],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "FLAC 24-bit".into(),
                        pattern: r"(?i)flac.*24[\s-]?bit|24[\s-]?bit.*flac".into(),
                        score: 600,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "FLAC".into(),
                        pattern: r"(?i)\bflac\b".into(),
                        score: 400,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "Log + Cue".into(),
                        pattern: r"(?i)\blog\b.*\bcue\b|\bcue\b.*\blog\b".into(),
                        score: 150,
                        required: false,
                        banned: false,
                    },
                ],
            },
            "hd-bluray-web" | "hd-1080p" => Self {
                name: "hd-bluray-web".into(),
                min_score: 200,
                cutoff_score: 1600,
                allowed_resolutions: vec![Resolution::R1080p, Resolution::R720p],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "BluRay".into(),
                        pattern: r"(?i)\bblu-?ray\b".into(),
                        score: 400,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "WEB-DL".into(),
                        pattern: r"(?i)\bweb-?dl\b".into(),
                        score: 250,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "CAM/TS Ban".into(),
                        pattern: r"(?i)\b(cam|hdcam|telesync|hdts|ts)\b".into(),
                        score: -10000,
                        required: false,
                        banned: true,
                    },
                ],
            },
            "anime-dual-audio" | "anime" => Self {
                name: "anime-dual-audio".into(),
                min_score: 200,
                cutoff_score: 1700,
                allowed_resolutions: vec![
                    Resolution::R1080p,
                    Resolution::R720p,
                    Resolution::R2160p,
                ],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "Dual Audio".into(),
                        pattern: r"(?i)\b(dual[\s\.-]?audio|multi[\s\.-]?audio)\b".into(),
                        score: 500,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "10-bit HEVC".into(),
                        pattern: r"(?i)\b(10-?bit|hi10p)\b".into(),
                        score: 250,
                        required: false,
                        banned: false,
                    },
                ],
            },
            "ebook-epub" | "books" => Self {
                name: "ebook-epub".into(),
                min_score: 100,
                cutoff_score: 600,
                allowed_resolutions: vec![Resolution::Unknown],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "EPUB".into(),
                        pattern: r"(?i)\bepub\b".into(),
                        score: 450,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "AZW3/MOBI".into(),
                        pattern: r"(?i)\b(azw3|mobi)\b".into(),
                        score: 250,
                        required: false,
                        banned: false,
                    },
                ],
            },
            "audiobook-mp3" => Self {
                name: "audiobook-mp3".into(),
                min_score: 100,
                cutoff_score: 700,
                allowed_resolutions: vec![Resolution::Unknown],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "MP3".into(),
                        pattern: r"(?i)\bmp3\b".into(),
                        score: 500,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "Unabridged".into(),
                        pattern: r"(?i)\bunabridged\b".into(),
                        score: 200,
                        required: false,
                        banned: false,
                    },
                ],
            },
            "audiobook-m4b" | "audiobooks" => Self {
                name: "audiobook-m4b".into(),
                min_score: 100,
                cutoff_score: 700,
                allowed_resolutions: vec![Resolution::Unknown],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "M4B Chaptered".into(),
                        pattern: r"(?i)\bm4b\b".into(),
                        score: 500,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "Unabridged".into(),
                        pattern: r"(?i)\bunabridged\b".into(),
                        score: 200,
                        required: false,
                        banned: false,
                    },
                ],
            },
            "comics-cbz" | "comics" => Self {
                name: "comics-cbz".into(),
                min_score: 100,
                cutoff_score: 600,
                allowed_resolutions: vec![Resolution::Unknown],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "CBZ".into(),
                        pattern: r"(?i)\bcbz\b".into(),
                        score: 450,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "Digital-HD".into(),
                        pattern: r"(?i)\b(digital|webrip)\b".into(),
                        score: 150,
                        required: false,
                        banned: false,
                    },
                ],
            },
            "manga-cbz" | "manga" => Self {
                name: "manga-cbz".into(),
                min_score: 100,
                cutoff_score: 650,
                allowed_resolutions: vec![Resolution::Unknown],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "CBZ".into(),
                        pattern: r"(?i)\bcbz\b".into(),
                        score: 450,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "Official/Digital".into(),
                        pattern: r"(?i)\b(official|digital|v\d{2})\b".into(),
                        score: 200,
                        required: false,
                        banned: false,
                    },
                ],
            },
            "adult-hd" | "whisparr" => Self {
                name: "adult-hd".into(),
                min_score: 200,
                cutoff_score: 1300,
                allowed_resolutions: vec![
                    Resolution::R2160p,
                    Resolution::R1080p,
                    Resolution::R720p,
                ],
                custom_formats: vec![CustomFormatRule {
                    name: "HEVC/MP4".into(),
                    pattern: r"(?i)\b(x265|hevc|mp4)\b".into(),
                    score: 200,
                    required: false,
                    banned: false,
                }],
            },
            "feeds-video" | "feeds" => Self {
                name: "feeds-video".into(),
                min_score: 50,
                cutoff_score: 900,
                allowed_resolutions: vec![
                    Resolution::R2160p,
                    Resolution::R1080p,
                    Resolution::R720p,
                    Resolution::Unknown,
                ],
                custom_formats: vec![CustomFormatRule {
                    name: "SponsorBlock/Chapters".into(),
                    pattern: r"(?i)\b(chapters|sponsorblock|opus)\b".into(),
                    score: 150,
                    required: false,
                    banned: false,
                }],
            },
            _ => Self {
                name: "default".into(),
                min_score: 100,
                cutoff_score: 1800,
                allowed_resolutions: vec![
                    Resolution::R2160p,
                    Resolution::R1080p,
                    Resolution::R720p,
                ],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "REMUX".into(),
                        pattern: r"(?i)\bremux\b".into(),
                        score: 500,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "HDR / DV".into(),
                        pattern: r"(?i)\b(dv|dovi|hdr10\+?|hdr)\b".into(),
                        score: 200,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "PROPER/REPACK".into(),
                        pattern: r"(?i)\b(proper|repack)\b".into(),
                        score: 75,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "CAM/TS Ban".into(),
                        pattern: r"(?i)\b(cam|hdcam|telesync|hdts)\b".into(),
                        score: -10000,
                        required: false,
                        banned: true,
                    },
                ],
            },
        }
    }

    /// Deserialize a `QualityProfile` previously persisted in SQLite `kv_settings`.
    pub fn from_custom_json(val: &serde_json::Value) -> Option<Self> {
        serde_json::from_value::<QualityProfile>(val.clone()).ok()
    }

    /// Import TRaSH Guides custom format JSON into a `QualityProfile`.
    pub fn from_trash_json(profile_name: &str, json_str: &str) -> monarr_core::Result<Self> {
        let root: serde_json::Value = serde_json::from_str(json_str)
            .map_err(|e| monarr_core::MonarrError::Parse(format!("invalid TRaSH JSON: {e}")))?;

        let (resolved_name, min_score, cutoff_score, cf_items): (
            String,
            i32,
            i32,
            Vec<&serde_json::Value>,
        ) = match &root {
            serde_json::Value::Array(arr) => {
                (profile_name.to_string(), 0, 1800, arr.iter().collect())
            }
            serde_json::Value::Object(obj) => {
                if let Some(arr) = obj.get("custom_formats").and_then(|v| v.as_array()) {
                    let name = obj
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or(profile_name)
                        .to_string();
                    let min_s = obj
                        .get("min_score")
                        .and_then(|v| v.as_i64())
                        .and_then(|v| i32::try_from(v).ok())
                        .unwrap_or(0);
                    let cutoff_s = obj
                        .get("cutoff_score")
                        .and_then(|v| v.as_i64())
                        .and_then(|v| i32::try_from(v).ok())
                        .unwrap_or(1800);
                    (name, min_s, cutoff_s, arr.iter().collect())
                } else {
                    (profile_name.to_string(), 0, 1800, vec![&root])
                }
            }
            _ => {
                return Err(monarr_core::MonarrError::Parse(
                    "TRaSH JSON must be an object or array of custom formats".into(),
                ));
            }
        };

        let mut custom_formats = Vec::new();
        for cf in cf_items {
            let Some(cf_obj) = cf.as_object() else {
                continue;
            };
            let cf_name = cf_obj
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("TRaSH Format");
            let base_score = cf_obj
                .get("score")
                .and_then(|v| v.as_i64())
                .or_else(|| {
                    cf_obj
                        .get("trash_scores")
                        .and_then(|ts| ts.get("default"))
                        .and_then(|v| v.as_i64())
                })
                .and_then(|v| i32::try_from(v).ok())
                .unwrap_or(100);

            let Some(specs) = cf_obj.get("specifications").and_then(|v| v.as_array()) else {
                continue;
            };
            for spec in specs {
                let Some(raw_pat) = spec
                    .get("fields")
                    .and_then(|f| f.get("value"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                else {
                    continue;
                };

                let ci_pat = format!("(?i:{raw_pat})");
                let valid_pat = if Regex::new(&ci_pat).is_ok() {
                    ci_pat
                } else if Regex::new(raw_pat).is_ok() {
                    raw_pat.to_string()
                } else {
                    continue;
                };

                let spec_name = spec
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                let rule_name = match spec_name {
                    Some(sn) if sn != cf_name => format!("{cf_name}: {sn}"),
                    _ => cf_name.to_string(),
                };
                let negate = spec
                    .get("negate")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let required = spec
                    .get("required")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let score = if negate && base_score > 0 {
                    -base_score
                } else {
                    base_score
                };
                let banned = score <= -1000;

                custom_formats.push(CustomFormatRule {
                    name: rule_name,
                    pattern: valid_pat,
                    score,
                    required: required && !negate && !banned,
                    banned,
                });
            }
        }

        if custom_formats.is_empty() {
            return Err(monarr_core::MonarrError::Parse(
                "no valid regex specifications found in TRaSH JSON".into(),
            ));
        }

        Ok(Self {
            name: resolved_name,
            min_score,
            cutoff_score,
            allowed_resolutions: Vec::new(),
            custom_formats,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomFormatHit {
    pub name: String,
    pub score: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreExplanation {
    /// SHA-256 of the scoring rules supplied to the canonical evaluator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_revision: Option<String>,
    pub parsed: ParsedRelease,
    pub profile: String,
    pub accepted: bool,
    pub meets_cutoff: bool,
    pub base_quality_score: i32,
    pub custom_format_score: i32,
    pub total_score: i32,
    pub hits: Vec<CustomFormatHit>,
    pub reject_reasons: Vec<String>,
}

fn re_se() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bS(\d{1,2})(?:E(\d{1,3}))?\b").unwrap())
}

pub fn parse_release(raw_title: &str) -> ParsedRelease {
    let ep_info = parse_episode_title(raw_title);
    let mv_info = parse_movie_title(raw_title);
    let looks_episodic = !ep_info.season_numbers.is_empty()
        || !ep_info.episode_numbers.is_empty()
        || !ep_info.absolute_episode_numbers.is_empty()
        || ep_info.air_date.is_some()
        || ep_info.full_season
        || ep_info.is_partial_season;
    let q_model = if looks_episodic {
        ep_info.quality.clone()
    } else {
        mv_info.quality.clone()
    };

    let season = ep_info
        .season_numbers
        .first()
        .copied()
        .map(|s| s.max(0) as u32)
        .or_else(|| (!ep_info.absolute_episode_numbers.is_empty()).then_some(1));
    let episode = ep_info
        .episode_numbers
        .first()
        .copied()
        .map(|e| e.max(0) as u32)
        .or_else(|| {
            ep_info
                .absolute_episode_numbers
                .first()
                .copied()
                .map(|e| e.max(0) as u32)
        });
    let is_season_pack = ep_info.full_season;
    let episodes: Vec<u32> = ep_info
        .episode_numbers
        .iter()
        .filter_map(|&n| u32::try_from(n).ok())
        .collect();
    let absolute_episodes: Vec<u32> = ep_info
        .absolute_episode_numbers
        .iter()
        .filter_map(|&n| u32::try_from(n).ok())
        .collect();

    let resolution = match q_model.quality.resolution_px() {
        2160 => Resolution::R2160p,
        1080 => Resolution::R1080p,
        720 => Resolution::R720p,
        576 => Resolution::R576p,
        480 => Resolution::R480p,
        _ => Resolution::Unknown,
    };

    let lower = raw_title.to_ascii_lowercase();
    let source = if matches!(
        q_model.quality,
        ArrQuality::Remux1080p | ArrQuality::Remux2160p
    ) {
        MediaSource::Remux
    } else {
        match q_model.quality.source() {
            QualitySource::BlurayRaw => MediaSource::Remux,
            QualitySource::Bluray => MediaSource::BluRay,
            QualitySource::Web => MediaSource::WebDl,
            QualitySource::WebRip => MediaSource::WebRip,
            QualitySource::Television | QualitySource::TelevisionRaw => MediaSource::Hdtv,
            QualitySource::Dvd => MediaSource::Dvd,
            QualitySource::Cam
            | QualitySource::Telesync
            | QualitySource::Telecine
            | QualitySource::Workprint => MediaSource::Cam,
            QualitySource::Unknown => {
                if has_token(raw_title, "vinyl") {
                    MediaSource::Vinyl
                } else if has_token(raw_title, "cd") {
                    MediaSource::Cd
                } else if has_token(raw_title, "flac") && has_token(raw_title, "web") {
                    MediaSource::WebAudio
                } else {
                    MediaSource::Unknown
                }
            }
        }
    };

    let video_codec = if has_token(raw_title, "av1") {
        VideoCodec::Av1
    } else if has_token(raw_title, "x265")
        || has_token(raw_title, "h265")
        || has_token(raw_title, "h.265")
        || has_token(raw_title, "hevc")
    {
        VideoCodec::Hevc
    } else if has_token(raw_title, "x264")
        || has_token(raw_title, "h264")
        || has_token(raw_title, "h.264")
        || has_token(raw_title, "avc")
    {
        VideoCodec::H264
    } else if has_token(raw_title, "xvid") {
        VideoCodec::Xvid
    } else {
        VideoCodec::Unknown
    };

    // Strict token checks: prevents "DVD" from triggering Dolby Vision!
    let hdr = if has_token(raw_title, "dv")
        || has_token(raw_title, "dovi")
        || lower.contains("dolby.vision")
        || lower.contains("dolby vision")
    {
        HdrFormat::DolbyVision
    } else if lower.contains("hdr10+") || has_token(raw_title, "hdr10plus") {
        HdrFormat::Hdr10Plus
    } else if has_token(raw_title, "hdr10") || has_token(raw_title, "hdr") {
        HdrFormat::Hdr10
    } else {
        HdrFormat::Sdr
    };

    let has_atmos = has_token(raw_title, "atmos");
    let has_ddp_channel = has_any_btn_channel_token(&lower, &["ddp", "eac3"]);
    let has_ddpa = has_token(raw_title, "ddpa") || has_any_btn_channel_token(&lower, &["ddpa"]);
    let has_truehda =
        has_token(raw_title, "truehda") || has_any_btn_channel_token(&lower, &["truehda"]);
    let has_dd_channel = has_any_btn_channel_token(&lower, &["dd", "ac3"]);
    let has_dts_hd_hra = lower.contains("dts-hd.hra")
        || lower.contains("dts-hd hra")
        || lower.contains("dtshd.hra")
        || lower.contains("dtshd-hra")
        || lower.contains("dts.hd.hra");
    let audio = if has_truehda || (has_token(raw_title, "truehd") && has_atmos) {
        AudioFormat::TrueHdAtmos
    } else if has_token(raw_title, "truehd") {
        AudioFormat::TrueHd
    } else if has_dts_hd_hra {
        AudioFormat::DtsHdHra
    } else if has_token(raw_title, "dts-hd")
        || has_token(raw_title, "dtshd")
        || lower.contains("dts.hd")
    {
        AudioFormat::DtsHdMa
    } else if has_ddpa
        || ((has_token(raw_title, "ddp")
            || has_ddp_channel
            || has_token(raw_title, "eac3")
            || lower.contains("dd+"))
            && has_atmos)
    {
        AudioFormat::DdpAtmos
    } else if has_token(raw_title, "ddp")
        || has_ddp_channel
        || has_token(raw_title, "eac3")
        || lower.contains("dd+")
    {
        AudioFormat::Ddp
    } else if has_token(raw_title, "lpcm")
        || has_token(raw_title, "pcm")
        || has_any_btn_channel_token(&lower, &["lpcm", "pcm"])
    {
        AudioFormat::Lpcm
    } else if has_token(raw_title, "flac") && has_token(raw_title, "24") {
        AudioFormat::Flac24
    } else if has_token(raw_title, "flac") || has_any_btn_channel_token(&lower, &["flac"]) {
        AudioFormat::Flac
    } else if has_token(raw_title, "dts") || has_any_btn_channel_token(&lower, &["dts"]) {
        AudioFormat::Dts
    } else if has_token(raw_title, "ac3") || has_dd_channel || lower.contains("dd5.1") {
        AudioFormat::Ac3
    } else if has_token(raw_title, "mp3") && has_token(raw_title, "320") {
        AudioFormat::Mp3320
    } else if has_token(raw_title, "aac") || has_any_btn_channel_token(&lower, &["aac"]) {
        AudioFormat::Aac
    } else {
        AudioFormat::Unknown
    };

    let release_group = mv_info
        .release_group
        .clone()
        .or_else(|| ep_info.release_group.clone());
    let is_proper = has_token(raw_title, "proper") || q_model.revision.version > 1;
    let is_repack = q_model.revision.is_repack;
    let is_lossless_audio = matches!(
        audio,
        AudioFormat::Flac
            | AudioFormat::Flac24
            | AudioFormat::TrueHd
            | AudioFormat::TrueHdAtmos
            | AudioFormat::DtsHdMa
            | AudioFormat::Lpcm
    );

    let mut clean = raw_title.replace(['.', '_'], " ");
    let mut clean_lower = clean.to_ascii_lowercase();
    for marker in [
        "2160p", "1080p", "720p", "480p", "remux", "bluray", "web-dl", "flac",
    ] {
        if let Some(pos) = clean_lower.find(marker) {
            clean.truncate(pos);
            clean_lower.truncate(pos);
        }
    }
    if let Some(cap) = re_se().find(&clean) {
        clean.truncate(cap.start());
    }
    let clean_title = clean.trim().trim_end_matches(['-', '(']).trim().to_string();

    let format_tag = if has_token(raw_title, "m4b") {
        Some("m4b".to_string())
    } else if has_token(raw_title, "epub") {
        Some("epub".to_string())
    } else if has_token(raw_title, "azw3") {
        Some("azw3".to_string())
    } else if has_token(raw_title, "cbz") {
        Some("cbz".to_string())
    } else if has_token(raw_title, "cbr") {
        Some("cbr".to_string())
    } else if has_token(raw_title, "tpb") || has_token(raw_title, "omnibus") {
        Some("tpb".to_string())
    } else if has_token(raw_title, "pdf") {
        Some("pdf".to_string())
    } else {
        None
    };

    let quality_label = match format_tag.as_deref() {
        Some(tag) if resolution == Resolution::Unknown && source == MediaSource::Unknown => {
            tag.to_ascii_uppercase()
        }
        _ if q_model.quality != ArrQuality::Unknown => q_model.quality.title().to_string(),
        _ => format!("{resolution:?}-{source:?}"),
    };

    ParsedRelease {
        raw_title: raw_title.to_string(),
        clean_title,
        year: mv_info.year,
        season,
        episode,
        is_season_pack,
        resolution,
        source,
        video_codec,
        hdr,
        audio,
        release_group,
        is_proper,
        is_repack,
        is_lossless_audio,
        quality_label,
        edition: mv_info.edition,
        format_tag,
        episodes,
        absolute_episodes,
        air_date: ep_info.air_date,
        quality: Some(q_model),
        languages: if looks_episodic {
            ep_info.languages
        } else {
            mv_info.languages
        },
        hardcoded_subs: mv_info.hardcoded_subs,
        release_type: ep_info.release_type,
        imdb_id: mv_info.imdb_id,
        tmdb_id: mv_info.tmdb_id,
    }
}

pub fn evaluate_release(raw_title: &str, profile: &QualityProfile) -> ScoreExplanation {
    let parsed = parse_release(raw_title);
    let mut reject_reasons = Vec::new();

    if !profile.allowed_resolutions.is_empty()
        && !profile.allowed_resolutions.contains(&parsed.resolution)
    {
        reject_reasons.push(format!(
            "resolution {:?} not allowed in profile '{}'",
            parsed.resolution, profile.name
        ));
    }

    let base_quality_score = if let Some(ref qm) = parsed.quality {
        if qm.quality != ArrQuality::Unknown {
            qm.quality.legacy_weight_score()
        } else {
            let res_score = match parsed.resolution {
                Resolution::R2160p => 1000,
                Resolution::R1080p => 750,
                Resolution::R720p => 450,
                Resolution::R576p => 250,
                Resolution::R480p => 150,
                Resolution::Unknown => 50,
            };
            let src_score = match parsed.source {
                MediaSource::Remux => 600,
                MediaSource::BluRay => 450,
                MediaSource::WebDl => 350,
                MediaSource::WebRip => 250,
                MediaSource::Hdtv => 150,
                MediaSource::Dvd => 100,
                MediaSource::Cd | MediaSource::Vinyl | MediaSource::WebAudio => 300,
                MediaSource::Cam => -5000,
                MediaSource::Unknown => 0,
            };
            res_score + src_score
        }
    } else {
        50
    };

    let mut custom_format_score = 0i32;
    let mut hits = Vec::new();
    for rule in &profile.custom_formats {
        let Some(re) = cached_exact_regex(&rule.pattern) else {
            continue;
        };
        if re.is_match(raw_title) {
            custom_format_score += rule.score;
            hits.push(CustomFormatHit {
                name: rule.name.clone(),
                score: rule.score,
            });
            if rule.banned {
                reject_reasons.push(format!("matched banned custom format '{}'", rule.name));
            }
        } else if rule.required {
            reject_reasons.push(format!("missing required custom format '{}'", rule.name));
        }
    }

    let total_score = base_quality_score + custom_format_score;
    if total_score < profile.min_score {
        reject_reasons.push(format!(
            "score {total_score} below profile min_score {}",
            profile.min_score
        ));
    }

    let accepted = reject_reasons.is_empty();
    let meets_cutoff = accepted && total_score >= profile.cutoff_score;

    ScoreExplanation {
        policy_revision: None,
        parsed,
        profile: profile.name.clone(),
        accepted,
        meets_cutoff,
        base_quality_score,
        custom_format_score,
        total_score,
        hits,
        reject_reasons,
    }
}

fn has_any_btn_channel_token(lower: &str, prefixes: &[&str]) -> bool {
    const CHANNELS: &[&str] = &["1.0", "2.0", "5.1", "7.1"];
    for prefix in prefixes {
        for ch in CHANNELS {
            let needle = format!("{prefix}{ch}");
            if has_token(lower, &needle) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_scores_uhd_remux_vs_cam() {
        let profile = QualityProfile::preset("uhd-remux");
        let good = evaluate_release(
            "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-FraMeSToR",
            &profile,
        );
        assert!(good.accepted);
        assert!(good.meets_cutoff);
        assert_eq!(good.parsed.resolution, Resolution::R2160p);
        assert_eq!(good.parsed.source, MediaSource::Remux);
        assert_eq!(good.parsed.hdr, HdrFormat::DolbyVision);
        assert_eq!(good.parsed.audio, AudioFormat::TrueHdAtmos);
        assert_eq!(good.parsed.release_group.as_deref(), Some("FraMeSToR"));

        let bad = evaluate_release("Dune.Part.Two.2024.1080p.HDCAM-BAD", &profile);
        assert!(!bad.accepted);
        assert!(!bad.reject_reasons.is_empty());
    }

    #[test]
    fn dvd_does_not_false_positive_dolby_vision() {
        let dvd = parse_release("Finding.Nemo.2003.DVDRip-GRP");
        assert_eq!(dvd.source, MediaSource::Dvd);
        assert_eq!(dvd.hdr, HdrFormat::Sdr);
    }

    #[test]
    fn parses_tv_episode_and_season_pack() {
        let ep = parse_release("Severance.S02E04.1080p.WEB-DL.DDP5.1.Atmos.H.264-NTb");
        assert_eq!(ep.season, Some(2));
        assert_eq!(ep.episode, Some(4));
        assert!(!ep.is_season_pack);

        let pack = parse_release("Severance.S01.2160p.WEB-DL.DDP5.1.DV.HEVC-FLUX");
        assert_eq!(pack.season, Some(1));
        assert_eq!(pack.episode, None);
        assert!(pack.is_season_pack);
    }

    #[test]
    fn imports_trash_guides_custom_format_json_and_scores_releases() {
        let trash_json = r#"[
            {
                "trash_id": "496f355514737f7d83bf7aa4d24f8169",
                "name": "TrueHD ATMOS",
                "trash_scores": { "default": 500 },
                "specifications": [
                    {
                        "name": "TrueHD ATMOS",
                        "implementation": "ReleaseTitleSpecification",
                        "negate": false,
                        "required": false,
                        "fields": { "value": "\\bTrueHD\\b.*\\bAtmos\\b" }
                    }
                ]
            },
            {
                "trash_id": "ed38b889b31be83fda192888e2286d83",
                "name": "BR-DISK / CAM Ban",
                "score": -10000,
                "specifications": [
                    {
                        "name": "CAM",
                        "implementation": "ReleaseTitleSpecification",
                        "negate": false,
                        "required": false,
                        "fields": { "value": "\\b(cam|hdcam)\\b" }
                    }
                ]
            }
        ]"#;

        let profile = QualityProfile::from_trash_json("trash-uhd", trash_json).unwrap();
        assert_eq!(profile.name, "trash-uhd");
        assert_eq!(profile.custom_formats.len(), 2);

        let good = evaluate_release(
            "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.TrueHD.Atmos-FraMeSToR",
            &profile,
        );
        assert!(good.accepted);
        assert_eq!(good.custom_format_score, 500);

        let bad = evaluate_release("Dune.Part.Two.2024.1080p.HDCAM-GRP", &profile);
        assert!(!bad.accepted);
        assert!(bad.reject_reasons.iter().any(|r| r.contains("banned")));
    }

    #[test]
    fn parses_editions_anime_and_non_video_domain_presets() {
        let ed = parse_release("Aliens.1986.Directors.Cut.2160p.UHD.BluRay.REMUX-GRP");
        assert_eq!(ed.edition.as_deref(), Some("Director's Cut"));

        let anime = parse_release("[SubsPlease] Frieren - 028 (1080p) [Dual-Audio].mkv");
        assert_eq!(anime.episode, Some(28));

        let book = evaluate_release(
            "Brandon.Sanderson.The.Way.of.Kings.EPUB-GRP",
            &QualityProfile::preset("ebook-epub"),
        );
        assert!(book.accepted);
        assert_eq!(book.parsed.format_tag.as_deref(), Some("epub"));

        let comic = evaluate_release(
            "Saga.001.2012.Digital.CBZ-EMPIRE",
            &QualityProfile::preset("comics-cbz"),
        );
        assert!(comic.accepted);
        assert_eq!(comic.parsed.format_tag.as_deref(), Some("cbz"));
    }

    #[test]
    fn parses_btn_audio_web_sources_origins_and_forbidden_groups() {
        let p1 = parse_release("Severance.S02E01.1080p.ATVP.WEB-DL.DDPA5.1.H.265-NTb");
        assert_eq!(p1.source, MediaSource::WebDl);
        assert_eq!(p1.audio, AudioFormat::DdpAtmos);
        assert_eq!(classify_btn_group("NTb"), BtnOrigin::Internal);

        let p2 = parse_release("Show.S01E01.720p.iP.WEB-DL.DDP2.0.H.264-BTN");
        assert_eq!(p2.source, MediaSource::WebDl);
        assert_eq!(p2.audio, AudioFormat::Ddp);

        let p3 = parse_release("Show.S01.1080p.BluRay.TrueHDA7.1.x264-CtrlHD");
        assert_eq!(p3.audio, AudioFormat::TrueHdAtmos);
        assert_eq!(classify_btn_group("CtrlHD"), BtnOrigin::P2p);

        let p4 = parse_release("Show.S01E01.1080p.BluRay.DTS-HD.HRA5.1.x264-DIMENSION");
        assert_eq!(p4.audio, AudioFormat::DtsHdHra);
        assert_eq!(classify_btn_group("DIMENSION"), BtnOrigin::Scene);

        let p5 = parse_release("Show.S01E01.1080p.BluRay.LPCM2.0.x264-NOGRP");
        assert_eq!(p5.audio, AudioFormat::Lpcm);
        assert_eq!(classify_btn_group("NOGRP"), BtnOrigin::None);

        let p6 = parse_release("Show.S01E01.720p.HDTV.DD2.0.H.264-LOL");
        assert_eq!(p6.audio, AudioFormat::Ac3);

        assert_eq!(canonical_btn_web_source("ip"), Some("iP"));
        assert_eq!(canonical_btn_web_source("it"), Some("iT"));
        assert_eq!(
            classify_btn_web_source("AMZN"),
            BtnWebSourcePolicy::Approved
        );
        assert!(matches!(
            classify_btn_web_source("VIKI"),
            BtnWebSourcePolicy::Banned(_)
        ));
        assert!(matches!(
            classify_btn_web_source("RED"),
            BtnWebSourcePolicy::Banned(_)
        ));
        assert!(matches!(
            classify_btn_web_source("VMEO"),
            BtnWebSourcePolicy::ConditionalApproval(_)
        ));

        assert_eq!(
            check_btn_forbidden_group("MeGusta"),
            BtnForbiddenGroupVerdict::ForbiddenUnconditional
        );
        assert!(matches!(
            check_btn_forbidden_group("ROBOTS"),
            BtnForbiddenGroupVerdict::ForbiddenConditional(_)
        ));
        assert!(is_btn_disallowed_format("Show.S01E01.1080p.BRRip.x264-GRP").is_some());
        assert!(is_btn_disallowed_format("Show.S01.BD5.x264-GRP").is_some());
    }

    #[test]
    fn audiobook_presets_score_mp3_and_m4b() {
        let mp3_profile = QualityProfile::preset("audiobook-mp3");
        assert_eq!(mp3_profile.name, "audiobook-mp3");
        let mp3_hit = evaluate_release(
            "Brandon.Sanderson.Mistborn.Unabridged.MP3-GRP",
            &mp3_profile,
        );
        assert!(mp3_hit.accepted);
        assert!(mp3_hit.meets_cutoff);

        let m4b_under_mp3 = evaluate_release("Brandon.Sanderson.Mistborn.M4B-GRP", &mp3_profile);
        assert!(!m4b_under_mp3.accepted);

        let m4b_profile = QualityProfile::preset("audiobook-m4b");
        assert_eq!(m4b_profile.name, "audiobook-m4b");
        let m4b_hit = evaluate_release(
            "Brandon.Sanderson.Mistborn.Unabridged.M4B-GRP",
            &m4b_profile,
        );
        assert!(m4b_hit.accepted);
        assert!(m4b_hit.meets_cutoff);
    }

    #[test]
    fn evaluate_release_reuses_exact_regex_cache_and_preserves_clean_title() {
        let profile = QualityProfile::preset("audiobook-mp3");
        let _ = evaluate_release("Title.One.Unabridged.MP3-GRP", &profile);
        let len_after_first = exact_regex_cache_len();
        assert!(len_after_first >= profile.custom_formats.len());
        for _ in 0..50 {
            let res = evaluate_release("Title.Two.Unabridged.MP3-GRP", &profile);
            assert!(res.accepted);
            assert!(res.meets_cutoff);
        }
        assert_eq!(exact_regex_cache_len(), len_after_first);

        let parsed = parse_release("Some.Movie.2024.1080p.BluRay.x264-GRP");
        assert_eq!(parsed.clean_title, "Some Movie 2024");
    }
}
