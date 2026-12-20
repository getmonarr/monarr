//! Shelfmark-style P11-C edition, language, abridgement, and narration variant isolation.
//!
//! Enforces strict medium separation so an available ebook edition (EPUB/PDF) NEVER satisfies a
//! missing narrated audiobook request (or a mismatched language, abridgement, or narrator),
//! filters author-follow discovery deterministically, and preserves explicit user edition/narrator
//! overrides across metadata refreshes.

use super::{validate_format_slot_separation, ReadingFormatSlot};
use chrono::{DateTime, Utc};
use monarr_core::{
    CatalogItem, CatalogNode, DomainScoreResult, MediaKind, MonarrError, NodeStatus,
    ReleaseGateStatus, Result,
};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Component, PathBuf};

/// Strictly separated reading medium for books vs narrated audiobooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingMedium {
    Ebook,
    Audiobook,
}

impl ReadingMedium {
    pub const fn from_media_kind(kind: MediaKind) -> Option<Self> {
        match kind {
            MediaKind::Book => Some(Self::Ebook),
            MediaKind::Audiobook => Some(Self::Audiobook),
            _ => None,
        }
    }

    pub const fn accepts_format_slot(self, slot: ReadingFormatSlot) -> bool {
        match self {
            Self::Ebook => matches!(slot, ReadingFormatSlot::Epub | ReadingFormatSlot::Pdf),
            Self::Audiobook => {
                matches!(
                    slot,
                    ReadingFormatSlot::M4b | ReadingFormatSlot::MultipartMp3
                )
            }
        }
    }
}

/// Audiobook abridgement / production variant.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AbridgementKind {
    Unabridged,
    Abridged,
    Dramatized,
    #[default]
    Unknown,
}

impl AbridgementKind {
    pub fn parse_normalized(raw: &str) -> Self {
        let low = raw.trim().to_ascii_lowercase();
        if low.contains("dramatiz") || low.contains("full cast") || low.contains("full-cast") {
            Self::Dramatized
        } else if low == "unabridged" || low.contains("unabridged") {
            Self::Unabridged
        } else if low == "abridged" || low.contains("abridged") {
            Self::Abridged
        } else {
            Self::Unknown
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unabridged => "unabridged",
            Self::Abridged => "abridged",
            Self::Dramatized => "dramatized",
            Self::Unknown => "unknown",
        }
    }
}

/// Canonicalize common ISO-639-1 / ISO-639-2 / BCP-47 language tags to a lowercase primary tag.
pub fn normalize_language_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "unknown" || trimmed == "und" {
        return None;
    }
    let primary = trimmed
        .split(['-', '_'])
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let mapped = match primary {
        "en" | "eng" | "english" => "en",
        "de" | "ger" | "deu" | "german" | "deutsch" => "de",
        "fr" | "fre" | "fra" | "french" => "fr",
        "es" | "spa" | "spanish" => "es",
        "it" | "ita" | "italian" => "it",
        "pt" | "por" | "portuguese" => "pt",
        "ja" | "jpn" | "japanese" => "ja",
        "zh" | "chi" | "zho" | "chinese" => "zh",
        "ru" | "rus" | "russian" => "ru",
        "nl" | "dut" | "nld" | "dutch" => "nl",
        "pl" | "pol" | "polish" => "pl",
        "sv" | "swe" | "swedish" => "sv",
        other if other.len() <= 16 && other.bytes().all(|b| b.is_ascii_alphabetic()) => other,
        _ => return None,
    };
    Some(mapped.to_string())
}

/// Normalize a narrator name by case-folding and collapsing internal whitespace.
pub fn normalize_narrator_name(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(|tok| {
            tok.trim_matches(|c: char| matches!(c, ',' | ';' | '.'))
                .to_ascii_lowercase()
        })
        .filter(|tok| !tok.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }
    let joined = tokens.join(" ");
    if matches!(joined.as_str(), "unknown" | "not_applicable" | "n/a") {
        return None;
    }
    Some(joined)
}

fn normalize_identifier(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Structured fail-closed rejection reason explaining why a candidate cannot fulfill a request.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VariantMismatchReason {
    WorkMismatch,
    MediumMismatch,
    FormatSlotMismatch,
    LanguageMismatch,
    EditionMismatch,
    NarratorMismatch,
    AbridgementMismatch,
    IdentifierMismatch,
    PartCountMismatch,
    SampleRejected,
    AuthorMismatch,
    ReleaseDateOutOfRange,
    ExcludedWorkOrEdition,
    ExcludedNarrator,
}

/// Requested reading variant identity (e.g. from Shelfmark/P08 request or monitored catalog node).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingVariantTarget {
    pub work_id: String,
    pub edition_id: Option<String>,
    pub medium: ReadingMedium,
    pub format_slot: Option<ReadingFormatSlot>,
    pub language: String,
    pub narrator: Option<String>,
    pub abridgement: Option<AbridgementKind>,
    pub isbn13: Option<String>,
    pub asin: Option<String>,
    pub expected_parts: Option<u32>,
}

/// Existing library edition or incoming release candidate evaluated against a target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingVariantCandidate {
    pub work_id: String,
    pub edition_id: Option<String>,
    pub medium: ReadingMedium,
    pub format_slot: Option<ReadingFormatSlot>,
    pub language: Option<String>,
    pub narrator: Option<String>,
    pub abridgement: AbridgementKind,
    pub isbn13: Option<String>,
    pub asin: Option<String>,
    pub part_count: Option<u32>,
    pub is_sample: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingVariantMatchResult {
    pub matched: bool,
    pub reasons: Vec<VariantMismatchReason>,
}

