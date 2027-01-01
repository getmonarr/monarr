//! Policy-driven Ingest-to-Swarm pipeline for Monarr Mycelium (`ModuleId::Swarm`).
//!
//! Safety architecture:
//! - Fail-closed defaults: `SwarmIngestPolicy::default()` has `auto_publish_enabled = false`
//!   and `auto_cross_seed_enabled = false`.
//! - Step A (immutable guardrails, always enforced regardless of permissive user policy):
//!   - Skip on `"no-swarm"` / `"no-mycelium"` tag.
//!   - Immutably block `exclusive = true`, BTN (`broadcasthe.net`, `landof.tv`), PTP
//!     (`passthepopcorn.me`), strict-whitelist domains, and malformed/obfuscated tracker hosts
//!     (`%2e`, double-encoding, `\\`, `@`, control/whitespace, non-ASCII) with
//!     `decision = "blocked_exclusive_source"`.
//!   - Block executable/script/archive extensions and failed `monarr-probe` integrity.
//! - Step B (O(1) BEP-52 `pieces_root` dedup -> zero-download cross-seed):
//!   - Computes SHA-256 `pieces_root` via `monarr_metainfo::merkle`.
//!   - Matches active (non-quarantined, non-tombstoned) `catalog_release_files` rows.
//!   - Hardlinks into `swarm-data/seeds/` with `O_NOFOLLOW` symlink/traversal refusal;
//!     a shared inode is immutable and cross-device publication is held.
//! - Step C (fresh BEP-52 Hybrid auto-publish + blast-radius brake):
//!   - Rolling 1h cap hard-clamped to `<= 10` auto-publishes per 3600s.
//!   - Circuit-breaker persisted in `swarm_member_state.auto_ingest_paused_reason` —
//!     immediately pauses on `>= 1` active Bad-Upload Flag against any auto-published release.
//!   - Packages via `monarr_maker::MakeTorrentV2Options::swarm_preset` (`Hybrid`, `private=1`,
//!     `MONARR-SWARM:<short>`, fresh randomized entropy, zero passkeys/watermarks), asserts
//!     distinct infohashes vs external BTN/PTP torrents, seeds locally first, and emits a
//!     signed [`ReleaseManifest`].

use crate::backend::{
    strict_swarm_bt_config, validate_swarm_metainfo, SwarmConfig, SwarmPaths,
    SWARM_INFO_SOURCE_PREFIX,
};
use crate::catalog::{
    ManifestFileEntry, ManifestMediaInfo, ReleaseManifest, ReleaseManifestPayload,
};
use crate::db::{SwarmCatalogDb, SwarmDb};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use monarr_bt::config::BtNativeConfig;
use monarr_core::{
    is_immutable_btn_tracker_domain, is_immutable_ptp_tracker_domain,
    is_strict_whitelist_tracker_domain, MediaKind, MonarrError, Result,
};
use monarr_maker::{
    auto_piece_length, build_torrent_v2, validate_swarm_id_short, MakeTorrentV2Options,
};
use monarr_metainfo::bencode::decode_with_raw_info;
use monarr_metainfo::merkle::{
    compute_file_merkle_root, compute_piece_merkle_root, compute_single_piece_file_merkle_root,
};
use monarr_metainfo::metainfo::TorrentMetainfo;
use monarr_swarm_crypto::SwarmSigningKey;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest as Sha2Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

/// Hard immutable ceiling on automatic swarm publishes within a rolling 3600s window.
pub const HARD_MAX_AUTO_PUBLISHES_PER_HOUR: u32 = 10;
/// Rolling window width for the auto-publish rate limiter (`3600s`).
pub const AUTO_PUBLISH_WINDOW_SECS: i64 = 3600;
/// Canonical decision string recorded when Step A blocks an exclusive/BTN/PTP source.
pub const DECISION_BLOCKED_EXCLUSIVE_SOURCE: &str = "blocked_exclusive_source";

const NO_SWARM_TAGS: &[&str] = &["no-swarm", "no-mycelium"];

const BLOCKED_EXTENSIONS: &[&str] = &[
    "exe", "sh", "bat", "cmd", "com", "scr", "msi", "dmg", "pkg", "app", "lnk", "ps1", "psm1",
    "vbs", "vbe", "js", "jse", "jar", "py", "rb", "pl", "elf", "so", "dylib", "dll", "zip", "rar",
    "7z", "tar", "gz", "bz2", "xz", "iso", "img", "cab", "ace",
];

const DEFAULT_ALLOWED_BACKENDS: &[&str] = &["usenet", "nzb", "sabnzbd", "nzbget"];

/// Policy controlling automatic Ingest-to-Swarm execution.
///
/// Defaults fail closed: both `auto_publish_enabled` and `auto_cross_seed_enabled`
/// are `false`, and Step A guardrails remain active regardless of policy settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmIngestPolicy {
    pub auto_publish_enabled: bool,
    pub auto_cross_seed_enabled: bool,
    /// Existing installations only consented to new imports.
    #[serde(default)]
    pub auto_backfill_enabled: bool,
    pub allowed_source_backends: Vec<String>,
    pub allowed_media_kinds: Vec<MediaKind>,
    pub require_probe_ok: bool,
    pub min_height_px: Option<u32>,
    pub allowed_tags: Option<BTreeSet<String>>,
    /// Requested auto-publish ceiling per rolling hour (hard-clamped to `<= 10`).
    pub max_auto_publishes_per_hour: u32,
    pub circuit_breaker_paused_reason: Option<String>,
}

impl Default for SwarmIngestPolicy {
    fn default() -> Self {
        Self {
            auto_publish_enabled: false,
            auto_cross_seed_enabled: false,
            auto_backfill_enabled: false,
            allowed_source_backends: DEFAULT_ALLOWED_BACKENDS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            allowed_media_kinds: vec![MediaKind::Movie, MediaKind::Tv],
            require_probe_ok: true,
            min_height_px: None,
            allowed_tags: None,
            max_auto_publishes_per_hour: HARD_MAX_AUTO_PUBLISHES_PER_HOUR,
            circuit_breaker_paused_reason: None,
        }
    }
}

impl SwarmIngestPolicy {
    /// Effective rolling-hour auto-publish limit, immutably clamped to `<= 10`.
    pub fn effective_max_auto_publishes_per_hour(&self) -> u32 {
        self.max_auto_publishes_per_hour
            .min(HARD_MAX_AUTO_PUBLISHES_PER_HOUR)
    }
}

/// Exact disposition assigned to an ingest candidate during dry-run preview or execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngestDisposition {
    CrossSeed,
    Publish,
    BlockedExclusiveSource,
    BlockedNoSwarm,
    BlockedUnsafeExt,
    BlockedQuality,
    BlockedRateCap,
    BlockedCircuitBreaker,
    SkippedDisabled,
}

impl IngestDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CrossSeed => "cross_seed",
            Self::Publish => "publish",
            Self::BlockedExclusiveSource => DECISION_BLOCKED_EXCLUSIVE_SOURCE,
            Self::BlockedNoSwarm => "blocked_no_swarm",
            Self::BlockedUnsafeExt => "blocked_unsafe_ext",
            Self::BlockedQuality => "blocked_quality",
            Self::BlockedRateCap => "blocked_rate_cap",
            Self::BlockedCircuitBreaker => "blocked_circuit_breaker",
            Self::SkippedDisabled => "skipped_disabled",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeasonFile {
    pub episode: u32,
    pub path: PathBuf,
    pub length: u64,
}

/// Candidate imported media item submitted to the Ingest-to-Swarm pipeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestCandidate {
    pub media_file_id: String,
    pub catalog_item_id: String,
    pub title: String,
    pub media_kind: MediaKind,
    pub source_backend: String,
    #[serde(default)]
    pub source_tracker_domain: Option<String>,
    #[serde(default)]
    pub source_announce_urls: Vec<String>,
    #[serde(default)]
    pub exclusive: bool,
    #[serde(default)]
    pub tags: Vec<String>,
    pub library_path: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub season_files: Vec<SeasonFile>,
    #[serde(default)]
    pub length_bytes: u64,
    #[serde(default)]
    pub piece_length: Option<u64>,
    #[serde(default)]
    pub probe_passed: Option<bool>,
    #[serde(default)]
    pub probe_height_px: Option<u32>,
    #[serde(default)]
    pub probe_mediainfo: ManifestMediaInfo,
    #[serde(default)]
    pub verify_container_magic: bool,
    #[serde(default)]
    pub external_info_hash_v1: Option<String>,
    #[serde(default)]
    pub external_info_hash_v2: Option<String>,
    #[serde(default)]
    pub precomputed_pieces_root_hex: Option<String>,
    #[serde(default)]
    pub matched_catalog_info_hash: Option<String>,
    #[serde(default)]
    pub category: Option<u32>,
    #[serde(default)]
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub tmdb_id: Option<u64>,
    #[serde(default)]
    pub tvdb_id: Option<u64>,
    #[serde(default)]
    pub season: Option<u32>,
    #[serde(default)]
    pub episode: Option<u32>,
    #[serde(default)]
    pub year: Option<u16>,
    #[serde(default)]
    pub fulfills_request_id: Option<String>,
    #[serde(default)]
    pub supersedes: Option<String>,
}

/// Per-item output from dry-run preview APIs (`0` disk mutations).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestPreviewItem {
    pub media_file_id: String,
    pub catalog_item_id: String,
    pub disposition: IngestDisposition,
    pub decision: String,
    pub reason: String,
    pub matched_info_hash: Option<String>,
}

/// Full outcome returned by [`SwarmIngestService::ingest_candidate`].
#[derive(Debug, Clone)]
pub struct IngestOutcome {
    pub media_file_id: String,
    pub disposition: IngestDisposition,
    pub decision: String,
    pub reason: String,
    pub pieces_root_hex: Option<String>,
    pub matched_info_hash: Option<String>,
    pub seed_paths: Vec<PathBuf>,
    pub torrent_path: Option<PathBuf>,
    pub manifest: Option<ReleaseManifest>,
}

fn decode_percent_strict(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            let b = ((hi << 4) | lo) as u8;
            if b.is_ascii_control()
                || b.is_ascii_whitespace()
                || !b.is_ascii()
                || matches!(b, b'%' | b'/' | b'\\' | b'?' | b'#' | b'@')
            {
                return None;
            }
            out.push(b);
            i += 3;
        } else {
            if !bytes[i].is_ascii() {
                return None;
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Strictly extract and normalize a tracker hostname for immutable BTN/PTP blocking.
///
/// Rejects percent-encoded smuggling (e.g. `%2e`, `%252e`), backslash/`@` authority confusion
/// (e.g. `safe.example\@tracker.landof.tv`), whitespace/control bytes, and non-ASCII hosts.
fn extract_host_strict_ingest(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.is_ascii()
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\' || c == '@')
    {
        return None;
    }
    let authority = if let Some((scheme, rest)) = trimmed.split_once("://") {
        if !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "udp"
        ) {
            return None;
        }
        rest.split(['/', '?', '#']).next().unwrap_or("")
    } else {
        let stripped = trimmed.strip_prefix("//").unwrap_or(trimmed);
        stripped.split(['/', '?', '#']).next().unwrap_or("")
    };
    if authority.is_empty() {
        return None;
    }
    let decoded = if authority.contains('%') {
        decode_percent_strict(authority)?
    } else {
        authority.to_string()
    };
    if decoded.contains('%')
        || decoded.contains('\\')
        || decoded.contains('@')
        || decoded
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || !c.is_ascii())
    {
        return None;
    }
    let parsed = url::Url::parse(&format!("http://{decoded}/")).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!host.is_empty() && !host.contains('%') && !host.contains('@') && !host.contains('\\'))
        .then_some(host)
}

fn is_forbidden_backend_label(backend: &str) -> bool {
    let low = backend.trim().to_ascii_lowercase();
    low.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|t| matches!(t, "btn" | "ptp" | "exclusive"))
        || low.contains("broadcasthe")
        || low.contains("landof.tv")
        || low.contains("passthepopcorn")
}

fn is_forbidden_tracker_raw(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw_low = trimmed.to_ascii_lowercase();
    if raw_low == "btn" || raw_low == "ptp" {
        return Some(format!("immutable exclusive tracker alias '{trimmed}'"));
    }
    let Some(host) = extract_host_strict_ingest(trimmed) else {
        return Some("malformed or obfuscated tracker host rejected fail-closed".into());
    };
    if is_immutable_btn_tracker_domain(&host) {
        return Some(format!("immutable BTN tracker domain '{host}'"));
    }
    if is_immutable_ptp_tracker_domain(&host) {
        return Some(format!("immutable PTP tracker domain '{host}'"));
    }
    if is_strict_whitelist_tracker_domain(&host) {
        return Some(format!(
            "immutable strict-whitelist tracker domain '{host}'"
        ));
    }
    None
}

