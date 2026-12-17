//! Strongly typed sports calendar domain logic.
//!
//! Provides provider-qualified canonical event IDs, aliases, monotonic versioned
//! event revisions tied to [`CatalogNodeKind::Event`] nodes, timezone/UTC offset
//! transition tracking, hold semantics (conflicting equal-revision and alias
//! collisions), and a non-mutating planning API for P15 persistence integration.

use crate::arr::{CatalogNode, CatalogNodeKind};
use crate::error::{MonarrError, Result};
use chrono::{DateTime, Duration, FixedOffset, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

fn normalize_provider(raw: &str) -> Result<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err(MonarrError::Parse(
            "sports provider identifier must not be empty".to_string(),
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err(MonarrError::Parse(format!(
            "sports provider '{trimmed}' contains invalid characters (expected [a-z0-9_-])"
        )));
    }
    Ok(trimmed)
}

fn normalize_non_empty(field: &str, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Parse(format!(
            "sports {field} must not be empty"
        )));
    }
    Ok(trimmed.to_string())
}

/// Provider-qualified canonical identifier (`<provider>:<external_id>`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProviderId {
    provider: String,
    external_id: String,
}

impl ProviderId {
    /// Construct a validated provider-qualified canonical ID.
    pub fn new(provider: impl AsRef<str>, external_id: impl AsRef<str>) -> Result<Self> {
        let provider = normalize_provider(provider.as_ref())?;
        let external_id = normalize_non_empty("external_id", external_id.as_ref())?;
        Ok(Self {
            provider,
            external_id,
        })
    }

    /// Parse a `<provider>:<external_id>` string.
    pub fn parse(raw: &str) -> Result<Self> {
        let (provider, external_id) = raw.trim().split_once(':').ok_or_else(|| {
            MonarrError::Parse(format!(
                "invalid provider-qualified ID '{raw}': expected '<provider>:<external_id>'"
            ))
        })?;
        Self::new(provider, external_id)
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn external_id(&self) -> &str {
        &self.external_id
    }

    pub fn canonical_key(&self) -> String {
        format!("{}:{}", self.provider, self.external_id)
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.provider, self.external_id)
    }
}

impl FromStr for ProviderId {
    type Err = MonarrError;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// Secondary identifier or feed slug associated with a sports event.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SportsEventAlias {
    Provider(ProviderId),
    FeedSlug { provider: String, slug: String },
}

impl SportsEventAlias {
    /// Construct a normalized feed-slug alias.
    pub fn feed_slug(provider: impl AsRef<str>, slug: impl AsRef<str>) -> Result<Self> {
        let provider = normalize_provider(provider.as_ref())?;
        let slug = normalize_non_empty("alias slug", slug.as_ref())?.to_ascii_lowercase();
        Ok(Self::FeedSlug { provider, slug })
    }

    /// Validate an alias (including deserialized values).
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Provider(id) => {
                let _ = ProviderId::new(id.provider(), id.external_id())?;
                Ok(())
            }
            Self::FeedSlug { provider, slug } => {
                let _ = normalize_provider(provider)?;
                let _ = normalize_non_empty("alias slug", slug)?;
                Ok(())
            }
        }
    }

    pub fn canonical_key(&self) -> String {
        match self {
            Self::Provider(id) => format!("provider:{}", id.canonical_key()),
            Self::FeedSlug { provider, slug } => format!("slug:{provider}:{slug}"),
        }
    }
}

/// Recorded UTC offset / timezone shift between two revisions of an event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OffsetTransition {
    pub from_offset_seconds: i32,
    pub to_offset_seconds: i32,
    pub from_timezone: Option<String>,
    pub to_timezone: Option<String>,
    pub utc_delta_seconds: i64,
}

/// Scheduled start instant paired with the venue/broadcast UTC offset and optional IANA timezone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventScheduleWindow {
    pub start_utc: DateTime<Utc>,
    pub utc_offset_seconds: i32,
    pub timezone: Option<String>,
    pub duration_minutes: Option<u32>,
}

impl EventScheduleWindow {
    /// Construct and validate a schedule window.
    pub fn new(
        start_utc: DateTime<Utc>,
        utc_offset_seconds: i32,
        timezone: Option<String>,
        duration_minutes: Option<u32>,
    ) -> Result<Self> {
        if FixedOffset::east_opt(utc_offset_seconds).is_none() {
            return Err(MonarrError::Parse(format!(
                "invalid UTC offset seconds: {utc_offset_seconds}"
            )));
        }
        let timezone = match timezone {
            Some(tz) => Some(normalize_non_empty("timezone", &tz)?),
            None => None,
        };
        Ok(Self {
            start_utc,
            utc_offset_seconds,
            timezone,
            duration_minutes,
        })
    }

    pub fn fixed_offset(&self) -> Option<FixedOffset> {
        FixedOffset::east_opt(self.utc_offset_seconds)
    }

    pub fn local_start(&self) -> Option<DateTime<FixedOffset>> {
        self.fixed_offset()
            .map(|offset| self.start_utc.with_timezone(&offset))
    }

    pub fn end_utc(&self) -> Option<DateTime<Utc>> {
        self.duration_minutes
            .map(|mins| self.start_utc + Duration::minutes(i64::from(mins)))
    }

    /// Detect whether this schedule window represents a UTC offset or timezone transition
    /// relative to `previous`.
    pub fn offset_transition_from(&self, previous: &Self) -> Option<OffsetTransition> {
        if self.utc_offset_seconds != previous.utc_offset_seconds
            || self.timezone != previous.timezone
        {
            Some(OffsetTransition {
                from_offset_seconds: previous.utc_offset_seconds,
                to_offset_seconds: self.utc_offset_seconds,
                from_timezone: previous.timezone.clone(),
                to_timezone: self.timezone.clone(),
                utc_delta_seconds: (self.start_utc - previous.start_utc).num_seconds(),
            })
        } else {
            None
        }
    }
}

/// Lifecycle state of a scheduled sports event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SportsEventStatus {
    Scheduled,
    Live,
    Postponed,
    Cancelled,
    Completed,
}

impl SportsEventStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Live => "live",
            Self::Postponed => "postponed",
            Self::Cancelled => "cancelled",
            Self::Completed => "completed",
        }
    }

    pub fn parse_strict(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "scheduled" => Some(Self::Scheduled),
            "live" => Some(Self::Live),
            "postponed" => Some(Self::Postponed),
            "cancelled" | "canceled" => Some(Self::Cancelled),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }

    /// Only active (`Scheduled` or `Live`) events may expose a recording timer intent.
    pub fn is_timer_eligible(&self) -> bool {
        matches!(self, Self::Scheduled | Self::Live)
    }
}

/// Immutable reference to an existing or captured recording associated with an event.
///
/// Prior recording references are never removed across postponements, cancellations,
/// or holds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RecordingRef {
    pub recording_id: String,
    pub media_file_id: Option<String>,
    pub transfer_info_hash: Option<String>,
    pub recorded_at: DateTime<Utc>,
    pub revision: u64,
}

impl RecordingRef {
    pub fn new(
        recording_id: impl AsRef<str>,
        media_file_id: Option<String>,
        transfer_info_hash: Option<String>,
        recorded_at: DateTime<Utc>,
        revision: u64,
    ) -> Result<Self> {
        Ok(Self {
            recording_id: normalize_non_empty("recording_id", recording_id.as_ref())?,
            media_file_id,
            transfer_info_hash,
            recorded_at,
            revision,
        })
    }
}

/// Typed media coverage variant for a sports event replay.
///
/// Only [`ReplayVariant::FullEvent`] can fulfil a wanted event.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayVariant {
    FullEvent,
    Highlights,
    Feed { label: String },
    Multipart { part: u8, total: Option<u8> },
}

impl ReplayVariant {
    /// Returns `true` only for the full-event variant.
    pub fn is_full_event(&self) -> bool {
        matches!(self, Self::FullEvent)
    }

    /// Validate variant fields (including deserialized values).
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::FullEvent | Self::Highlights => Ok(()),
            Self::Feed { label } => {
                let _ = normalize_non_empty("replay feed label", label)?;
                Ok(())
            }
            Self::Multipart { part, total } => {
                if *part == 0 {
                    return Err(MonarrError::Parse(
                        "replay multipart part must be >= 1".to_string(),
                    ));
                }
                if let Some(t) = total {
                    if *t == 0 || *part > *t {
                        return Err(MonarrError::Parse(format!(
                            "replay multipart part {part} is out of bounds for total {t}"
                        )));
                    }
                }
                Ok(())
            }
        }
    }
}

/// Verification proof for an existing imported media reference.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ReplayVerification {
    pub verified_at: DateTime<Utc>,
    pub verifier: String,
    pub checksum: Option<String>,
}

impl ReplayVerification {
    pub fn new(
        verified_at: DateTime<Utc>,
        verifier: impl AsRef<str>,
        checksum: Option<String>,
    ) -> Result<Self> {
        let verifier = normalize_non_empty("verifier", verifier.as_ref())?;
        let checksum = match checksum {
            Some(c) => Some(normalize_non_empty("checksum", &c)?),
            None => None,
        };
        Ok(Self {
            verified_at,
            verifier,
            checksum,
        })
    }