/// Deterministically evaluate whether `candidate` satisfies `target` across work, medium,
/// format slot, language, edition, narrator, abridgement, ISBN/ASIN, and part count.
///
/// Fails closed on any missing required attribute (unknown language, missing narrator when a
/// specific narrator is requested, sample flag, or ebook-vs-audiobook cross-medium mismatch).
pub fn evaluate_variant_match(
    target: &ReadingVariantTarget,
    candidate: &ReadingVariantCandidate,
) -> ReadingVariantMatchResult {
    let mut reasons = Vec::new();

    if candidate.is_sample {
        reasons.push(VariantMismatchReason::SampleRejected);
    }

    if target.work_id.trim().is_empty()
        || !target
            .work_id
            .trim()
            .eq_ignore_ascii_case(candidate.work_id.trim())
    {
        reasons.push(VariantMismatchReason::WorkMismatch);
    }

    if target.medium != candidate.medium {
        reasons.push(VariantMismatchReason::MediumMismatch);
    }

    if let Some(cand_slot) = candidate.format_slot {
        if !target.medium.accepts_format_slot(cand_slot) {
            reasons.push(VariantMismatchReason::FormatSlotMismatch);
        } else if let Some(req_slot) = target.format_slot {
            if cand_slot != req_slot {
                reasons.push(VariantMismatchReason::FormatSlotMismatch);
            }
        }
    } else if target.format_slot.is_some() {
        reasons.push(VariantMismatchReason::FormatSlotMismatch);
    }

    let req_lang = normalize_language_code(&target.language);
    let cand_lang = candidate
        .language
        .as_deref()
        .and_then(normalize_language_code);
    if req_lang.is_none() || cand_lang != req_lang {
        reasons.push(VariantMismatchReason::LanguageMismatch);
    }

    if let Some(req_ed) = target
        .edition_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let matches_ed = candidate
            .edition_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|c| c.eq_ignore_ascii_case(req_ed));
        if !matches_ed {
            reasons.push(VariantMismatchReason::EditionMismatch);
        }
    }

    if let Some(req_isbn) = target.isbn13.as_deref().and_then(normalize_identifier) {
        let cand_isbn = candidate.isbn13.as_deref().and_then(normalize_identifier);
        if cand_isbn.as_deref() != Some(req_isbn.as_str()) {
            reasons.push(VariantMismatchReason::IdentifierMismatch);
        }
    }
    if let Some(req_asin) = target.asin.as_deref().and_then(normalize_identifier) {
        let cand_asin = candidate.asin.as_deref().and_then(normalize_identifier);
        if cand_asin.as_deref() != Some(req_asin.as_str()) {
            reasons.push(VariantMismatchReason::IdentifierMismatch);
        }
    }

    if target.medium == ReadingMedium::Audiobook {
        if let Some(req_narr) = target.narrator.as_deref().and_then(normalize_narrator_name) {
            let cand_narr = candidate
                .narrator
                .as_deref()
                .and_then(normalize_narrator_name);
            if cand_narr.as_deref() != Some(req_narr.as_str()) {
                reasons.push(VariantMismatchReason::NarratorMismatch);
            }
        }
        if let Some(req_abr) = target
            .abridgement
            .filter(|a| *a != AbridgementKind::Unknown)
        {
            if candidate.abridgement != req_abr {
                reasons.push(VariantMismatchReason::AbridgementMismatch);
            }
        }
        if let Some(expected_parts) = target.expected_parts.filter(|&p| p > 0) {
            if candidate.part_count != Some(expected_parts) {
                reasons.push(VariantMismatchReason::PartCountMismatch);
            }
        }
    }

    reasons.sort();
    reasons.dedup();
    ReadingVariantMatchResult {
        matched: reasons.is_empty(),
        reasons,
    }
}

/// Returns `true` ONLY when at least one verified `available` edition strictly satisfies `target`.
/// Guarantees that an available ebook (EPUB/PDF) never satisfies a missing narrated audiobook
/// request or mismatched translation/narrator/abridgement.
pub fn request_is_satisfied_by_available(
    target: &ReadingVariantTarget,
    available: &[ReadingVariantCandidate],
) -> bool {
    available
        .iter()
        .any(|cand| evaluate_variant_match(target, cand).matched)
}

