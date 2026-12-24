use crate::custom_formats::{calculate_matching_custom_formats, CustomFormat, CustomFormatInput};
use crate::parser::{ParsedEpisodeInfo, ParsedMovieInfo, ReleaseType};
use crate::profiles::{
    compare_quality_and_revision, ArrQualityProfile, DelayProfile, ReleaseProfile,
};
use crate::quality::{ArrQuality, IndexerFlags, Language, ProperDownloadTypes, QualityModel};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionType {
    Permanent,
    Temporary,
}

/// Canonical upstream rejection codes from Sonarr v4 & Radarr v5 `DownloadRejectionReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadRejectionReason {
    QualityNotWanted,
    LanguageNotWanted,
    CustomFormatMinimumScore,
    BelowMinimumSize,
    AboveMaximumSize,
    UnknownRuntime,
    Blocklisted,
    ProtocolDisabled,
    MinimumAgeDelay,
    MustContainMissing,
    MustNotContainPresent,
    MinimumSeeders,
    RawDisk,
    Sample,
    HardcodeSubtitles,
    Availability,
    BeforeAirDate,
    FullSeasonNotAired,
    MultiSeasonNotSupported,
    SplitEpisode,
    SeasonPackOnly,
    AnimeVersionReleaseGroupMismatch,
    UpgradesNotAllowed,
    BetterQualityExists,
    BetterRevisionExists,
    QualityCutoffMet,
    CustomFormatCutoffMet,
    CustomFormatScoreNotImproved,
    MinCustomFormatUpgradeNotMet,
    AlreadyInQueue,
    AlreadyImported,
    Unmonitored,
    TitleMismatch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRejection {
    pub reason: DownloadRejectionReason,
    pub rejection_type: RejectionType,
    pub message: String,
}

impl DownloadRejection {
    pub fn permanent(reason: DownloadRejectionReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            rejection_type: RejectionType::Permanent,
            message: message.into(),
        }
    }

    pub fn temporary(reason: DownloadRejectionReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            rejection_type: RejectionType::Temporary,
            message: message.into(),
        }
    }
}

/// Exact 7-step upstream Sonarr v4 / Radarr v5 `UpgradableSpecification`.
pub struct UpgradableSpecification;

impl UpgradableSpecification {
    pub fn is_revision_upgrade(current: &QualityModel, candidate: &QualityModel) -> bool {
        current.quality == candidate.quality && candidate.revision > current.revision
    }

    pub fn quality_cutoff_not_met(
        profile: &ArrQualityProfile,
        current: &QualityModel,
        candidate: Option<&QualityModel>,
    ) -> bool {
        let cutoff_idx = if profile.upgrade_allowed {
            profile.get_cutoff_index()
        } else {
            profile.get_index(profile.first_allowed_quality(), false)
        };
        let current_idx = profile.get_index(current.quality, false);
        if current_idx < cutoff_idx {
            return true;
        }
        if let Some(new_q) = candidate {
            if Self::is_revision_upgrade(current, new_q) {
                return true;
            }
        }
        false
    }

    pub fn custom_format_cutoff_not_met(profile: &ArrQualityProfile, current_score: i32) -> bool {
        Self::custom_format_cutoff_not_met_with_threshold(
            profile,
            profile.cutoff_format_score,
            current_score,
        )
    }

    pub fn custom_format_cutoff_not_met_for_disk(
        profile: &ArrQualityProfile,
        custom_formats: &[CustomFormat],
        current_score: i32,
    ) -> bool {
        Self::custom_format_cutoff_not_met_with_threshold(
            profile,
            profile.effective_disk_cutoff_format_score(custom_formats),
            current_score,
        )
    }

    fn custom_format_cutoff_not_met_with_threshold(
        profile: &ArrQualityProfile,
        upgrade_cf_cutoff: i32,
        current_score: i32,
    ) -> bool {
        let cutoff = if profile.upgrade_allowed {
            upgrade_cf_cutoff
        } else {
            profile.min_format_score
        };
        current_score < cutoff
    }

    pub fn cutoff_not_met(
        profile: &ArrQualityProfile,
        current: &QualityModel,
        current_cf_score: i32,
        candidate: Option<&QualityModel>,
    ) -> bool {
        Self::quality_cutoff_not_met(profile, current, candidate)
            || Self::custom_format_cutoff_not_met(profile, current_cf_score)
    }

    /// Implements the exact 7-step decision order from `UpgradableSpecification.cs`.
    pub fn is_upgradable(
        profile: &ArrQualityProfile,
        proper_pref: ProperDownloadTypes,
        current_quality: &QualityModel,
        current_cf_score: i32,
        new_quality: &QualityModel,
        new_cf_score: i32,
    ) -> Result<(), DownloadRejection> {
        Self::is_upgradable_with_cf_cutoff(
            profile,
            proper_pref,
            current_quality,
            current_cf_score,
            new_quality,
            new_cf_score,
            profile.cutoff_format_score,
        )
    }

    /// Like `is_upgradable`, allowing callers comparing against on-disk episode
    /// files to pass an adjusted `cf_cutoff` (excluding pack-only bonuses).
    pub fn is_upgradable_with_cf_cutoff(
        profile: &ArrQualityProfile,
        proper_pref: ProperDownloadTypes,
        current_quality: &QualityModel,
        current_cf_score: i32,
        new_quality: &QualityModel,
        new_cf_score: i32,
        cf_cutoff: i32,
    ) -> Result<(), DownloadRejection> {
        let quality_compare = profile.compare_quality(new_quality.quality, current_quality.quality);

        // 1. Better quality AND quality cutoff not yet met (only when upgrades are allowed) -> immediate accept
        if profile.upgrade_allowed
            && quality_compare == Ordering::Greater
            && Self::quality_cutoff_not_met(profile, current_quality, Some(new_quality))
        {
            return Ok(());
        }

        // 2. Worse quality -> reject
        if quality_compare == Ordering::Less {
            return Err(DownloadRejection::permanent(
                DownloadRejectionReason::BetterQualityExists,
                format!(
                    "Existing quality '{}' beats candidate '{}'",
                    current_quality.quality.title(),
                    new_quality.quality.title()
                ),
            ));
        }

        // 3. Revision upgrade (PROPER/REPACK/REAL) applies ONLY within the same quality tier
        //    and when propers are preferred (does not bypass UpgradesNotAllowed or QualityCutoffMet
        //    for higher-quality releases).
        let rev_compare = new_quality.revision.cmp(&current_quality.revision);
        if quality_compare == Ordering::Equal
            && proper_pref == ProperDownloadTypes::PreferAndUpgrade
            && rev_compare == Ordering::Greater
        {
            return Ok(());
        }

        // 4. Upgrades disallowed on profile -> reject
        if !profile.upgrade_allowed {
            return Err(DownloadRejection::permanent(
                DownloadRejectionReason::UpgradesNotAllowed,
                format!("Profile '{}' does not allow upgrades", profile.name),
            ));
        }

        // 5. Better quality, but cutoff was already met -> reject
        if quality_compare == Ordering::Greater {
            return Err(DownloadRejection::permanent(
                DownloadRejectionReason::QualityCutoffMet,
                format!(
                    "Existing quality '{}' already meets profile cutoff",
                    current_quality.quality.title()
                ),
            ));
        }

        // 6. Same quality, revision downgrade -> reject
        if proper_pref != ProperDownloadTypes::DoNotPrefer && rev_compare == Ordering::Less {
            return Err(DownloadRejection::permanent(
                DownloadRejectionReason::BetterRevisionExists,
                "Existing item has a better PROPER/REPACK revision",
            ));
        }

        // 7. Same quality & revision: compare Custom Format score against cutoff & min increment
        if new_cf_score <= current_cf_score {
            return Err(DownloadRejection::permanent(
                DownloadRejectionReason::CustomFormatScoreNotImproved,
                format!(
                    "Candidate Custom Format score ({new_cf_score}) does not improve on existing ({current_cf_score})"
                ),
            ));
        }

        if current_cf_score >= cf_cutoff {
            return Err(DownloadRejection::permanent(
                DownloadRejectionReason::CustomFormatCutoffMet,
                format!(
                    "Existing Custom Format score ({current_cf_score}) already meets cutoff ({cf_cutoff})"
                ),
            ));
        }

        let gain = i64::from(new_cf_score) - i64::from(current_cf_score);
        if gain < i64::from(profile.min_upgrade_format_score) {
            return Err(DownloadRejection::permanent(
                DownloadRejectionReason::MinCustomFormatUpgradeNotMet,
                format!(
                    "Custom Format gain ({}) below min_upgrade_format_score ({})",
                    gain, profile.min_upgrade_format_score
                ),
            ));
        }

        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ExistingMediaSnapshot {
    pub quality: QualityModel,
    pub custom_format_score: i32,
    pub release_group: Option<String>,
}

#[derive(Debug, Clone)]
pub enum DomainDecisionContext<'a> {
    Tv {
        parsed: &'a ParsedEpisodeInfo,
        is_anime: bool,
        episode_runtimes_mins: Vec<u32>,
        episode_air_dates: Vec<Option<DateTime<Utc>>>,
        allow_multi_season: bool,
        allow_split_episode: bool,
        season_pack_only: bool,
        original_language: Option<Language>,
    },
    Movie {
        parsed: &'a ParsedMovieInfo,
        runtime_mins: u32,
        movie_is_available: bool,
        availability_label: &'a str,
        allow_hardcoded_subs: bool,
        whitelisted_hardcoded_subs: Vec<String>,
        original_language: Option<Language>,
    },
    Catalog {
        kind: monarr_core::MediaKind,
        target_revision: &'a str,
        format: &'a str,
        format_allowed: bool,
        title_matched: bool,
        original_language: Option<Language>,
    },
}

/// Immutable rule inputs shared by an entire search or RSS batch. The digest
/// cannot outlive or diverge from the borrowed rules used by the evaluator.
#[derive(Clone, Copy, Debug)]
pub struct DecisionRules<'a> {
    profile: &'a ArrQualityProfile,
    custom_formats: &'a [CustomFormat],
    delay_profile: &'a DelayProfile,
    release_profiles: &'a [ReleaseProfile],
    digest: [u8; 32],
}

