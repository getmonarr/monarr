//! Shared native Monarr virtual library playout scheduling core (§15.4).
//!
//! Persists explicit immutable schedule revisions, validated owned media references,
//! bounded deterministic ordered/seeded-random slots, approved filler, and explicit
//! timezone-offset metadata in SQLite `kv_settings`. Both guide projection and
//! tune/offset resolution read from the same revision and swap revisions cleanly
//! at program boundaries.

use crate::LiveTvEngine;
use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::{DateTime, FixedOffset, Utc};
use futures::{Stream, StreamExt};
use monarr_core::config::HwAccelMode;
use monarr_core::{MonarrError, Result};
use monarr_db::livetv::{LiveTvChannelRow, LiveTvEpgProgrammeRow};
use monarr_db::Database;
use monarr_kernel::ffmpeg::{build_live_fmp4_args, redact_ffmpeg_argv};
use monarr_kernel::{AdmissionPermit, MemoryPressureLevel};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use tokio::process::{Child, ChildStdout};
use tokio_util::io::ReaderStream;

pub const PLAYOUT_KV_PREFIX: &str = "livetv.playout.v1.";
pub const PLAYOUT_STAGING_KV_PREFIX: &str = "livetv.playout.staging.v1.";
pub const MAX_PLAYOUT_SLOTS: usize = 2048;
pub const MAX_SLOT_DURATION_SECS: u64 = 7 * 86_400;
pub const MAX_GUIDE_ENTRIES: usize = 1024;