/// Derive a `ReadingVariantTarget` from a persisted `CatalogItem` + `CatalogNode` (`domain_meta`).
pub fn variant_target_from_catalog_node(
    item: &CatalogItem,
    node: &CatalogNode,
) -> Result<ReadingVariantTarget> {
    let medium = ReadingMedium::from_media_kind(item.kind).ok_or_else(|| {
        MonarrError::Policy(format!(
            "catalog item '{}' kind '{}' is not a book or audiobook",
            item.id,
            item.kind.as_str()
        ))
    })?;
    let meta_str = |k: &str| -> Option<String> {
        node.domain_meta
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    let work_id = meta_str("work_id")
        .or_else(|| {
            item.metadata_json
                .get("work_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .or_else(|| item.external_id.clone())
        .unwrap_or_else(|| item.id.clone());
    let language = meta_str("language")
        .and_then(|l| normalize_language_code(&l))
        .ok_or_else(|| {
            MonarrError::Policy(format!(
                "reading node '{}' missing valid language for variant resolution",
                node.id
            ))
        })?;
    let format_slot = meta_str("format").and_then(|f| ReadingFormatSlot::parse_known(&f));
    if let Some(slot) = format_slot {
        if !medium.accepts_format_slot(slot) {
            return Err(MonarrError::Policy(format!(
                "reading node '{}' format slot '{slot:?}' conflicts with medium '{medium:?}'",
                node.id
            )));
        }
    }
    let abridgement = meta_str("abridgement").map(|a| AbridgementKind::parse_normalized(&a));
    let expected_parts = node
        .domain_meta
        .get("expected_parts")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());

    Ok(ReadingVariantTarget {
        work_id,
        edition_id: meta_str("edition_id").or_else(|| meta_str("edition")),
        medium,
        format_slot,
        language,
        narrator: meta_str("narrator").or_else(|| meta_str("narration")),
        abridgement,
        isbn13: meta_str("isbn13"),
        asin: meta_str("asin"),
        expected_parts,
    })
}

/// Deterministic author-follow discovery filter policy (P11-C).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthorFollowPolicy {
    pub author_id: String,
    pub allowed_mediums: BTreeSet<ReadingMedium>,
    pub allowed_languages: BTreeSet<String>,
    pub not_before: Option<DateTime<Utc>>,
    pub allow_future_prerelease: bool,
    pub require_unabridged: bool,
    pub preferred_narrators: BTreeSet<String>,
    pub excluded_narrators: BTreeSet<String>,
    pub excluded_work_ids: BTreeSet<String>,
    pub excluded_edition_ids: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorWorkRelease {
    pub release_id: String,
    pub author_id: String,
    pub work_id: String,
    pub edition_id: Option<String>,
    pub medium: ReadingMedium,
    pub format_slot: Option<ReadingFormatSlot>,
    pub language: Option<String>,
    pub narrator: Option<String>,
    pub abridgement: AbridgementKind,
    pub release_date: Option<DateTime<Utc>>,
    pub is_sample: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorFollowFilterDecision {
    pub accepted: Vec<AuthorWorkRelease>,
    pub rejected: Vec<(String, Vec<VariantMismatchReason>)>,
}

/// Filter author-follow releases deterministically by author ID, release date, medium, language,
/// abridgement, narrator preferences/exclusions, and work/edition exclusions.
/// Preferred narrators are ranked ahead of other accepted releases without dropping non-preferred
/// narrators unless excluded.
pub fn filter_author_follow_releases(
    policy: &AuthorFollowPolicy,
    releases: &[AuthorWorkRelease],
    now: DateTime<Utc>,
) -> AuthorFollowFilterDecision {
    let norm_allowed_langs: BTreeSet<String> = policy
        .allowed_languages
        .iter()
        .filter_map(|l| normalize_language_code(l))
        .collect();
    let norm_excluded_narrs: BTreeSet<String> = policy
        .excluded_narrators
        .iter()
        .filter_map(|n| normalize_narrator_name(n))
        .collect();
    let norm_preferred_narrs: BTreeSet<String> = policy
        .preferred_narrators
        .iter()
        .filter_map(|n| normalize_narrator_name(n))
        .collect();

    let mut accepted = Vec::new();
    let mut rejected = Vec::new();

    for rel in releases {
        let mut reasons = Vec::new();
        if rel.is_sample {
            reasons.push(VariantMismatchReason::SampleRejected);
        }
        if policy.author_id.trim().is_empty()
            || !policy
                .author_id
                .trim()
                .eq_ignore_ascii_case(rel.author_id.trim())
        {
            reasons.push(VariantMismatchReason::AuthorMismatch);
        }
        if !policy.allowed_mediums.is_empty() && !policy.allowed_mediums.contains(&rel.medium) {
            reasons.push(VariantMismatchReason::MediumMismatch);
        }
        if rel
            .format_slot
            .is_some_and(|slot| !rel.medium.accepts_format_slot(slot))
        {
            reasons.push(VariantMismatchReason::FormatSlotMismatch);
        }
        let rel_lang = rel.language.as_deref().and_then(normalize_language_code);
        if !norm_allowed_langs.is_empty()
            && rel_lang
                .as_deref()
                .is_none_or(|l| !norm_allowed_langs.contains(l))
        {
            reasons.push(VariantMismatchReason::LanguageMismatch);
        }
        if policy
            .excluded_work_ids
            .iter()
            .any(|w| w.eq_ignore_ascii_case(rel.work_id.trim()))
            || rel.edition_id.as_deref().is_some_and(|ed| {
                policy
                    .excluded_edition_ids
                    .iter()
                    .any(|ex| ex.eq_ignore_ascii_case(ed.trim()))
            })
        {
            reasons.push(VariantMismatchReason::ExcludedWorkOrEdition);
        }
        if let Some(release_at) = rel.release_date {
            if policy.not_before.is_some_and(|min_at| release_at < min_at) {
                reasons.push(VariantMismatchReason::ReleaseDateOutOfRange);
            }
            if !policy.allow_future_prerelease && release_at > now {
                reasons.push(VariantMismatchReason::ReleaseDateOutOfRange);
            }
        } else if policy.not_before.is_some() {
            reasons.push(VariantMismatchReason::ReleaseDateOutOfRange);
        }

        if rel.medium == ReadingMedium::Audiobook {
            if policy.require_unabridged && rel.abridgement != AbridgementKind::Unabridged {
                reasons.push(VariantMismatchReason::AbridgementMismatch);
            }
            if rel
                .narrator
                .as_deref()
                .and_then(normalize_narrator_name)
                .is_some_and(|narr| norm_excluded_narrs.contains(&narr))
            {
                reasons.push(VariantMismatchReason::ExcludedNarrator);
            }
        }

        if reasons.is_empty() {
            accepted.push(rel.clone());
        } else {
            reasons.sort();
            reasons.dedup();
            rejected.push((rel.release_id.clone(), reasons));
        }
    }

    accepted.sort_by(|a, b| {
        let a_pref = a
            .narrator
            .as_deref()
            .and_then(normalize_narrator_name)
            .is_some_and(|n| norm_preferred_narrs.contains(&n));
        let b_pref = b
            .narrator
            .as_deref()
            .and_then(normalize_narrator_name)
            .is_some_and(|n| norm_preferred_narrs.contains(&n));
        b_pref
            .cmp(&a_pref)
            .then_with(|| a.release_id.cmp(&b.release_id))
    });

    AuthorFollowFilterDecision { accepted, rejected }
}

/// Explicit operator/user variant pins that must survive upstream metadata refreshes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingUserOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_edition_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_narrator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_abridgement: Option<AbridgementKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_format_slot: Option<ReadingFormatSlot>,
}

/// Metadata payload carried on an edition before/after an upstream provider refresh.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshedEditionMetadata {
    pub edition_id: Option<String>,
    pub title: Option<String>,
    pub language: Option<String>,
    pub narrator: Option<String>,
    pub abridgement: Option<AbridgementKind>,
    pub format_slot: Option<ReadingFormatSlot>,
    pub isbn13: Option<String>,
    pub asin: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataOverrideConflict {
    pub field: String,
    pub pinned_value: String,
    pub incoming_value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedEditionMetadata {
    pub effective: RefreshedEditionMetadata,
    pub preserved_overrides: Vec<String>,
    pub conflicts: Vec<MetadataOverrideConflict>,
}

/// Merge incoming upstream metadata into `current` while strictly preserving every explicit
/// user edition/language/narrator/abridgement/format override and reporting any disagreements.
pub fn merge_metadata_refresh_preserving_overrides(
    overrides: &ReadingUserOverrides,
    current: &RefreshedEditionMetadata,
    incoming: &RefreshedEditionMetadata,
) -> MergedEditionMetadata {
    let mut effective = current.clone();
    let mut preserved_overrides = Vec::new();
    let mut conflicts = Vec::new();

    // Non-pinned descriptive identifiers update cleanly when incoming provides them.
    if let Some(title) = incoming
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        effective.title = Some(title.to_string());
    }
    if let Some(isbn) = incoming
        .isbn13
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        effective.isbn13 = Some(isbn.to_string());
    }
    if let Some(asin) = incoming
        .asin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        effective.asin = Some(asin.to_string());
    }

    // Edition ID
    if let Some(pin) = overrides
        .pinned_edition_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        effective.edition_id = Some(pin.to_string());
        preserved_overrides.push("edition_id".to_string());
        if let Some(inc) = incoming
            .edition_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(pin))
        {
            conflicts.push(MetadataOverrideConflict {
                field: "edition_id".to_string(),
                pinned_value: pin.to_string(),
                incoming_value: inc.to_string(),
            });
        }
    } else if incoming.edition_id.is_some() {
        effective.edition_id = incoming.edition_id.clone();
    }

    // Language
    if let Some(pin) = overrides
        .pinned_language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        effective.language = Some(pin.to_string());
        preserved_overrides.push("language".to_string());
        if let Some(inc) =
            incoming.language.as_deref().map(str::trim).filter(|s| {
                !s.is_empty() && normalize_language_code(s) != normalize_language_code(pin)
            })
        {
            conflicts.push(MetadataOverrideConflict {
                field: "language".to_string(),
                pinned_value: pin.to_string(),
                incoming_value: inc.to_string(),
            });
        }
    } else if incoming.language.is_some() {
        effective.language = incoming.language.clone();
    }

    // Narrator
    if let Some(pin) = overrides
        .pinned_narrator
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        effective.narrator = Some(pin.to_string());
        preserved_overrides.push("narrator".to_string());
        if let Some(inc) =
            incoming.narrator.as_deref().map(str::trim).filter(|s| {
                !s.is_empty() && normalize_narrator_name(s) != normalize_narrator_name(pin)
            })
        {
            conflicts.push(MetadataOverrideConflict {
                field: "narrator".to_string(),
                pinned_value: pin.to_string(),
                incoming_value: inc.to_string(),
            });
        }
    } else if incoming.narrator.is_some() {
        effective.narrator = incoming.narrator.clone();
    }

    // Abridgement
    if let Some(pin) = overrides
        .pinned_abridgement
        .filter(|a| *a != AbridgementKind::Unknown)
    {
        effective.abridgement = Some(pin);
        preserved_overrides.push("abridgement".to_string());
        if let Some(inc) = incoming
            .abridgement
            .filter(|a| *a != AbridgementKind::Unknown && *a != pin)
        {
            conflicts.push(MetadataOverrideConflict {
                field: "abridgement".to_string(),
                pinned_value: pin.as_str().to_string(),
                incoming_value: inc.as_str().to_string(),
            });
        }
    } else if incoming.abridgement.is_some() {
        effective.abridgement = incoming.abridgement;
    }

    // Format slot
    if let Some(pin) = overrides.pinned_format_slot {
        effective.format_slot = Some(pin);
        preserved_overrides.push("format".to_string());
        if let Some(inc) = incoming.format_slot.filter(|s| *s != pin) {
            conflicts.push(MetadataOverrideConflict {
                field: "format".to_string(),
                pinned_value: format!("{pin:?}"),
                incoming_value: format!("{inc:?}"),
            });
        }
    } else if incoming.format_slot.is_some() {
        effective.format_slot = incoming.format_slot;
    }

    MergedEditionMetadata {
        effective,
        preserved_overrides,
        conflicts,
    }
}