impl<'a> DecisionRules<'a> {
    pub fn new(
        profile: &'a ArrQualityProfile,
        custom_formats: &'a [CustomFormat],
        delay_profile: &'a DelayProfile,
        release_profiles: &'a [ReleaseProfile],
    ) -> Self {
        use sha2::{Digest, Sha256};
        // Preserve rule order. The score map is ordered by format name.
        let bytes = serde_json::to_vec(&(profile, custom_formats, delay_profile, release_profiles))
            .expect("typed scoring rules have JSON representations");
        Self {
            profile,
            custom_formats,
            delay_profile,
            release_profiles,
            digest: Sha256::digest(bytes).into(),
        }
    }
}

/// Complete release candidate context passed into the Decision Engine.
#[derive(Debug, Clone)]
pub struct DecisionEvaluationInput<'a> {
    pub release_title: String,
    pub protocol: String,
    pub size_bytes: u64,
    pub seeders: Option<u32>,
    pub peers: Option<u32>,
    pub min_seeders: u32,
    pub age_minutes: f64,
    pub indexer_id: String,
    pub indexer_priority: i32,
    pub indexer_flags: IndexerFlags,
    pub blocklisted: bool,
    pub user_invoked_search: bool,
    pub proper_preference: ProperDownloadTypes,
    pub rules: DecisionRules<'a>,
    pub item_tags: &'a [String],
    pub existing_disk: Vec<ExistingMediaSnapshot>,
    pub existing_queue: Vec<ExistingMediaSnapshot>,
    pub domain: DomainDecisionContext<'a>,
}

impl DecisionEvaluationInput<'_> {
    /// Fingerprint the actual rules (including defaults and local edits), independent
    /// of the release, clock, search mode, queue and disk state. This differs from
    /// the import transaction revision, which also covers non-scoring settings.
    fn policy_revision(&self) -> String {
        use sha2::{Digest, Sha256};

        // Normalize tags since applicability only tests set membership.
        let mut tags = self.item_tags.iter().collect::<Vec<_>>();
        tags.sort_unstable();
        tags.dedup();
        let rules = (
            "monarr.scoring.v1",
            self.rules.digest,
            self.proper_preference,
            self.min_seeders,
            tags,
        );
        let bytes = match &self.domain {
            DomainDecisionContext::Tv {
                is_anime,
                allow_multi_season,
                allow_split_episode,
                season_pack_only,
                original_language,
                ..
            } => serde_json::to_vec(&(
                rules,
                "tv",
                is_anime,
                allow_multi_season,
                allow_split_episode,
                season_pack_only,
                original_language,
            )),
            DomainDecisionContext::Movie {
                availability_label,
                allow_hardcoded_subs,
                whitelisted_hardcoded_subs,
                original_language,
                ..
            } => serde_json::to_vec(&(
                rules,
                "movie",
                availability_label,
                allow_hardcoded_subs,
                whitelisted_hardcoded_subs,
                original_language,
            )),
            DomainDecisionContext::Catalog {
                kind,
                target_revision,
                format,
                format_allowed,
                original_language,
                ..
            } => serde_json::to_vec(&(
                rules,
                "catalog",
                kind,
                target_revision,
                format,
                format_allowed,
                original_language,
            )),
        }
        .expect("typed scoring rules have JSON representations");
        hex::encode(Sha256::digest(bytes))
    }
}

/// Result of Sonarr/Radarr Decision Engine evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadDecision {
    /// SHA-256 of the scoring rules supplied to the canonical evaluator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_revision: Option<String>,
    pub release_title: String,
    pub approved: bool,
    pub temporarily_rejected: bool,
    pub quality: QualityModel,
    pub custom_format_score: i32,
    pub matched_custom_formats: Vec<(String, i32)>,
    pub indexer_flags: u32,
    pub rejections: Vec<DownloadRejection>,
}

fn parse_actual_title_languages(title: &str) -> Vec<Language> {
    let mut langs = crate::parser::parse_languages(title);
    if langs == [Language::English]
        && !crate::parser::has_token(title, "english")
        && !crate::parser::has_token(title, "eng")
    {
        langs.clear();
    }
    langs
}