const FALLBACK_FILLER_TITLE: &str = "Station Intermission";
const FALLBACK_HELD_TITLE: &str = "Off Air";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimezoneTransition {
    pub at_utc: i64,
    pub offset_secs: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlayoutTimezone {
    pub name: String,
    pub standard_offset_secs: i32,
    pub dst_offset_secs: Option<i32>,
    #[serde(default)]
    pub transitions: Vec<TimezoneTransition>,
}

impl PlayoutTimezone {
    pub fn utc() -> Self {
        Self {
            name: "UTC".to_string(),
            standard_offset_secs: 0,
            dst_offset_secs: None,
            transitions: Vec::new(),
        }
    }

    pub fn validate(&mut self) -> Result<()> {
        let name = self.name.trim();
        if name.is_empty() || name.len() > 128 {
            return Err(MonarrError::Parse("invalid playout timezone name".into()));
        }
        self.name = name.to_string();
        validate_utc_offset(self.standard_offset_secs)?;
        if let Some(dst) = self.dst_offset_secs {
            validate_utc_offset(dst)?;
        }
        for t in &self.transitions {
            validate_utc_offset(t.offset_secs)?;
        }
        self.transitions.sort_by_key(|t| t.at_utc);
        self.transitions.dedup_by_key(|t| t.at_utc);
        Ok(())
    }

    pub fn offset_secs_at(&self, utc_secs: i64) -> i32 {
        let mut current = self.standard_offset_secs;
        for t in &self.transitions {
            if t.at_utc <= utc_secs {
                current = t.offset_secs;
            } else {
                break;
            }
        }
        current
    }

    pub fn is_dst_at(&self, utc_secs: i64) -> bool {
        self.dst_offset_secs
            .is_some_and(|dst| self.offset_secs_at(utc_secs) == dst)
    }

    pub fn format_local_rfc3339(&self, utc_secs: i64) -> Result<String> {
        let offset_secs = self.offset_secs_at(utc_secs);
        let dt = DateTime::<Utc>::from_timestamp(utc_secs, 0)
            .ok_or_else(|| MonarrError::Parse(format!("invalid UTC timestamp {utc_secs}")))?;
        let fixed = FixedOffset::east_opt(offset_secs)
            .ok_or_else(|| MonarrError::Parse(format!("invalid UTC offset {offset_secs}")))?;
        Ok(dt.with_timezone(&fixed).to_rfc3339())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlayoutSlotOrder {
    Ordered,
    SeededRandom { seed: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlayoutSourceItem {
    pub media_file_id: String,
    pub duration_secs: u64,
    #[serde(default)]
    pub is_filler: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlayoutPublishRequest {
    pub channel_id: String,
    pub source_id: String,
    pub expected_revision: Option<u64>,
    pub anchor_utc: i64,
    pub published_at_utc: i64,
    pub timezone: PlayoutTimezone,
    pub order: PlayoutSlotOrder,
    pub items: Vec<PlayoutSourceItem>,
    #[serde(default)]
    pub approved_filler_ids: Vec<String>,
    #[serde(default = "default_true")]
    pub loop_schedule: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlayoutSlot {
    pub slot_index: usize,
    pub offset_in_cycle_secs: u64,
    pub duration_secs: u64,
    pub media_file_id: String,
    pub catalog_item_id: String,
    pub title: String,
    pub is_filler: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlayoutScheduleRevision {
    pub revision: u64,
    pub channel_id: String,
    pub source_id: String,
    pub anchor_utc: i64,
    pub published_at_utc: i64,
    pub total_duration_secs: u64,
    pub loop_schedule: bool,
    pub timezone: PlayoutTimezone,
    pub order: PlayoutSlotOrder,
    pub slots: Vec<PlayoutSlot>,
    pub approved_filler_ids: Vec<String>,
    pub digest_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingPlayoutSwap {
    pub swap_at_utc: i64,
    pub revision: PlayoutScheduleRevision,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedChannelPlayout {
    pub channel_id: String,
    pub active: PlayoutScheduleRevision,
    pub pending: Option<PendingPlayoutSwap>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StagedPlayoutWrite {
    pub channel_id: String,
    pub target_revision: u64,
    pub base_revision: u64,
    pub staged_at_utc: i64,
    pub committed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlayoutGuideEntry {
    pub channel_id: String,
    pub revision: u64,
    pub slot_index: usize,
    pub start_utc: i64,
    pub stop_utc: i64,
    pub local_start_rfc3339: String,
    pub local_stop_rfc3339: String,
    pub timezone_name: String,
    pub timezone_offset_secs: i32,
    pub stop_timezone_offset_secs: i32,
    pub is_dst_at_start: bool,
    pub is_dst_at_stop: bool,
    pub title: String,
    pub is_filler: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlayoutMediaResolution {
    Primary {
        media_file_id: String,
        catalog_item_id: String,
        path: PathBuf,
    },
    ApprovedFiller {
        media_file_id: String,
        catalog_item_id: String,
        path: PathBuf,
        reason: String,
    },
    Held {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlayoutTuneResolution {
    pub channel_id: String,
    pub revision: u64,
    pub slot_index: usize,
    pub start_utc: i64,
    pub stop_utc: i64,
    pub offset_secs: u64,
    pub remaining_secs: u64,
    pub local_start_rfc3339: String,
    pub local_stop_rfc3339: String,
    pub local_at_rfc3339: String,
    pub timezone_name: String,
    pub timezone_offset_secs: i32,
    pub is_dst: bool,
    pub display_title: String,
    pub media: PlayoutMediaResolution,
}

/// Explicit verified media handoff for an authorized playout tune.
///
/// Pairs [`PlayoutTuneResolution`] with a read-only, identity-verified OS file
/// descriptor (`Primary` or `ApprovedFiller`) or `None` (`Held`), after
/// before/after revalidation against pinned target and schedule identity.
#[derive(Debug)]
pub struct PlayoutMediaHandoff {
    pub tune: PlayoutTuneResolution,
    pub source_id: String,
    pub revision_digest_sha256: String,
    pub descriptor: Option<File>,
}

impl PlayoutMediaHandoff {
    pub fn is_held(&self) -> bool {
        matches!(self.tune.media, PlayoutMediaResolution::Held { .. })
    }

    pub fn descriptor(&self) -> Option<&File> {
        self.descriptor.as_ref()
    }

    pub fn into_descriptor(self) -> Option<File> {
        self.descriptor
    }
}

fn default_true() -> bool {
    true
}

fn validate_utc_offset(offset_secs: i32) -> Result<()> {
    if !(-43_200..=50_400).contains(&offset_secs) {
        return Err(MonarrError::Parse(format!(
            "timezone offset {offset_secs}s out of valid range [-43200, 50400]"
        )));
    }
    Ok(())
}

fn validate_stable_id(raw: &str, label: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.contains("..") {
        return Err(MonarrError::Parse(format!("invalid {label} '{raw}'")));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        return Err(MonarrError::Parse(format!(
            "invalid characters in {label} '{raw}'"
        )));
    }
    Ok(trimmed.to_string())
}

fn playout_kv_key(channel_id: &str) -> String {
    format!("{PLAYOUT_KV_PREFIX}{channel_id}")
}

fn playout_staging_kv_key(channel_id: &str) -> String {
    format!("{PLAYOUT_STAGING_KV_PREFIX}{channel_id}")
}

fn splitmix64_next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn deterministic_slot_indices(len: usize, order: PlayoutSlotOrder) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..len).collect();
    if let PlayoutSlotOrder::SeededRandom { seed } = order {
        let mut state = seed;
        for i in (1..indices.len()).rev() {
            let j = (splitmix64_next(&mut state) as usize) % (i + 1);
            indices.swap(i, j);
        }
    }
    indices
}

fn compute_revision_digest(rev: &PlayoutScheduleRevision) -> Result<String> {
    #[derive(Serialize)]
    struct DigestPayload<'a> {
        revision: u64,
        channel_id: &'a str,
        source_id: &'a str,
        anchor_utc: i64,
        published_at_utc: i64,
        total_duration_secs: u64,
        loop_schedule: bool,
        timezone: &'a PlayoutTimezone,
        order: PlayoutSlotOrder,
        slots: &'a [PlayoutSlot],
        approved_filler_ids: &'a [String],
    }
    let payload = DigestPayload {
        revision: rev.revision,
        channel_id: &rev.channel_id,
        source_id: &rev.source_id,
        anchor_utc: rev.anchor_utc,
        published_at_utc: rev.published_at_utc,
        total_duration_secs: rev.total_duration_secs,
        loop_schedule: rev.loop_schedule,
        timezone: &rev.timezone,
        order: rev.order,
        slots: &rev.slots,
        approved_filler_ids: &rev.approved_filler_ids,
    };
    let bytes = serde_json::to_vec(&payload)
        .map_err(|e| MonarrError::Internal(format!("serialize playout digest payload: {e}")))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hex::encode(hasher.finalize()))
}

fn verify_revision_integrity(rev: &PlayoutScheduleRevision) -> Result<()> {
    let expected = compute_revision_digest(rev)?;
    if rev.digest_sha256 != expected {
        return Err(MonarrError::Policy(format!(
            "corrupted playout revision {} for channel '{}'",
            rev.revision, rev.channel_id
        )));
    }
    Ok(())
}

async fn ensure_channel_access(engine: &LiveTvEngine, channel_id: &str) -> Result<()> {
    if let Some(ch) = engine.db().get_livetv_channel(channel_id).await? {
        if !ch.enabled {
            return Err(MonarrError::Policy(format!(
                "channel '{channel_id}' is disabled"
            )));
        }
    }
    Ok(())
}

async fn ensure_source_access(engine: &LiveTvEngine, source_id: &str) -> Result<()> {
    if let Some(src) = engine.db().get_livetv_source(source_id).await? {
        if !src.enabled {
            return Err(MonarrError::Policy(format!(
                "virtual source '{source_id}' is disabled"
            )));
        }
        if !matches!(src.kind.as_str(), "monarr_virtual" | "custom") {
            return Err(MonarrError::Policy(format!(
                "source '{source_id}' kind '{}' is not a virtual playout source",
                src.kind
            )));
        }
    }
    Ok(())
}

fn is_safe_public_media_path(path: &Path) -> bool {
    path.is_absolute()
        && !path.components().any(|c| matches!(c, Component::ParentDir))
        && path.to_str().is_some_and(|s| {
            !s.split(['/', '\\']).any(|part| {
                matches!(
                    part.trim().to_ascii_lowercase().as_str(),
                    "adult" | "xxx" | "whisparr"
                )
            })
        })
}

fn validate_owned_path_under_roots(
    engine: &LiveTvEngine,
    file_path: &Path,
    item_root: &Path,
) -> Result<()> {
    if !is_safe_public_media_path(file_path) || !is_safe_public_media_path(item_root) {
        return Err(MonarrError::Policy(
            "media path or catalog root is outside public scope".into(),
        ));
    }
    let canon_root = item_root
        .canonicalize()
        .map_err(|e| MonarrError::Policy(format!("catalog root unavailable: {e}")))?;
    let canon_file = file_path
        .canonicalize()
        .map_err(|e| MonarrError::Policy(format!("media path unavailable: {e}")))?;
    if !file_path.starts_with(item_root) || !canon_file.starts_with(&canon_root) {
        return Err(MonarrError::Policy(
            "media path escapes its catalog root".into(),
        ));
    }

    let configured_roots = &engine.config().allowed_local_roots;
    if !configured_roots.is_empty() {
        let mut allowed_roots: Vec<PathBuf> = configured_roots
            .iter()
            .filter(|p| !p.as_os_str().is_empty())
            .cloned()
            .collect();
        allowed_roots.push(engine.movie_root().clone());
        allowed_roots.push(engine.tv_root().clone());
        if let Some(ref dvr_dir) = engine.config().dvr_output_dir {
            allowed_roots.push(dvr_dir.clone());
        }
        let in_allowed_root = allowed_roots
            .iter()
            .filter_map(|r| r.canonicalize().ok())
            .any(|r| canon_file.starts_with(&r));
        if !in_allowed_root {
            return Err(MonarrError::Policy(
                "media path is outside configured local roots".into(),
            ));
        }
    }
    Ok(())
}

async fn validate_owned_media_ref(
    engine: &LiveTvEngine,
    media_file_id: &str,
) -> Result<(monarr_db::MediaFileEntry, monarr_core::CatalogItem)> {
    let id = validate_stable_id(media_file_id, "media_file_id")?;
    let file = engine.db().verified_media_file(&id).await?.ok_or_else(|| {
        MonarrError::Policy(format!(
            "media_file '{id}' is missing, superseded, or failed identity verification"
        ))
    })?;
    let item = engine
        .db()
        .get_catalog_item(&file.catalog_item_id)
        .await?
        .ok_or_else(|| {
            MonarrError::Policy(format!(
                "catalog_item '{}' for media_file '{id}' is unavailable",
                file.catalog_item_id
            ))
        })?;
    item.kind.ensure_public_catalog()?;
    validate_owned_path_under_roots(engine, &file.path, &item.root_path)?;
    Ok((file, item))
}

async fn open_verified_owned_media_ref(
    engine: &LiveTvEngine,
    media_file_id: &str,
) -> Result<(monarr_db::MediaFileEntry, monarr_core::CatalogItem, File)> {
    let id = validate_stable_id(media_file_id, "media_file_id")?;
    let (file, handle) = engine
        .db()
        .open_verified_media_file(&id)
        .await?
        .ok_or_else(|| {
            MonarrError::Policy(format!(
                "media_file '{id}' is missing, superseded, or failed identity verification"
            ))
        })?;
    let item = engine
        .db()
        .get_catalog_item(&file.catalog_item_id)
        .await?
        .ok_or_else(|| {
            MonarrError::Policy(format!(
                "catalog_item '{}' for media_file '{id}' is unavailable",
                file.catalog_item_id
            ))
        })?;
    item.kind.ensure_public_catalog()?;
    validate_owned_path_under_roots(engine, &file.path, &item.root_path)?;
    Ok((file, item, handle))
}

fn find_slot_at_utc(
    rev: &PlayoutScheduleRevision,
    at_utc: i64,
) -> Option<(&PlayoutSlot, i64, i64)> {
    if rev.slots.is_empty() || rev.total_duration_secs == 0 || at_utc < rev.anchor_utc {
        return None;
    }
    let elapsed = u64::try_from(at_utc - rev.anchor_utc).ok()?;
    let (cycle_start_utc, offset_in_cycle) = if rev.loop_schedule {
        let cycle = elapsed / rev.total_duration_secs;
        let cycle_secs = i64::try_from(cycle.saturating_mul(rev.total_duration_secs)).ok()?;
        (
            rev.anchor_utc.checked_add(cycle_secs)?,
            elapsed % rev.total_duration_secs,
        )
    } else if elapsed < rev.total_duration_secs {
        (rev.anchor_utc, elapsed)
    } else {
        return None;
    };

    let idx = rev
        .slots
        .partition_point(|s| s.offset_in_cycle_secs <= offset_in_cycle)
        .saturating_sub(1);
    let slot = rev.slots.get(idx)?;
    let start_utc = cycle_start_utc.checked_add(i64::try_from(slot.offset_in_cycle_secs).ok()?)?;
    let stop_utc = start_utc.checked_add(i64::try_from(slot.duration_secs).ok()?)?;
    if at_utc >= start_utc && at_utc < stop_utc {
        Some((slot, start_utc, stop_utc))
    } else {
        None
    }
}

type LocalMediaValidationCache =
    HashMap<String, Option<(monarr_db::MediaFileEntry, monarr_core::CatalogItem)>>;

struct ResolvedSlotDisplay {
    title: String,
    is_filler: bool,
    media: PlayoutMediaResolution,
}

async fn lookup_validated_owned_media_ref(
    engine: &LiveTvEngine,
    media_file_id: &str,
    cache: Option<&mut LocalMediaValidationCache>,
) -> Option<(monarr_db::MediaFileEntry, monarr_core::CatalogItem)> {
    if let Some(cache_ref) = cache.as_ref() {
        if let Some(cached) = cache_ref.get(media_file_id) {
            return cached.clone();
        }
    }
    let resolved = validate_owned_media_ref(engine, media_file_id).await.ok();
    if let Some(cache_mut) = cache {
        cache_mut.insert(media_file_id.to_string(), resolved.clone());
    }
    resolved
}

async fn resolve_slot_media(
    engine: &LiveTvEngine,
    rev: &PlayoutScheduleRevision,
    slot: &PlayoutSlot,
    mut cache: Option<&mut LocalMediaValidationCache>,
) -> ResolvedSlotDisplay {
    if let Some((file, item)) =
        lookup_validated_owned_media_ref(engine, &slot.media_file_id, cache.as_deref_mut()).await
    {
        if file.catalog_item_id == slot.catalog_item_id && item.id == slot.catalog_item_id {
            return ResolvedSlotDisplay {
                title: slot.title.clone(),
                is_filler: slot.is_filler,
                media: PlayoutMediaResolution::Primary {
                    media_file_id: file.id,
                    catalog_item_id: item.id,
                    path: file.path,
                },
            };
        }
    }

    for filler_id in &rev.approved_filler_ids {
        if let Some((filler_file, filler_item)) =
            lookup_validated_owned_media_ref(engine, filler_id, cache.as_deref_mut()).await
        {
            return ResolvedSlotDisplay {
                title: FALLBACK_FILLER_TITLE.to_string(),
                is_filler: true,
                media: PlayoutMediaResolution::ApprovedFiller {
                    media_file_id: filler_file.id,
                    catalog_item_id: filler_item.id,
                    path: filler_file.path,
                    reason: "primary source missing or identity changed".to_string(),
                },
            };
        }
    }

    ResolvedSlotDisplay {
        title: FALLBACK_HELD_TITLE.to_string(),
        is_filler: false,
        media: PlayoutMediaResolution::Held {
            reason: "primary source and approved filler unavailable".to_string(),
        },
    }
}

async fn project_revision_window(
    engine: &LiveTvEngine,
    rev: &PlayoutScheduleRevision,
    window_start_utc: i64,
    window_end_utc: i64,
    media_cache: &mut LocalMediaValidationCache,
    out: &mut Vec<PlayoutGuideEntry>,
) -> Result<()> {
    ensure_source_access(engine, &rev.source_id).await?;
    if window_end_utc <= window_start_utc || rev.slots.is_empty() || rev.total_duration_secs == 0 {
        return Ok(());
    }
    let mut cursor = window_start_utc.max(rev.anchor_utc);
    while cursor < window_end_utc && out.len() < MAX_GUIDE_ENTRIES {
        let Some((slot, start_utc, raw_stop_utc)) = find_slot_at_utc(rev, cursor) else {
            break;
        };
        let stop_utc = raw_stop_utc.min(window_end_utc);
        if stop_utc <= start_utc {
            break;
        }
        let resolved = resolve_slot_media(engine, rev, slot, Some(media_cache)).await;
        out.push(PlayoutGuideEntry {
            channel_id: rev.channel_id.clone(),
            revision: rev.revision,
            slot_index: slot.slot_index,
            start_utc,
            stop_utc,
            local_start_rfc3339: rev.timezone.format_local_rfc3339(start_utc)?,
            local_stop_rfc3339: rev.timezone.format_local_rfc3339(stop_utc)?,
            timezone_name: rev.timezone.name.clone(),
            timezone_offset_secs: rev.timezone.offset_secs_at(start_utc),
            stop_timezone_offset_secs: rev.timezone.offset_secs_at(stop_utc),
            is_dst_at_start: rev.timezone.is_dst_at(start_utc),
            is_dst_at_stop: rev.timezone.is_dst_at(stop_utc),
            title: resolved.title,
            is_filler: resolved.is_filler,
        });
        cursor = stop_utc;
    }
    Ok(())
}

/// Load persisted channel playout state, verifying revision digests and holding
/// any uncommitted/stale staging record left by an interrupted write.
pub async fn load_channel_playout(
    engine: &LiveTvEngine,
    channel_id: &str,
) -> Result<Option<PersistedChannelPlayout>> {
    let channel_id = validate_stable_id(channel_id, "channel_id")?;
    let Some(raw) = engine.db().get_kv(&playout_kv_key(&channel_id)).await? else {
        return Ok(None);
    };
    let state: PersistedChannelPlayout = serde_json::from_value(raw)
        .map_err(|e| MonarrError::Database(format!("decode playout state: {e}")))?;
    if state.channel_id != channel_id {
        return Err(MonarrError::Policy("playout channel_id mismatch".into()));
    }
    verify_revision_integrity(&state.active)?;
    if let Some(ref pending) = state.pending {
        verify_revision_integrity(&pending.revision)?;
    }
    Ok(Some(state))
}

fn compute_pending_swap_at_utc(
    active: &PlayoutScheduleRevision,
    published_at_utc: i64,
    requested_anchor_utc: i64,
) -> Option<i64> {
    let (_, _, current_stop_utc) = find_slot_at_utc(active, published_at_utc)?;
    if current_stop_utc <= published_at_utc {
        return None;
    }
    if requested_anchor_utc <= current_stop_utc {
        return Some(current_stop_utc);
    }
    match find_slot_at_utc(active, requested_anchor_utc) {
        Some((_, start_utc, stop_utc)) => {
            if requested_anchor_utc == start_utc {
                Some(start_utc)
            } else {
                Some(stop_utc)
            }
        }
        None => Some(requested_anchor_utc),
    }
}

/// Publish a new immutable schedule revision for `req.channel_id`.
///
/// Validates all referenced owned media files and approved fillers, checks
/// `expected_revision` to hold stale writes, and schedules a program-boundary swap
/// when publishing mid-program on an active channel.
pub async fn publish_playout_revision(
    engine: &LiveTvEngine,
    mut req: PlayoutPublishRequest,
) -> Result<PersistedChannelPlayout> {
    let channel_id = validate_stable_id(&req.channel_id, "channel_id")?;
    let source_id = validate_stable_id(&req.source_id, "source_id")?;
    ensure_channel_access(engine, &channel_id).await?;
    ensure_source_access(engine, &source_id).await?;
    req.timezone.validate()?;

    if req.items.is_empty() || req.items.len() > MAX_PLAYOUT_SLOTS {
        return Err(MonarrError::Parse(format!(
            "playout items count {} must be within 1..={MAX_PLAYOUT_SLOTS}",
            req.items.len()
        )));
    }

    let mut validated_items = Vec::with_capacity(req.items.len());
    for item in &req.items {
        if item.duration_secs == 0 || item.duration_secs > MAX_SLOT_DURATION_SECS {
            return Err(MonarrError::Parse(format!(
                "slot duration {}s must be within 1..={MAX_SLOT_DURATION_SECS}",
                item.duration_secs
            )));
        }
        let (file, catalog) = validate_owned_media_ref(engine, &item.media_file_id).await?;
        validated_items.push((file, catalog, item.duration_secs, item.is_filler));
    }

    let mut validated_fillers = Vec::with_capacity(req.approved_filler_ids.len());
    for filler_id in &req.approved_filler_ids {
        let (file, _) = validate_owned_media_ref(engine, filler_id).await?;
        validated_fillers.push(file.id);
    }

    let order_indices = deterministic_slot_indices(validated_items.len(), req.order);
    let mut base_slots = Vec::with_capacity(order_indices.len());
    let mut offset_in_cycle_secs = 0u64;
    for (slot_index, idx) in order_indices.into_iter().enumerate() {
        let (file, catalog, duration_secs, is_filler) = &validated_items[idx];
        base_slots.push(PlayoutSlot {
            slot_index,
            offset_in_cycle_secs,
            duration_secs: *duration_secs,
            media_file_id: file.id.clone(),
            catalog_item_id: catalog.id.clone(),
            title: catalog.title.clone(),
            is_filler: *is_filler,
        });
        offset_in_cycle_secs = offset_in_cycle_secs
            .checked_add(*duration_secs)
            .ok_or_else(|| MonarrError::Parse("playout total duration overflow".into()))?;
    }

    let state_key = playout_kv_key(&channel_id);
    let staging_key = playout_staging_kv_key(&channel_id);
    let expected_revision = req.expected_revision;
    let anchor_utc = req.anchor_utc;
    let published_at_utc = req.published_at_utc;
    let timezone = req.timezone;
    let order = req.order;
    let loop_schedule = req.loop_schedule;

    // Atomically read, compare-and-swap on `expected_revision`, stage, and publish inside one SQLite TX.
    engine
        .db()
        .with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            let existing_raw_opt: Option<String> = {
                let mut stmt = tx
                    .prepare_cached("SELECT value_json FROM kv_settings WHERE key = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut rows = stmt
                    .query([&state_key])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                rows.next()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .map(|row| row.get(0))
                    .transpose()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
            };

            let existing = match existing_raw_opt {
                Some(raw_str) => {
                    let state: PersistedChannelPlayout = serde_json::from_str(&raw_str)
                        .map_err(|e| MonarrError::Database(format!("decode playout state: {e}")))?;
                    if state.channel_id != channel_id {
                        return Err(MonarrError::Policy("playout channel_id mismatch".into()));
                    }
                    verify_revision_integrity(&state.active)?;
                    if let Some(ref pending) = state.pending {
                        verify_revision_integrity(&pending.revision)?;
                    }
                    Some(state)
                }
                None => None,
            };

            let normalized_existing = existing.map(|mut state| {
                if let Some(pending) = state.pending.take() {
                    if published_at_utc >= pending.swap_at_utc {
                        state.active = pending.revision;
                    } else {
                        state.pending = Some(pending);
                    }
                }
                state
            });

            let current_highest_rev = normalized_existing.as_ref().map_or(0, |s| {
                s.pending
                    .as_ref()
                    .map_or(s.active.revision, |p| p.revision.revision)
            });

            if let Some(expected) = expected_revision {
                if expected != current_highest_rev {
                    return Err(MonarrError::Policy(format!(
                        "stale playout revision write held: expected {expected}, current {current_highest_rev}"
                    )));
                }
            }

            let staging_raw_opt: Option<String> = {
                let mut stmt = tx
                    .prepare_cached("SELECT value_json FROM kv_settings WHERE key = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut rows = stmt
                    .query([&staging_key])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                rows.next()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .map(|row| row.get(0))
                    .transpose()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
            };
            if let Some(staging_str) = staging_raw_opt {
                if let Ok(staged) = serde_json::from_str::<StagedPlayoutWrite>(&staging_str) {
                    if !staged.committed && staged.target_revision > current_highest_rev {
                        tracing::warn!(
                            channel_id = %channel_id,
                            staged_revision = staged.target_revision,
                            current_revision = current_highest_rev,
                            "clearing interrupted uncommitted playout staging marker during CAS publish"
                        );
                    }
                }
            }

            let next_revision = current_highest_rev + 1;
            let mut new_rev = PlayoutScheduleRevision {
                revision: next_revision,
                channel_id: channel_id.clone(),
                source_id,
                anchor_utc,
                published_at_utc,
                total_duration_secs: offset_in_cycle_secs,
                loop_schedule,
                timezone,
                order,
                slots: base_slots,
                approved_filler_ids: validated_fillers,
                digest_sha256: String::new(),
            };
            new_rev.digest_sha256 = compute_revision_digest(&new_rev)?;

            let next_state = match normalized_existing {
                Some(mut state) => {
                    if let Some(swap_at_utc) =
                        compute_pending_swap_at_utc(&state.active, published_at_utc, anchor_utc)
                    {
                        state.pending = Some(PendingPlayoutSwap {
                            swap_at_utc,
                            revision: new_rev,
                        });
                    } else {
                        state.active = new_rev;
                        state.pending = None;
                    }
                    state
                }
                None => PersistedChannelPlayout {
                    channel_id: channel_id.clone(),
                    active: new_rev,
                    pending: None,
                },
            };

            let committed_val = serde_json::to_value(StagedPlayoutWrite {
                channel_id: channel_id.clone(),
                target_revision: next_revision,
                base_revision: current_highest_rev,
                staged_at_utc: published_at_utc,
                committed: true,
            })
            .map_err(|e| MonarrError::Internal(format!("serialize playout staging commit: {e}")))?;
            let state_val = serde_json::to_value(&next_state)
                .map_err(|e| MonarrError::Internal(format!("serialize playout state: {e}")))?;

            Database::set_kv_tx(&tx, &staging_key, &committed_val)?;
            Database::set_kv_tx(&tx, &state_key, &state_val)?;
            tx.commit().map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(next_state)
        })
        .await
}

/// Project guide entries over `[window_start_utc, window_end_utc)` from the same
/// persisted schedule revision(s) used for tune/offset resolution.
pub async fn project_playout_guide(
    engine: &LiveTvEngine,
    channel_id: &str,
    window_start_utc: i64,
    window_end_utc: i64,
) -> Result<Vec<PlayoutGuideEntry>> {
    let channel_id = validate_stable_id(channel_id, "channel_id")?;
    ensure_channel_access(engine, &channel_id).await?;
    if window_end_utc <= window_start_utc {
        return Ok(Vec::new());
    }
    let Some(state) = load_channel_playout(engine, &channel_id).await? else {
        return Ok(Vec::new());
    };

    let mut out = Vec::new();
    let mut media_cache = LocalMediaValidationCache::new();
    match &state.pending {
        Some(pending) => {
            if window_start_utc < pending.swap_at_utc {
                project_revision_window(
                    engine,
                    &state.active,
                    window_start_utc,
                    window_end_utc.min(pending.swap_at_utc),
                    &mut media_cache,
                    &mut out,
                )
                .await?;
            }
            if window_end_utc > pending.swap_at_utc {
                project_revision_window(
                    engine,
                    &pending.revision,
                    window_start_utc.max(pending.swap_at_utc),
                    window_end_utc,
                    &mut media_cache,
                    &mut out,
                )
                .await?;
            }
        }
        None => {
            project_revision_window(
                engine,
                &state.active,
                window_start_utc,
                window_end_utc,
                &mut media_cache,
                &mut out,
            )
            .await?;
        }
    }
    Ok(out)
}

/// Resolve the active program, playback offset, timezone metadata, and verified
/// media (or approved filler / held fallback with no private path/title) at `at_utc`.
pub async fn resolve_playout_tune(
    engine: &LiveTvEngine,
    channel_id: &str,
    at_utc: i64,
) -> Result<PlayoutTuneResolution> {
    let channel_id = validate_stable_id(channel_id, "channel_id")?;
    ensure_channel_access(engine, &channel_id).await?;
    let state = load_channel_playout(engine, &channel_id)
        .await?
        .ok_or_else(|| MonarrError::NotFound(format!("no playout schedule for '{channel_id}'")))?;

    let rev = match &state.pending {
        Some(pending) if at_utc >= pending.swap_at_utc => &pending.revision,
        _ => &state.active,
    };
    ensure_source_access(engine, &rev.source_id).await?;

    let (slot, start_utc, stop_utc) = find_slot_at_utc(rev, at_utc).ok_or_else(|| {
        MonarrError::NotFound(format!(
            "no scheduled playout slot for '{channel_id}' at {at_utc}"
        ))
    })?;
    let offset_secs = u64::try_from(at_utc - start_utc).unwrap_or(0);
    let remaining_secs = u64::try_from(stop_utc - at_utc).unwrap_or(0);
    let local_start_rfc3339 = rev.timezone.format_local_rfc3339(start_utc)?;
    let local_stop_rfc3339 = rev.timezone.format_local_rfc3339(stop_utc)?;
    let local_at_rfc3339 = rev.timezone.format_local_rfc3339(at_utc)?;
    let timezone_offset_secs = rev.timezone.offset_secs_at(at_utc);
    let is_dst = rev.timezone.is_dst_at(at_utc);

    let resolved = resolve_slot_media(engine, rev, slot, None).await;
    Ok(PlayoutTuneResolution {
        channel_id,
        revision: rev.revision,
        slot_index: slot.slot_index,
        start_utc,
        stop_utc,
        offset_secs,
        remaining_secs,
        local_start_rfc3339,
        local_stop_rfc3339,
        local_at_rfc3339,
        timezone_name: rev.timezone.name.clone(),
        timezone_offset_secs,
        is_dst,
        display_title: resolved.title,
        media: resolved.media,
    })
}

fn verify_descriptor_matches_disk(file: &File, expected: &monarr_db::MediaFileEntry) -> Result<()> {
    let fd_meta = file
        .metadata()
        .map_err(|e| MonarrError::Policy(format!("playout descriptor metadata failed: {e}")))?;
    let disk_meta = expected
        .path
        .symlink_metadata()
        .map_err(|e| MonarrError::Policy(format!("playout path stat failed: {e}")))?;
    if !fd_meta.is_file()
        || !disk_meta.is_file()
        || expected.size_bytes == 0
        || fd_meta.len() != expected.size_bytes
        || disk_meta.len() != expected.size_bytes
    {
        return Err(MonarrError::Policy(
            "playout media target changed size or type during handoff".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (fd_meta.dev(), fd_meta.ino()) != (expected.dev, expected.ino)
            || (disk_meta.dev(), disk_meta.ino()) != (expected.dev, expected.ino)
        {
            return Err(MonarrError::Policy(
                "playout media target swapped inode during handoff".into(),
            ));
        }
    }
    Ok(())
}

async fn revalidate_pinned_schedule_slot(
    engine: &LiveTvEngine,
    tune: &PlayoutTuneResolution,
    pinned_source_id: &str,
    pinned_digest: &str,
    at_utc: i64,
    expected_primary_media: Option<(&str, &str)>,
    expected_filler_id: Option<&str>,
) -> Result<()> {
    ensure_channel_access(engine, &tune.channel_id).await?;
    let state = load_channel_playout(engine, &tune.channel_id)
        .await?
        .ok_or_else(|| MonarrError::Policy("playout schedule disappeared during handoff".into()))?;
    let rev = match &state.pending {
        Some(pending) if at_utc >= pending.swap_at_utc => &pending.revision,
        _ => &state.active,
    };
    ensure_source_access(engine, &rev.source_id).await?;
    if rev.revision != tune.revision
        || rev.digest_sha256 != pinned_digest
        || rev.source_id != pinned_source_id
    {
        return Err(MonarrError::Policy(
            "playout schedule revision changed during handoff".into(),
        ));
    }
    let (slot, start_utc, stop_utc) = find_slot_at_utc(rev, at_utc)
        .ok_or_else(|| MonarrError::Policy("playout slot missing during handoff".into()))?;
    if slot.slot_index != tune.slot_index
        || start_utc != tune.start_utc
        || stop_utc != tune.stop_utc
    {
        return Err(MonarrError::Policy(
            "playout slot boundary changed during handoff".into(),
        ));
    }
    if let Some((media_id, catalog_id)) = expected_primary_media {
        if slot.media_file_id != media_id || slot.catalog_item_id != catalog_id {
            return Err(MonarrError::Policy(
                "playout slot media identity changed during handoff".into(),
            ));
        }
    }
    if let Some(filler_id) = expected_filler_id {
        if !rev.approved_filler_ids.iter().any(|id| id == filler_id) {
            return Err(MonarrError::Policy(
                "playout approved filler list changed during handoff".into(),
            ));
        }
    }
    Ok(())
}

/// Perform an explicit media playout handoff on top of [`resolve_playout_tune`].
///
/// Opens a read-only, identity-verified OS file descriptor for an authorized
/// `Primary` or `ApprovedFiller` resolution, revalidating channel/source access,
/// root confinement, pinned target identity, and schedule revision identity both
/// before and after opening the descriptor so a source swap cannot deliver
/// substituted bytes. Returns `descriptor: None` for `Held` resolutions.
pub async fn handoff_playout_tune(
    engine: &LiveTvEngine,
    channel_id: &str,
    at_utc: i64,
) -> Result<PlayoutMediaHandoff> {
    let tune = resolve_playout_tune(engine, channel_id, at_utc).await?;
    let state = load_channel_playout(engine, &tune.channel_id)
        .await?
        .ok_or_else(|| MonarrError::NotFound(format!("no playout schedule for '{channel_id}'")))?;
    let rev = match &state.pending {
        Some(pending) if at_utc >= pending.swap_at_utc => &pending.revision,
        _ => &state.active,
    };
    ensure_channel_access(engine, &tune.channel_id).await?;
    ensure_source_access(engine, &rev.source_id).await?;
    let pinned_source_id = rev.source_id.clone();
    let pinned_digest = rev.digest_sha256.clone();
    let approved_filler_ids = rev.approved_filler_ids.clone();

    if rev.revision != tune.revision {
        return Err(MonarrError::Policy(
            "playout schedule revision changed before handoff".into(),
        ));
    }

    if let PlayoutMediaResolution::Primary {
        ref media_file_id,
        ref catalog_item_id,
        ref path,
    } = tune.media
    {
        if let Ok((file, item, fd)) = open_verified_owned_media_ref(engine, media_file_id).await {
            if file.catalog_item_id == *catalog_item_id
                && item.id == *catalog_item_id
                && file.path == *path
            {
                verify_descriptor_matches_disk(&fd, &file)?;
                revalidate_pinned_schedule_slot(
                    engine,
                    &tune,
                    &pinned_source_id,
                    &pinned_digest,
                    at_utc,
                    Some((media_file_id, catalog_item_id)),
                    None,
                )
                .await?;
                verify_descriptor_matches_disk(&fd, &file)?;
                return Ok(PlayoutMediaHandoff {
                    tune,
                    source_id: pinned_source_id,
                    revision_digest_sha256: pinned_digest,
                    descriptor: Some(fd),
                });
            }
        }
    }

    if let PlayoutMediaResolution::ApprovedFiller {
        ref media_file_id,
        ref catalog_item_id,
        ref path,
        ..
    } = tune.media
    {
        if let Ok((file, item, fd)) = open_verified_owned_media_ref(engine, media_file_id).await {
            if file.catalog_item_id == *catalog_item_id
                && item.id == *catalog_item_id
                && file.path == *path
            {
                verify_descriptor_matches_disk(&fd, &file)?;
                revalidate_pinned_schedule_slot(
                    engine,
                    &tune,
                    &pinned_source_id,
                    &pinned_digest,
                    at_utc,
                    None,
                    Some(media_file_id),
                )
                .await?;
                verify_descriptor_matches_disk(&fd, &file)?;
                return Ok(PlayoutMediaHandoff {
                    tune,
                    source_id: pinned_source_id,
                    revision_digest_sha256: pinned_digest,
                    descriptor: Some(fd),
                });
            }
        }
    }

    for filler_id in &approved_filler_ids {
        if let Ok((filler_file, filler_item, fd)) =
            open_verified_owned_media_ref(engine, filler_id).await
        {
            verify_descriptor_matches_disk(&fd, &filler_file)?;
            let fallback_tune = PlayoutTuneResolution {
                display_title: FALLBACK_FILLER_TITLE.to_string(),
                media: PlayoutMediaResolution::ApprovedFiller {
                    media_file_id: filler_file.id.clone(),
                    catalog_item_id: filler_item.id,
                    path: filler_file.path.clone(),
                    reason: "primary source missing or identity changed".to_string(),
                },
                ..tune
            };
            revalidate_pinned_schedule_slot(
                engine,
                &fallback_tune,
                &pinned_source_id,
                &pinned_digest,
                at_utc,
                None,
                Some(filler_id),
            )
            .await?;
            verify_descriptor_matches_disk(&fd, &filler_file)?;
            return Ok(PlayoutMediaHandoff {
                tune: fallback_tune,
                source_id: pinned_source_id,
                revision_digest_sha256: pinned_digest,
                descriptor: Some(fd),
            });
        }
    }

    let held_tune = PlayoutTuneResolution {
        display_title: FALLBACK_HELD_TITLE.to_string(),
        media: PlayoutMediaResolution::Held {
            reason: "primary source and approved filler unavailable".to_string(),
        },
        ..tune
    };
    revalidate_pinned_schedule_slot(
        engine,
        &held_tune,
        &pinned_source_id,
        &pinned_digest,
        at_utc,
        None,
        None,
    )
    .await?;
    Ok(PlayoutMediaHandoff {
        tune: held_tune,
        source_id: pinned_source_id,
        revision_digest_sha256: pinned_digest,
        descriptor: None,
    })
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PlayoutStreamOutput {
    MpegTs,
    WebFmp4 {
        mode_transcode: bool,
        hw_accel: HwAccelMode,
    },
}

/// Shared guide projection combining XMLTV/Dummy EPG channels with persisted virtual
/// `tunarr.playout` channels from the same published revision used for tuning.
pub(crate) async fn resolve_epg_programmes_with_playout(
    engine: &LiveTvEngine,
    channels: &[LiveTvChannelRow],
    window_start_utc: i64,
    window_end_utc: i64,
    limit: usize,
) -> Result<(
    HashMap<String, Vec<LiveTvEpgProgrammeRow>>,
    HashMap<String, u64>,
)> {
    let mut prog_map = crate::epg::resolve_programmes_for_channels(
        engine.db(),
        channels,
        window_start_utc,
        window_end_utc,
        limit,
    )
    .await?;
    let mut playout_revisions = HashMap::new();
    let now_utc = Utc::now().timestamp();

    for ch in channels {
        match load_channel_playout(engine, &ch.id).await {
            Ok(None) => continue,
            Ok(Some(state)) => {
                let active_rev = match &state.pending {
                    Some(pending) if now_utc >= pending.swap_at_utc => pending.revision.revision,
                    _ => state.active.revision,
                };
                match project_playout_guide(engine, &ch.id, window_start_utc, window_end_utc).await
                {
                    Ok(entries) => {
                        let epg_chan_id =
                            ch.epg_channel_id.clone().unwrap_or_else(|| ch.id.clone());
                        let projected: Vec<LiveTvEpgProgrammeRow> = entries
                            .into_iter()
                            .take(limit)
                            .enumerate()
                            .map(|(idx, e)| LiveTvEpgProgrammeRow {
                                id: i64::try_from(e.revision)
                                    .unwrap_or(1)
                                    .saturating_mul(1_000_000)
                                    .saturating_add(i64::try_from(idx).unwrap_or(0)),
                                epg_channel_id: epg_chan_id.clone(),
                                start_utc: e.start_utc,
                                stop_utc: e.stop_utc,
                                title: e.title,
                                subtitle: Some(format!(
                                    "{} ({}, rev {})",
                                    e.local_start_rfc3339, e.timezone_name, e.revision
                                )),
                                description: None,
                                category: Some(if e.is_filler {
                                    "Intermission".into()
                                } else {
                                    "Playout".into()
                                }),
                                icon_url_hint: None,
                                season_num: None,
                                episode_num: None,
                                catchup_id: None,
                                flags: i64::from(e.is_dst_at_start),
                            })
                            .collect();
                        playout_revisions.insert(ch.id.clone(), active_rev);
                        prog_map.insert(ch.id.clone(), projected);
                    }
                    Err(_) => {
                        // Fail-closed: hold and conceal any cached programme metadata when inaccessible.
                        playout_revisions.insert(ch.id.clone(), active_rev);
                        prog_map.insert(ch.id.clone(), Vec::new());
                    }
                }
            }
            Err(_) => {
                prog_map.insert(ch.id.clone(), Vec::new());
            }
        }
    }

    Ok((prog_map, playout_revisions))
}

struct PlayoutStreamState {
    reader: ReaderStream<ChildStdout>,
    _child: Child,
    _permit: AdmissionPermit,
}

fn attach_playout_headers(headers: &mut axum::http::HeaderMap, tune: &PlayoutTuneResolution) {
    if let Ok(hv) = HeaderValue::from_str(&tune.revision.to_string()) {
        headers.insert("x-monarr-playout-revision", hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&tune.slot_index.to_string()) {
        headers.insert("x-monarr-playout-slot", hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&tune.offset_secs.to_string()) {
        headers.insert("x-monarr-playout-offset", hv);
    }
}

fn build_playout_ffmpeg_args(
    input: &str,
    offset_secs: u64,
    remaining_secs: u64,
    output: PlayoutStreamOutput,
) -> Vec<String> {
    match output {
        PlayoutStreamOutput::MpegTs => {
            let mut args = vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-fflags".into(),
                "+genpts+discardcorrupt".into(),
            ];
            if offset_secs > 0 {
                args.extend(["-ss".into(), offset_secs.to_string()]);
            }
            args.extend(["-re".into(), "-i".into(), input.to_string()]);
            if remaining_secs > 0 {
                args.extend(["-t".into(), remaining_secs.to_string()]);
            }
            args.extend([
                "-map".into(),
                "0:v:0?".into(),
                "-map".into(),
                "0:a:0?".into(),
                "-c".into(),
                "copy".into(),
                "-f".into(),
                "mpegts".into(),
                "pipe:1".into(),
            ]);
            args
        }
        PlayoutStreamOutput::WebFmp4 {
            mode_transcode,
            hw_accel,
        } => {
            let mode = if mode_transcode { "transcode" } else { "remux" };
            let mut args = build_live_fmp4_args(input, mode, hw_accel);
            args.retain(|a| a != "-nostdin");
            if let Some(pos) = args.iter().position(|a| a == "-i") {
                args.insert(pos, "-re".to_string());
            }
            if offset_secs > 0 {
                if let Some(pos) = args.iter().position(|a| a == "-i") {
                    args.splice(pos..pos, ["-ss".to_string(), offset_secs.to_string()]);
                }
            }
            if remaining_secs > 0 {
                if let Some(pos) = args.iter().position(|a| a == input) {
                    args.splice(
                        (pos + 1)..(pos + 1),
                        ["-t".to_string(), remaining_secs.to_string()],
                    );
                }
            }
            args
        }
    }
}

/// Prepare the first complete packet group before committing HTTP headers.
/// The stream retains the existing admission lease and verified descriptor,
/// produces one group per pull and advances according to its media clock.
#[cfg(unix)]
async fn native_playout_body(
    fd: &File,
    offset: u64,
    remaining: u64,
    transcode: bool,
    permit: AdmissionPermit,
) -> std::io::Result<std::result::Result<Body, AdmissionPermit>> {
    use std::io::{Error, Seek};
    use std::os::unix::fs::FileExt;
    use std::time::Duration;
    use tokio::time::{sleep_until, timeout, Instant};
    let mut header = [0u8; 8];
    if fd.read_exact_at(&mut header, 0).is_err()
        || (&header[4..] != b"ftyp" && header[..4] != [0x1a, 0x45, 0xdf, 0xa3])
    {
        return Ok(Err(permit));
    }
    let input = fd.try_clone()?;
    let prepare = tokio::task::spawn_blocking(move || {
        let start = || {
            let mut player =
                crate::transport::playout::Tune::open(input, offset, remaining, transcode).ok()?;
            let first = player.next_chunk().ok()??;
            Some((player, first))
        };
        (start(), permit)
    });
    let (prepared, permit) = timeout(Duration::from_secs(15), prepare)
        .await
        .map_err(Error::other)?
        .map_err(Error::other)?;
    let Some((player, first)) = prepared else {
        // try_clone shares the kernel file offset. Reset it for the compatibility path.
        let mut borrowed = fd;
        borrowed.rewind()?;
        return Ok(Err(permit));
    };
    let start = Instant::now();
    let deadline = (remaining != 0).then(|| start + Duration::from_secs(remaining));
    let stream = futures::stream::try_unfold(
        (player, Some(first), permit),
        move |(mut player, first, mut permit)| async move {
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Ok::<_, Error>(None);
            }
            let (delay, data) = if let Some(chunk) = first {
                chunk
            } else {
                let read = tokio::task::spawn_blocking(move || {
                    let next = player.next_chunk();
                    (player, next, permit)
                });
                let idle = Instant::now() + Duration::from_secs(60);
                let until = deadline.map_or(idle, |end| end.min(idle));
                let (next_player, next, next_permit) =
                    match tokio::time::timeout_at(until, read).await {
                        Err(_) if deadline == Some(until) => return Ok(None),
                        result => result.map_err(Error::other)?.map_err(Error::other)?,
                    };
                player = next_player;
                permit = next_permit;
                let Some(chunk) = next.map_err(Error::other)? else {
                    return Ok::<_, Error>(None);
                };
                chunk
            };
            // The media clock is relative to the original start, independent
            // of how long each read, encode or previous sleep actually took.
            let at = start + delay;
            if deadline.is_some_and(|end| at >= end) {
                return Ok(None);
            }
            sleep_until(at).await;
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Ok(None);
            }
            Ok(Some((Bytes::from(data), (player, None, permit))))
        },
    );
    Ok(Ok(Body::from_stream(stream)))
}

/// If `channel` has a persisted virtual `tunarr.playout` schedule, resolve its active
/// revision at current UTC time and stream its verified open descriptor
/// (or fail closed with `503` when held/disabled). Returns `None` for normal hub channels.
pub(crate) async fn try_open_playout_stream_response(
    engine: &LiveTvEngine,
    channel: &LiveTvChannelRow,
    output: PlayoutStreamOutput,
    head_only: bool,
) -> Option<Response> {
    let state = match load_channel_playout(engine, &channel.id).await {
        Ok(Some(s)) => s,
        Ok(None) => return None,
        Err(_) => {
            return Some(
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "channel schedule currently unavailable",
                )
                    .into_response(),
            );
        }
    };
    let _ = state;
    let now_utc = Utc::now().timestamp();
    if head_only {
        return Some(
            match resolve_playout_tune(engine, &channel.id, now_utc).await {
                Ok(tune) if !matches!(tune.media, PlayoutMediaResolution::Held { .. }) => {
                    let mut resp = Response::new(Body::empty());
                    *resp.status_mut() = StatusCode::OK;
                    match output {
                        PlayoutStreamOutput::MpegTs => {
                            crate::protocols::hdhr::set_live_stream_headers(resp.headers_mut());
                        }
                        PlayoutStreamOutput::WebFmp4 { .. } => {
                            resp.headers_mut().insert(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("video/mp4"),
                            );
                            resp.headers_mut().insert(
                                header::CACHE_CONTROL,
                                HeaderValue::from_static("no-store"),
                            );
                            resp.headers_mut()
                                .insert("x-accel-buffering", HeaderValue::from_static("no"));
                        }
                    }
                    attach_playout_headers(resp.headers_mut(), &tune);
                    resp
                }
                _ => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "channel schedule currently off air",
                )
                    .into_response(),
            },
        );
    }

    let handoff = match handoff_playout_tune(engine, &channel.id, now_utc).await {
        Ok(h) => h,
        Err(_) => {
            return Some(
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "channel schedule currently unavailable",
                )
                    .into_response(),
            );
        }
    };

    let Some(fd) = handoff.descriptor else {
        return Some(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "channel schedule currently off air",
            )
                .into_response(),
        );
    };

    #[cfg(not(unix))]
    {
        drop(fd);
        return Some(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "verified descriptor playout requires unix",
            )
                .into_response(),
        );
    }

    #[cfg(unix)]
    {
        if matches!(
            output,
            PlayoutStreamOutput::WebFmp4 {
                mode_transcode: true,
                ..
            }
        ) && engine.memory().pressure_level() != MemoryPressureLevel::Normal
        {
            return Some(
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "blocking transcode playback under Soft/Hard memory pressure",
                )
                    .into_response(),
            );
        }
        let permit = match engine.admission().acquire_ffmpeg().await {
            Ok(p) => p,
            Err(e) => {
                return Some((StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response());
            }
        };

        let transcode = matches!(
            output,
            PlayoutStreamOutput::WebFmp4 {
                mode_transcode: true,
                ..
            }
        );
        let hardware = matches!(output, PlayoutStreamOutput::WebFmp4 { mode_transcode: true, hw_accel } if !matches!(hw_accel, HwAccelMode::None));
        let permit = if !hardware {
            match native_playout_body(
                &fd,
                handoff.tune.offset_secs,
                handoff.tune.remaining_secs,
                transcode,
                permit,
            )
            .await
            {
                Ok(Ok(body)) => {
                    let mut resp = if matches!(output, PlayoutStreamOutput::MpegTs) {
                        let mut response = Response::new(body);
                        crate::protocols::hdhr::set_live_stream_headers(response.headers_mut());
                        response
                    } else if transcode {
                        let mut response = Response::new(body);
                        crate::proxy::web_player::set_fmp4_stream_headers(response.headers_mut());
                        response
                    } else {
                        crate::proxy::web_player::virtual_web_response(
                            &engine.config().ffmpeg_bin,
                            body,
                        )
                        .await
                    };
                    attach_playout_headers(resp.headers_mut(), &handoff.tune);
                    return Some(resp);
                }
                Ok(Err(permit)) => permit,
                Err(_) => {
                    return Some(
                        (StatusCode::BAD_GATEWAY, "unable to prepare local TV stream")
                            .into_response(),
                    )
                }
            }
        } else {
            permit
        };

        let args = build_playout_ffmpeg_args(
            "/dev/fd/0",
            handoff.tune.offset_secs,
            handoff.tune.remaining_secs,
            output,
        );
        tracing::debug!(
            bin = %engine.config().ffmpeg_bin,
            argv = ?redact_ffmpeg_argv(&args),
            revision = handoff.tune.revision,
            offset_secs = handoff.tune.offset_secs,
            "spawning virtual playout ffmpeg pipeline"
        );
        let mut cmd = crate::dvr::sanitized_ffmpeg_command(&engine.config().ffmpeg_bin);
        cmd.args(&args)
            .stdin(Stdio::from(fd))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Some(
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "ffmpeg binary unavailable for virtual playout",
                    )
                        .into_response(),
                );
            }
            Err(e) => {
                return Some((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response());
            }
        };
        let mut stderr_pipe = child.stderr.take();
        let stderr_tail =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::with_capacity(4096)));
        let tail_clone = std::sync::Arc::clone(&stderr_tail);
        let stderr_task = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            if let Some(ref mut err) = stderr_pipe {
                let mut buf = [0u8; 1024];
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut g) = tail_clone.lock() {
                        if g.len() + n > 4096 {
                            let drop_n = (g.len() + n - 4096).min(g.len());
                            g.drain(0..drop_n);
                        }
                        g.extend_from_slice(&buf[..n]);
                    }
                }
            }
        });
        let Some(stdout) = child.stdout.take() else {
            stderr_task.abort();
            return Some(
                (StatusCode::INTERNAL_SERVER_ERROR, "ffmpeg stdout missing").into_response(),
            );
        };
        let mut reader = ReaderStream::with_capacity(stdout, 64 * 1024);
        // Probe first output chunk before sending 200 OK so immediate ffmpeg failures return 502
        // with redacted stderr diagnostics instead of a silent 0-byte 200 OK (LTV-05).
        let first_chunk =
            match tokio::time::timeout(std::time::Duration::from_secs(5), reader.next()).await {
                Ok(Some(Ok(bytes))) if !bytes.is_empty() => bytes,
                _ => {
                    let _ = child.kill().await;
                    let _ =
                        tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await;
                    let _ =
                        tokio::time::timeout(std::time::Duration::from_millis(200), stderr_task)
                            .await;
                    let raw = stderr_tail
                        .lock()
                        .map(|g| String::from_utf8_lossy(&g).into_owned())
                        .unwrap_or_default();
                    let snippet = monarr_core::redact_url_secrets(raw.trim());
                    let msg = if snippet.is_empty() {
                        "virtual playout ffmpeg produced no output".to_string()
                    } else {
                        format!(
                            "virtual playout ffmpeg failed: {}",
                            snippet.chars().take(320).collect::<String>()
                        )
                    };
                    return Some((StatusCode::BAD_GATEWAY, msg).into_response());
                }
            };
        let state = PlayoutStreamState {
            reader,
            _child: child,
            _permit: permit,
        };
        let stream: Pin<Box<dyn Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send>> =
            Box::pin(futures::stream::unfold(
                (Some(first_chunk), state, stderr_task),
                |(first, mut st, err_h)| async move {
                    if let Some(chunk) = first {
                        return Some((Ok(chunk), (None, st, err_h)));
                    }
                    match tokio::time::timeout(std::time::Duration::from_secs(60), st.reader.next())
                        .await
                    {
                        Ok(Some(Ok(bytes))) => Some((Ok(bytes), (None, st, err_h))),
                        Ok(Some(Err(_))) | Ok(None) | Err(_) => {
                            err_h.abort();
                            None
                        }
                    }
                },
            ));
        let mut resp = Response::new(Body::from_stream(stream));
        *resp.status_mut() = StatusCode::OK;
        match output {
            PlayoutStreamOutput::MpegTs => {
                crate::protocols::hdhr::set_live_stream_headers(resp.headers_mut());
            }
            PlayoutStreamOutput::WebFmp4 { .. } => {
                resp.headers_mut()
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
                resp.headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                resp.headers_mut()
                    .insert("x-accel-buffering", HeaderValue::from_static("no"));
            }
        }
        attach_playout_headers(resp.headers_mut(), &handoff.tune);
        Some(resp)
    }
}