/// Apply an upstream metadata refresh directly to a `CatalogNode::domain_meta` JSON object while
/// honoring `domain_meta["user_overrides"]` and recording any disagreements under
/// `domain_meta["refresh_override_conflicts"]`.
pub fn apply_metadata_refresh_to_node_meta(
    node_meta: &mut Value,
    incoming: &RefreshedEditionMetadata,
) -> Result<Vec<MetadataOverrideConflict>> {
    let obj = node_meta.as_object_mut().ok_or_else(|| {
        MonarrError::Parse("reading node domain_meta must be a JSON object".into())
    })?;

    let overrides: ReadingUserOverrides = obj
        .get("user_overrides")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| MonarrError::Parse(format!("invalid reading node user_overrides: {e}")))?
        .unwrap_or_default();

    let str_field = |map: &serde_json::Map<String, Value>, k: &str| {
        map.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    let current = RefreshedEditionMetadata {
        edition_id: str_field(obj, "edition_id"),
        title: str_field(obj, "title"),
        language: str_field(obj, "language"),
        narrator: str_field(obj, "narrator"),
        abridgement: str_field(obj, "abridgement").map(|s| AbridgementKind::parse_normalized(&s)),
        format_slot: str_field(obj, "format").and_then(|s| ReadingFormatSlot::parse_known(&s)),
        isbn13: str_field(obj, "isbn13"),
        asin: str_field(obj, "asin"),
    };

    let merged = merge_metadata_refresh_preserving_overrides(&overrides, &current, incoming);
    if let Some(ed) = merged.effective.edition_id {
        obj.insert("edition_id".to_string(), json!(ed));
    }
    if let Some(title) = merged.effective.title {
        obj.insert("title".to_string(), json!(title));
    }
    if let Some(lang) = merged.effective.language {
        obj.insert("language".to_string(), json!(lang));
    }
    if let Some(narr) = merged.effective.narrator {
        obj.insert("narrator".to_string(), json!(narr));
    }
    if let Some(abr) = merged.effective.abridgement {
        obj.insert("abridgement".to_string(), json!(abr.as_str()));
    }
    if let Some(slot) = merged.effective.format_slot {
        obj.insert(
            "format".to_string(),
            serde_json::to_value(slot).unwrap_or(Value::Null),
        );
    }
    if let Some(isbn) = merged.effective.isbn13 {
        obj.insert("isbn13".to_string(), json!(isbn));
    }
    if let Some(asin) = merged.effective.asin {
        obj.insert("asin".to_string(), json!(asin));
    }
    if merged.conflicts.is_empty() {
        obj.remove("refresh_override_conflicts");
    } else {
        obj.insert(
            "refresh_override_conflicts".to_string(),
            serde_json::to_value(&merged.conflicts).unwrap_or_else(|_| json!([])),
        );
    }
    Ok(merged.conflicts)
}