fn is_blocked_extension(path: &Path) -> Option<String> {
    let fname = path.file_name()?.to_str()?.trim().to_ascii_lowercase();
    if fname.is_empty() {
        return None;
    }
    let ext = Path::new(&fname)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ext.is_empty() {
        return None;
    }
    let is_rar_part =
        ext.starts_with('r') && ext.len() == 3 && ext[1..].bytes().all(|b| b.is_ascii_digit());
    if BLOCKED_EXTENSIONS.contains(&ext.as_str()) || is_rar_part {
        return Some(format!(".{ext}"));
    }
    None
}

fn has_no_swarm_tag(tags: &[String]) -> Option<String> {
    for tag in tags {
        let low = tag.trim().to_ascii_lowercase();
        if NO_SWARM_TAGS.contains(&low.as_str()) {
            return Some(low);
        }
    }
    None
}

fn check_step_a_guardrails(
    candidate: &IngestCandidate,
    inspect_fs: bool,
) -> Option<(IngestDisposition, String)> {
    if candidate.source_backend.eq_ignore_ascii_case("qbittorrent")
        && (candidate
            .source_tracker_domain
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
            || (inspect_fs
                && !candidate
                    .library_path
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == candidate.length_bytes))
            || !candidate
                .library_path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| {
                    matches!(
                        e.to_ascii_lowercase().as_str(),
                        "mkv" | "mp4" | "m4v" | "mov" | "webm"
                    )
                }))
    {
        return Some((
            IngestDisposition::BlockedExclusiveSource,
            "qBittorrent requires a known tracker and one imported video".into(),
        ));
    }
    if let Some(tag) = has_no_swarm_tag(&candidate.tags) {
        return Some((
            IngestDisposition::BlockedNoSwarm,
            format!("candidate carries opt-out tag '{tag}'"),
        ));
    }
    if candidate.exclusive || candidate.tags.iter().any(|t| is_forbidden_backend_label(t)) {
        return Some((
            IngestDisposition::BlockedExclusiveSource,
            "source marked exclusive or tagged as restricted".to_string(),
        ));
    }
    if is_forbidden_backend_label(&candidate.source_backend) {
        return Some((
            IngestDisposition::BlockedExclusiveSource,
            "source backend is immutably isolated from Mycelium".to_string(),
        ));
    }
    if let Some(ref dom) = candidate.source_tracker_domain {
        if let Some(reason) = is_forbidden_tracker_raw(dom) {
            return Some((IngestDisposition::BlockedExclusiveSource, reason));
        }
    }
    for ann in &candidate.source_announce_urls {
        if let Some(reason) = is_forbidden_tracker_raw(ann) {
            return Some((IngestDisposition::BlockedExclusiveSource, reason));
        }
    }

    if let Some(ext) = is_blocked_extension(&candidate.library_path) {
        return Some((
            IngestDisposition::BlockedUnsafeExt,
            format!("blocked executable/script/archive extension '{ext}'"),
        ));
    }
    if candidate
        .library_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
        || candidate
            .library_path
            .as_os_str()
            .as_encoded_bytes()
            .contains(&b'\0')
    {
        return Some((
            IngestDisposition::BlockedUnsafeExt,
            "library path contains traversal or NUL byte".to_string(),
        ));
    }
    if inspect_fs {
        if let Err(err) = scan_release_tree_safe(&candidate.library_path) {
            return Some((IngestDisposition::BlockedUnsafeExt, err.to_string()));
        }
    }
    if candidate.probe_passed == Some(false) {
        return Some((
            IngestDisposition::BlockedQuality,
            "monarr-probe integrity check failed".to_string(),
        ));
    }
    None
}

fn scan_release_tree_safe(root: &Path) -> Result<Vec<PathBuf>> {
    let meta = fs::symlink_metadata(root).map_err(|e| {
        MonarrError::Policy(format!(
            "failed inspecting library path '{}': {e}",
            root.display()
        ))
    })?;
    if meta.file_type().is_symlink() {
        return Err(MonarrError::Policy(format!(
            "symlink refused at library path '{}'",
            root.display()
        )));
    }
    if meta.is_file() {
        if let Some(ext) = is_blocked_extension(root) {
            return Err(MonarrError::Policy(format!(
                "blocked executable/script/archive extension '{ext}'"
            )));
        }
        return Ok(vec![root.to_path_buf()]);
    }
    if !meta.is_dir() {
        return Err(MonarrError::Policy(format!(
            "non-regular library path refused '{}'",
            root.display()
        )));
    }
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries = Vec::new();
        for item in fs::read_dir(&dir)? {
            entries.push(item?.path());
        }
        entries.sort();
        for path in entries {
            let em = fs::symlink_metadata(&path)?;
            if em.file_type().is_symlink() {
                return Err(MonarrError::Policy(format!(
                    "symlink refused inside release directory '{}'",
                    path.display()
                )));
            }
            if em.is_dir() {
                stack.push(path);
            } else if em.is_file() {
                if let Some(ext) = is_blocked_extension(&path) {
                    return Err(MonarrError::Policy(format!(
                        "blocked executable/script/archive extension '{ext}' at '{}'",
                        path.display()
                    )));
                }
                files.push(path);
            } else {
                return Err(MonarrError::Policy(format!(
                    "unsupported non-regular entry '{}'",
                    path.display()
                )));
            }
        }
    }
    if files.is_empty() {
        return Err(MonarrError::Policy(
            "release directory contains no regular files".into(),
        ));
    }
    files.sort();
    Ok(files)
}

// Only project normalized codec names and dimensions, never container tags.
fn probe_qbit(candidate: &IngestCandidate) -> IngestCandidate {
    let mut enriched = candidate.clone();
    enriched.probe_mediainfo = ManifestMediaInfo::default();
    let header = verify_probe_integrity(&candidate.library_path, candidate.probe_passed, true)
        .ok()
        .flatten();
    let video = header
        .as_ref()
        .and_then(|v| v["streams"].as_array())
        .and_then(|streams| streams.iter().find(|s| s["codec_type"] == "video"));
    enriched.probe_passed = Some(video.is_some() && candidate.probe_passed != Some(false));
    enriched.verify_container_magic = true;
    if let Some(v) = video {
        enriched.probe_height_px = v["height"]
            .as_u64()
            .filter(|h| (1..=16384).contains(h))
            .map(|h| h as u32);
        if let Some(height) = enriched.probe_height_px {
            enriched.probe_mediainfo.resolution = Some(format!("{height}p"));
            enriched.title.push_str(&format!(" {height}p"));
        }
        if let Some(codec @ ("h264" | "hevc" | "vp9" | "vp8" | "av1" | "mpeg4" | "mpeg2video")) =
            v["codec_name"].as_str()
        {
            enriched.probe_mediainfo.video_codec = Some(codec.to_owned());
            enriched.title.push_str(&format!(" {codec}"));
        }
    }
    enriched
}

/// Cheap, read-only eligibility check. Content matching happens in the worker.
pub fn backfill_eligible(policy: &SwarmIngestPolicy, candidate: &IngestCandidate) -> bool {
    // Do not wake every disk in a large library for a confirmation screen.
    // Size, header, height and content verification run in the worker.
    let mut metadata_policy = policy.clone();
    metadata_policy.min_height_px = None;
    candidate.source_backend == "qbittorrent"
        && !candidate.exclusive
        && check_step_a_guardrails(candidate, false).is_none()
        && check_policy_filters(&metadata_policy, candidate).is_none()
}

fn check_policy_filters(
    policy: &SwarmIngestPolicy,
    candidate: &IngestCandidate,
) -> Option<(IngestDisposition, String)> {
    let backend_low = candidate.source_backend.trim().to_ascii_lowercase();
    if !policy
        .allowed_source_backends
        .iter()
        .any(|b| b.trim().eq_ignore_ascii_case(&backend_low))
    {
        return Some((
            IngestDisposition::BlockedQuality,
            format!(
                "source backend '{}' not in allowed_source_backends",
                candidate.source_backend
            ),
        ));
    }
    if !policy.allowed_media_kinds.contains(&candidate.media_kind) {
        return Some((
            IngestDisposition::BlockedQuality,
            format!(
                "media_kind {:?} not in allowed_media_kinds",
                candidate.media_kind
            ),
        ));
    }
    if policy.require_probe_ok && candidate.probe_passed == Some(false) {
        return Some((
            IngestDisposition::BlockedQuality,
            "monarr-probe integrity required".to_string(),
        ));
    }
    if let Some(min_h) = policy.min_height_px {
        match candidate.probe_height_px {
            Some(h) if h >= min_h => {}
            Some(h) => {
                return Some((
                    IngestDisposition::BlockedQuality,
                    format!("probed height {h}p below policy floor {min_h}p"),
                ));
            }
            None => {
                return Some((
                    IngestDisposition::BlockedQuality,
                    format!("missing probed height for policy floor {min_h}p"),
                ));
            }
        }
    }
    if let Some(ref allowed_tags) = policy.allowed_tags {
        let lower_allowed: BTreeSet<String> = allowed_tags
            .iter()
            .map(|t| t.trim().to_ascii_lowercase())
            .collect();
        let has_match = candidate
            .tags
            .iter()
            .any(|t| lower_allowed.contains(&t.trim().to_ascii_lowercase()));
        if !has_match {
            return Some((
                IngestDisposition::BlockedQuality,
                "candidate lacks any tag in policy allowed_tags".to_string(),
            ));
        }
    }
    None
}

/// Pure, read-only batch preview returning exact per-item dispositions with `0` disk mutations.
pub fn preview_ingest_batch(
    policy: &SwarmIngestPolicy,
    candidates: &[IngestCandidate],
) -> Vec<IngestPreviewItem> {
    let cap = policy.effective_max_auto_publishes_per_hour();
    let mut planned_publishes: u32 = 0;
    let mut out = Vec::with_capacity(candidates.len());

    for cand in candidates {
        let item = preview_one(
            policy,
            cand,
            cand.matched_catalog_info_hash.clone(),
            policy.circuit_breaker_paused_reason.as_deref(),
            planned_publishes,
            cap,
        );
        if item.disposition == IngestDisposition::Publish {
            planned_publishes = planned_publishes.saturating_add(1);
        }
        out.push(item);
    }
    out
}

/// Read-only batch preview consulting persisted `swarm_member_state`, `swarm_flags`,
/// rolling 1h `swarm_ingest_queue` publish counts, and active `catalog_release_files` matches.
/// Performs zero disk or database mutations.
pub async fn preview_ingest_batch_with_db(
    policy: &SwarmIngestPolicy,
    swarm_db: &SwarmDb,
    catalog_db: &SwarmCatalogDb,
    member_id: &str,
    now: DateTime<Utc>,
    candidates: &[IngestCandidate],
) -> Result<Vec<IngestPreviewItem>> {
    require_legacy_profile(swarm_db).await?;
    let persisted_pause = query_circuit_breaker_reason(swarm_db, member_id).await?;
    let active_flag_reason = query_active_auto_publish_flag_reason(swarm_db).await?;
    let pause_reason = policy
        .circuit_breaker_paused_reason
        .clone()
        .or(persisted_pause)
        .or(active_flag_reason);
    let existing_recent = count_recent_auto_publishes(swarm_db, now).await?;
    let cap = policy.effective_max_auto_publishes_per_hour();
    let mut planned_publishes = existing_recent;
    let mut out = Vec::with_capacity(candidates.len());

    for cand in candidates {
        let matched = if let Some(ref pre) = cand.matched_catalog_info_hash {
            Some(pre.clone())
        } else if let (Some(ref root_hex), len) =
            (&cand.precomputed_pieces_root_hex, cand.length_bytes)
        {
            lookup_active_release_by_pieces_root(catalog_db, root_hex, len)
                .await?
                .into_iter()
                .next()
        } else {
            None
        };
        let item = preview_one(
            policy,
            cand,
            matched,
            pause_reason.as_deref(),
            planned_publishes,
            cap,
        );
        if item.disposition == IngestDisposition::Publish {
            planned_publishes = planned_publishes.saturating_add(1);
        }
        out.push(item);
    }
    Ok(out)
}