async fn conceal_revision_slots(
    engine: &LiveTvEngine,
    rev: &mut PlayoutScheduleRevision,
    cache: &mut LocalMediaValidationCache,
) {
    let rev_snapshot = rev.clone();
    for slot in &mut rev.slots {
        let resolved = resolve_slot_media(engine, &rev_snapshot, slot, Some(cache)).await;
        slot.title = resolved.title;
        slot.is_filler = resolved.is_filler;
        if !matches!(resolved.media, PlayoutMediaResolution::Primary { .. }) {
            slot.media_file_id.clear();
            slot.catalog_item_id.clear();
        }
    }
}

/// Sanitized schedule metadata view concealing missing, disabled, or restricted item titles.
pub(crate) async fn sanitized_playout_status_json(
    engine: &LiveTvEngine,
    channel_id: &str,
) -> Result<Option<serde_json::Value>> {
    let channel_id = validate_stable_id(channel_id, "channel_id")?;
    ensure_channel_access(engine, &channel_id).await?;
    let Some(mut state) = load_channel_playout(engine, &channel_id).await? else {
        return Ok(None);
    };
    ensure_source_access(engine, &state.active.source_id).await?;
    let mut cache = LocalMediaValidationCache::new();
    conceal_revision_slots(engine, &mut state.active, &mut cache).await;
    if let Some(ref mut pending) = state.pending {
        ensure_source_access(engine, &pending.revision.source_id).await?;
        conceal_revision_slots(engine, &mut pending.revision, &mut cache).await;
    }
    serde_json::to_value(&state)
        .map(Some)
        .map_err(|e| MonarrError::Internal(e.to_string()))
}