/// Caller surface invoking shared reading decision logic.
/// The same item, target, candidate, and policy MUST yield identical decisions
/// across UI, API, and scheduler surfaces for the same intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadingDecisionSurface {
    Ui,
    Api,
    Scheduler,
}

/// Immutable shared decision context passed into [`evaluate_reading_with_context`]
/// and [`release_gate_reading_with_context`] without DB or network side effects.
#[derive(Debug, Clone, Copy)]
pub struct ReadingDecisionContext<'a> {
    pub item: &'a CatalogItem,
    pub target_node: &'a CatalogNode,
    pub candidate: &'a ReadingVariantCandidate,
    pub available_candidates: &'a [ReadingVariantCandidate],
    pub profile: &'a str,
    pub now: DateTime<Utc>,
    pub surface: ReadingDecisionSurface,
}

/// Evaluate the release gate for a book or audiobook target against an immutable
/// [`ReadingDecisionContext`].
pub fn release_gate_reading_with_context(ctx: &ReadingDecisionContext<'_>) -> ReleaseGateStatus {
    let _surface = ctx.surface;
    if ReadingMedium::from_media_kind(ctx.item.kind).is_none() || !ctx.item.monitored {
        return ReleaseGateStatus::Blocked {
            reason: "reading item is unmonitored or not a book/audiobook".to_string(),
        };
    }
    if ctx.target_node.catalog_item_id != ctx.item.id || !ctx.target_node.monitored {
        return ReleaseGateStatus::Blocked {
            reason: "reading target node is invalid or unmonitored".to_string(),
        };
    }
    if let Some(release_at) = ctx.target_node.air_or_release_at.filter(|&dt| dt > ctx.now) {
        return ReleaseGateStatus::Unreleased {
            release_date: Some(release_at),
            reason: "reading edition has not been released yet".to_string(),
        };
    }
    if let Err(err) = variant_target_from_catalog_node(ctx.item, ctx.target_node) {
        return ReleaseGateStatus::Blocked {
            reason: err.to_string(),
        };
    }
    ReleaseGateStatus::Available
}