    pub fn validate(&self) -> Result<()> {
        let _ = normalize_non_empty("verifier", &self.verifier)?;
        if let Some(checksum) = &self.checksum {
            let _ = normalize_non_empty("checksum", checksum)?;
        }
        Ok(())
    }
}

/// Verified replay coverage receipt recorded against a sports event.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ReplayCoverageEntry {
    pub event_id: ProviderId,
    pub approved_revision: u64,
    pub variant: ReplayVariant,
    pub recording: RecordingRef,
    pub verification: ReplayVerification,
}

impl ReplayCoverageEntry {
    pub fn validate(&self) -> Result<()> {
        let _ = ProviderId::new(self.event_id.provider(), self.event_id.external_id())?;
        self.variant.validate()?;
        let _ = normalize_non_empty("recording_id", &self.recording.recording_id)?;
        let has_media_file = self
            .recording
            .media_file_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if !has_media_file {
            return Err(MonarrError::Policy(
                "replay coverage entry requires an existing verified media_file_id".to_string(),
            ));
        }
        if self.recording.revision != self.approved_revision {
            return Err(MonarrError::Parse(format!(
                "replay recording revision {} does not match approved_revision {}",
                self.recording.revision, self.approved_revision
            )));
        }
        self.verification.validate()?;
        Ok(())
    }
}

/// Reason an incoming replay was placed on hold instead of recording coverage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayHoldReason {
    StaleReplay {
        approved_revision: u64,
        active_revision: u64,
    },
    UnapprovedRevision {
        approved_revision: u64,
        active_revision: u64,
    },
    AmbiguousAlias {
        alias: SportsEventAlias,
        conflicting_event_id: ProviderId,
    },
    IneligibleStatus {
        status: SportsEventStatus,
    },
    MissingVerification,
    ConflictingFullCoverage {
        approved_revision: u64,
        existing_recording_id: String,
        incoming_recording_id: String,
    },
    ConflictingVariantCoverage {
        approved_revision: u64,
        variant: ReplayVariant,
        existing_recording_id: String,
        incoming_recording_id: String,
    },
    UnknownEvent,
}

/// Held replay audit entry attached to an event record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayHold {
    pub reason: ReplayHoldReason,
    pub approved_revision: u64,
    pub variant: ReplayVariant,
    pub recording: RecordingRef,
    pub detected_at: DateTime<Utc>,
}

/// Incoming verified replay candidate to evaluate against a [`SportsCalendar`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncomingReplay {
    pub canonical_id: ProviderId,
    pub approved_revision: u64,
    pub variant: ReplayVariant,
    pub recording: RecordingRef,
    pub verification: Option<ReplayVerification>,
    pub aliases: BTreeSet<SportsEventAlias>,
}

impl IncomingReplay {
    pub fn validate(&self) -> Result<()> {
        let _ = ProviderId::new(
            self.canonical_id.provider(),
            self.canonical_id.external_id(),
        )?;
        self.variant.validate()?;
        let _ = normalize_non_empty("recording_id", &self.recording.recording_id)?;
        if self.recording.revision != self.approved_revision {
            return Err(MonarrError::Parse(format!(
                "incoming replay recording revision {} does not match approved_revision {}",
                self.recording.revision, self.approved_revision
            )));
        }
        if let Some(verification) = &self.verification {
            verification.validate()?;
        }
        for alias in &self.aliases {
            alias.validate()?;
        }
        Ok(())
    }
}

/// Outcome of evaluating an [`IncomingReplay`] against the live calendar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayOutcome {
    Recorded {
        approved_revision: u64,
        variant: ReplayVariant,
        fulfilled: bool,
    },
    IdempotentReplay {
        approved_revision: u64,
        variant: ReplayVariant,
        fulfilled: bool,
    },
    Held {
        reason: ReplayHoldReason,
    },
}

/// Non-mutating replay transition plan produced for P15 persistence integration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayMutationPlan {
    pub canonical_id: ProviderId,
    pub outcome: ReplayOutcome,
    pub resulting_record: Option<SportsEventRecord>,
    pub timer_intent: Option<TimerIntent>,
}

/// Pure recording timer intent derived solely from an event's newest active revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimerIntent {
    pub event_id: ProviderId,
    pub catalog_item_id: String,
    pub catalog_node_id: String,
    pub revision: u64,
    pub start_utc: DateTime<Utc>,
    pub utc_offset_seconds: i32,
    pub end_utc: Option<DateTime<Utc>>,
    pub title: String,
}

/// Monotonically versioned payload for a sports event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SportsEventRevision {
    pub revision: u64,
    pub title: String,
    pub competition: String,
    pub home_competitor: Option<String>,
    pub away_competitor: Option<String>,
    pub doubleheader_game: Option<u8>,
    pub schedule: EventScheduleWindow,
    pub status: SportsEventStatus,
    pub postponed_to_utc: Option<DateTime<Utc>>,
    pub aliases: BTreeSet<SportsEventAlias>,
    pub source_updated_at: DateTime<Utc>,
}

impl SportsEventRevision {
    /// Validate revision fields, schedule window, and aliases.
    pub fn validate(&self) -> Result<()> {
        let _ = normalize_non_empty("title", &self.title)?;
        let _ = normalize_non_empty("competition", &self.competition)?;
        let _ = EventScheduleWindow::new(
            self.schedule.start_utc,
            self.schedule.utc_offset_seconds,
            self.schedule.timezone.clone(),
            self.schedule.duration_minutes,
        )?;
        for alias in &self.aliases {
            alias.validate()?;
        }
        Ok(())
    }

    /// Returns `true` if `other` has the same revision number but differs in any
    /// substantive schedule, identity, or lifecycle field.
    pub fn conflicts_with_equal_revision(&self, other: &Self) -> bool {
        self.revision == other.revision && !self.substantive_eq(other)
    }

    /// Compare all substantive domain fields (ignoring `source_updated_at` timestamp).
    pub fn substantive_eq(&self, other: &Self) -> bool {
        self.revision == other.revision
            && self.title == other.title
            && self.competition == other.competition
            && self.home_competitor == other.home_competitor
            && self.away_competitor == other.away_competitor
            && self.doubleheader_game == other.doubleheader_game
            && self.schedule == other.schedule
            && self.status == other.status
            && self.postponed_to_utc == other.postponed_to_utc
            && self.aliases == other.aliases
    }
}

/// Reason an incoming event revision was placed on hold instead of activating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldReason {
    ConflictingEqualRevision {
        revision: u64,
    },
    AliasCollision {
        alias: SportsEventAlias,
        conflicting_event_id: ProviderId,
    },
}

/// Held revision audit entry attached to an event record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventHold {
    pub reason: HoldReason,
    pub held_revision: SportsEventRevision,
    pub detected_at: DateTime<Utc>,
}

/// Validate that a [`CatalogNode`] is an `Event` node matching the given IDs.
pub fn validate_event_catalog_node(
    node: &CatalogNode,
    catalog_item_id: &str,
    catalog_node_id: &str,
) -> Result<()> {
    if node.node_kind != CatalogNodeKind::Event {
        return Err(MonarrError::Policy(format!(
            "catalog node '{}' has kind '{}', expected 'event'",
            node.id,
            node.node_kind.as_str()
        )));
    }
    if node.catalog_item_id != catalog_item_id || node.id != catalog_node_id {
        return Err(MonarrError::Policy(format!(
            "catalog node '{}' (item '{}') does not match expected event binding ('{}' / '{}')",
            node.id, node.catalog_item_id, catalog_node_id, catalog_item_id
        )));
    }
    Ok(())
}

/// Canonical stored state for a single sports event tied to a `CatalogNodeKind::Event` node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SportsEventRecord {
    pub canonical_id: ProviderId,
    pub catalog_item_id: String,
    pub catalog_node_id: String,
    pub active_revision: SportsEventRevision,
    pub prior_revisions: Vec<SportsEventRevision>,
    pub recording_refs: BTreeSet<RecordingRef>,
    pub holds: Vec<EventHold>,
    #[serde(default)]
    pub replay_coverage: BTreeSet<ReplayCoverageEntry>,
    #[serde(default)]
    pub replay_holds: Vec<ReplayHold>,
}

impl SportsEventRecord {
    /// Validate that `node` is a `CatalogNodeKind::Event` matching this record's binding.
    pub fn validate_catalog_node(&self, node: &CatalogNode) -> Result<()> {
        validate_event_catalog_node(node, &self.catalog_item_id, &self.catalog_node_id)
    }