/// Evaluate all applicable Sonarr v4 / Radarr v5 specifications for a candidate release.
pub fn evaluate_download_decision(input: &DecisionEvaluationInput<'_>) -> DownloadDecision {
    let mut rejections = Vec::new();

    let (quality, cf_input) = match &input.domain {
        DomainDecisionContext::Tv {
            parsed,
            original_language,
            ..
        } => {
            let languages = if parsed.languages == [Language::English]
                && parse_actual_title_languages(&input.release_title).is_empty()
            {
                Vec::new()
            } else {
                parsed.languages.clone()
            };
            (
                parsed.quality.clone(),
                CustomFormatInput {
                    release_title: input.release_title.clone(),
                    release_group: parsed.release_group.clone(),
                    quality: parsed.quality.clone(),
                    edition: None,
                    languages,
                    original_language: *original_language,
                    indexer_flags: input.indexer_flags,
                    size_bytes: input.size_bytes,
                    release_type: parsed.release_type,
                    year: None,
                },
            )
        }
        DomainDecisionContext::Movie {
            parsed,
            original_language,
            ..
        } => {
            let languages = if parsed.languages == [Language::English]
                && parse_actual_title_languages(&input.release_title).is_empty()
            {
                Vec::new()
            } else {
                parsed.languages.clone()
            };
            (
                parsed.quality.clone(),
                CustomFormatInput {
                    release_title: input.release_title.clone(),
                    release_group: parsed.release_group.clone(),
                    quality: parsed.quality.clone(),
                    edition: parsed.edition.clone(),
                    languages,
                    original_language: *original_language,
                    indexer_flags: input.indexer_flags,
                    size_bytes: input.size_bytes,
                    release_type: ReleaseType::Unknown,
                    year: parsed.year,
                },
            )
        }
        DomainDecisionContext::Catalog {
            original_language, ..
        } => (
            QualityModel::default(),
            CustomFormatInput {
                release_title: input.release_title.clone(),
                release_group: crate::parser::parse_release_group(&input.release_title),
                quality: QualityModel::default(),
                edition: None,
                languages: parse_actual_title_languages(&input.release_title),
                original_language: *original_language,
                indexer_flags: input.indexer_flags,
                size_bytes: input.size_bytes,
                release_type: ReleaseType::Unknown,
                year: None,
            },
        ),
    };

    let matched = calculate_matching_custom_formats(input.rules.custom_formats, &cf_input);
    let mut matched_custom_formats = Vec::with_capacity(matched.len());
    let mut cf_score = 0i32;
    let mut upgrade_disk_cf_score = 0i32;
    for cf in &matched {
        let s = input.rules.profile.score_for_custom_format(cf, None);
        cf_score = cf_score.saturating_add(s);
        // Positive pack-only ReleaseType bonuses prefer full season packs over
        // single-episode candidates without triggering phantom CF upgrades
        // over already-satisfied individual episode files on disk.
        if !cf.is_pack_only_release_type() || s < 0 {
            upgrade_disk_cf_score = upgrade_disk_cf_score.saturating_add(s);
        }
        matched_custom_formats.push((cf.name.clone(), s));
    }
    let disk_cf_cutoff = input
        .rules
        .profile
        .effective_disk_cutoff_format_score(input.rules.custom_formats);

    // 1. ProtocolSpecification
    if !input.rules.delay_profile.protocol_allowed(&input.protocol) {
        rejections.push(DownloadRejection::permanent(
            DownloadRejectionReason::ProtocolDisabled,
            format!("Protocol '{}' disabled in Delay Profile", input.protocol),
        ));
    }

    // 2. RawDiskSpecification
    if !matches!(input.domain, DomainDecisionContext::Catalog { .. })
        && quality.quality.is_raw_disk()
        && !input.rules.profile.is_quality_allowed(quality.quality)
    {
        rejections.push(DownloadRejection::permanent(
            DownloadRejectionReason::RawDisk,
            format!("Raw disc image ({}) not wanted", quality.quality.title()),
        ));
    }

    // 3. NotSampleSpecification
    let lower_t = input.release_title.to_ascii_lowercase();
    if crate::parser::has_token(&lower_t, "sample")
        && input.size_bytes > 0
        && input.size_bytes < 150 * 1024 * 1024
    {
        rejections.push(DownloadRejection::permanent(
            DownloadRejectionReason::Sample,
            "Release detected as sample",
        ));
    }

    // 4. BlocklistSpecification
    if input.blocklisted {
        rejections.push(DownloadRejection::permanent(
            DownloadRejectionReason::Blocklisted,
            "Release is blocklisted",
        ));
    }

    // 5. QualityAllowedByProfileSpecification
    match &input.domain {
        DomainDecisionContext::Catalog {
            format,
            format_allowed,
            title_matched,
            ..
        } => {
            if format.trim().is_empty() {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::QualityNotWanted,
                    "Release format is unknown or empty",
                ));
            } else if !*format_allowed {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::QualityNotWanted,
                    format!(
                        "Format '{}' is not wanted in profile '{}'",
                        format.trim(),
                        input.rules.profile.name
                    ),
                ));
            }
            if !*title_matched {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::TitleMismatch,
                    "Release title does not match target catalog item",
                ));
            }
        }
        _ => {
            if !input.rules.profile.is_quality_allowed(quality.quality) {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::QualityNotWanted,
                    format!(
                        "{} is not wanted in profile '{}'",
                        quality.quality.title(),
                        input.rules.profile.name
                    ),
                ));
            }
        }
    }

    // 5b. LanguageAllowedByProfileSpecification
    if let Some(req_lang) = input.rules.profile.language {
        if !matches!(req_lang, Language::Any | Language::Unknown) {
            let is_catalog = matches!(input.domain, DomainDecisionContext::Catalog { .. });
            let known_original = cf_input
                .original_language
                .filter(|l| !matches!(l, Language::Unknown | Language::Original | Language::Any));
            let target_lang = if req_lang == Language::Original {
                if is_catalog {
                    known_original
                } else {
                    Some(known_original.unwrap_or(Language::English))
                }
            } else {
                Some(req_lang)
            };
            let eff_langs: Vec<Language> = if cf_input.languages.is_empty() {
                if is_catalog {
                    known_original.into_iter().collect()
                } else {
                    vec![known_original.unwrap_or(Language::English)]
                }
            } else {
                cf_input.languages.clone()
            };
            let wanted = target_lang.is_some_and(|target| {
                eff_langs.contains(&target) || eff_langs.contains(&Language::Multi)
            });
            if !wanted {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::LanguageNotWanted,
                    format!(
                        "Language {:?} is not wanted in profile '{}' (required {:?})",
                        eff_langs, input.rules.profile.name, target_lang
                    ),
                ));
            }
        }
    }

    // 6. CustomFormatAllowedByProfileSpecification
    if cf_score < input.rules.profile.min_format_score {
        rejections.push(DownloadRejection::permanent(
            DownloadRejectionReason::CustomFormatMinimumScore,
            format!(
                "Custom Format score {cf_score} is below minimum {}",
                input.rules.profile.min_format_score
            ),
        ));
    }

    // 7. ReleaseRestrictionsSpecification
    for rp in input.rules.release_profiles {
        if !rp.applies_to(input.item_tags, &input.indexer_id) {
            continue;
        }
        if !rp.required.is_empty()
            && !rp
                .required
                .iter()
                .any(|term| ReleaseProfile::term_matches(term, &input.release_title))
        {
            rejections.push(DownloadRejection::permanent(
                DownloadRejectionReason::MustContainMissing,
                format!("Missing required term from Release Profile '{}'", rp.name),
            ));
        }
        let bad: Vec<&str> = rp
            .ignored
            .iter()
            .filter(|term| ReleaseProfile::term_matches(term, &input.release_title))
            .map(String::as_str)
            .collect();
        if !bad.is_empty() {
            rejections.push(DownloadRejection::permanent(
                DownloadRejectionReason::MustNotContainPresent,
                format!("Contains ignored term(s): {}", bad.join(", ")),
            ));
        }
    }

    // 8. TorrentSeedingSpecification
    if input.protocol.eq_ignore_ascii_case("torrent") {
        if let Some(seeders) = input.seeders {
            if seeders < input.min_seeders {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::MinimumSeeders,
                    format!("Seeders ({seeders}) below minimum ({})", input.min_seeders),
                ));
            }
        }
    }

    // 9. Domain-specific specifications + AcceptableSizeSpecification
    match &input.domain {
        DomainDecisionContext::Tv {
            parsed,
            is_anime,
            episode_runtimes_mins,
            episode_air_dates,
            allow_multi_season,
            allow_split_episode,
            season_pack_only,
            ..
        } => {
            if parsed.is_multi_season && !allow_multi_season {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::MultiSeasonNotSupported,
                    "Multi-season packs are not supported automatically",
                ));
            }
            if parsed.is_split_episode && !allow_split_episode {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::SplitEpisode,
                    "Split episodes are rejected",
                ));
            }
            if *season_pack_only && (!parsed.full_season || parsed.is_partial_season) {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::SeasonPackOnly,
                    "Season pack required",
                ));
            }

            // FullSeasonSpecification: all episodes in full season pack must have aired within 24h unless overridden.
            if parsed.full_season && !parsed.is_partial_season && !parsed.special {
                let allow_uncompleted_season = input.rules.release_profiles.iter().any(|rp| {
                    rp.applies_to(input.item_tags, &input.indexer_id)
                        && rp.allow_season_pack_without_all_episodes_aired
                });
                let cutoff = Utc::now() + Duration::hours(24);
                if !allow_uncompleted_season
                    && episode_air_dates
                        .iter()
                        .any(|d| d.is_none_or(|dt| dt > cutoff))
                {
                    rejections.push(DownloadRejection::permanent(
                        DownloadRejectionReason::FullSeasonNotAired,
                        "Full season pack rejected: not all episodes have aired yet",
                    ));
                }
            }

            // AirDateSpecification (when ReleaseProfile enables airDateRestriction)
            if let Some(best_rp) = input
                .rules
                .release_profiles
                .iter()
                .filter(|rp| {
                    rp.applies_to(input.item_tags, &input.indexer_id) && rp.air_date_restriction
                })
                .max_by_key(|rp| rp.air_date_grace_period_hours)
            {
                let release_pub = monarr_core::utc_secs_ago(
                    Utc::now(),
                    (input.age_minutes as u64).saturating_mul(60),
                );
                for air in episode_air_dates {
                    match air {
                        None => rejections.push(DownloadRejection::permanent(
                            DownloadRejectionReason::BeforeAirDate,
                            "Episode air date unknown under AirDateRestriction",
                        )),
                        Some(dt) => {
                            let adj = *dt
                                + Duration::hours(i64::from(best_rp.air_date_grace_period_hours));
                            if release_pub < adj {
                                rejections.push(DownloadRejection::permanent(
                                    DownloadRejectionReason::BeforeAirDate,
                                    "Release published before air date + grace period",
                                ));
                            }
                        }
                    }
                }
            }

            // AcceptableSizeSpecification (skip specials, size == 0, unknown zero runtime,
            // or season packs lacking per-episode runtime breakdown)
            if input.size_bytes > 0 && !parsed.special {
                if parsed.full_season && !parsed.is_partial_season {
                    let known_season_runtime: u32 = episode_runtimes_mins
                        .iter()
                        .copied()
                        .filter(|&r| r > 0)
                        .sum();
                    if !episode_runtimes_mins.is_empty() && known_season_runtime > 0 {
                        check_size_bounds(
                            input.size_bytes,
                            known_season_runtime,
                            input.rules.profile,
                            quality.quality,
                            &mut rejections,
                        );
                    }
                } else {
                    let all_zero_explicit = !episode_runtimes_mins.is_empty()
                        && episode_runtimes_mins.iter().all(|&r| r == 0);
                    if !all_zero_explicit {
                        let total_runtime: u32 = if episode_runtimes_mins.is_empty() {
                            45 * parsed.episode_numbers.len().max(1) as u32
                        } else {
                            episode_runtimes_mins
                                .iter()
                                .map(|&r| if r == 0 { 45 } else { r })
                                .sum()
                        };
                        if total_runtime > 0 {
                            check_size_bounds(
                                input.size_bytes,
                                total_runtime,
                                input.rules.profile,
                                quality.quality,
                                &mut rejections,
                            );
                        }
                    }
                }
            }

            // AnimeVersionUpgradeSpecification (same release group on v2/v3 revision upgrade)
            if *is_anime && input.proper_preference != ProperDownloadTypes::DoNotPrefer {
                for existing in &input.existing_disk {
                    if UpgradableSpecification::is_revision_upgrade(&existing.quality, &quality)
                        && existing.release_group != parsed.release_group
                    {
                        rejections.push(DownloadRejection::permanent(
                            DownloadRejectionReason::AnimeVersionReleaseGroupMismatch,
                            "Anime v2/v3 upgrade release group does not match existing file",
                        ));
                    }
                }
            }
        }
        DomainDecisionContext::Movie {
            parsed,
            runtime_mins,
            movie_is_available,
            availability_label,
            allow_hardcoded_subs,
            whitelisted_hardcoded_subs,
            ..
        } => {
            if !input.user_invoked_search && !movie_is_available {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::Availability,
                    format!("Movie does not meet minimum availability ({availability_label})"),
                ));
            }
            if !allow_hardcoded_subs {
                if let Some(ref hc) = parsed.hardcoded_subs {
                    let ok = whitelisted_hardcoded_subs.iter().any(|w| {
                        !w.trim().is_empty()
                            && hc.to_ascii_lowercase().contains(&w.to_ascii_lowercase())
                    });
                    if !ok {
                        rejections.push(DownloadRejection::permanent(
                            DownloadRejectionReason::HardcodeSubtitles,
                            format!("Hardcoded subtitles detected: {hc}"),
                        ));
                    }
                }
            }
            if input.size_bytes > 0 && *runtime_mins > 0 {
                check_size_bounds(
                    input.size_bytes,
                    *runtime_mins,
                    input.rules.profile,
                    quality.quality,
                    &mut rejections,
                );
            }
        }
        DomainDecisionContext::Catalog { .. } => {}
    }

    // 10. UpgradeDiskSpecification
    for existing in &input.existing_disk {
        if let Err(rej) = UpgradableSpecification::is_upgradable_with_cf_cutoff(
            input.rules.profile,
            input.proper_preference,
            &existing.quality,
            existing.custom_format_score,
            &quality,
            upgrade_disk_cf_score,
            disk_cf_cutoff,
        ) {
            rejections.push(rej);
        }
    }

    // 11. QueueSpecification
    for queued in &input.existing_queue {
        if let Err(rej) = UpgradableSpecification::is_upgradable(
            input.rules.profile,
            input.proper_preference,
            &queued.quality,
            queued.custom_format_score,
            &quality,
            cf_score,
        ) {
            rejections.push(DownloadRejection::permanent(
                DownloadRejectionReason::AlreadyInQueue,
                format!("Queued release blocks candidate: {}", rej.message),
            ));
        }
    }

    // 12. DelaySpecification (only on RSS/automated evaluations)
    if !input.user_invoked_search {
        let delay = input.rules.delay_profile.delay_minutes(&input.protocol);
        let preferred = protocols_match(
            &input.protocol,
            &input.rules.delay_profile.preferred_protocol,
        );
        if delay > 0 && input.age_minutes < f64::from(delay) {
            let is_highest = !matches!(input.domain, DomainDecisionContext::Catalog { .. })
                && input.rules.delay_profile.bypass_if_highest_quality
                && preferred
                && input
                    .rules
                    .profile
                    .compare_quality(quality.quality, input.rules.profile.last_allowed_quality())
                    != Ordering::Less;
            let above_cf = input
                .rules
                .delay_profile
                .bypass_if_above_custom_format_score
                && preferred
                && cf_score >= input.rules.delay_profile.minimum_custom_format_score;
            let rev_upgrade = preferred
                && input.proper_preference == ProperDownloadTypes::PreferAndUpgrade
                && input
                    .existing_disk
                    .iter()
                    .any(|e| UpgradableSpecification::is_revision_upgrade(&e.quality, &quality));
            if !(is_highest || above_cf || rev_upgrade) {
                rejections.push(DownloadRejection::temporary(
                    DownloadRejectionReason::MinimumAgeDelay,
                    format!(
                        "Waiting for better quality ({:.0}m / {}m delay on {})",
                        input.age_minutes, delay, input.protocol
                    ),
                ));
            }
        }
    }

    let approved = rejections.is_empty();
    let temporarily_rejected = !approved
        && rejections
            .iter()
            .all(|r| r.rejection_type == RejectionType::Temporary);

    DownloadDecision {
        policy_revision: Some(input.policy_revision()),
        release_title: input.release_title.clone(),
        approved,
        temporarily_rejected,
        quality,
        custom_format_score: cf_score,
        matched_custom_formats,
        indexer_flags: input.indexer_flags.0,
        rejections,
    }
}