fn preview_one(
    policy: &SwarmIngestPolicy,
    cand: &IngestCandidate,
    matched_info_hash: Option<String>,
    pause_reason: Option<&str>,
    current_publishes_in_window: u32,
    cap: u32,
) -> IngestPreviewItem {
    if let Some((disp, reason)) = check_step_a_guardrails(cand, false) {
        return IngestPreviewItem {
            media_file_id: cand.media_file_id.clone(),
            catalog_item_id: cand.catalog_item_id.clone(),
            disposition: disp,
            decision: disp.as_str().to_string(),
            reason,
            matched_info_hash: None,
        };
    }
    if !policy.auto_cross_seed_enabled && !policy.auto_publish_enabled {
        return IngestPreviewItem {
            media_file_id: cand.media_file_id.clone(),
            catalog_item_id: cand.catalog_item_id.clone(),
            disposition: IngestDisposition::SkippedDisabled,
            decision: IngestDisposition::SkippedDisabled.as_str().to_string(),
            reason: "auto_cross_seed_enabled and auto_publish_enabled are both false".into(),
            matched_info_hash,
        };
    }
    if let Some((disp, reason)) = check_policy_filters(policy, cand) {
        return IngestPreviewItem {
            media_file_id: cand.media_file_id.clone(),
            catalog_item_id: cand.catalog_item_id.clone(),
            disposition: disp,
            decision: disp.as_str().to_string(),
            reason,
            matched_info_hash: None,
        };
    }
    if let Some(info_hash) = matched_info_hash {
        if !policy.auto_cross_seed_enabled {
            return IngestPreviewItem {
                media_file_id: cand.media_file_id.clone(),
                catalog_item_id: cand.catalog_item_id.clone(),
                disposition: IngestDisposition::SkippedDisabled,
                decision: IngestDisposition::SkippedDisabled.as_str().to_string(),
                reason: "matching catalog release found but auto_cross_seed_enabled=false".into(),
                matched_info_hash: Some(info_hash),
            };
        }
        return IngestPreviewItem {
            media_file_id: cand.media_file_id.clone(),
            catalog_item_id: cand.catalog_item_id.clone(),
            disposition: IngestDisposition::CrossSeed,
            decision: IngestDisposition::CrossSeed.as_str().to_string(),
            reason: "exact active BEP-52 pieces_root match for hard-linked cross-seeding".into(),
            matched_info_hash: Some(info_hash),
        };
    }
    if let Some(reason) = pause_reason {
        return IngestPreviewItem {
            media_file_id: cand.media_file_id.clone(),
            catalog_item_id: cand.catalog_item_id.clone(),
            disposition: IngestDisposition::BlockedCircuitBreaker,
            decision: IngestDisposition::BlockedCircuitBreaker
                .as_str()
                .to_string(),
            reason: format!("auto-ingest circuit breaker paused: {reason}"),
            matched_info_hash: None,
        };
    }
    if !policy.auto_publish_enabled {
        return IngestPreviewItem {
            media_file_id: cand.media_file_id.clone(),
            catalog_item_id: cand.catalog_item_id.clone(),
            disposition: IngestDisposition::SkippedDisabled,
            decision: IngestDisposition::SkippedDisabled.as_str().to_string(),
            reason: "auto_publish_enabled is false".into(),
            matched_info_hash: None,
        };
    }
    if current_publishes_in_window >= cap {
        return IngestPreviewItem {
            media_file_id: cand.media_file_id.clone(),
            catalog_item_id: cand.catalog_item_id.clone(),
            disposition: IngestDisposition::BlockedRateCap,
            decision: IngestDisposition::BlockedRateCap.as_str().to_string(),
            reason: format!(
                "rolling 1h auto-publish cap reached ({current_publishes_in_window}/{cap})"
            ),
            matched_info_hash: None,
        };
    }
    IngestPreviewItem {
        media_file_id: cand.media_file_id.clone(),
        catalog_item_id: cand.catalog_item_id.clone(),
        disposition: IngestDisposition::Publish,
        decision: IngestDisposition::Publish.as_str().to_string(),
        reason: "eligible for fresh BEP-52 Hybrid private=1 auto-publish".into(),
        matched_info_hash: None,
    }
}

/// Open a regular file strictly without following symlinks (`O_NOFOLLOW` on Unix).
#[cfg(unix)]
fn open_file_nofollow_rw(path: &Path, write: bool) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .write(write)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .map_err(|e| {
            MonarrError::Policy(format!(
                "O_NOFOLLOW open failed for '{}': {e}",
                path.display()
            ))
        })
}

#[cfg(not(unix))]
fn open_file_nofollow_rw(path: &Path, write: bool) -> Result<File> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        MonarrError::Policy(format!("metadata failed for '{}': {e}", path.display()))
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(MonarrError::Policy(format!(
            "refusing non-regular or symlink '{}'",
            path.display()
        )));
    }
    OpenOptions::new()
        .read(true)
        .write(write)
        .open(path)
        .map_err(|e| MonarrError::Policy(format!("open failed for '{}': {e}", path.display())))
}

#[cfg(unix)]
fn sync_dir_best_effort(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir_best_effort(_dir: &Path) {}

/// Refuse to detach a hardlinked seed. Replacing it, even by a private
/// temporary copy, would split one payload across two physical files.
#[cfg(unix)]
fn private_seed_at(dir: &File, name: &std::ffi::OsStr) -> Result<File> {
    use std::os::unix::fs::MetadataExt;
    let file = crate::backend::open_seed_at(dir, name, true)?;
    file.try_lock()
        .map_err(|_| MonarrError::Policy("seed is in use".into()))?;
    if file.metadata()?.nlink() != 1 {
        return Err(MonarrError::Policy(
            "shared seed is read-only; repair requires the storage owner".into(),
        ));
    }
    Ok(file)
}

/// Compatibility probe for callers of the old copy-on-write API. A private
/// seed needs no detachment. Shared files are always held for review.
#[cfg(unix)]
pub fn break_hardlink_cow_nofollow(path: &Path) -> Result<bool> {
    monarr_storage::payload::guard_legacy_path(path)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let leaf = path
        .file_name()
        .ok_or_else(|| MonarrError::Policy("seed path requires filename".into()))?;
    let (dir, name) = crate::backend::seed_parent(parent, Path::new(leaf))?;
    match private_seed_at(&dir, name) {
        Ok(_) => Ok(false),
        Err(MonarrError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
pub fn break_hardlink_cow_nofollow(path: &Path) -> Result<bool> {
    monarr_storage::payload::guard_legacy_path(path)?;
    Err(MonarrError::Policy(
        "cannot prove exclusive seed ownership on this platform".into(),
    ))
}

pub(crate) fn validate_safe_seed_rel_path(rel_path: &Path) -> Result<()> {
    if rel_path.as_os_str().is_empty()
        || rel_path.as_os_str().as_encoded_bytes().contains(&b'\0')
        || rel_path.is_absolute()
        || rel_path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(MonarrError::Policy(format!(
            "unsafe seed relative path rejected '{}'",
            rel_path.display()
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn verify_seed_ancestors_no_symlink(
    seeds_dir: &Path,
    rel_path: &Path,
) -> Result<PathBuf> {
    validate_safe_seed_rel_path(rel_path)?;
    let root_meta = fs::symlink_metadata(seeds_dir).map_err(|e| {
        MonarrError::Policy(format!(
            "seeds dir unavailable '{}': {e}",
            seeds_dir.display()
        ))
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(MonarrError::Policy(format!(
            "refusing non-directory or symlink seeds root '{}'",
            seeds_dir.display()
        )));
    }
    let mut cur = seeds_dir.to_path_buf();
    let comps: Vec<_> = rel_path.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        cur.push(comp.as_os_str());
        if idx + 1 < comps.len() {
            match fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
                    return Err(MonarrError::Policy(format!(
                        "refusing symlink or non-directory component '{}'",
                        cur.display()
                    )));
                }
                Ok(_) => {}
                Err(e) => {
                    return Err(MonarrError::Policy(format!(
                        "seed directory component unavailable '{}': {e}",
                        cur.display()
                    )));
                }
            }
        }
    }
    Ok(cur)
}

/// Rewrite only an exclusively held, single-link seed. No copy is created.
/// The compatibility return value is always false on success.
pub fn rewrite_seed_piece_cow(
    seeds_dir: &Path,
    rel_path: &Path,
    offset: u64,
    data: &[u8],
) -> Result<bool> {
    validate_safe_seed_rel_path(rel_path)?;
    monarr_storage::payload::guard_legacy_path(seeds_dir.join(rel_path))?;
    #[cfg(unix)]
    let (mut f, broke) = {
        let (dir, name) = crate::backend::seed_parent(seeds_dir, rel_path)?;
        (private_seed_at(&dir, name)?, false)
    };
    #[cfg(not(unix))]
    let (mut f, broke) = {
        let full = verify_seed_ancestors_no_symlink(seeds_dir, rel_path)?;
        let broke = break_hardlink_cow_nofollow(&full)?;
        (open_file_nofollow_rw(&full, true)?, broke)
    };
    let len = f.metadata()?.len();
    if offset
        .checked_add(data.len() as u64)
        .is_none_or(|end| end > len)
    {
        return Err(MonarrError::Policy("piece extends beyond seed file".into()));
    }
    f.seek(SeekFrom::Start(offset))?;
    f.write_all(data)?;
    f.sync_data()?;
    Ok(broke)
}

/// Verify media container integrity using `monarr-probe` over an `O_NOFOLLOW` descriptor.
///
/// Rejects explicit `probe_passed == Some(false)`, symlinks, non-regular files, and
/// unreadable/truncated headers. When `require_container_magic` is `true`, `.mkv`/`.mp4`
/// files must parse a valid Matroska or MP4 header structure.
pub fn verify_probe_integrity(
    path: &Path,
    probe_passed: Option<bool>,
    require_container_magic: bool,
) -> Result<Option<serde_json::Value>> {
    if probe_passed == Some(false) {
        return Err(MonarrError::Policy(
            "monarr-probe integrity check failed".into(),
        ));
    }
    let mut file = open_file_nofollow_rw(path, false)?;
    let header = monarr_probe::probe_verified_header(&mut file).map_err(|e| {
        MonarrError::Policy(format!(
            "monarr-probe header verification failed for '{}': {e}",
            path.display()
        ))
    })?;
    if require_container_magic {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(ext.as_str(), "mkv" | "mp4" | "m4v" | "mov" | "webm")
            && header.partial.is_none()
        {
            return Err(MonarrError::Policy(format!(
                "corrupt or unrecognized {ext} container header at '{}'",
                path.display()
            )));
        }
    }
    Ok(header.partial)
}

/// Compute a file's BEP-52 SHA-256 `pieces_root` (64 lowercase hex; `""` for 0-byte files)
/// via `monarr_metainfo::merkle`, reading over an `O_NOFOLLOW` descriptor with TOCTOU size checks.
pub fn compute_file_pieces_root_hex(
    path: &Path,
    piece_length: Option<u64>,
) -> Result<(String, u64)> {
    hash_seed_descriptor(open_file_nofollow_rw(path, false)?, path, piece_length)
}

pub(crate) fn hash_seed_descriptor(
    mut file: File,
    path: &Path,
    piece_length: Option<u64>,
) -> Result<(String, u64)> {
    use std::io::Seek;
    file.rewind()?;
    if piece_length.is_some_and(|v| !v.is_power_of_two() || !(16384..=16777216).contains(&v)) {
        return Err(MonarrError::Policy("invalid piece length".into()));
    }
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(MonarrError::Policy(format!(
            "pieces_root requires regular file '{}'",
            path.display()
        )));
    }
    let expected_len = meta.len();
    if expected_len == 0 {
        return Ok((String::new(), 0));
    }
    let pl = piece_length.unwrap_or_else(|| auto_piece_length(expected_len));
    let pl_usize = usize::try_from(pl)
        .map_err(|_| MonarrError::Config("piece_length exceeds addressable usize".into()))?;
    let mut read_total = 0u64;

    if expected_len <= pl {
        let expected_usize = usize::try_from(expected_len)
            .map_err(|_| MonarrError::Storage("single-piece file exceeds usize".into()))?;
        let mut data = Vec::with_capacity(expected_usize);
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            read_total = read_total
                .checked_add(n as u64)
                .ok_or_else(|| MonarrError::Storage("hashed byte count overflow".into()))?;
            if read_total > expected_len {
                return Err(MonarrError::Storage(format!(
                    "file '{}' grew during BEP-52 hashing",
                    path.display()
                )));
            }
            data.extend_from_slice(&buf[..n]);
        }
        if read_total != expected_len {
            return Err(MonarrError::Storage(format!(
                "file '{}' changed size during BEP-52 hashing",
                path.display()
            )));
        }
        let root = compute_single_piece_file_merkle_root(&data);
        return Ok((hex::encode(root), expected_len));
    }

    let mut piece_hashes = Vec::new();
    let mut piece_buf = vec![0u8; pl_usize];
    let mut in_piece = 0usize;
    loop {
        let n = file.read(&mut piece_buf[in_piece..])?;
        if n == 0 {
            break;
        }
        read_total = read_total
            .checked_add(n as u64)
            .ok_or_else(|| MonarrError::Storage("hashed byte count overflow".into()))?;
        if read_total > expected_len {
            return Err(MonarrError::Storage(format!(
                "file '{}' grew during BEP-52 hashing",
                path.display()
            )));
        }
        in_piece += n;
        if in_piece == pl_usize {
            piece_hashes.push(compute_piece_merkle_root(&piece_buf, pl_usize));
            in_piece = 0;
        }
    }
    if read_total != expected_len {
        return Err(MonarrError::Storage(format!(
            "file '{}' changed size during BEP-52 hashing",
            path.display()
        )));
    }
    if in_piece > 0 {
        piece_hashes.push(compute_piece_merkle_root(&piece_buf[..in_piece], pl_usize));
    }
    let root = compute_file_merkle_root(&piece_hashes, pl_usize);
    Ok((hex::encode(root), expected_len))
}

fn ensure_subdir_no_symlink(root: &Path, sub: &str) -> Result<PathBuf> {
    let root_meta = fs::symlink_metadata(root).map_err(|e| {
        MonarrError::Policy(format!("seeds dir unavailable '{}': {e}", root.display()))
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(MonarrError::Policy(format!(
            "refusing non-directory or symlink root '{}'",
            root.display()
        )));
    }
    let rel = Path::new(sub);
    validate_safe_seed_rel_path(rel)?;
    let target = root.join(rel);
    match fs::symlink_metadata(&target) {
        Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
            return Err(MonarrError::Policy(format!(
                "refusing symlink or non-directory seed folder '{}'",
                target.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&target).map_err(|err| {
                MonarrError::Storage(format!(
                    "failed creating seed folder '{}': {err}",
                    target.display()
                ))
            })?;
        }
        Err(e) => return Err(MonarrError::Storage(e.to_string())),
    }
    Ok(target)
}

fn hardlink_into_seeds(
    seeds_dir: &Path,
    info_hash_v1: &str,
    src_path: &Path,
    rel_dest: &Path,
) -> Result<PathBuf> {
    let hash_low = info_hash_v1.to_ascii_lowercase();
    if hash_low.len() != 40 || !hash_low.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MonarrError::Policy(
            "invalid info_hash_v1 for seed folder".into(),
        ));
    }
    validate_safe_seed_rel_path(rel_dest)?;
    monarr_storage::payload::guard_legacy_path(src_path)?;
    monarr_storage::payload::guard_legacy_path(seeds_dir.join(&hash_low).join(rel_dest))?;
    let release_dir = ensure_subdir_no_symlink(seeds_dir, &hash_low)?;
    link_seed(release_dir, src_path, rel_dest)
}

fn link_seed(release_dir: PathBuf, src_path: &Path, rel_dest: &Path) -> Result<PathBuf> {
    validate_safe_seed_rel_path(rel_dest)?;
    monarr_storage::payload::guard_legacy_path(src_path)?;
    monarr_storage::payload::guard_legacy_path(release_dir.join(rel_dest))?;
    let source = open_file_nofollow_rw(src_path, false)?;
    source
        .try_lock_shared()
        .map_err(|_| MonarrError::Policy("seed is being repaired".into()))?;
    let src = source.metadata()?;
    if !src.is_file() {
        return Err(MonarrError::Policy("expected regular seed file".into()));
    }
    let mut cur = release_dir;
    let comps: Vec<_> = rel_dest.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        cur.push(comp.as_os_str());
        if idx + 1 < comps.len() {
            match fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
                    return Err(MonarrError::Policy(format!(
                        "refusing symlink or non-directory seed parent '{}'",
                        cur.display()
                    )));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&cur)?;
                }
                Err(e) => return Err(MonarrError::Storage(e.to_string())),
            }
        }
    }

    // Never open a destination for writing. The only valid retry is an
    // existing name for this exact input inode, even if other bytes match.
    match fs::hard_link(src_path, &cur) {
        Ok(()) => {
            if let Some(parent) = cur.parent() {
                sync_dir_best_effort(parent);
            }
        }
        #[cfg(unix)]
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(MonarrError::Storage(format!(
                "A hard link on the same filesystem is required for Mycelium seeding: {e}"
            )))
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dest = fs::symlink_metadata(&cur)?;
        if !dest.is_file() || dest.dev() != src.dev() || dest.ino() != src.ino() {
            return Err(MonarrError::Policy(
                "seed destination is a different file".into(),
            ));
        }
    }
    Ok(cur)
}