    /// Validate all persisted fields, revisions, recording references, and holds.
    pub fn validate(&self) -> Result<()> {
        let _ = ProviderId::new(
            self.canonical_id.provider(),
            self.canonical_id.external_id(),
        )?;
        let _ = normalize_non_empty("catalog_item_id", &self.catalog_item_id)?;
        let _ = normalize_non_empty("catalog_node_id", &self.catalog_node_id)?;
        self.active_revision.validate()?;

        let mut prev_rev: Option<u64> = None;
        for prior in &self.prior_revisions {
            prior.validate()?;
            if prior.revision >= self.active_revision.revision {
                return Err(MonarrError::Parse(format!(
                    "prior revision {} must be less than active revision {}",
                    prior.revision, self.active_revision.revision
                )));
            }
            if let Some(prev) = prev_rev {
                if prior.revision <= prev {
                    return Err(MonarrError::Parse(format!(
                        "prior revisions must be strictly increasing ({} after {})",
                        prior.revision, prev
                    )));
                }
            }
            prev_rev = Some(prior.revision);
        }

        for rec in &self.recording_refs {
            let _ = normalize_non_empty("recording_id", &rec.recording_id)?;
        }

        for hold in &self.holds {
            hold.held_revision.validate()?;
            if let HoldReason::AliasCollision {
                alias,
                conflicting_event_id,
            } = &hold.reason
            {
                alias.validate()?;
                let _ = ProviderId::new(
                    conflicting_event_id.provider(),
                    conflicting_event_id.external_id(),
                )?;
            }
        }

        let mut seen_replay_keys: BTreeSet<(u64, ReplayVariant)> = BTreeSet::new();
        for entry in &self.replay_coverage {
            entry.validate()?;
            if entry.event_id != self.canonical_id {
                return Err(MonarrError::Policy(format!(
                    "replay coverage event_id '{}' does not match record canonical_id '{}'",
                    entry.event_id, self.canonical_id
                )));
            }
            if entry.approved_revision > self.active_revision.revision {
                return Err(MonarrError::Parse(format!(
                    "replay coverage approved_revision {} exceeds active revision {}",
                    entry.approved_revision, self.active_revision.revision
                )));
            }
            if !seen_replay_keys.insert((entry.approved_revision, entry.variant.clone())) {
                return Err(MonarrError::Policy(format!(
                    "duplicate replay coverage for revision {} and variant '{:?}'",
                    entry.approved_revision, entry.variant
                )));
            }
        }

        for hold in &self.replay_holds {
            hold.variant.validate()?;
            let _ = normalize_non_empty("recording_id", &hold.recording.recording_id)?;
            if let ReplayHoldReason::AmbiguousAlias {
                alias,
                conflicting_event_id,
            } = &hold.reason
            {
                alias.validate()?;
                let _ = ProviderId::new(
                    conflicting_event_id.provider(),
                    conflicting_event_id.external_id(),
                )?;
            }
        }

        Ok(())
    }

    /// Returns the qualified full-event replay coverage for the active approved revision, if any.
    pub fn full_event_coverage(&self) -> Option<&ReplayCoverageEntry> {
        self.replay_coverage.iter().find(|entry| {
            entry.approved_revision == self.active_revision.revision
                && entry.variant.is_full_event()
        })
    }

    /// Returns `true` only when a verified [`ReplayVariant::FullEvent`] covers the active
    /// approved revision. Highlights, feeds, and multipart-only coverage do not fulfil.
    pub fn is_fulfilled(&self) -> bool {
        self.full_event_coverage().is_some()
    }

    /// Expose at most one [`TimerIntent`] from the newest active revision.
    ///
    /// Prior revisions and held revisions never expose a timer intent.
    /// Postponed, cancelled, and completed events return `None`.
    pub fn timer_intent(&self) -> Option<TimerIntent> {
        if !self.active_revision.status.is_timer_eligible() {
            return None;
        }
        Some(TimerIntent {
            event_id: self.canonical_id.clone(),
            catalog_item_id: self.catalog_item_id.clone(),
            catalog_node_id: self.catalog_node_id.clone(),
            revision: self.active_revision.revision,
            start_utc: self.active_revision.schedule.start_utc,
            utc_offset_seconds: self.active_revision.schedule.utc_offset_seconds,
            end_utc: self.active_revision.schedule.end_utc(),
            title: self.active_revision.title.clone(),
        })
    }
}

/// Incoming provider event revision to evaluate against the calendar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncomingSportsEvent {
    pub canonical_id: ProviderId,
    pub catalog_item_id: String,
    pub catalog_node_id: String,
    pub revision: SportsEventRevision,
    pub recording_refs: Vec<RecordingRef>,
}

impl IncomingSportsEvent {
    pub fn validate(&self) -> Result<()> {
        let _ = ProviderId::new(
            self.canonical_id.provider(),
            self.canonical_id.external_id(),
        )?;
        let _ = normalize_non_empty("catalog_item_id", &self.catalog_item_id)?;
        let _ = normalize_non_empty("catalog_node_id", &self.catalog_node_id)?;
        self.revision.validate()?;
        for rec in &self.recording_refs {
            let _ = normalize_non_empty("recording_id", &rec.recording_id)?;
        }
        Ok(())
    }
}

/// Outcome of evaluating an [`IncomingSportsEvent`] against the live calendar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyOutcome {
    Created,
    Updated {
        from_revision: u64,
        to_revision: u64,
        offset_transition: Option<OffsetTransition>,
    },
    IdempotentReplay {
        revision: u64,
    },
    IgnoredStale {
        incoming_revision: u64,
        active_revision: u64,
    },
    Held {
        reason: HoldReason,
    },
}

/// Non-mutating transition plan produced for P15 persistence integration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarMutationPlan {
    pub canonical_id: ProviderId,
    pub outcome: ApplyOutcome,
    /// Post-transition record to persist if `outcome` changed or held an existing event;
    /// `None` when a stale replay was ignored or a brand-new event was held on alias collision.
    pub resulting_record: Option<SportsEventRecord>,
    /// At most one active timer intent for the event after applying this plan.
    pub timer_intent: Option<TimerIntent>,
}

mod events_pair_seq {
    use super::*;
    use serde::de::{Deserializer, Error as DeError, SeqAccess, Visitor};
    use serde::ser::Serializer;

    pub fn serialize<S>(
        events: &BTreeMap<ProviderId, SportsEventRecord>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(events.iter())
    }

    pub fn deserialize<'de, D>(
        deserializer: D,
    ) -> std::result::Result<BTreeMap<ProviderId, SportsEventRecord>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct EventsVisitor;

        impl<'de> Visitor<'de> for EventsVisitor {
            type Value = BTreeMap<ProviderId, SportsEventRecord>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a sequence of (ProviderId, SportsEventRecord) pairs")
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut events = BTreeMap::new();
                while let Some((id, record)) =
                    seq.next_element::<(ProviderId, SportsEventRecord)>()?
                {
                    if events.contains_key(&id) {
                        return Err(DeError::custom(format!(
                            "duplicate sports event key '{id}'"
                        )));
                    }
                    events.insert(id, record);
                }
                let snapshot = SportsCalendarSnapshot { events };
                snapshot.validate_and_index().map_err(DeError::custom)?;
                Ok(snapshot.events)
            }
        }

        deserializer.deserialize_seq(EventsVisitor)
    }
}

/// Serializable snapshot of the sports calendar for P15 persistence roundtrip.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SportsCalendarSnapshot {
    #[serde(with = "events_pair_seq")]
    pub events: BTreeMap<ProviderId, SportsEventRecord>,
}

impl SportsCalendarSnapshot {
    /// Validate all records, IDs, revisions, and aliases, returning the rebuilt alias index.
    pub fn validate_and_index(&self) -> Result<BTreeMap<SportsEventAlias, ProviderId>> {
        let mut alias_index = BTreeMap::new();
        for (id, record) in &self.events {
            let _ = ProviderId::new(id.provider(), id.external_id())?;
            if id != &record.canonical_id {
                return Err(MonarrError::Parse(format!(
                    "sports calendar snapshot key '{id}' does not match record canonical_id '{}'",
                    record.canonical_id
                )));
            }
            record.validate()?;
            for alias in &record.active_revision.aliases {
                if let Some(existing_owner) = alias_index.get(alias) {
                    if existing_owner != id {
                        return Err(MonarrError::Policy(format!(
                            "sports calendar snapshot has colliding alias '{}' between '{}' and '{}'",
                            alias.canonical_key(),
                            existing_owner,
                            id
                        )));
                    }
                }
                alias_index.insert(alias.clone(), id.clone());
            }
        }
        Ok(alias_index)
    }
}

/// Deterministic, in-memory sports calendar state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SportsCalendar {
    events: BTreeMap<ProviderId, SportsEventRecord>,
    alias_index: BTreeMap<SportsEventAlias, ProviderId>,
}

impl SportsCalendar {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reconstruct a [`SportsCalendar`] from a persisted [`SportsCalendarSnapshot`],
    /// validating all records and rebuilding the alias index.
    pub fn from_snapshot(snapshot: SportsCalendarSnapshot) -> Result<Self> {
        let alias_index = snapshot.validate_and_index()?;
        Ok(Self {
            events: snapshot.events,
            alias_index,
        })
    }

    /// Export a read-only [`SportsCalendarSnapshot`] for P15 persistence.
    pub fn snapshot(&self) -> SportsCalendarSnapshot {
        SportsCalendarSnapshot {
            events: self.events.clone(),
        }
    }

    pub fn get(&self, id: &ProviderId) -> Option<&SportsEventRecord> {
        self.events.get(id)
    }

    pub fn resolve_alias(&self, alias: &SportsEventAlias) -> Option<&ProviderId> {
        self.alias_index.get(alias)
    }

    /// Return at most one active [`TimerIntent`] per event in canonical ID order.
    pub fn timer_intents(&self) -> Vec<TimerIntent> {
        self.events
            .values()
            .filter_map(SportsEventRecord::timer_intent)
            .collect()
    }