/// Convert a canonical `DownloadDecision` into a `ScoreExplanation` without re-evaluating via legacy rules.
pub fn score_explanation_from_decision(
    decision: &DownloadDecision,
    title: &str,
) -> crate::ScoreExplanation {
    let effective_title = if title.trim().is_empty() {
        decision.release_title.as_str()
    } else {
        title
    };
    let parsed = crate::parse_release(effective_title);
    let base_quality_score = decision.quality.quality.legacy_weight_score();
    let hits = decision
        .matched_custom_formats
        .iter()
        .map(|(name, score)| crate::CustomFormatHit {
            name: name.clone(),
            score: *score,
        })
        .collect();
    let reject_reasons = decision
        .rejections
        .iter()
        .map(|r| r.message.clone())
        .collect();

    crate::ScoreExplanation {
        policy_revision: decision.policy_revision.clone(),
        parsed,
        profile: "canonical".to_string(),
        accepted: decision.approved,
        meets_cutoff: decision.approved,
        base_quality_score,
        custom_format_score: decision.custom_format_score,
        total_score: decision.custom_format_score,
        hits,
        reject_reasons,
    }
}

/// Convert a canonical `DownloadDecision` + `ArrQualityProfile` into a `ScoreExplanation`
/// with exact profile name and cutoff evaluation.
pub fn score_explanation_from_decision_with_profile(
    decision: &DownloadDecision,
    profile: &ArrQualityProfile,
    title: &str,
) -> crate::ScoreExplanation {
    let mut explanation = score_explanation_from_decision(decision, title);
    explanation.profile = profile.name.clone();
    explanation.meets_cutoff = decision.approved
        && !UpgradableSpecification::cutoff_not_met(
            profile,
            &decision.quality,
            decision.custom_format_score,
            None,
        );
    explanation
}

fn check_size_bounds(
    size_bytes: u64,
    runtime_mins: u32,
    profile: &ArrQualityProfile,
    quality: ArrQuality,
    rejections: &mut Vec<DownloadRejection>,
) {
    let (min_mb_per_min, max_mb_per_min, _) = profile.size_bounds_for(quality);
    if let Some(min_mb) = min_mb_per_min {
        if min_mb > 0.0 {
            let min_bytes = (min_mb * f64::from(runtime_mins) * 1_048_576.0) as u64;
            if size_bytes < min_bytes {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::BelowMinimumSize,
                    format!(
                        "Size {} MB is below minimum {} MB ({} min)",
                        size_bytes / 1_048_576,
                        min_bytes / 1_048_576,
                        runtime_mins
                    ),
                ));
            }
        }
    }
    if let Some(max_mb) = max_mb_per_min {
        if max_mb > 0.0 {
            let max_bytes = (max_mb * f64::from(runtime_mins) * 1_048_576.0) as u64;
            if size_bytes > max_bytes {
                rejections.push(DownloadRejection::permanent(
                    DownloadRejectionReason::AboveMaximumSize,
                    format!(
                        "Size {} MB exceeds maximum {} MB ({} min)",
                        size_bytes / 1_048_576,
                        max_bytes / 1_048_576,
                        runtime_mins
                    ),
                ));
            }
        }
    }
}

/// Sort key metadata alongside `DownloadDecision` for exact upstream `DownloadDecisionComparer`.
#[derive(Debug, Clone)]
pub struct ComparableDecision<'a> {
    pub decision: &'a DownloadDecision,
    pub protocol: &'a str,
    pub is_full_season: bool,
    pub episode_count: usize,
    pub first_episode_number: i32,
    pub is_anime: bool,
    pub indexer_priority: i32,
    pub seeders: u32,
    pub peers: u32,
    pub age_hours: f64,
    pub size_bytes: u64,
    pub prefer_indexer_flags: bool,
}

/// Upstream `DownloadDecisionComparer.Compare` returning Ordering where *better* comes *first* (`Ordering::Less` in sort).
pub fn compare_decisions_descending(
    left: &ComparableDecision<'_>,
    right: &ComparableDecision<'_>,
    profile: &ArrQualityProfile,
    delay: &DelayProfile,
    proper_pref: ProperDownloadTypes,
    is_movie: bool,
) -> Ordering {
    // Approved candidates always rank ahead of rejected candidates.
    right
        .decision
        .approved
        .cmp(&left.decision.approved)
        // 1. Quality + Revision
        .then_with(|| {
            compare_quality_and_revision(
                profile,
                right.decision.quality.quality,
                right.decision.quality.revision,
                left.decision.quality.quality,
                left.decision.quality.revision,
                proper_pref,
            )
        })
        // 2. Custom Format Score
        .then_with(|| {
            right
                .decision
                .custom_format_score
                .cmp(&left.decision.custom_format_score)
        })
        // 3. Preferred Protocol
        .then_with(|| {
            let r_pref = protocols_match(right.protocol, &delay.preferred_protocol);
            let l_pref = protocols_match(left.protocol, &delay.preferred_protocol);
            r_pref.cmp(&l_pref)
        })
        // 4. Domain-specific Sonarr episode count / season pack OR Radarr Indexer Flags
        .then_with(|| {
            if is_movie {
                left.indexer_priority
                    .cmp(&right.indexer_priority)
                    .then_with(|| {
                        let r_score = if right.prefer_indexer_flags {
                            IndexerFlags(right.decision.indexer_flags).score()
                        } else {
                            0
                        };
                        let l_score = if left.prefer_indexer_flags {
                            IndexerFlags(left.decision.indexer_flags).score()
                        } else {
                            0
                        };
                        r_score.cmp(&l_score)
                    })
            } else {
                right
                    .is_full_season
                    .cmp(&left.is_full_season)
                    .then_with(|| right.is_anime.cmp(&left.is_anime))
                    .then_with(|| {
                        if left.is_anime {
                            right.episode_count.cmp(&left.episode_count)
                        } else {
                            left.episode_count.cmp(&right.episode_count)
                        }
                    })
                    .then_with(|| left.first_episode_number.cmp(&right.first_episode_number))
                    .then_with(|| left.indexer_priority.cmp(&right.indexer_priority))
            }
        })
        // 5. Partition by protocol first to guarantee strict total order (no driftsort 3-cycle),
        //    then compare log10 seeders/peers within torrent or age bucket within usenet/other.
        .then_with(|| {
            let l_rank = protocol_sort_rank(left.protocol);
            let r_rank = protocol_sort_rank(right.protocol);
            l_rank.cmp(&r_rank).then_with(|| {
                if l_rank == 1 {
                    let ls = if left.seeders > 0 {
                        (left.seeders as f64).log10().round() as i32
                    } else {
                        0
                    };
                    let rs = if right.seeders > 0 {
                        (right.seeders as f64).log10().round() as i32
                    } else {
                        0
                    };
                    let lp = if left.peers > 0 {
                        (left.peers as f64).log10().round() as i32
                    } else {
                        0
                    };
                    let rp = if right.peers > 0 {
                        (right.peers as f64).log10().round() as i32
                    } else {
                        0
                    };
                    rs.cmp(&ls).then_with(|| rp.cmp(&lp))
                } else {
                    let lb = usenet_age_bucket(left.age_hours);
                    let rb = usenet_age_bucket(right.age_hours);
                    rb.cmp(&lb)
                }
            })
        })
        // 6. Larger size within bounds as final tiebreaker
        .then_with(|| right.size_bytes.cmp(&left.size_bytes))
}