pub(crate) fn persist_swarm_torrent_0600(
    torrents_dir: &Path,
    info_hash: &str,
    bytes: &[u8],
) -> Result<PathBuf> {
    let lower = info_hash.to_ascii_lowercase();
    if lower.len() != 40 || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MonarrError::Policy(
            "invalid info_hash_v1 for torrent persistence".into(),
        ));
    }
    let dir_meta = fs::symlink_metadata(torrents_dir)?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(MonarrError::Policy(
            "torrents_dir must be a non-symlink directory".into(),
        ));
    }
    let dest = torrents_dir.join(format!("{lower}.torrent"));
    let tmp = torrents_dir.join(format!(".{lower}.{}.tmp", Uuid::new_v4()));
    #[cfg(unix)]
    let mut f = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&tmp)?
    };
    #[cfg(not(unix))]
    let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_data()?;
    drop(f);
    fs::rename(&tmp, &dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        MonarrError::Storage(format!("failed finalizing swarm torrent: {e}"))
    })?;
    sync_dir_best_effort(torrents_dir);
    Ok(dest)
}

/// A different torrent can name the same file. Check the profile before
/// creating even the temporary season directory or publishing a fresh hash.
pub(crate) async fn require_legacy_profile(db: &SwarmDb) -> Result<()> {
    db.call_conn(|conn| check_legacy_profile(conn)).await
}

fn check_legacy_profile(conn: &rusqlite::Connection) -> Result<()> {
    let managed: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM swarm_broker_profile)",
            [],
            |r| r.get(0),
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    if managed {
        return Err(MonarrError::Policy(
            "Managed Mycelium profile requires the storage owner".into(),
        ));
    }
    Ok(())
}

/// The module serializes this check and legacy staging with broker admission.
/// A damaged or empty broker receipt still reserves the release for its owner.
/// Removing the staged job leaves that reservation and the broker payload intact.
pub(crate) async fn require_legacy_seed(db: &SwarmDb, v1: &str, v2: &str) -> Result<()> {
    let hashes = [v1.to_ascii_lowercase(), v2.to_ascii_lowercase()];
    db.call_conn(move |conn| {
        check_legacy_profile(conn)?;
        let managed: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_broker_seed_reservations
                               WHERE info_hash_v1=?1 OR info_hash_v2=?2)
                     OR EXISTS(SELECT 1 FROM swarm_staged_torrents
                               WHERE (info_hash_v1=?1 OR info_hash_v2=?2) AND broker_seed IS NOT NULL)",
                hashes,
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if managed {
            return Err(MonarrError::Policy(
                "Managed Mycelium seed requires the storage owner".into(),
            ));
        }
        Ok(())
    })
    .await
}

async fn lookup_active_release_by_pieces_root(
    catalog_db: &SwarmCatalogDb,
    pieces_root_hex: &str,
    length_bytes: u64,
) -> Result<Vec<String>> {
    let root = pieces_root_hex.trim().to_ascii_lowercase();
    if root.is_empty() && length_bytes > 0 {
        return Ok(Vec::new());
    }
    let len_i64 = i64::try_from(length_bytes)
        .map_err(|_| MonarrError::Policy("length_bytes overflows i64".into()))?;
    catalog_db
        .call_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT f.info_hash_v1
                     FROM catalog_release_files f
                     JOIN catalog_releases r ON r.info_hash_v1 = f.info_hash_v1
                     WHERE f.pieces_root_hex = ?1
                       AND f.length_bytes = ?2
                       AND r.quarantined_state = 'active' AND r.file_count=1 ORDER BY r.info_hash_v1",
                )
                .map_err(|e| {
                    MonarrError::Database(format!("active pieces_root lookup prepare failed: {e}"))
                })?;
            let rows = stmt
                .query_map(params![root, len_i64], |r| r.get::<_, String>(0))
                .map_err(|e| {
                    MonarrError::Database(format!("active pieces_root lookup failed: {e}"))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| MonarrError::Database(format!("row error: {e}")))?);
            }
            Ok(out)
        })
        .await
}

pub(crate) async fn query_circuit_breaker_reason(
    swarm_db: &SwarmDb,
    member_id: &str,
) -> Result<Option<String>> {
    let mid = member_id.to_string();
    swarm_db
        .call_conn(move |conn| {
            let reason: Option<Option<String>> = conn
                .query_row(
                    "SELECT auto_ingest_paused_reason FROM swarm_member_state WHERE member_id = ?1",
                    params![mid],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(format!("circuit breaker query failed: {e}")))?;
            Ok(reason.flatten().filter(|s| !s.trim().is_empty()))
        })
        .await
}

async fn persist_circuit_breaker_reason(
    swarm_db: &SwarmDb,
    member_id: &str,
    reason: Option<String>,
    now: DateTime<Utc>,
) -> Result<()> {
    let mid = member_id.to_string();
    let ts = now.to_rfc3339_opts(SecondsFormat::Micros, true);
    swarm_db
        .call_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(format!("circuit breaker tx begin: {e}")))?;
            tx.execute(
                "INSERT OR IGNORE INTO swarm_member_state
                 (member_id, unpaid_clawback_debt_mbp, activation_proof_claimed, self_retract_count_90d, updated_at)
                 VALUES (?1, 0, 0, 0, ?2)",
                params![mid, ts],
            )
            .map_err(|e| MonarrError::Database(format!("member state init failed: {e}")))?;
            tx.execute(
                "UPDATE swarm_member_state
                 SET auto_ingest_paused_reason = ?2, updated_at = ?3
                 WHERE member_id = ?1",
                params![mid, reason, ts],
            )
            .map_err(|e| MonarrError::Database(format!("circuit breaker update failed: {e}")))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(format!("circuit breaker tx commit: {e}")))?;
            Ok(())
        })
        .await
}

pub(crate) async fn query_active_auto_publish_flag_reason(
    swarm_db: &SwarmDb,
) -> Result<Option<String>> {
    swarm_db.call_conn(|conn| active_flag(conn)).await
}