    /// Evaluate an incoming sports event revision without mutating `self`.
    ///
    /// P15 persistence can inspect `outcome`, persist `resulting_record` if `Some`,
    /// or stage into an isolated copy via [`SportsCalendar::apply_planned`].
    pub fn plan_apply(
        &self,
        incoming: &IncomingSportsEvent,
        now: DateTime<Utc>,
    ) -> Result<CalendarMutationPlan> {
        incoming.validate()?;

        let colliding_alias = incoming.revision.aliases.iter().find_map(|alias| {
            self.alias_index
                .get(alias)
                .filter(|owner| *owner != &incoming.canonical_id)
                .map(|owner| (alias.clone(), owner.clone()))
        });

        match self.events.get(&incoming.canonical_id) {
            None => {
                if let Some((alias, conflicting_event_id)) = colliding_alias {
                    return Ok(CalendarMutationPlan {
                        canonical_id: incoming.canonical_id.clone(),
                        outcome: ApplyOutcome::Held {
                            reason: HoldReason::AliasCollision {
                                alias,
                                conflicting_event_id,
                            },
                        },
                        resulting_record: None,
                        timer_intent: None,
                    });
                }

                let mut recording_refs = BTreeSet::new();
                for rec in &incoming.recording_refs {
                    recording_refs.insert(rec.clone());
                }
                let record = SportsEventRecord {
                    canonical_id: incoming.canonical_id.clone(),
                    catalog_item_id: incoming.catalog_item_id.clone(),
                    catalog_node_id: incoming.catalog_node_id.clone(),
                    active_revision: incoming.revision.clone(),
                    prior_revisions: Vec::new(),
                    recording_refs,
                    holds: Vec::new(),
                    replay_coverage: BTreeSet::new(),
                    replay_holds: Vec::new(),
                };
                let timer_intent = record.timer_intent();
                Ok(CalendarMutationPlan {
                    canonical_id: incoming.canonical_id.clone(),
                    outcome: ApplyOutcome::Created,
                    resulting_record: Some(record),
                    timer_intent,
                })
            }
            Some(existing) => {
                let active_rev = existing.active_revision.revision;
                let incoming_rev = incoming.revision.revision;

                if incoming_rev < active_rev {
                    return Ok(CalendarMutationPlan {
                        canonical_id: incoming.canonical_id.clone(),
                        outcome: ApplyOutcome::IgnoredStale {
                            incoming_revision: incoming_rev,
                            active_revision: active_rev,
                        },
                        resulting_record: None,
                        timer_intent: existing.timer_intent(),
                    });
                }

                if incoming_rev == active_rev {
                    if existing
                        .active_revision
                        .conflicts_with_equal_revision(&incoming.revision)
                    {
                        let mut held = existing.clone();
                        let reason = HoldReason::ConflictingEqualRevision {
                            revision: incoming_rev,
                        };
                        held.holds.push(EventHold {
                            reason: reason.clone(),
                            held_revision: incoming.revision.clone(),
                            detected_at: now,
                        });
                        // Preserve any new recording references even when held.
                        for rec in &incoming.recording_refs {
                            held.recording_refs.insert(rec.clone());
                        }
                        let timer_intent = held.timer_intent();
                        return Ok(CalendarMutationPlan {
                            canonical_id: incoming.canonical_id.clone(),
                            outcome: ApplyOutcome::Held { reason },
                            resulting_record: Some(held),
                            timer_intent,
                        });
                    }

                    // Idempotent replay of the exact same revision.
                    let had_new_recordings = incoming
                        .recording_refs
                        .iter()
                        .any(|r| !existing.recording_refs.contains(r));
                    if had_new_recordings {
                        let mut updated = existing.clone();
                        for rec in &incoming.recording_refs {
                            updated.recording_refs.insert(rec.clone());
                        }
                        let timer_intent = updated.timer_intent();
                        return Ok(CalendarMutationPlan {
                            canonical_id: incoming.canonical_id.clone(),
                            outcome: ApplyOutcome::IdempotentReplay {
                                revision: incoming_rev,
                            },
                            resulting_record: Some(updated),
                            timer_intent,
                        });
                    }

                    return Ok(CalendarMutationPlan {
                        canonical_id: incoming.canonical_id.clone(),
                        outcome: ApplyOutcome::IdempotentReplay {
                            revision: incoming_rev,
                        },
                        resulting_record: None,
                        timer_intent: existing.timer_intent(),
                    });
                }

                // incoming_rev > active_rev
                if let Some((alias, conflicting_event_id)) = colliding_alias {
                    let mut held = existing.clone();
                    let reason = HoldReason::AliasCollision {
                        alias,
                        conflicting_event_id,
                    };
                    held.holds.push(EventHold {
                        reason: reason.clone(),
                        held_revision: incoming.revision.clone(),
                        detected_at: now,
                    });
                    for rec in &incoming.recording_refs {
                        held.recording_refs.insert(rec.clone());
                    }
                    let timer_intent = held.timer_intent();
                    return Ok(CalendarMutationPlan {
                        canonical_id: incoming.canonical_id.clone(),
                        outcome: ApplyOutcome::Held { reason },
                        resulting_record: Some(held),
                        timer_intent,
                    });
                }

                let offset_transition = incoming
                    .revision
                    .schedule
                    .offset_transition_from(&existing.active_revision.schedule);

                let mut updated = existing.clone();
                updated.catalog_item_id = incoming.catalog_item_id.clone();
                updated.catalog_node_id = incoming.catalog_node_id.clone();
                updated
                    .prior_revisions
                    .push(existing.active_revision.clone());
                updated.active_revision = incoming.revision.clone();
                for rec in &incoming.recording_refs {
                    updated.recording_refs.insert(rec.clone());
                }
                let timer_intent = updated.timer_intent();

                Ok(CalendarMutationPlan {
                    canonical_id: incoming.canonical_id.clone(),
                    outcome: ApplyOutcome::Updated {
                        from_revision: active_rev,
                        to_revision: incoming_rev,
                        offset_transition,
                    },
                    resulting_record: Some(updated),
                    timer_intent,
                })
            }
        }
    }

    /// Apply a previously planned [`CalendarMutationPlan`] to this calendar instance.
    pub fn apply_planned(&mut self, plan: CalendarMutationPlan) -> Result<()> {
        let Some(record) = plan.resulting_record else {
            return Ok(());
        };
        if record.canonical_id != plan.canonical_id {
            return Err(MonarrError::Internal(
                "calendar mutation plan canonical_id mismatch".to_string(),
            ));
        }

        // Remove stale alias entries owned by this canonical_id before inserting current active aliases.
        let old_aliases: Vec<SportsEventAlias> = self
            .alias_index
            .iter()
            .filter_map(|(alias, owner)| {
                if owner == &record.canonical_id {
                    Some(alias.clone())
                } else {
                    None
                }
            })
            .collect();
        for alias in old_aliases {
            self.alias_index.remove(&alias);
        }
        for alias in &record.active_revision.aliases {
            self.alias_index
                .insert(alias.clone(), record.canonical_id.clone());
        }
        self.events.insert(record.canonical_id.clone(), record);
        Ok(())
    }