fn protocols_match(a: &str, b: &str) -> bool {
    (crate::profiles::is_usenet_protocol(a) && crate::profiles::is_usenet_protocol(b))
        || a.eq_ignore_ascii_case(b)
}

fn protocol_sort_rank(protocol: &str) -> u8 {
    if crate::profiles::is_usenet_protocol(protocol) {
        0
    } else if protocol.eq_ignore_ascii_case("torrent") {
        1
    } else {
        2
    }
}

fn usenet_age_bucket(age_hours: f64) -> i32 {
    if age_hours < 1.0 {
        1000
    } else if age_hours <= 24.0 {
        100
    } else if age_hours <= 168.0 {
        10
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::Revision;

    #[test]
    fn policy_revision_tracks_rules_across_search_modes_and_legacy_json() {
        let profile = ArrQualityProfile::preset("default", monarr_core::MediaKind::Tv);
        let parsed_sp = crate::parser::parse_episode_title("Severance.S01.1080p.WEB-DL-GRP");
        let delay = DelayProfile::default();
        let mut input = DecisionEvaluationInput {
            release_title: parsed_sp.release_title.clone(),
            protocol: "torrent".into(),
            size_bytes: 50_000_000_000,
            seeders: Some(10),
            peers: Some(1),
            min_seeders: 1,
            age_minutes: 60.0,
            indexer_id: "idx".into(),
            indexer_priority: 1,
            indexer_flags: IndexerFlags::default(),
            blocklisted: false,
            user_invoked_search: false,
            proper_preference: ProperDownloadTypes::PreferAndUpgrade,
            rules: DecisionRules::new(&profile, &[], &delay, &[]),
            item_tags: &[],
            existing_disk: Vec::new(),
            existing_queue: Vec::new(),
            domain: DomainDecisionContext::Tv {
                parsed: &parsed_sp,
                is_anime: false,
                episode_runtimes_mins: Vec::new(),
                episode_air_dates: vec![Some(Utc::now() - Duration::days(30))],
                allow_multi_season: true,
                allow_split_episode: false,
                season_pack_only: false,
                original_language: Some(Language::English),
            },
        };
        let rules = input.rules;
        let original = evaluate_download_decision(&input);
        let revision = original.policy_revision.as_ref().unwrap();
        assert_eq!(revision.len(), 64);
        input.age_minutes = 5.0;
        input.user_invoked_search = true;
        input.blocklisted = true;
        input.release_title.push_str("-another");
        let rejected = evaluate_download_decision(&input);
        assert!(!rejected.approved);
        assert_eq!(rejected.policy_revision.as_ref(), Some(revision));
        let explanation = score_explanation_from_decision(&rejected, "");
        assert_eq!(explanation.policy_revision.as_ref(), Some(revision));
        let mut legacy = serde_json::to_value(explanation).unwrap();
        legacy.as_object_mut().unwrap().remove("policy_revision");
        let decoded: crate::ScoreExplanation = serde_json::from_value(legacy).unwrap();
        assert!(decoded.policy_revision.is_none());

        let mut updated = profile.clone();
        updated.format_scores.insert("HD".into(), 200);
        input.rules = DecisionRules::new(&updated, &[], &delay, &[]);
        assert_ne!(&input.policy_revision(), revision);

        let delay_change = DelayProfile {
            torrent_delay_mins: 99,
            ..delay.clone()
        };
        input.rules = DecisionRules::new(&profile, &[], &delay_change, &[]);
        assert_ne!(&input.policy_revision(), revision);

        let filters = [ReleaseProfile {
            enabled: true,
            ignored: vec!["sample".into()],
            ..Default::default()
        }];
        input.rules = DecisionRules::new(&profile, &[], &delay, &filters);
        assert_ne!(&input.policy_revision(), revision);
        input.rules = rules;
        assert_eq!(&input.policy_revision(), revision);
    }

    #[test]
    fn upgradable_specification_covers_all_seven_branches() {
        let mut profile = ArrQualityProfile::preset("default", monarr_core::MediaKind::Movie);
        profile.cutoff_format_score = 1000;
        profile.min_upgrade_format_score = 100;

        let web_1080 = QualityModel {
            quality: ArrQuality::Webdl1080p,
            revision: Revision::default(),
        };
        let bluray_2160 = QualityModel {
            quality: ArrQuality::Bluray2160p,
            revision: Revision::default(),
        };
        let web_1080_proper = QualityModel {
            quality: ArrQuality::Webdl1080p,
            revision: Revision {
                version: 2,
                real: 0,
                is_repack: false,
            },
        };
        let remux_2160 = QualityModel {
            quality: ArrQuality::Remux2160p,
            revision: Revision::default(),
        };

        // 1. Quality upgrade before cutoff -> Ok
        assert!(UpgradableSpecification::is_upgradable(
            &profile,
            ProperDownloadTypes::PreferAndUpgrade,
            &web_1080,
            0,
            &bluray_2160,
            0,
        )
        .is_ok());

        // 2. Quality downgrade -> BetterQualityExists
        let err = UpgradableSpecification::is_upgradable(
            &profile,
            ProperDownloadTypes::PreferAndUpgrade,
            &bluray_2160,
            0,
            &web_1080,
            0,
        )
        .unwrap_err();
        assert_eq!(err.reason, DownloadRejectionReason::BetterQualityExists);

        // 3. Revision upgrade on same quality -> Ok
        assert!(UpgradableSpecification::is_upgradable(
            &profile,
            ProperDownloadTypes::PreferAndUpgrade,
            &web_1080,
            0,
            &web_1080_proper,
            0,
        )
        .is_ok());

        // 4. Quality already at/above cutoff -> QualityCutoffMet
        let err = UpgradableSpecification::is_upgradable(
            &profile,
            ProperDownloadTypes::PreferAndUpgrade,
            &bluray_2160,
            0,
            &remux_2160,
            0,
        )
        .unwrap_err();
        assert_eq!(err.reason, DownloadRejectionReason::QualityCutoffMet);

        // 5. Same quality: CF increment below min_upgrade_format_score -> MinCustomFormatUpgradeNotMet
        let err = UpgradableSpecification::is_upgradable(
            &profile,
            ProperDownloadTypes::PreferAndUpgrade,
            &bluray_2160,
            200,
            &bluray_2160,
            250,
        )
        .unwrap_err();
        assert_eq!(
            err.reason,
            DownloadRejectionReason::MinCustomFormatUpgradeNotMet
        );

        // 6. Same quality: CF increment sufficient -> Ok
        assert!(UpgradableSpecification::is_upgradable(
            &profile,
            ProperDownloadTypes::PreferAndUpgrade,
            &bluray_2160,
            200,
            &bluray_2160,
            500,
        )
        .is_ok());

        // 7. Existing CF already meets cutoff_format_score -> CustomFormatCutoffMet
        let err = UpgradableSpecification::is_upgradable(
            &profile,
            ProperDownloadTypes::PreferAndUpgrade,
            &bluray_2160,
            1000,
            &bluray_2160,
            1500,
        )
        .unwrap_err();
        assert_eq!(err.reason, DownloadRejectionReason::CustomFormatCutoffMet);

        // 8. ProperDownloadTypes::DoNotUpgrade refuses revision upgrade even on same quality
        let err_rev = UpgradableSpecification::is_upgradable(
            &profile,
            ProperDownloadTypes::DoNotUpgrade,
            &web_1080,
            0,
            &web_1080_proper,
            0,
        )
        .unwrap_err();
        assert_eq!(
            err_rev.reason,
            DownloadRejectionReason::CustomFormatScoreNotImproved
        );

        // 9. Season pack with empty runtimes & movie with runtime == 0 skip size checks cleanly
        let parsed_sp = crate::parser::parse_episode_title("Severance.S01.1080p.WEB-DL-GRP");
        let parsed_mv = crate::parser::parse_movie_title("Arrival.2016.1080p.WEB-DL-GRP");
        let delay = DelayProfile::default();
        let tv_dec = evaluate_download_decision(&DecisionEvaluationInput {
            release_title: parsed_sp.release_title.clone(),
            protocol: "torrent".into(),
            size_bytes: 50_000_000_000,
            seeders: Some(10),
            peers: Some(1),
            min_seeders: 1,
            age_minutes: 60.0,
            indexer_id: "idx".into(),
            indexer_priority: 1,
            indexer_flags: IndexerFlags::default(),
            blocklisted: false,
            user_invoked_search: false,
            proper_preference: ProperDownloadTypes::PreferAndUpgrade,
            rules: DecisionRules::new(&profile, &[], &delay, &[]),
            item_tags: &[],
            existing_disk: Vec::new(),
            existing_queue: Vec::new(),
            domain: DomainDecisionContext::Tv {
                parsed: &parsed_sp,
                is_anime: false,
                episode_runtimes_mins: Vec::new(),
                episode_air_dates: vec![Some(Utc::now() - Duration::days(30))],
                allow_multi_season: true,
                allow_split_episode: false,
                season_pack_only: false,
                original_language: Some(Language::English),
            },
        });
        assert!(
            tv_dec.approved,
            "season pack skipped size limit: {:?}",
            tv_dec.rejections
        );

        let mv_dec = evaluate_download_decision(&DecisionEvaluationInput {
            release_title: parsed_mv.release_title.clone(),
            protocol: "torrent".into(),
            size_bytes: 99_000_000_000,
            seeders: Some(10),
            peers: Some(1),
            min_seeders: 1,
            age_minutes: 60.0,
            indexer_id: "idx".into(),
            indexer_priority: 1,
            indexer_flags: IndexerFlags::default(),
            blocklisted: false,
            user_invoked_search: false,
            proper_preference: ProperDownloadTypes::PreferAndUpgrade,
            rules: DecisionRules::new(&profile, &[], &delay, &[]),
            item_tags: &[],
            existing_disk: Vec::new(),
            existing_queue: Vec::new(),
            domain: DomainDecisionContext::Movie {
                parsed: &parsed_mv,
                runtime_mins: 0,
                movie_is_available: true,
                availability_label: "released",
                allow_hardcoded_subs: false,
                whitelisted_hardcoded_subs: Vec::new(),
                original_language: Some(Language::English),
            },
        });
        assert!(
            mv_dec.approved,
            "runtime=0 movie skipped size limit: {:?}",
            mv_dec.rejections
        );

        // 10. Symmetry of compare_decisions_descending with prefer_indexer_flags
        let left_flag = ComparableDecision {
            decision: &DownloadDecision {
                policy_revision: None,
                release_title: "A".into(),
                approved: true,
                temporarily_rejected: false,
                quality: web_1080.clone(),
                custom_format_score: 0,
                matched_custom_formats: Vec::new(),
                indexer_flags: IndexerFlags::G_FREELEECH,
                rejections: Vec::new(),
            },
            protocol: "torrent",
            is_full_season: false,
            episode_count: 1,
            first_episode_number: 1,
            is_anime: false,
            indexer_priority: 1,
            seeders: 10,
            peers: 1,
            age_hours: 1.0,
            size_bytes: 1_000_000,
            prefer_indexer_flags: true,
        };
        let right_no_flag = ComparableDecision {
            prefer_indexer_flags: false,
            ..left_flag.clone()
        };
        assert_eq!(
            compare_decisions_descending(
                &left_flag,
                &right_no_flag,
                &profile,
                &delay,
                ProperDownloadTypes::PreferAndUpgrade,
                true
            ),
            compare_decisions_descending(
                &right_no_flag,
                &left_flag,
                &profile,
                &delay,
                ProperDownloadTypes::PreferAndUpgrade,
                true
            )
            .reverse()
        );
    }

    #[test]
    fn catalog_decision_rejects_empty_format_disallowed_format_title_mismatch_and_unknown_language()
    {
        use crate::custom_formats::{CustomFormatSpecKind, CustomFormatSpecification};

        let mut profile = ArrQualityProfile::preset("default", monarr_core::MediaKind::Music);
        profile.items.clear();
        profile.language = Some(Language::Original);
        let delay = DelayProfile::default();

        fn make_input<'a>(
            release_title: &str,
            format: &'static str,
            format_allowed: bool,
            title_matched: bool,
            original_language: Option<Language>,
            rules: DecisionRules<'a>,
        ) -> DecisionEvaluationInput<'a> {
            DecisionEvaluationInput {
                release_title: release_title.to_string(),
                protocol: "torrent".into(),
                size_bytes: 250 * 1024 * 1024,
                seeders: Some(12),
                peers: Some(2),
                min_seeders: 1,
                age_minutes: 120.0,
                indexer_id: "idx".into(),
                indexer_priority: 1,
                indexer_flags: IndexerFlags::default(),
                blocklisted: false,
                user_invoked_search: true,
                proper_preference: ProperDownloadTypes::PreferAndUpgrade,
                rules,
                item_tags: &[],
                existing_disk: Vec::new(),
                existing_queue: Vec::new(),
                domain: DomainDecisionContext::Catalog {
                    kind: monarr_core::MediaKind::Music,
                    target_revision: "rev-1",
                    format,
                    format_allowed,
                    title_matched,
                    original_language,
                },
            }
        }

        let rules = DecisionRules::new(&profile, &[], &delay, &[]);
        let ok = evaluate_download_decision(&make_input(
            "Artist - Album [2024] [FLAC]-GRP",
            "flac",
            true,
            true,
            Some(Language::English),
            rules,
        ));
        assert!(
            ok.approved,
            "valid catalog candidate rejected: {:?}",
            ok.rejections
        );
        assert_eq!(ok.quality, QualityModel::default());

        let empty_fmt = evaluate_download_decision(&make_input(
            "Artist - Album [2024]-GRP",
            "   ",
            true,
            true,
            Some(Language::English),
            rules,
        ));
        assert!(!empty_fmt.approved);
        assert_eq!(
            empty_fmt.rejections[0].reason,
            DownloadRejectionReason::QualityNotWanted
        );

        let bad_fmt = evaluate_download_decision(&make_input(
            "Artist - Album [2024] [MP3]-GRP",
            "mp3",
            false,
            true,
            Some(Language::English),
            rules,
        ));
        assert!(!bad_fmt.approved);
        assert_eq!(
            bad_fmt.rejections[0].reason,
            DownloadRejectionReason::QualityNotWanted
        );

        let bad_title = evaluate_download_decision(&make_input(
            "Other Artist - Other Album [FLAC]-GRP",
            "flac",
            true,
            false,
            Some(Language::English),
            rules,
        ));
        assert!(!bad_title.approved);
        assert_eq!(
            bad_title.rejections[0].reason,
            DownloadRejectionReason::TitleMismatch
        );

        // Unknown catalog language must be rejected when profile requires Original or English,
        // without assuming English by default.
        let unknown_orig = evaluate_download_decision(&make_input(
            "Artist - Album [2024] [FLAC]-GRP",
            "flac",
            true,
            true,
            None,
            rules,
        ));
        assert!(!unknown_orig.approved);
        assert_eq!(
            unknown_orig.rejections[0].reason,
            DownloadRejectionReason::LanguageNotWanted
        );

        let mut english_profile = profile.clone();
        english_profile.language = Some(Language::English);
        let english_rules = DecisionRules::new(&english_profile, &[], &delay, &[]);
        let unknown_lang_for_en = evaluate_download_decision(&make_input(
            "Artist - Album [2024] [FLAC]-GRP",
            "flac",
            true,
            true,
            None,
            english_rules,
        ));
        assert!(!unknown_lang_for_en.approved);
        assert_eq!(
            unknown_lang_for_en.rejections[0].reason,
            DownloadRejectionReason::LanguageNotWanted
        );

        let explicit_en = evaluate_download_decision(&make_input(
            "Artist - Album [ENG] [FLAC]-GRP",
            "flac",
            true,
            true,
            None,
            english_rules,
        ));
        assert!(explicit_en.approved, "{:?}", explicit_en.rejections);

        // Custom formats evaluate against actual title languages and release group.
        let cfs = [
            CustomFormat {
                id: "cf-grp".into(),
                name: "PreferredGroup".into(),
                include_when_renaming: false,
                specifications: vec![CustomFormatSpecification {
                    name: "grp".into(),
                    negate: false,
                    required: true,
                    spec: CustomFormatSpecKind::ReleaseGroup {
                        pattern: "^GRP$".into(),
                    },
                }],
                default_score: Some(50),
            },
            CustomFormat {
                id: "cf-fr".into(),
                name: "FrenchTag".into(),
                include_when_renaming: false,
                specifications: vec![CustomFormatSpecification {
                    name: "fr".into(),
                    negate: false,
                    required: true,
                    spec: CustomFormatSpecKind::Language {
                        language: Language::French,
                        except_language: false,
                    },
                }],
                default_score: Some(25),
            },
        ];
        let mut cf_profile = profile.clone();
        cf_profile.language = Some(Language::Any);
        cf_profile.min_format_score = 100;
        let cf_rules = DecisionRules::new(&cf_profile, &cfs, &delay, &[]);
        let cf_dec = evaluate_download_decision(&make_input(
            "Artist - Album [French] [FLAC]-GRP",
            "flac",
            true,
            true,
            None,
            cf_rules,
        ));
        assert_eq!(cf_dec.custom_format_score, 75);
        assert!(!cf_dec.approved);
        assert_eq!(
            cf_dec.rejections[0].reason,
            DownloadRejectionReason::CustomFormatMinimumScore
        );

        // Delay specification still applies to catalog items without bypassing via placeholder Unknown quality.
        let mut delay_profile = delay.clone();
        delay_profile.torrent_delay_mins = 60;
        delay_profile.bypass_if_highest_quality = true;
        let mut any_lang_profile = profile.clone();
        any_lang_profile.language = Some(Language::Any);
        let delay_rules = DecisionRules::new(&any_lang_profile, &[], &delay_profile, &[]);
        let mut rss_input = make_input(
            "Artist - Album [2024] [FLAC]-GRP",
            "flac",
            true,
            true,
            None,
            delay_rules,
        );
        rss_input.user_invoked_search = false;
        rss_input.age_minutes = 5.0;
        let delayed = evaluate_download_decision(&rss_input);
        assert!(!delayed.approved);
        assert!(delayed.temporarily_rejected);
        assert_eq!(
            delayed.rejections[0].reason,
            DownloadRejectionReason::MinimumAgeDelay
        );
    }

    #[test]
    fn catalog_policy_revision_tracks_kind_target_format_and_rules() {
        let mut profile = ArrQualityProfile::preset("default", monarr_core::MediaKind::Book);
        profile.items.clear();
        profile.language = Some(Language::Any);
        let delay = DelayProfile::default();
        let rules = DecisionRules::new(&profile, &[], &delay, &[]);

        let mut input = DecisionEvaluationInput {
            release_title: "Author - Book Title [EPUB]-GRP".into(),
            protocol: "torrent".into(),
            size_bytes: 5_000_000,
            seeders: Some(5),
            peers: Some(1),
            min_seeders: 1,
            age_minutes: 90.0,
            indexer_id: "idx".into(),
            indexer_priority: 1,
            indexer_flags: IndexerFlags::default(),
            blocklisted: false,
            user_invoked_search: false,
            proper_preference: ProperDownloadTypes::PreferAndUpgrade,
            rules,
            item_tags: &[],
            existing_disk: Vec::new(),
            existing_queue: Vec::new(),
            domain: DomainDecisionContext::Catalog {
                kind: monarr_core::MediaKind::Book,
                target_revision: "target-rev-1",
                format: "epub",
                format_allowed: true,
                title_matched: true,
                original_language: Some(Language::English),
            },
        };

        let baseline = evaluate_download_decision(&input)
            .policy_revision
            .expect("catalog decision should emit policy_revision");
        assert_eq!(baseline.len(), 64);

        // Per-release / clock / search-mode / title_matched changes must not alter policy_revision.
        input.age_minutes = 1.0;
        input.user_invoked_search = true;
        input.blocklisted = true;
        input.release_title.push_str("-alt");
        if let DomainDecisionContext::Catalog { title_matched, .. } = &mut input.domain {
            *title_matched = false;
        }
        assert_eq!(input.policy_revision(), baseline);

        // Changing kind, target_revision, format, format_allowed, original_language, or rules changes revision.
        if let DomainDecisionContext::Catalog { kind, .. } = &mut input.domain {
            *kind = monarr_core::MediaKind::Audiobook;
        }
        assert_ne!(input.policy_revision(), baseline);
        if let DomainDecisionContext::Catalog { kind, .. } = &mut input.domain {
            *kind = monarr_core::MediaKind::Book;
        }
        assert_eq!(input.policy_revision(), baseline);

        if let DomainDecisionContext::Catalog {
            target_revision, ..
        } = &mut input.domain
        {
            *target_revision = "target-rev-2";
        }
        assert_ne!(input.policy_revision(), baseline);
        if let DomainDecisionContext::Catalog {
            target_revision, ..
        } = &mut input.domain
        {
            *target_revision = "target-rev-1";
        }

        if let DomainDecisionContext::Catalog { format_allowed, .. } = &mut input.domain {
            *format_allowed = false;
        }
        assert_ne!(input.policy_revision(), baseline);
        if let DomainDecisionContext::Catalog { format_allowed, .. } = &mut input.domain {
            *format_allowed = true;
        }

        if let DomainDecisionContext::Catalog { format, .. } = &mut input.domain {
            *format = "pdf";
        }
        assert_ne!(input.policy_revision(), baseline);
        if let DomainDecisionContext::Catalog { format, .. } = &mut input.domain {
            *format = "epub";
        }

        let mut updated_profile = profile.clone();
        updated_profile.min_format_score = 10;
        input.rules = DecisionRules::new(&updated_profile, &[], &delay, &[]);
        assert_ne!(input.policy_revision(), baseline);
        input.rules = rules;
        assert_eq!(input.policy_revision(), baseline);
    }

    #[test]
    fn season_pack_cf_bonus_does_not_regrab_satisfied_720p_but_prefers_packs_on_quality_upgrade() {
        use crate::custom_formats::{CustomFormatSpecKind, CustomFormatSpecification};
        use crate::parser::parse_episode_title;
        use crate::profiles::QualityProfileItem;
        use crate::quality::Revision;

        let mut profile = ArrQualityProfile::preset("HD-1080p", monarr_core::MediaKind::Tv);
        // Rank WEB 720p above WEB 1080p and set cutoff to WEB 720p, matching a 720p-first profile.
        profile.items = vec![
            QualityProfileItem {
                id: 9,
                name: None,
                quality: Some(ArrQuality::Hdtv1080p),
                items: vec![],
                allowed: true,
                min_size: None,
                max_size: None,
                preferred_size: None,
            },
            QualityProfileItem {
                id: 7,
                name: None,
                quality: Some(ArrQuality::Bluray1080p),
                items: vec![],
                allowed: true,
                min_size: None,
                max_size: None,
                preferred_size: None,
            },
            QualityProfileItem {
                id: 1002,
                name: Some("WEB 1080p".into()),
                quality: None,
                items: vec![ArrQuality::Webrip1080p, ArrQuality::Webdl1080p],
                allowed: true,
                min_size: None,
                max_size: None,
                preferred_size: None,
            },
            QualityProfileItem {
                id: 1001,
                name: Some("WEB 720p".into()),
                quality: None,
                items: vec![ArrQuality::Webrip720p, ArrQuality::Webdl720p],
                allowed: true,
                min_size: None,
                max_size: None,
                preferred_size: None,
            },
        ];
        profile.cutoff_id = 1001;
        profile.upgrade_allowed = true;
        profile.cutoff_format_score = 5000;
        profile.min_upgrade_format_score = 2000;
        profile.format_scores.insert("Season Pack".into(), 5000);
        profile.format_scores.insert("WEB Tier 01".into(), 1700);
        profile.format_scores.insert("AMZN".into(), 75);
        profile.format_scores.insert("x265 (HD)".into(), -10_000);

        let season_pack_cf = CustomFormat {
            id: "sp".into(),
            name: "Season Pack".into(),
            include_when_renaming: false,
            default_score: None,
            specifications: vec![CustomFormatSpecification {
                name: "Season Pack".into(),
                negate: false,
                required: true,
                spec: CustomFormatSpecKind::ReleaseType {
                    release_type: crate::parser::ReleaseType::SeasonPack,
                },
            }],
        };
        let web_tier_cf = CustomFormat {
            id: "wt1".into(),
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
        let x265_cf = CustomFormat {
            id: "x265".into(),
            name: "x265 (HD)".into(),
            include_when_renaming: false,
            default_score: None,
            specifications: vec![CustomFormatSpecification {
                name: "x265".into(),
                negate: false,
                required: true,
                spec: CustomFormatSpecKind::ReleaseTitle {
                    pattern: r"\b[xh]\.?265\b".into(),
                },
            }],
        };
        let cfs = vec![season_pack_cf, web_tier_cf, x265_cf];
        let delay = DelayProfile::default();
        let rules = DecisionRules::new(&profile, &cfs, &delay, &[]);

        let pack_title = "Show.Name.S01.720p.AMZN.WEB-DL.DDP5.1.H.264-NTb";
        let parsed_pack = parse_episode_title(pack_title);
        let eval_against = |existing: ExistingMediaSnapshot| {
            evaluate_download_decision(&DecisionEvaluationInput {
                release_title: pack_title.into(),
                protocol: "torrent".into(),
                size_bytes: 5_000_000_000,
                seeders: Some(10),
                peers: Some(10),
                min_seeders: 0,
                age_minutes: 100.0,
                indexer_id: "btn".into(),
                indexer_priority: 1,
                indexer_flags: IndexerFlags::default(),
                blocklisted: false,
                user_invoked_search: false,
                proper_preference: ProperDownloadTypes::PreferAndUpgrade,
                rules,
                item_tags: &[],
                existing_disk: vec![existing],
                existing_queue: vec![],
                domain: DomainDecisionContext::Tv {
                    parsed: &parsed_pack,
                    is_anime: false,
                    episode_runtimes_mins: vec![22; 10],
                    episode_air_dates: vec![Some(Utc::now() - Duration::days(30)); 10],
                    allow_multi_season: false,
                    allow_split_episode: false,
                    season_pack_only: false,
                    original_language: None,
                },
            })
        };

        // 1 & 2: Already WEBDL-720p (scored 1775 or 0 after rename) must NOT re-grab for Season Pack bonus.
        for score in [1775, 0] {
            let dec = eval_against(ExistingMediaSnapshot {
                quality: QualityModel {
                    quality: ArrQuality::Webdl720p,
                    revision: Revision::default(),
                },
                custom_format_score: score,
                release_group: Some("NTb".into()),
            });
            assert!(!dec.approved, "score={score} should be rejected: {dec:?}");
            assert!(
                dec.rejections.iter().any(|r| {
                    matches!(
                        r.reason,
                        DownloadRejectionReason::CustomFormatCutoffMet
                            | DownloadRejectionReason::CustomFormatScoreNotImproved
                    )
                }),
                "{:?}",
                dec.rejections
            );
        }

        // 3: Already WEBDL-720p with negative CF (-10000 x265) MUST upgrade to clean Season Pack.
        let neg_dec = eval_against(ExistingMediaSnapshot {
            quality: QualityModel {
                quality: ArrQuality::Webdl720p,
                revision: Revision::default(),
            },
            custom_format_score: -10_000,
            release_group: None,
        });
        assert!(neg_dec.approved, "{:?}", neg_dec.rejections);
        assert_eq!(neg_dec.custom_format_score, 6700);

        // 4: Existing WEBDL-1080p under 720p-first profile upgrades to WEBDL-720p Season Pack with full 6700 ranking score.
        let q_dec = eval_against(ExistingMediaSnapshot {
            quality: QualityModel {
                quality: ArrQuality::Webdl1080p,
                revision: Revision::default(),
            },
            custom_format_score: 1700,
            release_group: Some("NTb".into()),
        });
        assert!(q_dec.approved, "{:?}", q_dec.rejections);
        assert_eq!(q_dec.custom_format_score, 6700);

        // 5: Negatively penalized Season Pack (-10000) is still rejected against 0 disk file.
        let mut neg_pack_profile = profile.clone();
        neg_pack_profile
            .format_scores
            .insert("Season Pack".into(), -10_000);
        let neg_pack_rules = DecisionRules::new(&neg_pack_profile, &cfs, &delay, &[]);
        let neg_pack_dec = evaluate_download_decision(&DecisionEvaluationInput {
            release_title: pack_title.into(),
            protocol: "torrent".into(),
            size_bytes: 5_000_000_000,
            seeders: Some(10),
            peers: Some(10),
            min_seeders: 0,
            age_minutes: 100.0,
            indexer_id: "btn".into(),
            indexer_priority: 1,
            indexer_flags: IndexerFlags::default(),
            blocklisted: false,
            user_invoked_search: false,
            proper_preference: ProperDownloadTypes::PreferAndUpgrade,
            rules: neg_pack_rules,
            item_tags: &[],
            existing_disk: vec![ExistingMediaSnapshot {
                quality: QualityModel {
                    quality: ArrQuality::Webdl720p,
                    revision: Revision::default(),
                },
                custom_format_score: 0,
                release_group: None,
            }],
            existing_queue: vec![],
            domain: DomainDecisionContext::Tv {
                parsed: &parsed_pack,
                is_anime: false,
                episode_runtimes_mins: vec![22; 10],
                episode_air_dates: vec![Some(Utc::now() - Duration::days(30)); 10],
                allow_multi_season: false,
                allow_split_episode: false,
                season_pack_only: false,
                original_language: None,
            },
        });
        assert!(!neg_pack_dec.approved);
        assert!(neg_pack_dec
            .rejections
            .iter()
            .any(|r| { r.reason == DownloadRejectionReason::CustomFormatScoreNotImproved }));
    }

    #[test]
    fn as03_as29_as30_total_order_original_language_and_proper_cutoff() {
        // AS-03: 6 permutations of [torrent hi-seed old, torrent lo-seed fresh, usenet mid-age]
        use monarr_core::MediaKind;
        let profile = ArrQualityProfile::preset("HD-1080p", MediaKind::Movie);
        let delay = DelayProfile {
            preferred_protocol: String::new(),
            ..Default::default()
        };
        let dec = DownloadDecision {
            policy_revision: None,
            release_title: String::new(),
            approved: true,
            temporarily_rejected: false,
            quality: QualityModel {
                quality: ArrQuality::Bluray1080p,
                revision: Revision::default(),
            },
            custom_format_score: 0,
            matched_custom_formats: vec![],
            indexer_flags: 0,
            rejections: vec![],
        };
        let items = [
            ("t1", "torrent", 1000u32, 200.0f64),
            ("t2", "torrent", 1u32, 0.5f64),
            ("u1", "usenet", 0u32, 10.0f64),
        ];
        let perms = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        let mut first_order: Option<Vec<&str>> = None;
        for perm in perms {
            let mut v: Vec<_> = perm.iter().map(|&i| items[i]).collect();
            v.sort_by(|a, b| {
                let ca = ComparableDecision {
                    decision: &dec,
                    protocol: a.1,
                    is_full_season: false,
                    episode_count: 1,
                    first_episode_number: 1,
                    is_anime: false,
                    indexer_priority: 25,
                    seeders: a.2,
                    peers: 0,
                    age_hours: a.3,
                    size_bytes: 1_000_000,
                    prefer_indexer_flags: false,
                };
                let cb = ComparableDecision {
                    decision: &dec,
                    protocol: b.1,
                    is_full_season: false,
                    episode_count: 1,
                    first_episode_number: 1,
                    is_anime: false,
                    indexer_priority: 25,
                    seeders: b.2,
                    peers: 0,
                    age_hours: b.3,
                    size_bytes: 1_000_000,
                    prefer_indexer_flags: false,
                };
                compare_decisions_descending(
                    &ca,
                    &cb,
                    &profile,
                    &delay,
                    ProperDownloadTypes::PreferAndUpgrade,
                    true,
                )
            });
            let names: Vec<&str> = v.iter().map(|x| x.0).collect();
            if let Some(ref expected) = first_order {
                assert_eq!(&names, expected);
            } else {
                first_order = Some(names);
            }
        }

        // AS-29: untagged movie with original_language = French inherits French
        let mut fr_profile = ArrQualityProfile::preset("HD-1080p", MediaKind::Movie);
        fr_profile.language = Some(Language::Original);
        let parsed_mv = crate::parser::parse_movie_title("Amelie.2001.1080p.BluRay-GRP");
        let fr_delay = DelayProfile::default();
        let rules = DecisionRules::new(&fr_profile, &[], &fr_delay, &[]);
        let d = evaluate_download_decision(&DecisionEvaluationInput {
            release_title: "Amelie.2001.1080p.BluRay-GRP".into(),
            protocol: "torrent".into(),
            size_bytes: 8_000_000_000,
            seeders: Some(10),
            peers: Some(12),
            min_seeders: 1,
            age_minutes: 60.0,
            indexer_id: "idx".into(),
            indexer_priority: 25,
            indexer_flags: IndexerFlags::default(),
            blocklisted: false,
            user_invoked_search: true,
            proper_preference: ProperDownloadTypes::PreferAndUpgrade,
            rules,
            item_tags: &[],
            existing_disk: vec![],
            existing_queue: vec![],
            domain: DomainDecisionContext::Movie {
                parsed: &parsed_mv,
                runtime_mins: 120,
                movie_is_available: true,
                availability_label: "released",
                allow_hardcoded_subs: false,
                whitelisted_hardcoded_subs: vec![],
                original_language: Some(Language::French),
            },
        });
        assert!(
            !d.rejections
                .iter()
                .any(|r| r.reason == DownloadRejectionReason::LanguageNotWanted),
            "unexpected rejections: {:?}",
            d.rejections
        );

        // AS-30: PROPER on higher quality must NOT bypass QualityCutoffMet
        let cutoff_prof = ArrQualityProfile::from_trash_profile_json(
            &serde_json::json!({
                "name": "Cutoff1080",
                "upgradeAllowed": true,
                "cutoff": "Bluray-1080p",
                "items": [
                    { "name": "Remux-2160p", "allowed": true },
                    { "name": "Bluray-1080p", "allowed": true },
                    { "name": "DVD", "allowed": false }
                ]
            }),
            MediaKind::Movie,
            &std::collections::HashMap::new(),
            None,
        )
        .unwrap();
        let cur = QualityModel {
            quality: ArrQuality::Bluray1080p,
            revision: Revision::default(),
        };
        let proper_2160 = QualityModel {
            quality: ArrQuality::Remux2160p,
            revision: Revision {
                version: 2,
                real: 0,
                is_repack: false,
            },
        };
        let rej = UpgradableSpecification::is_upgradable(
            &cutoff_prof,
            ProperDownloadTypes::PreferAndUpgrade,
            &cur,
            0,
            &proper_2160,
            0,
        )
        .unwrap_err();
        assert_eq!(rej.reason, DownloadRejectionReason::QualityCutoffMet);
    }
}