fn active_flag(conn: &rusqlite::Connection) -> Result<Option<String>> {
    let row: Option<(String, String, String)> = conn
                .query_row(
                    "SELECT f.flag_id, f.info_hash_v1, f.status
                     FROM swarm_flags f
                     JOIN swarm_ingest_queue q ON q.published_info_hash = f.info_hash_v1
                     WHERE q.decision = 'publish'
                       AND lower(f.status) NOT IN (
                           'resolved', 'dismissed', 'rejected', 'ruled_dismissed', 'ruled_rejected', 'withdrawn'
                       )
                     ORDER BY f.created_at DESC
                     LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(|e| MonarrError::Database(format!("active flag check failed: {e}")))?;
    Ok(row.map(|(fid, hash, status)| format!("active_bad_upload_flag:{fid}:{hash}:{status}")))
}

pub(crate) async fn count_recent_auto_publishes(
    swarm_db: &SwarmDb,
    now: DateTime<Utc>,
) -> Result<u32> {
    swarm_db
        .call_conn(move |conn| recent_publishes(conn, now))
        .await
}

fn recent_publishes(conn: &rusqlite::Connection, now: DateTime<Utc>) -> Result<u32> {
    let cutoff = now - ChronoDuration::seconds(AUTO_PUBLISH_WINDOW_SECS);
    // Count future timestamps as well, so a clock rollback cannot reset the quota.
    conn.query_row(
        "SELECT count(*) FROM swarm_ingest_queue WHERE decision = 'publish'
         AND julianday(updated_at) >= julianday(?1)",
        [cutoff.to_rfc3339()],
        |r| r.get(0),
    )
    .map_err(|e| MonarrError::Database(format!("rate cap query failed: {e}")))
}

#[allow(clippy::too_many_arguments)]
async fn record_ingest_decision(
    swarm_db: &SwarmDb,
    cand: &IngestCandidate,
    pieces_root_hex: Option<&str>,
    disposition: IngestDisposition,
    reason: &str,
    published_info_hash: Option<&str>,
    now: DateTime<Utc>,
    publish_guard: Option<(&str, u32)>,
) -> Result<()> {
    let guard = publish_guard.map(|(member, cap)| (member.to_owned(), cap));
    let id = Uuid::new_v4().to_string();
    let mf_id = cand.media_file_id.clone();
    let cat_id = cand.catalog_item_id.clone();
    let src_backend = cand.source_backend.clone();
    // A tracker hint may include a private passkey, including on the rejection path.
    let src_dom = cand
        .source_tracker_domain
        .as_deref()
        .and_then(extract_host_strict_ingest);
    let tags_json = serde_json::to_string(&cand.tags)
        .map_err(|e| MonarrError::Internal(format!("serialize tags failed: {e}")))?;
    let lib_path = cand.library_path.to_string_lossy().to_string();
    let pr = pieces_root_hex.map(str::to_string);
    let decision = disposition.as_str().to_string();
    let dec_reason = reason.to_string();
    let pub_hash = published_info_hash.map(str::to_string);
    let ts = now.to_rfc3339_opts(SecondsFormat::Micros, true);

    swarm_db
        .call_conn(move |conn| {
            // The EXCLUSIVE actor serializes this final quota/flag recheck with the
            // durable reservation. Concurrent workers can never spend the same slot.
            if disposition == IngestDisposition::Publish {
                let (member, cap) =
                    guard.ok_or_else(|| MonarrError::Policy("missing ingest guard".into()))?;
                let paused: bool = conn
                    .query_row(
                        "SELECT cryo OR EXISTS(SELECT 1 FROM swarm_member_state
                       WHERE member_id=?1 AND coalesce(auto_ingest_paused_reason, '')<>'')
                     FROM swarm_controls WHERE singleton=1",
                        [member],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if paused || active_flag(conn)?.is_some() {
                    return Err(MonarrError::Policy(
                        "auto-ingest paused during publication".into(),
                    ));
                }
                if recent_publishes(conn, now)? >= cap.min(HARD_MAX_AUTO_PUBLISHES_PER_HOUR) {
                    return Err(MonarrError::Policy("auto-publish quota exhausted".into()));
                }
            }
            let changed = conn
                .execute(
                    "INSERT INTO swarm_ingest_queue (
                    id, media_file_id, catalog_item_id, source_backend,
                    source_tracker_domain, source_tags_json, library_path,
                    pieces_root_hex, decision, decision_reason,
                    published_info_hash, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(media_file_id) DO UPDATE SET
                    decision = excluded.decision,
                    decision_reason = excluded.decision_reason,
                    pieces_root_hex = excluded.pieces_root_hex,
                    published_info_hash = excluded.published_info_hash,
                    updated_at = excluded.updated_at
                 WHERE swarm_ingest_queue.decision <> 'publish'",
                    params![
                        id,
                        mf_id,
                        cat_id,
                        src_backend,
                        src_dom,
                        tags_json,
                        lib_path,
                        pr,
                        decision,
                        dec_reason,
                        pub_hash,
                        ts,
                        ts,
                    ],
                )
                .map_err(|e| MonarrError::Database(format!("ingest queue upsert failed: {e}")))?;
            if changed == 0 && disposition == IngestDisposition::Publish {
                return Err(MonarrError::Policy(
                    "media file already auto-published".into(),
                ));
            }
            Ok(())
        })
        .await
}

fn manifest_media_kind(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => "movie",
        MediaKind::Tv | MediaKind::ChannelFeed | MediaKind::LiveChannel => "tv",
        MediaKind::Music | MediaKind::Audiobook => "music",
        MediaKind::Book | MediaKind::Comic | MediaKind::Manga => "book",
        MediaKind::Subtitle | MediaKind::Adult => "other",
    }
}

fn build_manifest_from_built(
    cand: &IngestCandidate,
    meta: &TorrentMetainfo,
    torrent_bytes: &[u8],
    member_id: &str,
    swarm_id_short: &str,
    log_seq: u64,
    now: DateTime<Utc>,
) -> Result<ReleaseManifestPayload> {
    let (_root, raw_info_opt) = decode_with_raw_info(torrent_bytes)?;
    let raw_info = raw_info_opt
        .ok_or_else(|| MonarrError::Parse("built swarm torrent missing raw info dict".into()))?;
    let raw_info_sha256 = hex::encode(Sha256::digest(raw_info));
    let info_hash_v1 = meta.info_hash_v1_hex.to_ascii_lowercase();
    let info_hash_v2 = meta
        .info_hash_v2_hex
        .as_deref()
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            MonarrError::Policy("swarm auto-publish requires BEP-52 Hybrid info_hash_v2".into())
        })?;

    if !meta.is_private {
        return Err(MonarrError::Policy(
            "swarm auto-publish refused non-private metainfo".into(),
        ));
    }
    let expected_source = format!("{SWARM_INFO_SOURCE_PREFIX}{swarm_id_short}");
    if meta.source.as_deref() != Some(expected_source.as_str()) {
        return Err(MonarrError::Policy(format!(
            "swarm auto-publish source mismatch: expected '{expected_source}'"
        )));
    }
    if let Some(ref ext_v1) = cand.external_info_hash_v1 {
        if info_hash_v1.eq_ignore_ascii_case(ext_v1.trim()) {
            return Err(MonarrError::Policy(
                "info_hash_v1 collision with external torrent refused fail-closed".into(),
            ));
        }
    }
    if let Some(ref ext_v2) = cand.external_info_hash_v2 {
        if info_hash_v2.eq_ignore_ascii_case(ext_v2.trim()) {
            return Err(MonarrError::Policy(
                "info_hash_v2 collision with external torrent refused fail-closed".into(),
            ));
        }
    }

    let mut files = Vec::new();
    for f in &meta.files {
        if f.is_padding {
            continue;
        }
        let rel = f
            .relative_path
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        let pieces_root = match f.pieces_root {
            Some(r) => hex::encode(r),
            None if f.length == 0 => String::new(),
            None => {
                return Err(MonarrError::Policy(format!(
                    "BEP-52 file '{rel}' missing pieces_root"
                )));
            }
        };
        files.push(ManifestFileEntry {
            rel_path: rel,
            length: f.length,
            pieces_root,
        });
    }

    let category = cand.category.unwrap_or(match cand.media_kind {
        MediaKind::Movie => 2000,
        MediaKind::Tv => 5000,
        MediaKind::Music | MediaKind::Audiobook => 3000,
        MediaKind::Book | MediaKind::Comic | MediaKind::Manga => 7000,
        _ => 8000,
    });

    let payload = ReleaseManifestPayload {
        log_seq,
        info_hash_v1,
        info_hash_v2,
        raw_info_sha256,
        title: cand.title.clone(),
        clean_title: cand.title.to_ascii_lowercase(),
        category,
        media_kind: manifest_media_kind(cand.media_kind).to_string(),
        imdb_id: cand.imdb_id.clone(),
        tmdb_id: cand.tmdb_id,
        tvdb_id: cand.tvdb_id,
        season: cand.season,
        episode: cand.episode,
        year: cand.year,
        mediainfo: cand.probe_mediainfo.clone(),
        tags: Vec::new(),
        total_bytes: files.iter().map(|entry| entry.length).sum(),
        piece_length: meta.piece_length,
        private: 1,
        info_source: expected_source,
        files,
        uploader_id: member_id.to_string(),
        published_at: now,
        is_freeleech: false,
        bounty_milli: 1_000,
        fulfills_request_id: cand.fulfills_request_id.clone(),
        supersedes: cand.supersedes.clone(),
    };
    payload.validate()?;
    Ok(payload)
}

mod season;
/// Persisted Ingest-to-Swarm execution service bound to isolated `swarm-data/` actors.
#[derive(Clone)]
pub struct SwarmIngestService {
    paths: SwarmPaths,
    swarm_db: SwarmDb,
    catalog_db: SwarmCatalogDb,
    swarm_id_hex: String,
    swarm_id_short: String,
    member_id: String,
    bt_cfg: BtNativeConfig,
}

impl SwarmIngestService {
    pub fn new(
        paths: SwarmPaths,
        cfg: &SwarmConfig,
        swarm_db: SwarmDb,
        catalog_db: SwarmCatalogDb,
        swarm_id_hex: String,
        swarm_id_short: String,
        member_id: String,
    ) -> Result<Self> {
        let short = validate_swarm_id_short(&swarm_id_short)?;
        let bt_cfg = strict_swarm_bt_config(&paths, cfg);
        Ok(Self {
            paths,
            swarm_db,
            catalog_db,
            swarm_id_hex,
            swarm_id_short: short,
            member_id,
            bt_cfg,
        })
    }

    pub fn paths(&self) -> &SwarmPaths {
        &self.paths
    }

    /// Inspect `swarm_flags` for any active Bad-Upload Flag against an auto-published release
    /// and persist `auto_ingest_paused_reason` in `swarm_member_state` immediately.
    pub async fn sync_circuit_breaker(&self, now: DateTime<Utc>) -> Result<Option<String>> {
        if let Some(existing) =
            query_circuit_breaker_reason(&self.swarm_db, &self.member_id).await?
        {
            return Ok(Some(existing));
        }
        if let Some(flag_reason) = query_active_auto_publish_flag_reason(&self.swarm_db).await? {
            persist_circuit_breaker_reason(
                &self.swarm_db,
                &self.member_id,
                Some(flag_reason.clone()),
                now,
            )
            .await?;
            return Ok(Some(flag_reason));
        }
        Ok(None)
    }

    /// Explicitly clear a persisted circuit-breaker pause after operator review.
    pub async fn clear_circuit_breaker(&self, now: DateTime<Utc>) -> Result<()> {
        persist_circuit_breaker_reason(&self.swarm_db, &self.member_id, None, now).await
    }

    pub async fn recent_auto_publish_count(&self, now: DateTime<Utc>) -> Result<u32> {
        count_recent_auto_publishes(&self.swarm_db, now).await
    }

    /// Execute the full Step A -> Step B -> Step C pipeline for one candidate.
    pub async fn ingest_candidate(
        &self,
        policy: &SwarmIngestPolicy,
        candidate: &IngestCandidate,
        signing_key: &SwarmSigningKey,
        next_log_seq: u64,
        now: DateTime<Utc>,
    ) -> Result<IngestOutcome> {
        require_legacy_profile(&self.swarm_db).await?;
        self.paths.ensure_dirs_0700()?;
        // Step A: hard immutable guardrails (always enforced even if policy is permissive).
        if let Some((disp, reason)) = check_step_a_guardrails(candidate, true) {
            record_ingest_decision(
                &self.swarm_db,
                candidate,
                None,
                disp,
                &reason,
                None,
                now,
                None,
            )
            .await?;
            return Ok(IngestOutcome {
                media_file_id: candidate.media_file_id.clone(),
                disposition: disp,
                decision: disp.as_str().to_string(),
                reason,
                pieces_root_hex: None,
                matched_info_hash: None,
                seed_paths: Vec::new(),
                torrent_path: None,
                manifest: None,
            });
        }

        if !policy.auto_cross_seed_enabled && !policy.auto_publish_enabled {
            let reason = "auto_cross_seed_enabled and auto_publish_enabled are both false";
            return Ok(IngestOutcome {
                media_file_id: candidate.media_file_id.clone(),
                disposition: IngestDisposition::SkippedDisabled,
                decision: IngestDisposition::SkippedDisabled.as_str().to_string(),
                reason: reason.to_string(),
                pieces_root_hex: None,
                matched_info_hash: None,
                seed_paths: Vec::new(),
                torrent_path: None,
                manifest: None,
            });
        }

        let enriched;
        let candidate = if candidate.source_backend == "qbittorrent"
            && policy
                .allowed_source_backends
                .iter()
                .any(|b| b == "qbittorrent")
        {
            enriched = probe_qbit(candidate);
            &enriched
        } else {
            candidate
        };

        if let Some((disp, reason)) = check_policy_filters(policy, candidate) {
            record_ingest_decision(
                &self.swarm_db,
                candidate,
                None,
                disp,
                &reason,
                None,
                now,
                None,
            )
            .await?;
            return Ok(IngestOutcome {
                media_file_id: candidate.media_file_id.clone(),
                disposition: disp,
                decision: disp.as_str().to_string(),
                reason,
                pieces_root_hex: None,
                matched_info_hash: None,
                seed_paths: Vec::new(),
                torrent_path: None,
                manifest: None,
            });
        }

        // Only our private temporary directory can become a multi-file qBittorrent release.
        let prepared = if candidate.season_files.is_empty() {
            None
        } else {
            Some(season::prepare(&self.paths, policy, candidate)?)
        };
        let candidate = prepared.as_ref().map_or(candidate, |(_, pack)| pack);
        let release_files = scan_release_tree_safe(&candidate.library_path)?;
        for file_path in &release_files {
            if let Err(err) = verify_probe_integrity(
                file_path,
                candidate.probe_passed,
                candidate.verify_container_magic,
            ) {
                let reason = err.to_string();
                record_ingest_decision(
                    &self.swarm_db,
                    candidate,
                    None,
                    IngestDisposition::BlockedQuality,
                    &reason,
                    None,
                    now,
                    None,
                )
                .await?;
                return Ok(IngestOutcome {
                    media_file_id: candidate.media_file_id.clone(),
                    disposition: IngestDisposition::BlockedQuality,
                    decision: IngestDisposition::BlockedQuality.as_str().to_string(),
                    reason,
                    pieces_root_hex: None,
                    matched_info_hash: None,
                    seed_paths: Vec::new(),
                    torrent_path: None,
                    manifest: None,
                });
            }
        }

        // Step B: use the BEP-52 pieces_root index to find a hard-link candidate.
        if release_files.len() == 1 {
            let (pieces_root_hex, actual_len) =
                compute_file_pieces_root_hex(&release_files[0], candidate.piece_length)?;
            let matches = lookup_active_release_by_pieces_root(
                &self.catalog_db,
                &pieces_root_hex,
                actual_len,
            )
            .await?;
            if let Some(matched_hash) = matches.into_iter().next() {
                if !policy.auto_cross_seed_enabled {
                    let reason = "matching catalog release found but auto_cross_seed_enabled=false";
                    return Ok(IngestOutcome {
                        media_file_id: candidate.media_file_id.clone(),
                        disposition: IngestDisposition::SkippedDisabled,
                        decision: IngestDisposition::SkippedDisabled.as_str().to_string(),
                        reason: reason.to_string(),
                        pieces_root_hex: Some(pieces_root_hex),
                        matched_info_hash: Some(matched_hash),
                        seed_paths: Vec::new(),
                        torrent_path: None,
                        manifest: None,
                    });
                }
                // The remote release can use a different filename than the library.
                let lookup = matched_hash.clone();
                let (fname, v2): (String, String) = self
                    .catalog_db
                    .call_conn(move |c| {
                        c.query_row(
                            "SELECT f.rel_path, r.info_hash_v2 FROM catalog_release_files f
                             JOIN catalog_releases r USING(info_hash_v1)
                             WHERE f.info_hash_v1=?1 AND r.quarantined_state='active' AND r.file_count=1",
                            [lookup],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))
                    })
                    .await?;
                require_legacy_seed(&self.swarm_db, &matched_hash, &v2).await?;
                let seed_dest = hardlink_into_seeds(
                    &self.paths.seeds_dir(),
                    &matched_hash,
                    &release_files[0],
                    Path::new(&fname),
                )?;
                let reason = format!("hard-linked cross-seed matched {matched_hash}");
                record_ingest_decision(
                    &self.swarm_db,
                    candidate,
                    Some(&pieces_root_hex),
                    IngestDisposition::CrossSeed,
                    &reason,
                    Some(&matched_hash),
                    now,
                    None,
                )
                .await?;
                return Ok(IngestOutcome {
                    media_file_id: candidate.media_file_id.clone(),
                    disposition: IngestDisposition::CrossSeed,
                    decision: IngestDisposition::CrossSeed.as_str().to_string(),
                    reason,
                    pieces_root_hex: Some(pieces_root_hex),
                    matched_info_hash: Some(matched_hash),
                    seed_paths: vec![seed_dest],
                    torrent_path: None,
                    manifest: None,
                });
            }
        }