/// Evaluate a reading release candidate against an immutable [`ReadingDecisionContext`],
/// enforcing strict medium separation (ebook never satisfies audiobook), language, format slot,
/// narrator, abridgement, ordered part count, and UI/API/scheduler surface parity.
pub fn evaluate_reading_with_context(ctx: &ReadingDecisionContext<'_>) -> DomainScoreResult {
    let _surface = ctx.surface;
    let quality_label = ctx
        .candidate
        .format_slot
        .map(|slot| format!("{slot:?}").to_ascii_lowercase())
        .unwrap_or_else(|| "unknown".to_string());
    let reject = |reasons: Vec<String>| DomainScoreResult {
        accepted: false,
        total_score: 0,
        cutoff_met: false,
        quality_label: quality_label.clone(),
        reasons,
    };

    match release_gate_reading_with_context(ctx) {
        ReleaseGateStatus::Available => {}
        ReleaseGateStatus::Unreleased { reason, .. } | ReleaseGateStatus::Blocked { reason } => {
            return reject(vec![reason]);
        }
    }

    let target = match variant_target_from_catalog_node(ctx.item, ctx.target_node) {
        Ok(t) => t,
        Err(err) => return reject(vec![err.to_string()]),
    };

    if request_is_satisfied_by_available(&target, ctx.available_candidates) {
        return reject(vec![
            "reading target variant is already satisfied by verified coverage".to_string(),
        ]);
    }

    let match_res = evaluate_variant_match(&target, ctx.candidate);
    if !match_res.matched {
        let reasons = match_res
            .reasons
            .into_iter()
            .map(|r| format!("variant mismatch: {r:?}"))
            .collect();
        return reject(reasons);
    }

    let score = match ctx.candidate.format_slot {
        Some(ReadingFormatSlot::Epub | ReadingFormatSlot::M4b) => 1000,
        Some(ReadingFormatSlot::Pdf | ReadingFormatSlot::MultipartMp3) => 850,
        _ => 700,
    };
    let profile_low = ctx.profile.trim().to_ascii_lowercase();
    if profile_low.contains("epub") && ctx.candidate.format_slot != Some(ReadingFormatSlot::Epub) {
        return reject(vec![
            "reading candidate format does not satisfy epub profile".to_string(),
        ]);
    }
    if profile_low.contains("m4b") && ctx.candidate.format_slot != Some(ReadingFormatSlot::M4b) {
        return reject(vec![
            "reading candidate format does not satisfy m4b profile".to_string(),
        ]);
    }

    DomainScoreResult {
        accepted: true,
        total_score: score,
        cutoff_met: score >= 1000,
        quality_label,
        reasons: Vec::new(),
    }
}

/// Detached upstream reading migration record (e.g. Readarr export) carrying explicit
/// detached source IDs and monitoring state so repeated imports stay idempotent and
/// homonym authors/books are NEVER merged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachedReadingSourceRecord {
    pub source_system: String,
    pub source_author_id: String,
    pub source_book_id: String,
    pub source_edition_id: String,
    pub author_name: String,
    pub title: String,
    pub year: Option<u16>,
    pub medium: ReadingMedium,
    pub format_slot: ReadingFormatSlot,
    pub language: String,
    pub narrator: Option<String>,
    pub abridgement: Option<AbridgementKind>,
    pub expected_parts: Option<u32>,
    pub monitored: bool,
    pub root_path: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachedReadingImportSummary {
    pub inserted_items: usize,
    pub updated_items: usize,
    pub upserted_editions: usize,
    pub item_ids: Vec<String>,
}

fn validate_detached_token(raw: &str, label: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | ':'))
    {
        return Err(MonarrError::Policy(format!(
            "invalid detached reading {label}"
        )));
    }
    Ok(trimmed.to_string())
}