    /// Evaluate an incoming replay against the calendar without mutating `self`.
    ///
    /// Only a verified [`ReplayVariant::FullEvent`] for the active approved revision
    /// fulfils a wanted event. Stale replays, ambiguous aliases, postponed/cancelled
    /// events, and missing verification are held without changing timers or overwriting
    /// full coverage.
    pub fn plan_replay(
        &self,
        incoming: &IncomingReplay,
        now: DateTime<Utc>,
    ) -> Result<ReplayMutationPlan> {
        incoming.validate()?;

        let ambiguous_alias = incoming.aliases.iter().find_map(|alias| {
            self.alias_index
                .get(alias)
                .filter(|owner| *owner != &incoming.canonical_id)
                .map(|owner| (alias.clone(), owner.clone()))
        });

        let Some(existing) = self.events.get(&incoming.canonical_id) else {
            let reason = if let Some((alias, conflicting_event_id)) = ambiguous_alias {
                ReplayHoldReason::AmbiguousAlias {
                    alias,
                    conflicting_event_id,
                }
            } else {
                ReplayHoldReason::UnknownEvent
            };
            return Ok(ReplayMutationPlan {
                canonical_id: incoming.canonical_id.clone(),
                outcome: ReplayOutcome::Held { reason },
                resulting_record: None,
                timer_intent: None,
            });
        };

        let hold_existing = |reason: ReplayHoldReason| {
            let mut held = existing.clone();
            held.replay_holds.push(ReplayHold {
                reason: reason.clone(),
                approved_revision: incoming.approved_revision,
                variant: incoming.variant.clone(),
                recording: incoming.recording.clone(),
                detected_at: now,
            });
            let timer_intent = held.timer_intent();
            ReplayMutationPlan {
                canonical_id: incoming.canonical_id.clone(),
                outcome: ReplayOutcome::Held { reason },
                resulting_record: Some(held),
                timer_intent,
            }
        };

        if let Some((alias, conflicting_event_id)) = ambiguous_alias {
            return Ok(hold_existing(ReplayHoldReason::AmbiguousAlias {
                alias,
                conflicting_event_id,
            }));
        }

        let active_rev = existing.active_revision.revision;
        if incoming.approved_revision < active_rev {
            return Ok(hold_existing(ReplayHoldReason::StaleReplay {
                approved_revision: incoming.approved_revision,
                active_revision: active_rev,
            }));
        }
        if incoming.approved_revision > active_rev {
            return Ok(hold_existing(ReplayHoldReason::UnapprovedRevision {
                approved_revision: incoming.approved_revision,
                active_revision: active_rev,
            }));
        }

        if matches!(
            existing.active_revision.status,
            SportsEventStatus::Postponed | SportsEventStatus::Cancelled
        ) {
            return Ok(hold_existing(ReplayHoldReason::IneligibleStatus {
                status: existing.active_revision.status,
            }));
        }

        let has_media_file = incoming
            .recording
            .media_file_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        let Some(verification) = &incoming.verification else {
            return Ok(hold_existing(ReplayHoldReason::MissingVerification));
        };
        if !has_media_file {
            return Ok(hold_existing(ReplayHoldReason::MissingVerification));
        }

        if let Some(existing_entry) = existing.replay_coverage.iter().find(|entry| {
            entry.approved_revision == incoming.approved_revision
                && entry.variant == incoming.variant
        }) {
            if existing_entry.recording.recording_id == incoming.recording.recording_id
                && existing_entry.recording.media_file_id == incoming.recording.media_file_id
            {
                return Ok(ReplayMutationPlan {
                    canonical_id: incoming.canonical_id.clone(),
                    outcome: ReplayOutcome::IdempotentReplay {
                        approved_revision: incoming.approved_revision,
                        variant: incoming.variant.clone(),
                        fulfilled: existing.is_fulfilled(),
                    },
                    resulting_record: None,
                    timer_intent: existing.timer_intent(),
                });
            }

            let reason = if incoming.variant.is_full_event() {
                ReplayHoldReason::ConflictingFullCoverage {
                    approved_revision: incoming.approved_revision,
                    existing_recording_id: existing_entry.recording.recording_id.clone(),
                    incoming_recording_id: incoming.recording.recording_id.clone(),
                }
            } else {
                ReplayHoldReason::ConflictingVariantCoverage {
                    approved_revision: incoming.approved_revision,
                    variant: incoming.variant.clone(),
                    existing_recording_id: existing_entry.recording.recording_id.clone(),
                    incoming_recording_id: incoming.recording.recording_id.clone(),
                }
            };
            return Ok(hold_existing(reason));
        }

        let entry = ReplayCoverageEntry {
            event_id: incoming.canonical_id.clone(),
            approved_revision: incoming.approved_revision,
            variant: incoming.variant.clone(),
            recording: incoming.recording.clone(),
            verification: verification.clone(),
        };

        let mut updated = existing.clone();
        updated.replay_coverage.insert(entry);
        updated.recording_refs.insert(incoming.recording.clone());
        let fulfilled = updated.is_fulfilled();
        let timer_intent = updated.timer_intent();

        Ok(ReplayMutationPlan {
            canonical_id: incoming.canonical_id.clone(),
            outcome: ReplayOutcome::Recorded {
                approved_revision: incoming.approved_revision,
                variant: incoming.variant.clone(),
                fulfilled,
            },
            resulting_record: Some(updated),
            timer_intent,
        })
    }

    /// Apply a previously planned [`ReplayMutationPlan`] to this calendar instance.
    pub fn apply_planned_replay(&mut self, plan: ReplayMutationPlan) -> Result<()> {
        let Some(record) = plan.resulting_record else {
            return Ok(());
        };
        if record.canonical_id != plan.canonical_id {
            return Err(MonarrError::Internal(
                "replay mutation plan canonical_id mismatch".to_string(),
            ));
        }
        record.validate()?;
        self.events.insert(record.canonical_id.clone(), record);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arr::NodeStatus;
    use chrono::TimeZone;

    fn utc(year: i32, month: u32, day: u32, hour: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, hour, min, 0)
            .single()
            .expect("valid UTC timestamp")
    }

    fn make_revision(
        revision: u64,
        title: &str,
        start_utc: DateTime<Utc>,
        offset_seconds: i32,
        timezone: Option<&str>,
        status: SportsEventStatus,
    ) -> SportsEventRevision {
        SportsEventRevision {
            revision,
            title: title.to_string(),
            competition: "MLB".to_string(),
            home_competitor: Some("Red Sox".to_string()),
            away_competitor: Some("Yankees".to_string()),
            doubleheader_game: None,
            schedule: EventScheduleWindow::new(
                start_utc,
                offset_seconds,
                timezone.map(str::to_string),
                Some(180),
            )
            .expect("valid schedule window"),
            status,
            postponed_to_utc: None,
            aliases: BTreeSet::new(),
            source_updated_at: start_utc,
        }
    }

    #[test]
    fn provider_id_validation_and_canonical_key() {
        let id = ProviderId::parse(" ESPN : 401581234 ").expect("valid provider id");
        assert_eq!(id.provider(), "espn");
        assert_eq!(id.external_id(), "401581234");
        assert_eq!(id.canonical_key(), "espn:401581234");
        assert_eq!(id.to_string(), "espn:401581234");

        assert!(ProviderId::parse("missing_colon").is_err());
        assert!(ProviderId::new("", "123").is_err());
        assert!(ProviderId::new("espn", "   ").is_err());
        assert!(ProviderId::new("bad provider", "123").is_err());
    }