        if prepared.is_some() {
            if let Some(outcome) = season::match_pack(self, policy, candidate, now).await? {
                return Ok(outcome);
            }
        }

        // Step C: circuit-breaker pause + rolling 1h rate cap + BEP-52 Hybrid publish.
        let pause_reason = match policy.circuit_breaker_paused_reason.clone() {
            Some(r) => Some(r),
            None => self.sync_circuit_breaker(now).await?,
        };
        if let Some(pause) = pause_reason {
            let reason = format!("auto-ingest circuit breaker paused: {pause}");
            record_ingest_decision(
                &self.swarm_db,
                candidate,
                None,
                IngestDisposition::BlockedCircuitBreaker,
                &reason,
                None,
                now,
                None,
            )
            .await?;
            return Ok(IngestOutcome {
                media_file_id: candidate.media_file_id.clone(),
                disposition: IngestDisposition::BlockedCircuitBreaker,
                decision: IngestDisposition::BlockedCircuitBreaker
                    .as_str()
                    .to_string(),
                reason,
                pieces_root_hex: None,
                matched_info_hash: None,
                seed_paths: Vec::new(),
                torrent_path: None,
                manifest: None,
            });
        }

        if !policy.auto_publish_enabled {
            let reason = "auto_publish_enabled is false";
            return Ok(IngestOutcome {
                media_file_id: candidate.media_file_id.clone(),
                disposition: IngestDisposition::SkippedDisabled,
                decision: IngestDisposition::SkippedDisabled.as_str().to_string(),
                reason: reason.to_string(),
                pieces_root_hex: None,
                matched_info_hash: None,
                seed_paths: Vec::new(),
                torrent_path: None,
                manifest: None,
            });
        }

        let recent = count_recent_auto_publishes(&self.swarm_db, now).await?;
        let cap = policy.effective_max_auto_publishes_per_hour();
        if recent >= cap {
            let reason = format!("rolling 1h auto-publish cap reached ({recent}/{cap})");
            record_ingest_decision(
                &self.swarm_db,
                candidate,
                None,
                IngestDisposition::BlockedRateCap,
                &reason,
                None,
                now,
                None,
            )
            .await?;
            return Ok(IngestOutcome {
                media_file_id: candidate.media_file_id.clone(),
                disposition: IngestDisposition::BlockedRateCap,
                decision: IngestDisposition::BlockedRateCap.as_str().to_string(),
                reason,
                pieces_root_hex: None,
                matched_info_hash: None,
                seed_paths: Vec::new(),
                torrent_path: None,
                manifest: None,
            });
        }