/// Import or re-import detached Readarr/reading source records into native `catalog_items` and
/// `catalog_nodes` keyed strictly by `(source_system, medium, source_author_id, source_book_id)`.
///
/// Running the same batch twice is idempotent and preserves detached source IDs and monitoring
/// flags without ever merging homonym authors or homonym book titles.
pub async fn reconcile_detached_reading_import(
    db: &Database,
    records: &[DetachedReadingSourceRecord],
) -> Result<DetachedReadingImportSummary> {
    let mut summary = DetachedReadingImportSummary::default();
    let now = Utc::now();

    for rec in records {
        let source_system =
            validate_detached_token(&rec.source_system, "source_system")?.to_ascii_lowercase();
        let source_author_id = validate_detached_token(&rec.source_author_id, "source_author_id")?;
        let source_book_id = validate_detached_token(&rec.source_book_id, "source_book_id")?;
        let source_edition_id =
            validate_detached_token(&rec.source_edition_id, "source_edition_id")?;
        let author_name = rec.author_name.trim();
        let title = rec.title.trim();
        if author_name.is_empty() || title.is_empty() {
            return Err(MonarrError::Policy(
                "detached reading record requires non-empty author_name and title".into(),
            ));
        }
        if !rec.root_path.is_absolute()
            || rec
                .root_path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        {
            return Err(MonarrError::Policy(
                "detached reading record requires canonical absolute root_path".into(),
            ));
        }

        let kind = match rec.medium {
            ReadingMedium::Ebook => MediaKind::Book,
            ReadingMedium::Audiobook => MediaKind::Audiobook,
        };
        let slot_label = match rec.format_slot {
            ReadingFormatSlot::Epub => "epub",
            ReadingFormatSlot::Pdf => "pdf",
            ReadingFormatSlot::M4b => "m4b",
            ReadingFormatSlot::MultipartMp3 => "multipart_mp3",
            ReadingFormatSlot::Cbz => "cbz",
            ReadingFormatSlot::Cbr => "cbr",
        };
        validate_format_slot_separation(kind, Some(slot_label), None)?;

        let language = normalize_language_code(&rec.language).ok_or_else(|| {
            MonarrError::Policy(format!(
                "detached reading record '{source_book_id}' missing valid language"
            ))
        })?;

        // Key strictly by detached source tuple so homonyms (same author name or book title,
        // distinct detached source IDs) are NEVER merged across migrations.
        let item_id = format!(
            "{source_system}:{}:{source_author_id}:{source_book_id}",
            kind.as_str()
        );
        let edition_node_id =
            format!("{source_system}:ed:{source_author_id}:{source_book_id}:{source_edition_id}");

        let rec_monitored = rec.monitored;
        let rec_year = rec.year;
        let rec_root_path = rec.root_path.to_string_lossy().into_owned();
        let rec_narrator = rec
            .narrator
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let rec_abridgement = rec.abridgement;
        let rec_format_slot = rec.format_slot;
        let rec_expected_parts = rec.expected_parts;
        let author_name_owned = author_name.to_string();
        let title_owned = title.to_string();
        let item_id_c = item_id.clone();
        let edition_node_id_c = edition_node_id.clone();
        let now_s = now.to_rfc3339();
        let slot_label_owned = slot_label.to_string();

        let was_existing = db
            .with_conn(move |conn| {
                use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let existing_item: Option<(String, String)> = tx
                    .query_row(
                        "SELECT status, created_at FROM catalog_items WHERE id = ?1",
                        params![item_id_c],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let (item_status, item_created_at) = existing_item.clone().unwrap_or_else(|| {
                    (
                        if rec_monitored {
                            "wanted".to_string()
                        } else {
                            "unmonitored".to_string()
                        },
                        now_s.clone(),
                    )
                });
                let item_meta_s = json!({
                    "source_system": source_system,
                    "source_author_id": source_author_id,
                    "source_book_id": source_book_id,
                    "source_edition_id": source_edition_id,
                    "author_name": author_name_owned,
                    "work_id": format!("{source_system}:work:{source_author_id}:{source_book_id}"),
                    "detached_migration": true,
                })
                .to_string();
                let item_written = tx
                    .execute(
                        "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                         ON CONFLICT(id) DO UPDATE SET
                           title = excluded.title,
                           year = excluded.year,
                           external_id = excluded.external_id,
                           monitored = excluded.monitored,
                           root_path = excluded.root_path,
                           status = catalog_items.status,
                           metadata_json = excluded.metadata_json,
                           updated_at = excluded.updated_at
                         WHERE NOT monarr_restricted_kind(catalog_items.kind)",
                        params![
                            item_id_c,
                            kind.as_str(),
                            title_owned,
                            rec_year.map(i64::from),
                            format!("{source_system}:book:{source_book_id}"),
                            if rec_monitored { 1i64 } else { 0i64 },
                            "default",
                            rec_root_path,
                            item_status,
                            item_meta_s,
                            item_created_at,
                            now_s,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if item_written != 1 {
                    return Err(MonarrError::Policy("catalog scope unavailable".into()));
                }

                let existing_ed: Option<(String, i64, String, String)> = tx
                    .query_row(
                        "SELECT status, cutoff_met, domain_meta_json, created_at FROM catalog_nodes WHERE id = ?1",
                        params![edition_node_id_c],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let incoming_refresh = RefreshedEditionMetadata {
                    edition_id: Some(edition_node_id_c.clone()),
                    title: Some(title_owned.clone()),
                    language: Some(language.clone()),
                    narrator: rec_narrator.clone(),
                    abridgement: rec_abridgement,
                    format_slot: Some(rec_format_slot),
                    isbn13: None,
                    asin: None,
                };
                let (ed_status, ed_cutoff_met, edition_meta, ed_created_at) =
                    if let Some((st, cm, dm_s, ca)) = existing_ed {
                        let mut dm: Value =
                            serde_json::from_str(&dm_s).unwrap_or_else(|_| json!({}));
                        let _ = apply_metadata_refresh_to_node_meta(&mut dm, &incoming_refresh)?;
                        dm["source_system"] = json!(source_system);
                        dm["source_author_id"] = json!(source_author_id);
                        dm["source_book_id"] = json!(source_book_id);
                        dm["source_edition_id"] = json!(source_edition_id);
                        if let Some(parts) = rec_expected_parts.filter(|&p| p > 0) {
                            dm["expected_parts"] = json!(parts);
                        }
                        let preserved_status = if st == NodeStatus::Available.as_str() {
                            st
                        } else if rec_monitored {
                            NodeStatus::Wanted.as_str().to_string()
                        } else {
                            NodeStatus::Unmonitored.as_str().to_string()
                        };
                        (preserved_status, cm, dm, ca)
                    } else {
                        let mut dm = json!({
                            "edition_id": edition_node_id_c,
                            "source_system": source_system,
                            "source_author_id": source_author_id,
                            "source_book_id": source_book_id,
                            "source_edition_id": source_edition_id,
                            "language": language,
                            "format": slot_label_owned,
                        });
                        if let Some(ref narrator) = rec_narrator {
                            dm["narrator"] = json!(narrator);
                        }
                        if let Some(abr) = rec_abridgement {
                            dm["abridgement"] = json!(abr.as_str());
                        }
                        if let Some(parts) = rec_expected_parts.filter(|&p| p > 0) {
                            dm["expected_parts"] = json!(parts);
                        }
                        let st = if rec_monitored {
                            NodeStatus::Wanted.as_str().to_string()
                        } else {
                            NodeStatus::Unmonitored.as_str().to_string()
                        };
                        (st, 0i64, dm, now_s.clone())
                    };
                let _ = edition_meta.as_object();
                let ed_written = tx
                    .execute(
                        "INSERT INTO catalog_nodes (id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index, title, monitored, air_or_release_at, status, cutoff_met, domain_meta_json, created_at, updated_at)
                         SELECT ?1, ?2, NULL, 'edition', 1, 1, ?3, ?4, NULL, ?5, ?6, ?7, ?8, ?9
                         WHERE NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = ?2 AND monarr_restricted_kind(kind))
                         ON CONFLICT(id) DO UPDATE SET
                           title = excluded.title,
                           monitored = excluded.monitored,
                           status = excluded.status,
                           cutoff_met = excluded.cutoff_met,
                           domain_meta_json = excluded.domain_meta_json,
                           updated_at = excluded.updated_at
                         WHERE catalog_nodes.catalog_item_id = excluded.catalog_item_id
                           AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = catalog_nodes.catalog_item_id AND monarr_restricted_kind(kind))",
                        params![
                            edition_node_id_c,
                            item_id_c,
                            title_owned,
                            if rec_monitored { 1i64 } else { 0i64 },
                            ed_status,
                            ed_cutoff_met,
                            edition_meta.to_string(),
                            ed_created_at,
                            now_s,
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if ed_written != 1 {
                    return Err(MonarrError::Policy("catalog scope unavailable".into()));
                }

                if kind == MediaKind::Audiobook {
                    let part_count = rec_expected_parts.unwrap_or(1).clamp(1, 256);
                    for part_idx in 1..=part_count {
                        let part_id = format!("{edition_node_id_c}:part-{part_idx:03}");
                        let existing_part: Option<(String, i64, String, String)> = tx
                            .query_row(
                                "SELECT status, cutoff_met, domain_meta_json, created_at FROM catalog_nodes WHERE id = ?1",
                                params![part_id],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                            )
                            .optional()
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let (part_status, part_cutoff, part_meta, part_created) =
                            if let Some((st, cm, dm_s, ca)) = existing_part {
                                let mut dm: Value =
                                    serde_json::from_str(&dm_s).unwrap_or_else(|_| json!({}));
                                let _ = apply_metadata_refresh_to_node_meta(
                                    &mut dm,
                                    &incoming_refresh,
                                )?;
                                dm["source_edition_id"] = json!(source_edition_id);
                                dm["expected_parts"] = json!(part_count);
                                let preserved_status = if st == NodeStatus::Available.as_str() {
                                    st
                                } else if rec_monitored {
                                    NodeStatus::Wanted.as_str().to_string()
                                } else {
                                    NodeStatus::Unmonitored.as_str().to_string()
                                };
                                (preserved_status, cm, dm, ca)
                            } else {
                                let mut dm = json!({
                                    "edition_id": edition_node_id_c,
                                    "source_edition_id": source_edition_id,
                                    "language": language,
                                    "format": slot_label_owned,
                                    "expected_parts": part_count,
                                });
                                if let Some(ref narrator) = rec_narrator {
                                    dm["narrator"] = json!(narrator);
                                }
                                if let Some(abr) = rec_abridgement {
                                    dm["abridgement"] = json!(abr.as_str());
                                }
                                let st = if rec_monitored {
                                    NodeStatus::Wanted.as_str().to_string()
                                } else {
                                    NodeStatus::Unmonitored.as_str().to_string()
                                };
                                (st, 0i64, dm, now_s.clone())
                            };
                        let _ = part_meta.as_object();
                        tx.execute(
                            "INSERT INTO catalog_nodes (id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index, title, monitored, air_or_release_at, status, cutoff_met, domain_meta_json, created_at, updated_at)
                             SELECT ?1, ?2, ?3, 'chapter', ?4, 1, ?5, ?6, NULL, ?7, ?8, ?9, ?10, ?11
                             WHERE NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = ?2 AND monarr_restricted_kind(kind))
                             ON CONFLICT(id) DO UPDATE SET
                               title = excluded.title,
                               monitored = excluded.monitored,
                               status = excluded.status,
                               cutoff_met = excluded.cutoff_met,
                               domain_meta_json = excluded.domain_meta_json,
                               updated_at = excluded.updated_at
                             WHERE catalog_nodes.catalog_item_id = excluded.catalog_item_id
                               AND NOT EXISTS (SELECT 1 FROM catalog_items WHERE id = catalog_nodes.catalog_item_id AND monarr_restricted_kind(kind))",
                            params![
                                part_id,
                                item_id_c,
                                edition_node_id_c,
                                i64::from(part_idx),
                                format!("Part {part_idx}"),
                                if rec_monitored { 1i64 } else { 0i64 },
                                part_status,
                                part_cutoff,
                                part_meta.to_string(),
                                part_created,
                                now_s,
                            ],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                    // Prune orphaned trailing part nodes when expected_parts shrinks (only if unattached).
                    tx.execute(
                        "DELETE FROM catalog_nodes
                         WHERE catalog_item_id = ?1
                           AND parent_node_id = ?2
                           AND node_kind = 'chapter'
                           AND index_number > ?3
                           AND status != 'available'
                           AND NOT EXISTS (
                               SELECT 1 FROM media_file_details mfd, json_each(mfd.node_ids_json) je
                               WHERE je.value = catalog_nodes.id
                           )",
                        params![item_id_c, edition_node_id_c, i64::from(part_count)],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(existing_item.is_some())
            })
            .await?;
        if was_existing {
            summary.updated_items += 1;
        } else {
            summary.inserted_items += 1;
        }
        summary.upserted_editions += 1;

        summary.item_ids.push(item_id);
    }

    Ok(summary)
}