    #[test]
    fn catalog_node_kind_event_strict_roundtrip() {
        assert_eq!(CatalogNodeKind::Event.as_str(), "event");
        assert_eq!(
            CatalogNodeKind::parse_strict("Event"),
            Some(CatalogNodeKind::Event)
        );
        assert_eq!(CatalogNodeKind::parse_strict("unknown_kind"), None);
        assert_eq!(CatalogNodeKind::parse("event"), CatalogNodeKind::Event);
        assert_eq!(CatalogNodeKind::parse("album"), CatalogNodeKind::Album);

        let now = utc(2026, 7, 4, 12, 0);
        let event_node = CatalogNode {
            id: "node-1".to_string(),
            catalog_item_id: "item-1".to_string(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Event,
            index_number: Some(1),
            secondary_index: None,
            title: "Yankees at Red Sox".to_string(),
            monitored: true,
            air_or_release_at: Some(utc(2026, 7, 4, 17, 5)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::Value::Null,
            created_at: now,
            updated_at: now,
        };
        assert!(validate_event_catalog_node(&event_node, "item-1", "node-1").is_ok());

        let mut episode_node = event_node;
        episode_node.node_kind = CatalogNodeKind::Episode;
        assert!(validate_event_catalog_node(&episode_node, "item-1", "node-1").is_err());
    }

    #[test]
    fn namesake_doubleheaders_preserve_distinct_identities_and_timers() {
        let mut cal = SportsCalendar::new();
        let now = utc(2026, 7, 4, 10, 0);

        let mut rev1 = make_revision(
            1,
            "Yankees at Red Sox",
            utc(2026, 7, 4, 17, 5),
            -4 * 3600,
            Some("America/New_York"),
            SportsEventStatus::Scheduled,
        );
        rev1.doubleheader_game = Some(1);

        let mut rev2 = make_revision(
            1,
            "Yankees at Red Sox",
            utc(2026, 7, 4, 23, 10),
            -4 * 3600,
            Some("America/New_York"),
            SportsEventStatus::Scheduled,
        );
        rev2.doubleheader_game = Some(2);

        let g1 = IncomingSportsEvent {
            canonical_id: ProviderId::new("espn", "dh-game-1").unwrap(),
            catalog_item_id: "mlb-2026".to_string(),
            catalog_node_id: "node-dh-1".to_string(),
            revision: rev1,
            recording_refs: vec![],
        };
        let g2 = IncomingSportsEvent {
            canonical_id: ProviderId::new("espn", "dh-game-2").unwrap(),
            catalog_item_id: "mlb-2026".to_string(),
            catalog_node_id: "node-dh-2".to_string(),
            revision: rev2,
            recording_refs: vec![],
        };

        let p1 = cal.plan_apply(&g1, now).unwrap();
        assert_eq!(p1.outcome, ApplyOutcome::Created);
        cal.apply_planned(p1).unwrap();

        let p2 = cal.plan_apply(&g2, now).unwrap();
        assert_eq!(p2.outcome, ApplyOutcome::Created);
        cal.apply_planned(p2).unwrap();

        let intents = cal.timer_intents();
        assert_eq!(intents.len(), 2);
        assert_ne!(intents[0].event_id, intents[1].event_id);
        assert_ne!(intents[0].start_utc, intents[1].start_utc);
    }

    #[test]
    fn timezone_and_utc_offset_transition_tracked() {
        let mut cal = SportsCalendar::new();
        let id = ProviderId::new("espn", "dst-game").unwrap();
        let now = utc(2026, 11, 1, 12, 0);

        // Before DST ends: 13:00-04:00 == 17:00Z
        let rev1 = make_revision(
            1,
            "Patriots at Bills",
            utc(2026, 11, 1, 17, 0),
            -4 * 3600,
            Some("America/New_York"),
            SportsEventStatus::Scheduled,
        );
        let p1 = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id.clone(),
                    catalog_item_id: "nfl-2026".to_string(),
                    catalog_node_id: "node-dst".to_string(),
                    revision: rev1,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();
        cal.apply_planned(p1).unwrap();

        // After DST ends: 13:00-05:00 == 18:00Z
        let rev2 = make_revision(
            2,
            "Patriots at Bills",
            utc(2026, 11, 1, 18, 0),
            -5 * 3600,
            Some("America/New_York"),
            SportsEventStatus::Scheduled,
        );
        let p2 = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id.clone(),
                    catalog_item_id: "nfl-2026".to_string(),
                    catalog_node_id: "node-dst".to_string(),
                    revision: rev2,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();

        assert_eq!(
            p2.outcome,
            ApplyOutcome::Updated {
                from_revision: 1,
                to_revision: 2,
                offset_transition: Some(OffsetTransition {
                    from_offset_seconds: -14400,
                    to_offset_seconds: -18000,
                    from_timezone: Some("America/New_York".to_string()),
                    to_timezone: Some("America/New_York".to_string()),
                    utc_delta_seconds: 3600,
                }),
            }
        );
        cal.apply_planned(p2).unwrap();

        let record = cal.get(&id).unwrap();
        let local = record.active_revision.schedule.local_start().unwrap();
        assert_eq!(local.offset().local_minus_utc(), -18000);
        assert_eq!(cal.timer_intents().len(), 1);
        assert_eq!(cal.timer_intents()[0].revision, 2);

        // Invalid UTC offset is rejected.
        assert!(EventScheduleWindow::new(utc(2026, 11, 1, 18, 0), 999_999, None, None).is_err());
    }

    #[test]
    fn replay_stale_revision_ignored_without_mutating_live_calendar() {
        let mut cal = SportsCalendar::new();
        let id = ProviderId::new("espn", "evt-100").unwrap();
        let now = utc(2026, 8, 1, 12, 0);

        let rev3 = make_revision(
            3,
            "Match A",
            utc(2026, 8, 1, 19, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Scheduled,
        );
        let p3 = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id.clone(),
                    catalog_item_id: "item-a".to_string(),
                    catalog_node_id: "node-a".to_string(),
                    revision: rev3.clone(),
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();
        cal.apply_planned(p3).unwrap();

        // Stale page (revision 2 < active 3)
        let rev2 = make_revision(
            2,
            "Match A (old)",
            utc(2026, 8, 1, 18, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Scheduled,
        );
        let stale_plan = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id.clone(),
                    catalog_item_id: "item-a".to_string(),
                    catalog_node_id: "node-a".to_string(),
                    revision: rev2,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();
        assert_eq!(
            stale_plan.outcome,
            ApplyOutcome::IgnoredStale {
                incoming_revision: 2,
                active_revision: 3,
            }
        );
        assert!(stale_plan.resulting_record.is_none());
        assert_eq!(
            stale_plan.timer_intent.as_ref().map(|t| t.revision),
            Some(3)
        );

        // Idempotent replay of revision 3
        let idempotent_plan = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id.clone(),
                    catalog_item_id: "item-a".to_string(),
                    catalog_node_id: "node-a".to_string(),
                    revision: rev3,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();
        assert_eq!(
            idempotent_plan.outcome,
            ApplyOutcome::IdempotentReplay { revision: 3 }
        );
        assert!(idempotent_plan.resulting_record.is_none());
    }

    #[test]
    fn conflicting_equal_revision_triggers_hold_preserving_active_timer() {
        let mut cal = SportsCalendar::new();
        let id = ProviderId::new("espn", "evt-200").unwrap();
        let now = utc(2026, 8, 2, 12, 0);

        let rev1 = make_revision(
            5,
            "Finals",
            utc(2026, 8, 2, 20, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Scheduled,
        );
        let p1 = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id.clone(),
                    catalog_item_id: "item-b".to_string(),
                    catalog_node_id: "node-b".to_string(),
                    revision: rev1,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();
        cal.apply_planned(p1).unwrap();

        // Conflicting equal revision 5 with different start time
        let conflicting_rev = make_revision(
            5,
            "Finals",
            utc(2026, 8, 2, 21, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Scheduled,
        );
        let hold_plan = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id.clone(),
                    catalog_item_id: "item-b".to_string(),
                    catalog_node_id: "node-b".to_string(),
                    revision: conflicting_rev,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();

        assert_eq!(
            hold_plan.outcome,
            ApplyOutcome::Held {
                reason: HoldReason::ConflictingEqualRevision { revision: 5 }
            }
        );
        assert_eq!(
            hold_plan.timer_intent.as_ref().map(|t| t.start_utc),
            Some(utc(2026, 8, 2, 20, 0))
        );

        cal.apply_planned(hold_plan).unwrap();
        let stored = cal.get(&id).unwrap();
        assert_eq!(stored.holds.len(), 1);
        assert_eq!(
            stored.active_revision.schedule.start_utc,
            utc(2026, 8, 2, 20, 0)
        );
    }

    #[test]
    fn alias_collision_triggers_hold_without_clobbering_existing_event() {
        let mut cal = SportsCalendar::new();
        let now = utc(2026, 8, 3, 12, 0);
        let shared_alias = SportsEventAlias::feed_slug("xmltv", "nyy-bos-2026-08-03").unwrap();

        let id1 = ProviderId::new("espn", "game-1").unwrap();
        let mut rev1 = make_revision(
            1,
            "Yankees at Red Sox G1",
            utc(2026, 8, 3, 17, 0),
            -4 * 3600,
            Some("America/New_York"),
            SportsEventStatus::Scheduled,
        );
        rev1.aliases.insert(shared_alias.clone());

        let p1 = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id1.clone(),
                    catalog_item_id: "mlb".to_string(),
                    catalog_node_id: "node-g1".to_string(),
                    revision: rev1,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();
        cal.apply_planned(p1).unwrap();

        let id2 = ProviderId::new("espn", "game-2").unwrap();
        let mut rev2 = make_revision(
            1,
            "Yankees at Red Sox G2",
            utc(2026, 8, 3, 23, 0),
            -4 * 3600,
            Some("America/New_York"),
            SportsEventStatus::Scheduled,
        );
        rev2.aliases.insert(shared_alias.clone());

        let hold_plan = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id2.clone(),
                    catalog_item_id: "mlb".to_string(),
                    catalog_node_id: "node-g2".to_string(),
                    revision: rev2,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();

        assert_eq!(
            hold_plan.outcome,
            ApplyOutcome::Held {
                reason: HoldReason::AliasCollision {
                    alias: shared_alias.clone(),
                    conflicting_event_id: id1.clone(),
                }
            }
        );
        assert!(hold_plan.resulting_record.is_none());
        assert!(hold_plan.timer_intent.is_none());
        assert_eq!(cal.resolve_alias(&shared_alias), Some(&id1));
        assert!(cal.get(&id2).is_none());
    }

    #[test]
    fn postponement_and_cancellation_suppress_timer_and_retain_prior_recordings() {
        let mut cal = SportsCalendar::new();
        let id = ProviderId::new("sportradar", "sr-555").unwrap();
        let now = utc(2026, 9, 1, 12, 0);

        let rec1 = RecordingRef::new(
            "rec-pregame-1",
            Some("mf-1".to_string()),
            Some("deadbeef".to_string()),
            utc(2026, 9, 1, 18, 0),
            1,
        )
        .unwrap();

        let rev1 = make_revision(
            1,
            "Rainout Match",
            utc(2026, 9, 1, 19, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Scheduled,
        );
        let p1 = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id.clone(),
                    catalog_item_id: "item-r".to_string(),
                    catalog_node_id: "node-r".to_string(),
                    revision: rev1,
                    recording_refs: vec![rec1.clone()],
                },
                now,
            )
            .unwrap();
        cal.apply_planned(p1).unwrap();
        assert_eq!(cal.timer_intents().len(), 1);

        // Revision 2: Postponed (no recordings in incoming payload)
        let mut rev2 = make_revision(
            2,
            "Rainout Match",
            utc(2026, 9, 1, 19, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Postponed,
        );
        rev2.postponed_to_utc = Some(utc(2026, 9, 2, 19, 0));
        let p2 = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id.clone(),
                    catalog_item_id: "item-r".to_string(),
                    catalog_node_id: "node-r".to_string(),
                    revision: rev2,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();
        assert!(p2.timer_intent.is_none());
        cal.apply_planned(p2).unwrap();
        assert!(cal.timer_intents().is_empty());
        assert!(cal.get(&id).unwrap().recording_refs.contains(&rec1));

        // Revision 3: Cancelled
        let rev3 = make_revision(
            3,
            "Rainout Match",
            utc(2026, 9, 1, 19, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Cancelled,
        );
        let p3 = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id.clone(),
                    catalog_item_id: "item-r".to_string(),
                    catalog_node_id: "node-r".to_string(),
                    revision: rev3,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();
        assert!(p3.timer_intent.is_none());
        cal.apply_planned(p3).unwrap();

        let stored = cal.get(&id).unwrap();
        assert!(stored.timer_intent().is_none());
        assert!(stored.recording_refs.contains(&rec1));
        assert_eq!(stored.prior_revisions.len(), 2);
    }

    #[test]
    fn p15_persistence_roundtrip_and_non_mutating_plan_apply() {
        let mut cal = SportsCalendar::new();
        let id = ProviderId::new("espn", "roundtrip-1").unwrap();
        let now = utc(2026, 10, 10, 12, 0);

        let mut rev1 = make_revision(
            1,
            "Roundtrip Bowl",
            utc(2026, 10, 10, 20, 0),
            -5 * 3600,
            Some("America/Chicago"),
            SportsEventStatus::Scheduled,
        );
        rev1.aliases.insert(SportsEventAlias::Provider(
            ProviderId::new("xmltv", "rb-1").unwrap(),
        ));

        let incoming = IncomingSportsEvent {
            canonical_id: id.clone(),
            catalog_item_id: "cfb-2026".to_string(),
            catalog_node_id: "node-rb-1".to_string(),
            revision: rev1,
            recording_refs: vec![],
        };

        // plan_apply must not mutate the live calendar.
        let plan = cal.plan_apply(&incoming, now).unwrap();
        assert!(cal.get(&id).is_none());
        assert!(cal.timer_intents().is_empty());

        cal.apply_planned(plan).unwrap();

        let snapshot = cal.snapshot();
        let json = serde_json::to_string(&snapshot).expect("serialize snapshot");
        let decoded: SportsCalendarSnapshot =
            serde_json::from_str(&json).expect("deserialize snapshot");
        let restored = SportsCalendar::from_snapshot(decoded).expect("restore calendar");

        assert_eq!(restored, cal);
        assert_eq!(restored.timer_intents(), cal.timer_intents());
    }

    #[test]
    fn snapshot_rejects_duplicate_keys_and_invalid_entries_before_timers() {
        let mut cal = SportsCalendar::new();
        let id = ProviderId::new("espn", "snap-1").unwrap();
        let now = utc(2026, 10, 11, 12, 0);

        let mut rev1 = make_revision(
            1,
            "Snapshot Bowl",
            utc(2026, 10, 11, 20, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Scheduled,
        );
        rev1.aliases
            .insert(SportsEventAlias::feed_slug("xmltv", "snap-bowl").unwrap());

        let plan = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id.clone(),
                    catalog_item_id: "cfb-2026".to_string(),
                    catalog_node_id: "node-snap-1".to_string(),
                    revision: rev1,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();
        cal.apply_planned(plan).unwrap();

        let snapshot = cal.snapshot();
        let mut value = serde_json::to_value(&snapshot).expect("serialize snapshot to value");

        // Duplicate key in pair sequence must be rejected on deserialize.
        let mut dup_value = value.clone();
        let first_pair = dup_value["events"][0].clone();
        dup_value["events"].as_array_mut().unwrap().push(first_pair);
        assert!(serde_json::from_value::<SportsCalendarSnapshot>(dup_value).is_err());

        // Invalid provider ID must be rejected on deserialize.
        let mut bad_id_value = value.clone();
        bad_id_value["events"][0][0]["provider"] = serde_json::json!("bad provider");
        assert!(serde_json::from_value::<SportsCalendarSnapshot>(bad_id_value).is_err());

        // Invalid revision (bad UTC offset) must be rejected on deserialize.
        let mut bad_rev_value = value.clone();
        bad_rev_value["events"][0][1]["active_revision"]["schedule"]["utc_offset_seconds"] =
            serde_json::json!(999_999);
        assert!(serde_json::from_value::<SportsCalendarSnapshot>(bad_rev_value).is_err());

        // Invalid alias must be rejected on deserialize.
        let mut bad_alias_value = value.clone();
        bad_alias_value["events"][0][1]["active_revision"]["aliases"] =
            serde_json::json!([{ "feed_slug": { "provider": "", "slug": "x" } }]);
        assert!(serde_json::from_value::<SportsCalendarSnapshot>(bad_alias_value).is_err());

        // Directly constructed invalid snapshot must also be rejected before timers via from_snapshot.
        let mut invalid_snapshot = snapshot.clone();
        invalid_snapshot
            .events
            .get_mut(&id)
            .unwrap()
            .active_revision
            .title = "   ".to_string();
        assert!(SportsCalendar::from_snapshot(invalid_snapshot).is_err());

        // Original valid value still roundtrips cleanly.
        let decoded: SportsCalendarSnapshot =
            serde_json::from_value(value.take()).expect("deserialize valid snapshot");
        let restored = SportsCalendar::from_snapshot(decoded).expect("restore valid snapshot");
        assert_eq!(restored.timer_intents(), cal.timer_intents());
    }

    #[test]
    fn replay_independent_variants_and_duplicated_replay_across_restart() {
        let mut cal = SportsCalendar::new();
        let id1 = ProviderId::new("espn", "dh-replay-1").unwrap();
        let id2 = ProviderId::new("espn", "dh-replay-2").unwrap();
        let now = utc(2026, 12, 1, 12, 0);

        let rev1 = make_revision(
            1,
            "Doubleheader G1",
            utc(2026, 12, 1, 17, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Scheduled,
        );
        let rev2 = make_revision(
            1,
            "Doubleheader G2",
            utc(2026, 12, 1, 21, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Scheduled,
        );

        let p1 = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id1.clone(),
                    catalog_item_id: "mlb".to_string(),
                    catalog_node_id: "node-1".to_string(),
                    revision: rev1,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();
        cal.apply_planned(p1).unwrap();

        let p2 = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id2.clone(),
                    catalog_item_id: "mlb".to_string(),
                    catalog_node_id: "node-2".to_string(),
                    revision: rev2,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap();
        cal.apply_planned(p2).unwrap();

        let initial_timers = cal.timer_intents();
        assert_eq!(initial_timers.len(), 2);

        let verification = ReplayVerification::new(
            utc(2026, 12, 1, 20, 30),
            "p02-import",
            Some("sha256:abc123".to_string()),
        )
        .unwrap();

        // 1. Highlights alone do not fulfil the wanted event or change timers.
        let hl_plan = cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: id1.clone(),
                    approved_revision: 1,
                    variant: ReplayVariant::Highlights,
                    recording: RecordingRef::new(
                        "rec-hl-1",
                        Some("mf-hl-1".to_string()),
                        Some("hash-hl-1".to_string()),
                        utc(2026, 12, 1, 20, 15),
                        1,
                    )
                    .unwrap(),
                    verification: Some(verification.clone()),
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        assert_eq!(
            hl_plan.outcome,
            ReplayOutcome::Recorded {
                approved_revision: 1,
                variant: ReplayVariant::Highlights,
                fulfilled: false,
            }
        );
        cal.apply_planned_replay(hl_plan).unwrap();
        assert!(!cal.get(&id1).unwrap().is_fulfilled());
        assert_eq!(cal.timer_intents(), initial_timers);

        // 2. Feed variant also leaves event unfulfilled.
        let feed_plan = cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: id1.clone(),
                    approved_revision: 1,
                    variant: ReplayVariant::Feed {
                        label: "home-radio".to_string(),
                    },
                    recording: RecordingRef::new(
                        "rec-feed-1",
                        Some("mf-feed-1".to_string()),
                        None,
                        utc(2026, 12, 1, 20, 20),
                        1,
                    )
                    .unwrap(),
                    verification: Some(verification.clone()),
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        assert_eq!(
            feed_plan.outcome,
            ReplayOutcome::Recorded {
                approved_revision: 1,
                variant: ReplayVariant::Feed {
                    label: "home-radio".to_string(),
                },
                fulfilled: false,
            }
        );
        cal.apply_planned_replay(feed_plan).unwrap();
        assert!(!cal.get(&id1).unwrap().is_fulfilled());

        // 3. Qualified FullEvent fulfils only id1 without touching id2 or timers.
        let full_rec = RecordingRef::new(
            "rec-full-1",
            Some("mf-full-1".to_string()),
            Some("hash-full-1".to_string()),
            utc(2026, 12, 1, 20, 30),
            1,
        )
        .unwrap();
        let full_incoming = IncomingReplay {
            canonical_id: id1.clone(),
            approved_revision: 1,
            variant: ReplayVariant::FullEvent,
            recording: full_rec.clone(),
            verification: Some(verification.clone()),
            aliases: BTreeSet::new(),
        };
        let full_plan = cal.plan_replay(&full_incoming, now).unwrap();
        assert_eq!(
            full_plan.outcome,
            ReplayOutcome::Recorded {
                approved_revision: 1,
                variant: ReplayVariant::FullEvent,
                fulfilled: true,
            }
        );
        cal.apply_planned_replay(full_plan).unwrap();

        let rec1 = cal.get(&id1).unwrap();
        assert!(rec1.is_fulfilled());
        assert_eq!(rec1.replay_coverage.len(), 3);
        assert_eq!(
            rec1.full_event_coverage().map(|e| &e.recording),
            Some(&full_rec)
        );
        assert!(!cal.get(&id2).unwrap().is_fulfilled());
        assert!(cal.get(&id2).unwrap().replay_coverage.is_empty());
        assert_eq!(cal.timer_intents(), initial_timers);

        // 4. Persist and re-open via snapshot, then replay duplicated FullEvent.
        let json = serde_json::to_string(&cal.snapshot()).expect("serialize snapshot");
        let decoded: SportsCalendarSnapshot =
            serde_json::from_str(&json).expect("deserialize snapshot");
        let mut restored = SportsCalendar::from_snapshot(decoded).expect("restore calendar");
        assert_eq!(restored, cal);
        assert_eq!(restored.timer_intents(), initial_timers);

        let dup_plan = restored.plan_replay(&full_incoming, now).unwrap();
        assert_eq!(
            dup_plan.outcome,
            ReplayOutcome::IdempotentReplay {
                approved_revision: 1,
                variant: ReplayVariant::FullEvent,
                fulfilled: true,
            }
        );
        assert!(dup_plan.resulting_record.is_none());
        restored.apply_planned_replay(dup_plan).unwrap();
        assert_eq!(restored.get(&id1).unwrap().replay_coverage.len(), 3);
        assert_eq!(restored.timer_intents(), initial_timers);
    }

    #[test]
    fn replay_holds_stale_ambiguous_alias_ineligible_status_and_missing_verification() {
        let mut cal = SportsCalendar::new();
        let now = utc(2026, 12, 2, 12, 0);
        let id1 = ProviderId::new("espn", "evt-r1").unwrap();
        let id2 = ProviderId::new("espn", "evt-r2").unwrap();
        let alias2 = SportsEventAlias::feed_slug("xmltv", "game-two").unwrap();

        let rev1 = make_revision(
            2,
            "Game One",
            utc(2026, 12, 2, 18, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Scheduled,
        );
        let mut rev2 = make_revision(
            1,
            "Game Two",
            utc(2026, 12, 2, 21, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Postponed,
        );
        rev2.aliases.insert(alias2.clone());

        cal.apply_planned(
            cal.plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id1.clone(),
                    catalog_item_id: "item-1".to_string(),
                    catalog_node_id: "node-1".to_string(),
                    revision: rev1,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap(),
        )
        .unwrap();
        cal.apply_planned(
            cal.plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id2.clone(),
                    catalog_item_id: "item-2".to_string(),
                    catalog_node_id: "node-2".to_string(),
                    revision: rev2,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap(),
        )
        .unwrap();

        let verification =
            ReplayVerification::new(utc(2026, 12, 2, 20, 0), "p02-import", None).unwrap();

        // Missing verification (verification = None) is held.
        let unverified_plan = cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: id1.clone(),
                    approved_revision: 2,
                    variant: ReplayVariant::FullEvent,
                    recording: RecordingRef::new(
                        "rec-unverified",
                        Some("mf-1".to_string()),
                        None,
                        now,
                        2,
                    )
                    .unwrap(),
                    verification: None,
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        assert_eq!(
            unverified_plan.outcome,
            ReplayOutcome::Held {
                reason: ReplayHoldReason::MissingVerification,
            }
        );
        cal.apply_planned_replay(unverified_plan).unwrap();
        assert!(!cal.get(&id1).unwrap().is_fulfilled());

        // Missing media_file_id is also held.
        let no_media_plan = cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: id1.clone(),
                    approved_revision: 2,
                    variant: ReplayVariant::FullEvent,
                    recording: RecordingRef::new("rec-no-mf", None, None, now, 2).unwrap(),
                    verification: Some(verification.clone()),
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        assert_eq!(
            no_media_plan.outcome,
            ReplayOutcome::Held {
                reason: ReplayHoldReason::MissingVerification,
            }
        );

        // Ambiguous alias pointing to id2 is held.
        let mut ambiguous_aliases = BTreeSet::new();
        ambiguous_aliases.insert(alias2.clone());
        let alias_plan = cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: id1.clone(),
                    approved_revision: 2,
                    variant: ReplayVariant::FullEvent,
                    recording: RecordingRef::new(
                        "rec-alias",
                        Some("mf-alias".to_string()),
                        None,
                        now,
                        2,
                    )
                    .unwrap(),
                    verification: Some(verification.clone()),
                    aliases: ambiguous_aliases,
                },
                now,
            )
            .unwrap();
        assert_eq!(
            alias_plan.outcome,
            ReplayOutcome::Held {
                reason: ReplayHoldReason::AmbiguousAlias {
                    alias: alias2,
                    conflicting_event_id: id2.clone(),
                },
            }
        );

        // Stale replay (approved_revision 1 < active_revision 2) is held.
        let stale_plan = cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: id1.clone(),
                    approved_revision: 1,
                    variant: ReplayVariant::FullEvent,
                    recording: RecordingRef::new(
                        "rec-stale",
                        Some("mf-stale".to_string()),
                        None,
                        now,
                        1,
                    )
                    .unwrap(),
                    verification: Some(verification.clone()),
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        assert_eq!(
            stale_plan.outcome,
            ReplayOutcome::Held {
                reason: ReplayHoldReason::StaleReplay {
                    approved_revision: 1,
                    active_revision: 2,
                },
            }
        );

        // Postponed event is held.
        let postponed_plan = cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: id2.clone(),
                    approved_revision: 1,
                    variant: ReplayVariant::FullEvent,
                    recording: RecordingRef::new(
                        "rec-postponed",
                        Some("mf-postponed".to_string()),
                        None,
                        now,
                        1,
                    )
                    .unwrap(),
                    verification: Some(verification.clone()),
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        assert_eq!(
            postponed_plan.outcome,
            ReplayOutcome::Held {
                reason: ReplayHoldReason::IneligibleStatus {
                    status: SportsEventStatus::Postponed,
                },
            }
        );

        // Valid FullEvent fulfils id1, and a conflicting second FullEvent is held without overwriting.
        let ok_plan = cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: id1.clone(),
                    approved_revision: 2,
                    variant: ReplayVariant::FullEvent,
                    recording: RecordingRef::new("rec-ok", Some("mf-ok".to_string()), None, now, 2)
                        .unwrap(),
                    verification: Some(verification.clone()),
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        cal.apply_planned_replay(ok_plan).unwrap();
        assert!(cal.get(&id1).unwrap().is_fulfilled());

        let conflict_plan = cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: id1.clone(),
                    approved_revision: 2,
                    variant: ReplayVariant::FullEvent,
                    recording: RecordingRef::new(
                        "rec-other",
                        Some("mf-other".to_string()),
                        None,
                        now,
                        2,
                    )
                    .unwrap(),
                    verification: Some(verification),
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        assert_eq!(
            conflict_plan.outcome,
            ReplayOutcome::Held {
                reason: ReplayHoldReason::ConflictingFullCoverage {
                    approved_revision: 2,
                    existing_recording_id: "rec-ok".to_string(),
                    incoming_recording_id: "rec-other".to_string(),
                },
            }
        );
        cal.apply_planned_replay(conflict_plan).unwrap();
        assert_eq!(
            cal.get(&id1)
                .unwrap()
                .full_event_coverage()
                .map(|e| e.recording.recording_id.as_str()),
            Some("rec-ok")
        );
    }

    #[test]
    fn snapshot_rejects_invalid_replay_coverage_invariants() {
        let mut cal = SportsCalendar::new();
        let id = ProviderId::new("espn", "snap-replay-1").unwrap();
        let now = utc(2026, 12, 3, 12, 0);

        let rev1 = make_revision(
            1,
            "Snap Replay Match",
            utc(2026, 12, 3, 19, 0),
            0,
            Some("UTC"),
            SportsEventStatus::Scheduled,
        );
        cal.apply_planned(
            cal.plan_apply(
                &IncomingSportsEvent {
                    canonical_id: id.clone(),
                    catalog_item_id: "item-sr".to_string(),
                    catalog_node_id: "node-sr".to_string(),
                    revision: rev1,
                    recording_refs: vec![],
                },
                now,
            )
            .unwrap(),
        )
        .unwrap();

        let verification = ReplayVerification::new(now, "p02-import", None).unwrap();
        let plan = cal
            .plan_replay(
                &IncomingReplay {
                    canonical_id: id.clone(),
                    approved_revision: 1,
                    variant: ReplayVariant::FullEvent,
                    recording: RecordingRef::new(
                        "rec-sr-1",
                        Some("mf-sr-1".to_string()),
                        None,
                        now,
                        1,
                    )
                    .unwrap(),
                    verification: Some(verification),
                    aliases: BTreeSet::new(),
                },
                now,
            )
            .unwrap();
        cal.apply_planned_replay(plan).unwrap();

        let snapshot = cal.snapshot();
        let value = serde_json::to_value(&snapshot).expect("serialize snapshot");

        // Missing media_file_id in replay_coverage must be rejected on deserialize.
        let mut bad_media = value.clone();
        bad_media["events"][0][1]["replay_coverage"][0]["recording"]["media_file_id"] =
            serde_json::Value::Null;
        assert!(serde_json::from_value::<SportsCalendarSnapshot>(bad_media).is_err());

        // approved_revision > active_revision must be rejected on deserialize.
        let mut bad_rev = value.clone();
        bad_rev["events"][0][1]["replay_coverage"][0]["approved_revision"] = serde_json::json!(99);
        bad_rev["events"][0][1]["replay_coverage"][0]["recording"]["revision"] =
            serde_json::json!(99);
        assert!(serde_json::from_value::<SportsCalendarSnapshot>(bad_rev).is_err());

        // Mismatched event_id must be rejected on deserialize.
        let mut bad_event_id = value.clone();
        bad_event_id["events"][0][1]["replay_coverage"][0]["event_id"]["external_id"] =
            serde_json::json!("other-event");
        assert!(serde_json::from_value::<SportsCalendarSnapshot>(bad_event_id).is_err());

        // Duplicate (approved_revision, variant) must be rejected on deserialize.
        let mut dup_coverage = value.clone();
        let mut second_entry = dup_coverage["events"][0][1]["replay_coverage"][0].clone();
        second_entry["recording"]["recording_id"] = serde_json::json!("rec-sr-2");
        dup_coverage["events"][0][1]["replay_coverage"]
            .as_array_mut()
            .unwrap()
            .push(second_entry);
        assert!(serde_json::from_value::<SportsCalendarSnapshot>(dup_coverage).is_err());
    }
}