#[cfg(test)]
pub(crate) mod decode_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{CatalogItem, EventBus, LiveTvModuleConfig, MediaKind, SecretVault};
    use monarr_db::livetv::LiveTvChannelRow;
    use monarr_db::{Database, MediaFileEntry};
    use monarr_kernel::{
        ContainerMemoryBudget, HttpClientPool, MemoryPressureMonitor, SharedAdmissionController,
        MIB,
    };
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn open_test_engine(dir: &Path) -> LiveTvEngine {
        let db = Database::open(&dir.join("monarr.db")).unwrap();
        let vault = SecretVault::from_raw_key([0x42; 32]);
        let http = HttpClientPool::new().unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
        let admission = SharedAdmissionController::new(&budget);
        let memory = Arc::new(MemoryPressureMonitor::new(budget));
        let events = EventBus::default();
        LiveTvEngine::new(
            LiveTvModuleConfig::default(),
            dir.to_path_buf(),
            db,
            vault,
            http,
            admission,
            memory,
            events,
        )
    }

    async fn register_owned_file(
        db: &Database,
        root: &Path,
        item_id: &str,
        title: &str,
        filename: &str,
        contents: &[u8],
    ) -> (MediaFileEntry, PathBuf) {
        let path = root.join(filename);
        fs::write(&path, contents).unwrap();
        let now = Utc::now();
        let item = CatalogItem {
            id: item_id.to_string(),
            kind: MediaKind::Movie,
            title: title.to_string(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root.to_path_buf(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let file = MediaFileEntry::discovered(item_id, path.clone(), &fs::metadata(&path).unwrap());
        db.register_discovered_media(&[item], vec![file.clone()])
            .await
            .unwrap();
        (file, path)
    }

    #[tokio::test]
    async fn playout_persists_reopens_mid_program_across_dst_and_agrees_with_guide() {
        let dir = tempdir().unwrap();
        let engine = open_test_engine(dir.path());
        let (f1, _) = register_owned_file(
            engine.db(),
            dir.path(),
            "movie-1",
            "Public Feature One",
            "feature1.mkv",
            b"feature-one-bytes",
        )
        .await;
        let (f2, _) = register_owned_file(
            engine.db(),
            dir.path(),
            "movie-2",
            "Public Feature Two",
            "feature2.mkv",
            b"feature-two-bytes",
        )
        .await;

        // Spring-forward DST transition at 2026-03-08T07:00:00Z (-05:00 -> -04:00).
        let anchor_utc = 1_772_949_600; // 2026-03-08T06:00:00Z (01:00 EST)
        let dst_at_utc = 1_772_953_200; // 2026-03-08T07:00:00Z (03:00 EDT)
        let tz = PlayoutTimezone {
            name: "America/New_York".into(),
            standard_offset_secs: -18_000,
            dst_offset_secs: Some(-14_400),
            transitions: vec![TimezoneTransition {
                at_utc: dst_at_utc,
                offset_secs: -14_400,
            }],
        };

        let published = engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "virtual-1".into(),
                source_id: "monarr-virtual-main".into(),
                expected_revision: Some(0),
                anchor_utc,
                published_at_utc: anchor_utc,
                timezone: tz,
                order: PlayoutSlotOrder::Ordered,
                items: vec![
                    PlayoutSourceItem {
                        media_file_id: f1.id.clone(),
                        duration_secs: 5400, // 90m: spans 06:00Z..07:30Z across DST!
                        is_filler: false,
                    },
                    PlayoutSourceItem {
                        media_file_id: f2.id.clone(),
                        duration_secs: 3600,
                        is_filler: false,
                    },
                ],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();
        assert_eq!(published.active.revision, 1);
        drop(engine);

        // Reopen real SQLite DB mid-program after DST transition (07:15:00Z = +4500s into slot 0).
        let reopened = open_test_engine(dir.path());
        let tune_utc = dst_at_utc + 900;
        let tune = reopened
            .resolve_playout_tune("virtual-1", tune_utc)
            .await
            .unwrap();
        let guide = reopened
            .project_playout_guide("virtual-1", anchor_utc, anchor_utc + 9000)
            .await
            .unwrap();

        assert_eq!(tune.revision, 1);
        assert_eq!(tune.slot_index, 0);
        assert_eq!(tune.offset_secs, 4500);
        assert_eq!(tune.remaining_secs, 900);
        assert_eq!(tune.timezone_offset_secs, -14_400);
        assert!(tune.is_dst);
        assert!(tune.local_start_rfc3339.ends_with("-05:00"));
        assert!(tune.local_stop_rfc3339.ends_with("-04:00"));
        assert!(tune.local_at_rfc3339.ends_with("-04:00"));

        assert_eq!(guide.len(), 2);
        assert_eq!(guide[0].revision, tune.revision);
        assert_eq!(guide[0].slot_index, tune.slot_index);
        assert_eq!(guide[0].start_utc, tune.start_utc);
        assert_eq!(guide[0].stop_utc, tune.stop_utc);
        assert_eq!(guide[0].title, tune.display_title);
        assert!(!guide[0].is_dst_at_start);
        assert!(guide[0].is_dst_at_stop);
    }

    #[tokio::test]
    async fn playout_swaps_revision_at_program_boundary_and_holds_stale_writes() {
        let dir = tempdir().unwrap();
        let engine = open_test_engine(dir.path());
        let (f1, _) = register_owned_file(
            engine.db(),
            dir.path(),
            "m1",
            "Slot A",
            "a.mkv",
            b"slot-a-bytes",
        )
        .await;
        let (f2, _) = register_owned_file(
            engine.db(),
            dir.path(),
            "m2",
            "Slot B",
            "b.mkv",
            b"slot-b-bytes",
        )
        .await;

        let t0 = 1_772_949_600;
        engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-swap".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(0),
                anchor_utc: t0,
                published_at_utc: t0,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f1.id.clone(),
                    duration_secs: 1800,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();

        // Publish revision 2 mid-program (at t0 + 600); must schedule swap at t0 + 1800.
        let state = engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-swap".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(1),
                anchor_utc: t0 + 1800,
                published_at_utc: t0 + 600,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f2.id.clone(),
                    duration_secs: 1800,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();
        assert_eq!(state.active.revision, 1);
        assert_eq!(state.pending.as_ref().unwrap().swap_at_utc, t0 + 1800);
        assert_eq!(state.pending.as_ref().unwrap().revision.revision, 2);

        // Stale write with expected_revision = 1 must be held.
        let stale_err = engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-swap".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(1),
                anchor_utc: t0 + 1800,
                published_at_utc: t0 + 700,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f1.id.clone(),
                    duration_secs: 1800,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap_err();
        assert!(stale_err.to_string().contains("stale"));

        // Simulate an interrupted uncommitted stale write in KV, then reopen.
        let interrupted = StagedPlayoutWrite {
            channel_id: "ch-swap".into(),
            target_revision: 99,
            base_revision: 1,
            staged_at_utc: t0 + 800,
            committed: false,
        };
        engine
            .db()
            .set_kv(
                &playout_staging_kv_key("ch-swap"),
                &serde_json::to_value(&interrupted).unwrap(),
            )
            .await
            .unwrap();
        drop(engine);

        let reopened = open_test_engine(dir.path());
        let before_swap = reopened
            .resolve_playout_tune("ch-swap", t0 + 1200)
            .await
            .unwrap();
        assert_eq!(before_swap.revision, 1);
        assert_eq!(before_swap.display_title, "Slot A");

        let after_swap = reopened
            .resolve_playout_tune("ch-swap", t0 + 1800)
            .await
            .unwrap();
        assert_eq!(after_swap.revision, 2);
        assert_eq!(after_swap.display_title, "Slot B");
        assert_eq!(after_swap.offset_secs, 0);
    }

    #[tokio::test]
    async fn playout_publish_with_pending_swap_uses_pending_revision_number() {
        let dir = tempdir().unwrap();
        let engine = open_test_engine(dir.path());
        let (f1, _) = register_owned_file(
            engine.db(),
            dir.path(),
            "m1",
            "Slot A",
            "a.mkv",
            b"slot-a-bytes",
        )
        .await;
        let (f2, _) = register_owned_file(
            engine.db(),
            dir.path(),
            "m2",
            "Slot B",
            "b.mkv",
            b"slot-b-bytes",
        )
        .await;

        let t0 = 1_772_949_600;
        engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-pending-rev".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(0),
                anchor_utc: t0,
                published_at_utc: t0,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f1.id.clone(),
                    duration_secs: 1800,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();

        // Publish revision 2 mid-program (pending swap at t0 + 1800).
        let state_v2 = engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-pending-rev".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(1),
                anchor_utc: t0 + 1800,
                published_at_utc: t0 + 600,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f2.id.clone(),
                    duration_secs: 1800,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();
        assert_eq!(state_v2.active.revision, 1);
        assert_eq!(state_v2.pending.as_ref().unwrap().revision.revision, 2);

        // Publish revision 3 while revision 2 is still pending; must match expected_revision = 2.
        let state_v3 = engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-pending-rev".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(2),
                anchor_utc: t0 + 1800,
                published_at_utc: t0 + 900,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f1.id.clone(),
                    duration_secs: 1800,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();
        assert_eq!(state_v3.active.revision, 1);
        assert_eq!(state_v3.pending.as_ref().unwrap().revision.revision, 3);
        assert_eq!(state_v3.pending.as_ref().unwrap().swap_at_utc, t0 + 1800);

        // Publish revision 4 at the swap boundary; pending rev 3 promotes to active before rev 4.
        let state_v4 = engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-pending-rev".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(3),
                anchor_utc: t0 + 3600,
                published_at_utc: t0 + 1800,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f2.id.clone(),
                    duration_secs: 1800,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();
        assert_eq!(state_v4.active.revision, 3);
        assert_eq!(state_v4.pending.as_ref().unwrap().revision.revision, 4);
        assert_eq!(state_v4.pending.as_ref().unwrap().swap_at_utc, t0 + 3600);
    }

    #[tokio::test]
    async fn playout_missing_or_changed_identity_uses_approved_filler_or_held_with_no_private_metadata(
    ) {
        let dir = tempdir().unwrap();
        let engine = open_test_engine(dir.path());
        let (primary, primary_path) = register_owned_file(
            engine.db(),
            dir.path(),
            "priv-movie",
            "Top Secret Private Screener",
            "secret_screener.mkv",
            b"original-primary-bytes",
        )
        .await;
        let (filler, filler_path) = register_owned_file(
            engine.db(),
            dir.path(),
            "filler-1",
            "Approved Station Bumper",
            "bumper.mkv",
            b"approved-filler-bytes",
        )
        .await;

        let t0 = 1_772_949_600;
        engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-fallback".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(0),
                anchor_utc: t0,
                published_at_utc: t0,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: primary.id.clone(),
                    duration_secs: 1800,
                    is_filler: false,
                }],
                approved_filler_ids: vec![filler.id.clone()],
                loop_schedule: true,
            })
            .await
            .unwrap();

        // Tamper with primary file bytes -> identity check fails -> approved filler selected.
        fs::write(&primary_path, b"tampered-bytes").unwrap();
        let fallback = engine
            .resolve_playout_tune("ch-fallback", t0 + 100)
            .await
            .unwrap();
        assert_eq!(fallback.display_title, FALLBACK_FILLER_TITLE);
        assert!(!fallback.display_title.contains("Secret"));
        match fallback.media {
            PlayoutMediaResolution::ApprovedFiller {
                media_file_id,
                path,
                ..
            } => {
                assert_eq!(media_file_id, filler.id);
                assert_eq!(path, filler_path);
            }
            other => panic!("expected ApprovedFiller, got {other:?}"),
        }
        let filler_guide = engine
            .project_playout_guide("ch-fallback", t0, t0 + 3600)
            .await
            .unwrap();
        assert_eq!(filler_guide.len(), 2);
        for entry in &filler_guide {
            assert_eq!(entry.title, FALLBACK_FILLER_TITLE);
            assert!(!entry.title.contains("Secret"));
            assert!(entry.is_filler);
        }

        // Remove approved filler too and reopen -> Held result in both tune and guide with no private title.
        fs::remove_file(&filler_path).unwrap();
        drop(engine);
        let reopened = open_test_engine(dir.path());
        let held = reopened
            .resolve_playout_tune("ch-fallback", t0 + 200)
            .await
            .unwrap();
        assert_eq!(held.display_title, FALLBACK_HELD_TITLE);
        assert!(!held.display_title.contains("Secret"));
        assert!(matches!(held.media, PlayoutMediaResolution::Held { .. }));
        let held_guide = reopened
            .project_playout_guide("ch-fallback", t0, t0 + 3600)
            .await
            .unwrap();
        assert_eq!(held_guide.len(), 2);
        for entry in &held_guide {
            assert_eq!(entry.title, FALLBACK_HELD_TITLE);
            assert!(!entry.title.contains("Secret"));
            assert!(!entry.is_filler);
        }
    }

    #[tokio::test]
    async fn playout_guide_resolves_pending_revision_roots_and_repeated_slots_consistently_with_tune(
    ) {
        let root_a = tempdir().unwrap();
        let root_b = tempdir().unwrap();
        let engine = open_test_engine(root_a.path());
        let (f_active, _) = register_owned_file(
            engine.db(),
            root_a.path(),
            "m-active",
            "Active Public Show",
            "active.mkv",
            b"active-bytes",
        )
        .await;
        let (f_pending_outside, pending_path) = register_owned_file(
            engine.db(),
            root_b.path(),
            "m-pending",
            "Private Pending Outside Root",
            "pending.mkv",
            b"pending-bytes",
        )
        .await;

        let t0 = 1_772_949_600;
        engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-guide-pending".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(0),
                anchor_utc: t0,
                published_at_utc: t0,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f_active.id.clone(),
                    duration_secs: 600,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();

        // Publish pending revision within the second active slot (t0 + 700) with anchor at t0 + 1200.
        engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-guide-pending".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(1),
                anchor_utc: t0 + 1200,
                published_at_utc: t0 + 700,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f_pending_outside.id.clone(),
                    duration_secs: 600,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();
        drop(engine);

        // Reopen with allowed_local_roots restricted to root_a only:
        // active revision remains valid, pending revision's root_b media is outside roots -> Held.
        let db = Database::open(&root_a.path().join("monarr.db")).unwrap();
        let vault = SecretVault::from_raw_key([0x42; 32]);
        let http = HttpClientPool::new().unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
        let admission = SharedAdmissionController::new(&budget);
        let memory = Arc::new(MemoryPressureMonitor::new(budget));
        let events = EventBus::default();
        let restricted = LiveTvEngine::new(
            LiveTvModuleConfig {
                allowed_local_roots: vec![root_a.path().to_path_buf()],
                ..Default::default()
            },
            root_a.path().to_path_buf(),
            db,
            vault,
            http,
            admission,
            memory,
            events,
        );

        let guide = restricted
            .project_playout_guide("ch-guide-pending", t0, t0 + 2400)
            .await
            .unwrap();
        assert_eq!(guide.len(), 4);

        let tune_active = restricted
            .resolve_playout_tune("ch-guide-pending", t0 + 700)
            .await
            .unwrap();
        assert_eq!(guide[0].title, "Active Public Show");
        assert_eq!(guide[1].title, tune_active.display_title);
        assert!(!guide[1].is_filler);

        let tune_pending = restricted
            .resolve_playout_tune("ch-guide-pending", t0 + 1300)
            .await
            .unwrap();
        assert_eq!(tune_pending.revision, 2);
        assert_eq!(tune_pending.display_title, FALLBACK_HELD_TITLE);
        assert_eq!(guide[2].revision, 2);
        assert_eq!(guide[2].title, FALLBACK_HELD_TITLE);
        assert_eq!(guide[3].title, FALLBACK_HELD_TITLE);
        assert!(!guide[2].title.contains("Private"));
        assert!(!guide[2].is_filler);

        // Also delete the pending file on disk -> remains Held with no private title leak.
        fs::remove_file(&pending_path).unwrap();
        let guide_after_delete = restricted
            .project_playout_guide("ch-guide-pending", t0 + 1200, t0 + 2400)
            .await
            .unwrap();
        assert_eq!(guide_after_delete.len(), 2);
        assert_eq!(guide_after_delete[0].title, FALLBACK_HELD_TITLE);
        assert!(!guide_after_delete[0].is_filler);
    }

    #[tokio::test]
    async fn playout_disabled_channel_is_denied_and_never_auto_activated() {
        let dir = tempdir().unwrap();
        let engine = open_test_engine(dir.path());
        let now = Utc::now().to_rfc3339();
        engine
            .db()
            .upsert_livetv_channel(&LiveTvChannelRow {
                id: "ch-disabled".into(),
                xc_stream_id: None,
                channel_number: Some(99.0),
                name: "Disabled Virtual".into(),
                slug: "disabled-virtual".into(),
                group_id: None,
                logo_url_hint: None,
                logo_cache_key: None,
                epg_channel_id: None,
                epg_match_mode: "auto".into(),
                dummy_epg_block_mins: 240,
                timeshift_mins: 0,
                stream_profile_id: None,
                is_hd: true,
                is_favorite: false,
                catchup_mode: None,
                catchup_days: 0,
                catchup_source_template: None,
                enabled: false,
                created_at: now.clone(),
                updated_at: now,
            })
            .await
            .unwrap();

        let err = engine
            .resolve_playout_tune("ch-disabled", 1_772_949_600)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("disabled"));
        let ch = engine
            .db()
            .get_livetv_channel("ch-disabled")
            .await
            .unwrap()
            .unwrap();
        assert!(!ch.enabled);
    }

    #[tokio::test]
    async fn playout_handoff_opens_readonly_descriptor_and_rejects_swapped_disk_target() {
        let dir = tempdir().unwrap();
        let engine = open_test_engine(dir.path());
        let (f1, p1) = register_owned_file(
            engine.db(),
            dir.path(),
            "m-handoff",
            "Verified Feature",
            "verified.mkv",
            b"verified-media-payload",
        )
        .await;

        let t0 = 1_772_949_600;
        engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-handoff".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(0),
                anchor_utc: t0,
                published_at_utc: t0,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f1.id.clone(),
                    duration_secs: 600,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();

        let handoff = handoff_playout_tune(&engine, "ch-handoff", t0 + 42)
            .await
            .unwrap();
        assert_eq!(handoff.tune.offset_secs, 42);
        assert_eq!(handoff.tune.display_title, "Verified Feature");
        let mut fd = handoff.into_descriptor().expect("expected verified fd");
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut fd, &mut buf).unwrap();
        assert_eq!(buf, b"verified-media-payload");

        // Descriptor must be read-only (writes fail).
        assert!(std::io::Write::write(&mut fd, b"x").is_err());

        // Simulating a mid-handoff file swap on disk while holding the old fd must be rejected.
        let swapped = dir.path().join("swapped.mkv");
        fs::write(&swapped, b"substituted-bytes-different-length").unwrap();
        fs::rename(&swapped, &p1).unwrap();
        let swap_err = verify_descriptor_matches_disk(&fd, &f1).unwrap_err();
        assert!(
            swap_err.to_string().contains("swapped") || swap_err.to_string().contains("changed")
        );
    }

    #[tokio::test]
    async fn playout_handoff_enforces_configured_allowed_local_roots() {
        let allowed_dir = tempdir().unwrap();
        let outside_dir = tempdir().unwrap();
        let db = Database::open(&allowed_dir.path().join("monarr.db")).unwrap();
        let vault = SecretVault::from_raw_key([0x42; 32]);
        let http = HttpClientPool::new().unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
        let admission = SharedAdmissionController::new(&budget);
        let memory = Arc::new(MemoryPressureMonitor::new(budget));
        let events = EventBus::default();
        let cfg = LiveTvModuleConfig {
            allowed_local_roots: vec![allowed_dir.path().to_path_buf()],
            ..Default::default()
        };
        let engine = LiveTvEngine::new(
            cfg,
            allowed_dir.path().to_path_buf(),
            db,
            vault,
            http,
            admission,
            memory,
            events,
        );

        let (outside_file, _) = register_owned_file(
            engine.db(),
            outside_dir.path(),
            "outside-movie",
            "Outside Root Movie",
            "outside.mkv",
            b"outside-bytes",
        )
        .await;

        let t0 = 1_772_949_600;
        let err = engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-roots".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(0),
                anchor_utc: t0,
                published_at_utc: t0,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: outside_file.id.clone(),
                    duration_secs: 600,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("outside configured local roots"));
    }

    #[tokio::test]
    async fn playout_handoff_falls_back_to_verified_approved_filler_descriptor() {
        let dir = tempdir().unwrap();
        let engine = open_test_engine(dir.path());
        let (primary, primary_path) = register_owned_file(
            engine.db(),
            dir.path(),
            "handoff-primary",
            "Primary Feature",
            "primary_feature.mkv",
            b"primary-feature-bytes",
        )
        .await;
        let (filler, filler_path) = register_owned_file(
            engine.db(),
            dir.path(),
            "handoff-filler",
            "Station Bumper",
            "station_bumper.mkv",
            b"approved-filler-payload",
        )
        .await;

        let t0 = 1_772_949_600;
        engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-handoff-filler".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(0),
                anchor_utc: t0,
                published_at_utc: t0,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: primary.id.clone(),
                    duration_secs: 600,
                    is_filler: false,
                }],
                approved_filler_ids: vec![filler.id.clone()],
                loop_schedule: true,
            })
            .await
            .unwrap();

        fs::write(&primary_path, b"tampered-primary").unwrap();

        let handoff = handoff_playout_tune(&engine, "ch-handoff-filler", t0 + 15)
            .await
            .unwrap();
        assert_eq!(handoff.tune.display_title, FALLBACK_FILLER_TITLE);
        match &handoff.tune.media {
            PlayoutMediaResolution::ApprovedFiller {
                media_file_id,
                catalog_item_id,
                path,
                ..
            } => {
                assert_eq!(media_file_id, &filler.id);
                assert_eq!(catalog_item_id, &filler.catalog_item_id);
                assert_eq!(path, &filler_path);
            }
            other => panic!("expected ApprovedFiller, got {other:?}"),
        }
        let mut fd = handoff
            .into_descriptor()
            .expect("expected verified filler fd");
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut fd, &mut buf).unwrap();
        assert_eq!(buf, b"approved-filler-payload");
    }

    #[tokio::test]
    async fn playout_future_anchor_past_next_boundary_swaps_without_gap_when_looping() {
        let dir = tempdir().unwrap();
        let engine = open_test_engine(dir.path());
        let (f_active, _) = register_owned_file(
            engine.db(),
            dir.path(),
            "gap-active",
            "Active Loop Show",
            "gap_active.mkv",
            b"gap-active-bytes",
        )
        .await;
        let (f_future, _) = register_owned_file(
            engine.db(),
            dir.path(),
            "gap-future",
            "Future Public Show",
            "gap_future.mkv",
            b"gap-future-bytes",
        )
        .await;

        let t0 = 1_772_949_600;
        engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-future-aligned".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(0),
                anchor_utc: t0,
                published_at_utc: t0,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f_active.id.clone(),
                    duration_secs: 600,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();

        // Publish at t0 + 100 (within slot 0: [t0, t0 + 600)) with future anchor at t0 + 1200.
        // Swap must happen at t0 + 1200 (not t0 + 600) so [t0 + 600, t0 + 1200) has no dead air.
        let aligned_state = engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-future-aligned".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(1),
                anchor_utc: t0 + 1200,
                published_at_utc: t0 + 100,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f_future.id.clone(),
                    duration_secs: 600,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();
        assert_eq!(aligned_state.active.revision, 1);
        assert_eq!(
            aligned_state.pending.as_ref().unwrap().swap_at_utc,
            t0 + 1200
        );

        let guide = engine
            .project_playout_guide("ch-future-aligned", t0, t0 + 2400)
            .await
            .unwrap();
        assert_eq!(guide.len(), 4);
        for i in 0..3 {
            assert_eq!(guide[i].stop_utc, guide[i + 1].start_utc);
        }
        assert_eq!(guide[0].revision, 1);
        assert_eq!(guide[1].revision, 1);
        assert_eq!(guide[1].title, "Active Loop Show");
        assert_eq!(guide[2].revision, 2);
        assert_eq!(guide[2].title, "Future Public Show");
        assert_eq!(guide[3].revision, 2);

        let tune_in_second_slot = engine
            .resolve_playout_tune("ch-future-aligned", t0 + 700)
            .await
            .unwrap();
        assert_eq!(tune_in_second_slot.revision, 1);
        assert_eq!(tune_in_second_slot.display_title, "Active Loop Show");
        assert_eq!(tune_in_second_slot.start_utc, t0 + 600);
        assert_eq!(tune_in_second_slot.stop_utc, t0 + 1200);
        assert_eq!(tune_in_second_slot.offset_secs, 100);

        let tune_at_swap = engine
            .resolve_playout_tune("ch-future-aligned", t0 + 1200)
            .await
            .unwrap();
        assert_eq!(tune_at_swap.revision, 2);
        assert_eq!(tune_at_swap.display_title, "Future Public Show");
        assert_eq!(tune_at_swap.offset_secs, 0);

        // Mid-slot future anchor (t0 + 1500, inside [t0 + 1200, t0 + 1800)) must swap at the
        // next active program boundary (t0 + 1800) with no gap.
        engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-future-midslot".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(0),
                anchor_utc: t0,
                published_at_utc: t0,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f_active.id.clone(),
                    duration_secs: 600,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();

        let midslot_state = engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-future-midslot".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(1),
                anchor_utc: t0 + 1500,
                published_at_utc: t0 + 100,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: f_future.id.clone(),
                    duration_secs: 600,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();
        assert_eq!(
            midslot_state.pending.as_ref().unwrap().swap_at_utc,
            t0 + 1800
        );

        let tune_before_midslot_swap = engine
            .resolve_playout_tune("ch-future-midslot", t0 + 1500)
            .await
            .unwrap();
        assert_eq!(tune_before_midslot_swap.revision, 1);
        assert_eq!(tune_before_midslot_swap.display_title, "Active Loop Show");
        assert_eq!(tune_before_midslot_swap.offset_secs, 300);

        let tune_at_midslot_swap = engine
            .resolve_playout_tune("ch-future-midslot", t0 + 1800)
            .await
            .unwrap();
        assert_eq!(tune_at_midslot_swap.revision, 2);
        assert_eq!(tune_at_midslot_swap.display_title, "Future Public Show");
    }

    #[tokio::test]
    async fn p15e_concurrent_publish_cas_rejects_stale_and_commits_once() {
        let dir = tempdir().unwrap();
        let engine = open_test_engine(dir.path());

        let (fa, _) = register_owned_file(
            engine.db(),
            dir.path(),
            "cas-a",
            "CAS Film A",
            "cas_a.mkv",
            b"cas-a-bytes",
        )
        .await;
        let (fb, _) = register_owned_file(
            engine.db(),
            dir.path(),
            "cas-b",
            "CAS Film B",
            "cas_b.mkv",
            b"cas-b-bytes",
        )
        .await;
        let t0 = 1_780_000_000_i64;

        let initial = engine
            .publish_playout_revision(PlayoutPublishRequest {
                channel_id: "ch-cas".into(),
                source_id: "src-virt".into(),
                expected_revision: Some(0),
                anchor_utc: t0,
                published_at_utc: t0,
                timezone: PlayoutTimezone::utc(),
                order: PlayoutSlotOrder::Ordered,
                items: vec![PlayoutSourceItem {
                    media_file_id: fa.id.clone(),
                    duration_secs: 600,
                    is_filler: false,
                }],
                approved_filler_ids: Vec::new(),
                loop_schedule: true,
            })
            .await
            .unwrap();
        assert_eq!(initial.active.revision, 1);

        let req_1 = PlayoutPublishRequest {
            channel_id: "ch-cas".into(),
            source_id: "src-virt".into(),
            expected_revision: Some(1),
            anchor_utc: t0 + 10_000,
            published_at_utc: t0 + 10_000,
            timezone: PlayoutTimezone::utc(),
            order: PlayoutSlotOrder::Ordered,
            items: vec![PlayoutSourceItem {
                media_file_id: fa.id.clone(),
                duration_secs: 600,
                is_filler: false,
            }],
            approved_filler_ids: Vec::new(),
            loop_schedule: true,
        };
        let req_2 = PlayoutPublishRequest {
            items: vec![PlayoutSourceItem {
                media_file_id: fb.id.clone(),
                duration_secs: 600,
                is_filler: false,
            }],
            ..req_1.clone()
        };

        let (r1, r2) = tokio::join!(
            engine.publish_playout_revision(req_1),
            engine.publish_playout_revision(req_2),
        );
        let ok_count = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
        assert_eq!(
            ok_count, 1,
            "exactly one CAS writer with expected_revision=1 must win"
        );
        let err_count = usize::from(r1.is_err()) + usize::from(r2.is_err());
        assert_eq!(err_count, 1);

        let cur = engine.get_playout_state("ch-cas").await.unwrap().unwrap();
        assert_eq!(cur.active.revision, 1);
        assert_eq!(cur.pending.as_ref().unwrap().revision.revision, 2);
    }
}