        let mut make_opts = MakeTorrentV2Options::swarm_preset(
            candidate.library_path.clone(),
            &self.swarm_id_short,
            "Monarr-Swarm/1.0".to_string(),
        )?;
        make_opts.base.piece_length = candidate.piece_length;
        let is_single_file = candidate.library_path.is_file();
        let single_ext = if is_single_file {
            let ext = candidate
                .library_path
                .extension()
                .and_then(|v| v.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            match ext.as_str() {
                "mkv" | "mp4" | "webm" | "mov" | "m4v" | "avi" | "ts" | "m2ts" | "mp3" | "flac"
                | "m4a" => ext,
                _ => "bin".to_string(),
            }
        } else {
            String::new()
        };
        let built = tokio::task::spawn_blocking(move || {
            if is_single_file {
                monarr_maker::build_mycelium_file(&make_opts, &format!("media.{single_ext}"))
            } else {
                build_torrent_v2(&make_opts)
            }
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("torrent build task panicked: {e}")))??;
        let validated_meta = validate_swarm_metainfo(&built.bytes, &self.bt_cfg)?;

        let payload = build_manifest_from_built(
            candidate,
            &validated_meta,
            &built.bytes,
            &self.member_id,
            &self.swarm_id_short,
            next_log_seq,
            now,
        )?;
        require_legacy_seed(&self.swarm_db, &payload.info_hash_v1, &payload.info_hash_v2).await?;
        let manifest = ReleaseManifest::sign(signing_key, &self.swarm_id_hex, payload)?;
        let info_hash_v1 = manifest.payload().info_hash_v1.clone();
        let primary_root = manifest
            .payload()
            .files
            .first()
            .map(|f| f.pieces_root.clone());

        // Seed locally first (hardlink into swarm-data/seeds/ + persist 0600 .torrent)
        // on a blocking worker so multi-file copies and fsyncs never stall Tokio threads.
        let seeds_dir = self.paths.seeds_dir();
        let torrents_dir = self.paths.torrents_dir();
        let lib_path = candidate.library_path.clone();
        let ih_seed = info_hash_v1.clone();
        let single_rel = if is_single_file {
            Some(validated_meta.files[0].relative_path.clone())
        } else {
            None
        };
        let files_for_seed = release_files.clone();
        let torrent_bytes_for_persist = built.bytes.clone();
        let (seed_paths, torrent_path) = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut seed_paths = Vec::with_capacity(files_for_seed.len());
            if let Some(fname) = single_rel {
                seed_paths.push(hardlink_into_seeds(
                    &seeds_dir,
                    &ih_seed,
                    &lib_path,
                    Path::new(&fname),
                )?);
            } else {
                for f in &files_for_seed {
                    let rel = f
                        .strip_prefix(&lib_path)
                        .map_err(|e| MonarrError::Storage(e.to_string()))?;
                    seed_paths.push(hardlink_into_seeds(&seeds_dir, &ih_seed, f, rel)?);
                }
            }
            let torrent_path =
                persist_swarm_torrent_0600(&torrents_dir, &ih_seed, &torrent_bytes_for_persist)?;
            Ok((seed_paths, torrent_path))
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("seed staging task panicked: {e}")))??;

        // Persist signed ReleaseManifest into local catalog + record queue decision.
        let manifest_json = String::from_utf8(manifest.to_bounded_json()?)
            .map_err(|e| MonarrError::Parse(format!("manifest UTF-8 error: {e}")))?;
        let cat_input = manifest
            .payload()
            .to_catalog_release_input(manifest_json, manifest.publisher_sig_b64().to_string())?;
        // Reserve before exposing the catalog entry. If interrupted, the reservation
        // remains counted rather than opening a second slot for the same item.
        let reason = format!("published fresh BEP-52 Hybrid private=1 release {info_hash_v1}");
        record_ingest_decision(
            &self.swarm_db,
            candidate,
            primary_root.as_deref(),
            IngestDisposition::Publish,
            &reason,
            Some(&info_hash_v1),
            now,
            Some((&self.member_id, cap)),
        )
        .await?;
        if let Err(err) = self.catalog_db.upsert_release(cat_input).await {
            let hash = info_hash_v1.clone();
            self.swarm_db.call_conn(move |conn| {
                conn.execute(
                    "UPDATE swarm_ingest_queue SET decision='failed', decision_reason='catalog write failed',
                        published_info_hash=NULL WHERE decision='publish' AND published_info_hash=?1",
                    [hash],
                ).map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }).await?;
            return Err(err);
        }

        Ok(IngestOutcome {
            media_file_id: candidate.media_file_id.clone(),
            disposition: IngestDisposition::Publish,
            decision: IngestDisposition::Publish.as_str().to_string(),
            reason,
            pieces_root_hex: primary_root,
            matched_info_hash: Some(info_hash_v1),
            seed_paths,
            torrent_path: Some(torrent_path),
            manifest: Some(manifest),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{CatalogFileInput, CatalogReleaseInput};
    use monarr_metainfo::metainfo::TorrentVersion;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[test]
    fn legacy_ingest_never_substitutes_a_copy_for_a_link() {
        use std::os::unix::fs::MetadataExt;
        let root = TempDir::new().unwrap();
        let dir = root.path().to_path_buf();
        let seed = dir.join("seed");
        let name = Path::new("alias");
        fs::write(&seed, b"private").unwrap();
        assert!(!rewrite_seed_piece_cow(&dir, Path::new("seed"), 1, b"R").unwrap());
        assert_eq!(fs::read(&seed).unwrap(), b"pRivate");
        let alias = link_seed(dir.clone(), &seed, name).unwrap();
        assert_eq!(link_seed(dir.clone(), &seed, name).unwrap(), alias);
        assert!(rewrite_seed_piece_cow(&dir, name, 1, b"X").is_err());
        assert_eq!(
            fs::metadata(&alias).unwrap().ino(),
            fs::metadata(&seed).unwrap().ino()
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::write(dir.join("incumbent"), b"keep me").unwrap();
        assert!(link_seed(dir.clone(), &seed, Path::new("incumbent")).is_err());
        assert_eq!(fs::read(dir.join("incumbent")).unwrap(), b"keep me");
        // A filesystem can reject the link even if it is writable.
        #[cfg(target_os = "linux")]
        if let Ok(other) = tempfile::tempdir_in("/dev/shm") {
            if other.path().metadata().unwrap().dev() != dir.metadata().unwrap().dev() {
                assert!(link_seed(other.path().to_owned(), &seed, name).is_err());
                assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
            }
        }
    }

    #[test]
    fn enrolled_seed_cannot_be_staged_or_rewritten_by_legacy_ingest() {
        let pool = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        let seed = pool.path().join("episode.mkv");
        fs::write(&seed, b"still serving").unwrap();
        fs::hard_link(&seed, pool.path().join("alias")).unwrap();
        fs::write(pool.path().join(".monarr-storage-pool"), b"reserved").unwrap();
        assert!(break_hardlink_cow_nofollow(&seed).is_err());
        assert!(rewrite_seed_piece_cow(pool.path(), Path::new("alias"), 0, b"X").is_err());
        assert!(hardlink_into_seeds(
            other.path(),
            &"a".repeat(40),
            &seed,
            Path::new("mirror.mkv")
        )
        .is_err());
        assert_eq!(fs::read(seed).unwrap(), b"still serving");
        assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
    }

    fn test_swarm_id_hex() -> String {
        hex::encode([0x42u8; 32])
    }

    fn make_service(tmp: &TempDir) -> SwarmIngestService {
        let root = tmp.path().join("swarm-data");
        let paths = SwarmPaths::new(root.clone());
        paths.ensure_dirs_0700().unwrap();
        let cfg = SwarmConfig {
            enabled: true,
            data_dir: root,
            ..SwarmConfig::default()
        };
        let swarm_db = SwarmDb::open(&paths.swarm_db_path()).unwrap();
        let catalog_db = SwarmCatalogDb::open(&paths.catalog_db_path()).unwrap();
        SwarmIngestService::new(
            paths,
            &cfg,
            swarm_db,
            catalog_db,
            test_swarm_id_hex(),
            "alpha-01".to_string(),
            "member-node-1".to_string(),
        )
        .unwrap()
    }

    fn permissive_policy() -> SwarmIngestPolicy {
        SwarmIngestPolicy {
            auto_publish_enabled: true,
            auto_cross_seed_enabled: true,
            auto_backfill_enabled: false,
            allowed_source_backends: vec![
                "usenet".into(),
                "nzb".into(),
                "btn".into(),
                "qbit".into(),
            ],
            allowed_media_kinds: vec![MediaKind::Movie, MediaKind::Tv],
            require_probe_ok: false,
            min_height_px: None,
            allowed_tags: None,
            max_auto_publishes_per_hour: 999, // must still clamp to <= 10!
            circuit_breaker_paused_reason: None,
        }
    }

    fn base_candidate(id: &str, path: PathBuf, len: u64) -> IngestCandidate {
        IngestCandidate {
            media_file_id: id.to_string(),
            catalog_item_id: format!("cat-{id}"),
            title: format!("Sample.Movie.{id}.2026.1080p.WEB-DL"),
            media_kind: MediaKind::Movie,
            source_backend: "usenet".to_string(),
            source_tracker_domain: None,
            source_announce_urls: Vec::new(),
            exclusive: false,
            tags: Vec::new(),
            season_files: Vec::new(),
            library_path: path,
            length_bytes: len,
            piece_length: Some(16_384),
            probe_passed: Some(true),
            probe_height_px: Some(1080),
            probe_mediainfo: ManifestMediaInfo::default(),
            verify_container_magic: false,
            external_info_hash_v1: None,
            external_info_hash_v2: None,
            precomputed_pieces_root_hex: None,
            matched_catalog_info_hash: None,
            category: None,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            season: None,
            episode: None,
            year: Some(2026),
            fulfills_request_id: None,
            supersedes: None,
        }
    }

    fn sha256_file_hex(path: &Path) -> String {
        let bytes = fs::read(path).unwrap();
        hex::encode(Sha256::digest(bytes))
    }

    #[test]
    fn default_policy_fails_closed_and_hard_caps_rate() {
        let def = SwarmIngestPolicy::default();
        assert!(!def.auto_publish_enabled);
        assert!(!def.auto_cross_seed_enabled);
        assert_eq!(def.effective_max_auto_publishes_per_hour(), 10);

        let perm = permissive_policy();
        assert_eq!(perm.effective_max_auto_publishes_per_hour(), 10);

        let c = base_candidate("c1", PathBuf::from("/lib/Movie.mkv"), 100);
        let prev = preview_ingest_batch(&def, &[c]);
        assert_eq!(prev[0].disposition, IngestDisposition::SkippedDisabled);
    }

    #[tokio::test]
    async fn immutable_guardrails_block_btn_ptp_obfuscated_exclusive_noswarm_and_exe_with_zero_disk_mutation(
    ) {
        let tmp = TempDir::new().unwrap();
        let svc = make_service(&tmp);
        let lib_dir = tmp.path().join("library");
        fs::create_dir_all(&lib_dir).unwrap();
        let mkv = lib_dir.join("Show.S01E01.mkv");
        let exe = lib_dir.join("Installer.exe");
        fs::write(&mkv, vec![0x33u8; 32_768]).unwrap();
        fs::write(&exe, vec![0x4Du8; 1_024]).unwrap();

        let policy = permissive_policy();
        let key = SwarmSigningKey::generate().unwrap();
        let now = Utc::now();

        let blocked_cases: Vec<(IngestCandidate, IngestDisposition, &str)> = vec![
            (
                {
                    let mut c = base_candidate("btn1", mkv.clone(), 32_768);
                    c.source_tracker_domain = Some("https://tracker.landof.tv/announce".into());
                    c
                },
                IngestDisposition::BlockedExclusiveSource,
                DECISION_BLOCKED_EXCLUSIVE_SOURCE,
            ),
            (
                {
                    let mut c = base_candidate("btn2", mkv.clone(), 32_768);
                    c.source_tracker_domain = Some("https://broadcasthe.net/announce".into());
                    c
                },
                IngestDisposition::BlockedExclusiveSource,
                DECISION_BLOCKED_EXCLUSIVE_SOURCE,
            ),
            (
                {
                    let mut c = base_candidate("ptp1", mkv.clone(), 32_768);
                    c.source_tracker_domain =
                        Some("https://please.passthepopcorn.me/announce".into());
                    c
                },
                IngestDisposition::BlockedExclusiveSource,
                DECISION_BLOCKED_EXCLUSIVE_SOURCE,
            ),
            (
                {
                    let mut c = base_candidate("pct1", mkv.clone(), 32_768);
                    c.source_tracker_domain = Some("https://tracker%2elandof%2etv/announce".into());
                    c
                },
                IngestDisposition::BlockedExclusiveSource,
                DECISION_BLOCKED_EXCLUSIVE_SOURCE,
            ),
            (
                {
                    let mut c = base_candidate("pct2", mkv.clone(), 32_768);
                    c.source_tracker_domain =
                        Some("https://safe.example\\@tracker.landof.tv/announce".into());
                    c
                },
                IngestDisposition::BlockedExclusiveSource,
                DECISION_BLOCKED_EXCLUSIVE_SOURCE,
            ),
            (
                {
                    let mut c = base_candidate("pct3", mkv.clone(), 32_768);
                    c.source_announce_urls =
                        vec!["https://tracker%252elandof%252etv/announce".into()];
                    c
                },
                IngestDisposition::BlockedExclusiveSource,
                DECISION_BLOCKED_EXCLUSIVE_SOURCE,
            ),
            (
                {
                    let mut c = base_candidate("excl1", mkv.clone(), 32_768);
                    c.exclusive = true;
                    c
                },
                IngestDisposition::BlockedExclusiveSource,
                DECISION_BLOCKED_EXCLUSIVE_SOURCE,
            ),
            (
                {
                    let mut c = base_candidate("back1", mkv.clone(), 32_768);
                    c.source_backend = "btn".into();
                    c
                },
                IngestDisposition::BlockedExclusiveSource,
                DECISION_BLOCKED_EXCLUSIVE_SOURCE,
            ),
            (
                {
                    let mut c = base_candidate("ns1", mkv.clone(), 32_768);
                    c.tags = vec!["No-Swarm".into()];
                    c
                },
                IngestDisposition::BlockedNoSwarm,
                "blocked_no_swarm",
            ),
            (
                {
                    let mut c = base_candidate("ns2", mkv.clone(), 32_768);
                    c.tags = vec!["no-mycelium".into()];
                    c
                },
                IngestDisposition::BlockedNoSwarm,
                "blocked_no_swarm",
            ),
            (
                base_candidate("exe1", exe.clone(), 1_024),
                IngestDisposition::BlockedUnsafeExt,
                "blocked_unsafe_ext",
            ),
            (
                {
                    let mut c = base_candidate("probe1", mkv.clone(), 32_768);
                    c.probe_passed = Some(false);
                    c
                },
                IngestDisposition::BlockedQuality,
                "blocked_quality",
            ),
        ];

        // Dry-run preview must flag 100% of blocked cases identically with zero writes.
        let just_cands: Vec<_> = blocked_cases.iter().map(|(c, _, _)| c.clone()).collect();
        let previews = preview_ingest_batch(&policy, &just_cands);
        for (idx, ((_, exp_disp, exp_str), prev)) in
            blocked_cases.iter().zip(previews.iter()).enumerate()
        {
            assert_eq!(prev.disposition, *exp_disp, "preview mismatch at idx {idx}");
            assert_eq!(
                prev.decision, *exp_str,
                "preview decision mismatch at idx {idx}"
            );
        }

        // Execution must block 100% with zero files created in seeds/ or torrents/.
        for (seq, (cand, exp_disp, exp_str)) in blocked_cases.into_iter().enumerate() {
            let outcome = svc
                .ingest_candidate(&policy, &cand, &key, (seq + 1) as u64, now)
                .await
                .unwrap();
            assert_eq!(outcome.disposition, exp_disp);
            assert_eq!(outcome.decision, exp_str);
            assert!(outcome.seed_paths.is_empty());
            assert!(outcome.torrent_path.is_none());
            assert!(outcome.manifest.is_none());
        }
        assert_eq!(fs::read_dir(svc.paths().seeds_dir()).unwrap().count(), 0);
        assert_eq!(fs::read_dir(svc.paths().torrents_dir()).unwrap().count(), 0);

        // Corrupt .mkv container header fails closed when verify_container_magic is enabled.
        let mut corrupt = base_candidate("corrupt1", mkv.clone(), 32_768);
        corrupt.verify_container_magic = true;
        let corrupt_out = svc
            .ingest_candidate(&policy, &corrupt, &key, 99, now)
            .await
            .unwrap();
        assert_eq!(corrupt_out.disposition, IngestDisposition::BlockedQuality);
        assert_eq!(fs::read_dir(svc.paths().seeds_dir()).unwrap().count(), 0);
    }

    async fn cross_seed_match(svc: &SwarmIngestService, src_file: &Path) -> (String, String, u64) {
        let (root_hex, len) = compute_file_pieces_root_hex(src_file, Some(16_384)).unwrap();
        let match_hash = hex::encode([0xAAu8; 20]);
        let v2 = hex::encode([0xBBu8; 32]);
        svc.catalog_db
            .upsert_release(CatalogReleaseInput {
                info_hash_v1: match_hash.clone(),
                info_hash_v2: v2.clone(),
                raw_info_sha256: hex::encode([0xCCu8; 32]),
                log_seq: 1,
                title: "Movie 2026".into(),
                clean_title: "movie 2026".into(),
                category: 2000,
                media_kind: "movie".into(),
                imdb_id: None,
                tmdb_id: None,
                tvdb_id: None,
                season: None,
                episode: None,
                year: Some(2026),
                resolution: Some("1080p".into()),
                video_codec: Some("hevc".into()),
                hdr_format: None,
                audio_codec: None,
                audio_channels: None,
                edition: None,
                release_group: Some("MYC".into()),
                tags_text: String::new(),
                total_bytes: len as i64,
                piece_length: 16_384,
                file_count: 1,
                uploader_id: "peer-1".into(),
                published_at: "2026-01-01T00:00:00Z".into(),
                manifest_json: "{}".into(),
                publisher_sig_b64: "sig".into(),
                files: vec![CatalogFileInput {
                    pieces_root_hex: root_hex.clone(),
                    file_index: 0,
                    rel_path: "Movie.2026.mkv".into(),
                    length_bytes: len as i64,
                }],
            })
            .await
            .unwrap();
        (match_hash, v2, len)
    }

    #[tokio::test]
    async fn reserved_broker_profile_blocks_unrelated_ingest_before_creating_seed_paths() {
        let tmp = TempDir::new().unwrap();
        let svc = make_service(&tmp);
        svc.swarm_db.reserve_broker_profile().await.unwrap();
        // A broker profile can be reserved before any torrent is staged.
        fs::remove_dir(svc.paths().seeds_dir()).unwrap();
        let src = tmp.path().join("unrelated.mkv");
        fs::write(&src, vec![0x5a; 40_000]).unwrap();
        let cand = base_candidate("unrelated", src, 40_000);
        let key = SwarmSigningKey::generate().unwrap();
        let policy = permissive_policy();
        assert!(
            require_legacy_seed(&svc.swarm_db, &"11".repeat(20), &"22".repeat(32))
                .await
                .is_err()
        );
        assert!(preview_ingest_batch_with_db(
            &policy,
            &svc.swarm_db,
            &svc.catalog_db,
            &svc.member_id,
            Utc::now(),
            std::slice::from_ref(&cand)
        )
        .await
        .is_err());
        let result = svc
            .ingest_candidate(&policy, &cand, &key, 1, Utc::now())
            .await;
        assert!(matches!(result, Err(MonarrError::Policy(s)) if s.contains("storage owner")));
        assert!(!svc.paths().seeds_dir().exists());
        assert_eq!(fs::read_dir(svc.paths().torrents_dir()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn broker_seed_on_either_hash_blocks_legacy_cross_seed_before_linking() {
        for by_v1 in [true, false] {
            let tmp = TempDir::new().unwrap();
            let svc = make_service(&tmp);
            let src = tmp.path().join("Movie.2026.mkv");
            fs::write(&src, vec![0x5a; 40_000]).unwrap();
            let (v1, v2, len) = cross_seed_match(&svc, &src).await;
            // Neither an empty receipt nor a damaged one permits legacy writes.
            let fields = if by_v1 {
                (v1, "11".repeat(32), "")
            } else {
                ("22".repeat(20), v2, "malformed")
            };
            svc.swarm_db
                .call_conn(move |c| {
                    c.execute(
                        "INSERT INTO swarm_staged_torrents
                         (info_hash_v1,info_hash_v2,total_bytes,added_at,state,broker_seed)
                         VALUES(?1,?2,?3,unixepoch(),'seeding',?4)",
                        params![fields.0, fields.1, len, fields.2],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await
                .unwrap();
            let cand = base_candidate("broker", src, len);
            let key = SwarmSigningKey::generate().unwrap();
            for removed in [false, true] {
                if removed {
                    let deleted = svc
                        .swarm_db
                        .call_conn(|c| {
                            c.execute(
                                "DELETE FROM swarm_staged_torrents WHERE broker_seed IS NOT NULL",
                                [],
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))
                        })
                        .await
                        .unwrap();
                    assert_eq!(deleted, 1);
                }
                let result = svc
                    .ingest_candidate(&permissive_policy(), &cand, &key, 2, Utc::now())
                    .await;
                assert!(
                    matches!(result, Err(MonarrError::Policy(s)) if s.contains("storage owner"))
                );
            }
            assert_eq!(fs::read_dir(svc.paths().seeds_dir()).unwrap().count(), 0);
            assert_eq!(fs::read_dir(svc.paths().torrents_dir()).unwrap().count(), 0);
            let queued = svc
                .swarm_db
                .call_conn(|c| {
                    c.query_row("SELECT COUNT(*) FROM swarm_ingest_queue", [], |r| {
                        r.get::<_, u64>(0)
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await
                .unwrap();
            assert_eq!(queued, 0);
        }
    }

    #[tokio::test]
    async fn exact_pieces_root_cross_seeds_zero_download_preserving_library_inode() {
        let tmp = TempDir::new().unwrap();
        let svc = make_service(&tmp);
        let lib_dir = tmp.path().join("library");
        fs::create_dir_all(&lib_dir).unwrap();
        let src_file = lib_dir.join("Movie.2026.mkv");
        let original_bytes = vec![0x5Au8; 40_000];
        fs::write(&src_file, &original_bytes).unwrap();
        let original_sha = sha256_file_hex(&src_file);
        let (match_hash, _, len) = cross_seed_match(&svc, &src_file).await;

        let policy = permissive_policy();
        let key = SwarmSigningKey::generate().unwrap();
        let cand = base_candidate("xseed1", src_file.clone(), len);
        let outcome = svc
            .ingest_candidate(&policy, &cand, &key, 2, Utc::now())
            .await
            .unwrap();
        assert_eq!(outcome.disposition, IngestDisposition::CrossSeed);
        assert_eq!(
            outcome.matched_info_hash.as_deref(),
            Some(match_hash.as_str())
        );
        assert_eq!(outcome.seed_paths.len(), 1);
        assert!(outcome.torrent_path.is_none());

        // Shared seed repair must leave both names and the single inode intact.
        let seeds_dir = svc.paths().seeds_dir();
        let seed = &outcome.seed_paths[0];
        let rel = seed.strip_prefix(&seeds_dir).unwrap();
        assert!(break_hardlink_cow_nofollow(seed).is_err());
        assert!(rewrite_seed_piece_cow(&seeds_dir, rel, 0, &[0xFFu8; 4096]).is_err());
        assert_eq!(sha256_file_hex(&src_file), original_sha);
        assert_eq!(sha256_file_hex(seed), original_sha);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                fs::metadata(seed).unwrap().ino(),
                fs::metadata(&src_file).unwrap().ino()
            );
            assert_eq!(fs::metadata(seed).unwrap().nlink(), 2);
        }

        // Traversal and symlink rejection on Wall 4 boundary.
        assert!(rewrite_seed_piece_cow(&seeds_dir, Path::new("../escape.mkv"), 0, b"bad").is_err());
        #[cfg(unix)]
        {
            let link_path = seeds_dir.join("sym.mkv");
            std::os::unix::fs::symlink(&src_file, &link_path).unwrap();
            assert!(break_hardlink_cow_nofollow(&link_path).is_err());
            assert!(rewrite_seed_piece_cow(&seeds_dir, Path::new("sym.mkv"), 0, b"bad").is_err());
            std::os::unix::fs::symlink(&lib_dir, seeds_dir.join("sym-dir")).unwrap();
            assert!(rewrite_seed_piece_cow(
                &seeds_dir,
                Path::new("sym-dir/Movie.2026.mkv"),
                0,
                b"bad"
            )
            .is_err());
            assert!(rewrite_seed_piece_cow(&seeds_dir, rel, u64::MAX, b"bad").is_err());
            assert_eq!(sha256_file_hex(&src_file), original_sha);
        }
    }

    #[tokio::test]
    async fn fresh_publish_hybrid_private_rate_cap_and_circuit_breaker_pause() {
        let tmp = TempDir::new().unwrap();
        let svc = make_service(&tmp);
        let lib_dir = tmp.path().join("library");
        fs::create_dir_all(&lib_dir).unwrap();
        let policy = permissive_policy();
        let key = SwarmSigningKey::generate().unwrap();
        let pk = key.public_key_bytes();
        let now = Utc::now();

        let mut published_hashes = Vec::new();
        for idx in 1..=11u8 {
            let f = lib_dir.join(format!("Release.{idx:02}.mkv"));
            fs::write(&f, vec![idx.wrapping_mul(17); 24_000]).unwrap();
            let mut cand = base_candidate(&format!("pub-{idx:02}"), f, 24_000);
            cand.external_info_hash_v1 = Some(hex::encode([0xEEu8; 20]));
            cand.external_info_hash_v2 = Some(hex::encode([0xDDu8; 32]));
            let outcome = svc
                .ingest_candidate(&policy, &cand, &key, u64::from(idx), now)
                .await
                .unwrap();

            if idx <= 10 {
                assert_eq!(outcome.disposition, IngestDisposition::Publish);
                let torrent_path = outcome.torrent_path.unwrap();
                let raw_torrent = fs::read(&torrent_path).unwrap();
                let meta = TorrentMetainfo::from_bytes(&raw_torrent).unwrap();
                assert_eq!(meta.protocol_version, TorrentVersion::Hybrid);
                assert!(meta.is_private);
                assert_eq!(meta.source.as_deref(), Some("MONARR-SWARM:alpha-01"));
                assert!(meta.all_announce_urls().is_empty());
                assert_ne!(meta.info_hash_v1_hex, hex::encode([0xEEu8; 20]));
                let manifest = outcome.manifest.unwrap();
                manifest.verify(&pk, &test_swarm_id_hex()).unwrap();
                assert_eq!(manifest.payload().private, 1);
                assert_eq!(manifest.payload().info_source, "MONARR-SWARM:alpha-01");
                published_hashes.push(manifest.payload().info_hash_v1.clone());
            } else {
                // 11th auto-publish in 1h MUST hit hard ceiling of 10!
                assert_eq!(outcome.disposition, IngestDisposition::BlockedRateCap);
                assert_eq!(outcome.decision, "blocked_rate_cap");
                assert!(outcome.torrent_path.is_none());
            }
        }
        assert_eq!(published_hashes.len(), 10);
        // Revisiting a published item with a blocked source cannot erase the rate
        // limit or the hash used to join the active flag below.
        let mut retry = base_candidate("pub-01", lib_dir.join("Release.01.mkv"), 24_000);
        retry.tags.push("exclusive".into());
        assert_eq!(
            svc.ingest_candidate(&policy, &retry, &key, 12, now)
                .await
                .unwrap()
                .disposition,
            IngestDisposition::BlockedExclusiveSource
        );
        assert_eq!(svc.recent_auto_publish_count(now).await.unwrap(), 10);

        // Dry-run preview batch with 12 items also caps at 10 publishes.
        let batch_cands: Vec<_> = (0..12)
            .map(|i| {
                base_candidate(
                    &format!("dry-{i}"),
                    lib_dir.join(format!("dry-{i}.mkv")),
                    1_000,
                )
            })
            .collect();
        let previews = preview_ingest_batch(&policy, &batch_cands);
        assert_eq!(
            previews
                .iter()
                .filter(|p| p.disposition == IngestDisposition::Publish)
                .count(),
            10
        );
        assert_eq!(
            previews
                .iter()
                .filter(|p| p.disposition == IngestDisposition::BlockedRateCap)
                .count(),
            2
        );

        // Advance clock past the 1h rate window so only circuit breaker can block publish.
        let later = now + ChronoDuration::seconds(3700);
        let f_after = lib_dir.join("AfterFlag.mkv");
        fs::write(&f_after, vec![0xC3u8; 24_000]).unwrap();
        let cand_after = base_candidate("after-flag", f_after, 24_000);

        // A resolved frivolous (rejected) flag MUST NOT trip the circuit breaker.
        let target_hash_rej = published_hashes[0].clone();
        svc.swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "INSERT INTO swarm_flags (
                        flag_id, info_hash_v1, reporter_id, reporter_sponsor_id,
                        reporter_subnet, reason_code, severity_class, bond_mbp,
                        status, ruling, ruled_at, created_at
                     ) VALUES ('flag-rej', ?1, 'rep-0', 'sp-0', '10.0.0.0/24',
                               'spam', 'defect', 100000, 'resolved', 'rejected',
                               '2026-12-26T00:05:00Z', '2026-12-26T00:00:00Z')",
                    params![target_hash_rej],
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(svc.sync_circuit_breaker(later).await.unwrap(), None);
        let rej_prev = preview_ingest_batch_with_db(
            &policy,
            &svc.swarm_db,
            &svc.catalog_db,
            "member-node-1",
            later,
            std::slice::from_ref(&cand_after),
        )
        .await
        .unwrap();
        assert_eq!(rej_prev[0].disposition, IngestDisposition::Publish);

        // Insert 1 active Bad-Upload Flag against an auto-published release.
        let target_hash = published_hashes[0].clone();
        svc.swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "INSERT INTO swarm_flags (
                        flag_id, info_hash_v1, reporter_id, reporter_sponsor_id,
                        reporter_subnet, reason_code, severity_class, bond_mbp,
                        status, created_at
                     ) VALUES ('flag-1', ?1, 'rep-1', 'sp-1', '10.0.1.0/24',
                               'bad_encode', 'defect', 100000, 'open', '2026-12-26T00:00:00Z')",
                    params![target_hash],
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();

        let blocked = svc
            .ingest_candidate(&policy, &cand_after, &key, 99, later)
            .await
            .unwrap();
        assert_eq!(
            blocked.disposition,
            IngestDisposition::BlockedCircuitBreaker
        );
        assert_eq!(blocked.decision, "blocked_circuit_breaker");

        // Confirm pause reason persisted in swarm_member_state.
        let persisted = query_circuit_breaker_reason(&svc.swarm_db, "member-node-1")
            .await
            .unwrap();
        assert!(persisted.unwrap().contains("flag-1"));

        // Dry-run DB preview also reflects persisted circuit breaker pause.
        let db_prev = preview_ingest_batch_with_db(
            &policy,
            &svc.swarm_db,
            &svc.catalog_db,
            "member-node-1",
            later,
            std::slice::from_ref(&cand_after),
        )
        .await
        .unwrap();
        assert_eq!(
            db_prev[0].disposition,
            IngestDisposition::BlockedCircuitBreaker
        );

        // Resolving flag-1 as honest_defect keeps the persisted pause active until operator
        // calls clear_circuit_breaker(), and MUST NOT re-trip once cleared.
        svc.swarm_db
            .call_conn(|conn| {
                conn.execute(
                    "UPDATE swarm_flags SET status = 'resolved', ruling = 'honest_defect',
                     ruled_at = '2026-12-26T01:00:00Z' WHERE flag_id = 'flag-1'",
                    [],
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        assert!(svc.sync_circuit_breaker(later).await.unwrap().is_some());
        svc.clear_circuit_breaker(later).await.unwrap();
        assert_eq!(svc.sync_circuit_breaker(later).await.unwrap(), None);
        let cleared_prev = preview_ingest_batch_with_db(
            &policy,
            &svc.swarm_db,
            &svc.catalog_db,
            "member-node-1",
            later,
            &[cand_after],
        )
        .await
        .unwrap();
        assert_eq!(cleared_prev[0].disposition, IngestDisposition::Publish);
    }
}
