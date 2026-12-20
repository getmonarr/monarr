pub mod catalog_api;

use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, CatalogNodeKind, CatalogOccurrence,
    DomainScoreResult, ExternalIdRef, MediaKind, Module, ModuleId, MonarrError, ReleaseGateStatus,
    Result, SearchQuery,
};
use monarr_db::rusqlite::params;
use monarr_db::{CatalogCoverage, Database, MediaFileDetailsRow, MediaFileEntry};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::warn;

const DEFAULT_SCAN_INTERVAL_SECS: u64 = 300;
const DEFAULT_PAGE_SIZE: usize = 64;
const MAX_PAGE_SIZE: usize = 500;
const MAX_CUE_WALK_DEPTH: usize = 16;
const MAX_CUE_WALK_ENTRIES: usize = 10_000;
const MAX_CUE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CUE_HOLDS: usize = 256;
const MUSIC_CURSOR_KV_KEY: &str = "media_music.shadow_scan.cursor.v1";
const MUSIC_SUMMARY_KV_KEY: &str = "media_music.shadow_scan.summary.v1";

pub struct MusicDomain;

/// Caller surface invoking shared music decision logic.
/// The same item, target, candidate, and policy MUST yield identical decisions
/// across UI, API, and scheduler surfaces for the same intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MusicDecisionSurface {
    Ui,
    Api,
    Scheduler,
}

/// Immutable shared decision context passed into [`MusicDomain::evaluate_with_context`]
/// and [`MusicDomain::release_gate_with_context`] without DB or network side effects.
#[derive(Debug, Clone, Copy)]
pub struct MusicDecisionContext<'a> {
    pub item: &'a CatalogItem,
    pub target_node: &'a CatalogNode,
    pub edition_node: Option<&'a CatalogNode>,
    pub sibling_nodes: &'a [CatalogNode],
    pub candidate_title: &'a str,
    pub candidate_edition_id: Option<&'a str>,
    pub candidate_recording_id: Option<&'a str>,
    pub candidate_release_track_id: Option<&'a str>,
    pub candidate_quality: &'a str,
    pub profile: &'a str,
    pub now: DateTime<Utc>,
    pub surface: MusicDecisionSurface,
}

fn normalize_music_title(raw: &str) -> String {
    raw.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

impl MusicDomain {
    /// Evaluate release availability gate against an immutable [`MusicDecisionContext`].
    pub fn release_gate_with_context(&self, ctx: &MusicDecisionContext<'_>) -> ReleaseGateStatus {
        let _surface = ctx.surface;
        if ctx.item.kind != MediaKind::Music || !ctx.item.monitored {
            return ReleaseGateStatus::Blocked {
                reason: "music catalog item is unmonitored or not music".to_string(),
            };
        }
        if ctx.target_node.catalog_item_id != ctx.item.id
            || ctx.target_node.node_kind != CatalogNodeKind::Track
            || !ctx.target_node.monitored
        {
            return ReleaseGateStatus::Blocked {
                reason: "target music track is invalid or unmonitored".to_string(),
            };
        }
        let expected_edition_id = match Self::extract_edition_id(ctx.target_node) {
            Ok(id) => id,
            Err(err) => {
                return ReleaseGateStatus::Blocked {
                    reason: err.to_string(),
                };
            }
        };
        if let Some(ed) = ctx.edition_node {
            if ed.catalog_item_id != ctx.item.id
                || ed.node_kind != CatalogNodeKind::Edition
                || ed.id != expected_edition_id
                || !ed.monitored
            {
                return ReleaseGateStatus::Blocked {
                    reason: "music edition binding is mismatched or unmonitored".to_string(),
                };
            }
            if let Some(release_at) = ed.air_or_release_at.filter(|&dt| dt > ctx.now) {
                return ReleaseGateStatus::Unreleased {
                    release_date: Some(release_at),
                    reason: "music edition has not been released yet".to_string(),
                };
            }
        }
        if let Some(release_at) = ctx.target_node.air_or_release_at.filter(|&dt| dt > ctx.now) {
            return ReleaseGateStatus::Unreleased {
                release_date: Some(release_at),
                reason: "music track has not been released yet".to_string(),
            };
        }
        ReleaseGateStatus::Available
    }

    /// Evaluate a music release candidate against an immutable [`MusicDecisionContext`],
    /// enforcing artist/edition/recording/release-track identity, rejecting wrong editions,
    /// holding duplicate titles without recording+edition proof (`soularr.match`), and
    /// yielding identical results across UI, API, and scheduler surfaces.
    pub fn evaluate_with_context(&self, ctx: &MusicDecisionContext<'_>) -> DomainScoreResult {
        let _surface = ctx.surface;
        let quality_label = ctx.candidate_quality.trim().to_ascii_lowercase();
        let reject = |reason: String| DomainScoreResult {
            accepted: false,
            total_score: 0,
            cutoff_met: false,
            quality_label: if quality_label.is_empty() {
                "unknown".to_string()
            } else {
                quality_label.clone()
            },
            reasons: vec![reason],
        };

        match self.release_gate_with_context(ctx) {
            ReleaseGateStatus::Available => {}
            ReleaseGateStatus::Unreleased { reason, .. }
            | ReleaseGateStatus::Blocked { reason } => return reject(reason),
        }

        if ctx.candidate_title.trim().is_empty() {
            return reject("music candidate title must not be empty".to_string());
        }

        let base_score = match quality_label.as_str() {
            "flac" => 1000,
            "alac" | "wav" | "aiff" => 950,
            "opus" => 800,
            "mp3" | "aac" | "ogg" => 600,
            _ => {
                return reject("unsupported or unknown music candidate quality format".to_string());
            }
        };

        let profile_low = ctx.profile.trim().to_ascii_lowercase();
        if (profile_low.contains("lossless") || profile_low.contains("flac")) && base_score < 950 {
            return reject(format!(
                "music candidate format '{quality_label}' does not satisfy lossless profile '{}'",
                ctx.profile.trim()
            ));
        }

        let expected_edition_id = match Self::extract_edition_id(ctx.target_node) {
            Ok(id) => id,
            Err(err) => return reject(err.to_string()),
        };
        let expected_foreign_release_id = ctx
            .edition_node
            .and_then(|ed| ed.domain_meta.get("foreign_release_id"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let actual_edition = ctx
            .candidate_edition_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(actual_ed) = actual_edition else {
            return reject(
                "music candidate held until exact recording and edition proof".to_string(),
            );
        };
        let edition_matches = actual_ed == expected_edition_id
            || expected_foreign_release_id.is_some_and(|exp| actual_ed.eq_ignore_ascii_case(exp));
        if !edition_matches {
            return reject(
                "wrong edition rejected: candidate edition does not match selected edition"
                    .to_string(),
            );
        }

        let expected_recording_id = match Self::extract_recording_id(ctx.target_node) {
            Ok(id) => id,
            Err(err) => return reject(err.to_string()),
        };
        let actual_recording = ctx
            .candidate_recording_id
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let norm_target_title = normalize_music_title(&ctx.target_node.title);
        let has_duplicate_title = !norm_target_title.is_empty()
            && ctx.sibling_nodes.iter().any(|sib| {
                sib.id != ctx.target_node.id
                    && sib.node_kind == CatalogNodeKind::Track
                    && normalize_music_title(&sib.title) == norm_target_title
            });

        match (expected_recording_id.as_deref(), actual_recording) {
            (Some(exp_rec), Some(act_rec)) => {
                if !act_rec.eq_ignore_ascii_case(exp_rec) {
                    return reject(
                        "recording_id mismatch: candidate recording does not match target track"
                            .to_string(),
                    );
                }
            }
            (Some(_), None) => {
                return reject(
                    "music candidate held: missing required recording_id proof".to_string(),
                );
            }
            (None, _) if has_duplicate_title => {
                return reject(
                    "duplicate track title held without canonical recording_id proof".to_string(),
                );
            }
            (None, _) => {}
        }

        let expected_foreign_track_id = ctx
            .target_node
            .domain_meta
            .get("foreign_track_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let actual_release_track = ctx
            .candidate_release_track_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (expected_foreign_track_id, actual_release_track) {
            (Some(exp_ft), Some(act_ft)) if !act_ft.eq_ignore_ascii_case(exp_ft) => {
                return reject(
                    "foreign_track_id mismatch: candidate track does not match selected edition track"
                        .to_string(),
                );
            }
            (Some(_), None) => {
                return reject(
                    "music candidate held: missing required foreign_track_id proof".to_string(),
                );
            }
            _ => {}
        }

        DomainScoreResult {
            accepted: true,
            total_score: base_score,
            cutoff_met: base_score >= 1000,
            quality_label,
            reasons: Vec::new(),
        }
    }
    fn safe_segment(raw: &str, fallback: &str) -> String {
        let cleaned = sanitize_path_segment(raw)
            .trim_matches('.')
            .trim()
            .to_string();
        if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
            fallback.to_string()
        } else {
            cleaned
        }
    }

    fn safe_extension(source_path: &Path) -> String {
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            "flac".to_string()
        } else {
            ext
        }
    }

    fn extract_edition_id(node: &CatalogNode) -> Result<String> {
        let parent = node
            .parent_node_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Policy(format!(
                    "music track '{}' missing parent_node_id (edition_id)",
                    node.id
                ))
            })?;

        if let Some(meta_edition) = node.domain_meta.get("edition_id") {
            let meta_str = meta_edition
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Policy(format!(
                        "music track '{}' has invalid domain_meta.edition_id",
                        node.id
                    ))
                })?;
            if meta_str != parent {
                return Err(MonarrError::Policy(format!(
                    "music track '{}' edition_id mismatch between parent_node_id and domain_meta",
                    node.id
                )));
            }
        }

        Ok(parent.to_string())
    }

    fn extract_positive_index(value: Option<i32>, label: &str, node_id: &str) -> Result<u32> {
        let raw = value.ok_or_else(|| {
            MonarrError::Policy(format!("music track '{node_id}' missing {label}"))
        })?;
        if raw <= 0 {
            return Err(MonarrError::Policy(format!(
                "music track '{node_id}' has invalid {label} ({raw})"
            )));
        }
        u32::try_from(raw).map_err(|_| {
            MonarrError::Policy(format!(
                "music track '{node_id}' {label} out of range ({raw})"
            ))
        })
    }

    fn extract_recording_id(node: &CatalogNode) -> Result<Option<String>> {
        let Some(raw) = node.domain_meta.get("recording_id") else {
            return Ok(None);
        };
        if raw.is_null() {
            return Ok(None);
        }
        let s = raw
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Policy(format!(
                    "music track '{}' has invalid domain_meta.recording_id",
                    node.id
                ))
            })?;
        Ok(Some(s.to_string()))
    }
}

impl ArrCatalogDomain for MusicDomain {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaMusic)
            .expect("music metadata registered")
    }

    fn build_search_queries(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        _ids: &[ExternalIdRef],
    ) -> Vec<SearchQuery> {
        let artist = item.title.trim();
        if artist.is_empty() {
            return Vec::new();
        }
        let text = match node.map(|n| n.title.trim()).filter(|t| !t.is_empty()) {
            Some(node_title) => format!("{artist} {node_title}"),
            None => artist.to_string(),
        };
        vec![SearchQuery {
            text: Some(text),
            kind: Some(MediaKind::Music),
            categories: vec![3000],
            year: item.year,
            ..Default::default()
        }]
    }

    fn evaluate_candidate(
        &self,
        _release_title: &str,
        _profile: &str,
        _item: &CatalogItem,
    ) -> DomainScoreResult {
        DomainScoreResult {
            accepted: false,
            total_score: 0,
            cutoff_met: false,
            quality_label: "unknown".to_string(),
            reasons: vec![
                "music candidate held until exact recording and edition proof".to_string(),
            ],
        }
    }

    fn plan_import_path(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        source_path: &Path,
        quality_label: &str,
    ) -> PathBuf {
        let artist_dir = Self::safe_segment(&item.title, "Unknown Artist");
        let edition_dir = node
            .and_then(|n| n.parent_node_id.as_deref())
            .map(|e| Self::safe_segment(e, "Default Edition"))
            .unwrap_or_else(|| "Default Edition".to_string());
        let medium = node
            .and_then(|n| n.secondary_index)
            .filter(|&m| m > 0)
            .unwrap_or(1);
        let position = node
            .and_then(|n| n.index_number)
            .filter(|&p| p > 0)
            .unwrap_or(1);
        let track_title = node
            .map(|n| Self::safe_segment(&n.title, "Track"))
            .unwrap_or_else(|| "Track".to_string());
        let safe_quality = Self::safe_segment(quality_label, "Unknown");
        let ext = Self::safe_extension(source_path);

        item.root_path
            .join(artist_dir)
            .join(edition_dir)
            .join(format!("Disc {medium:02}"))
            .join(format!(
                "{position:02} - {track_title} [{safe_quality}].{ext}"
            ))
    }

    fn release_gate(&self, _item: &CatalogItem, _node: Option<&CatalogNode>) -> ReleaseGateStatus {
        ReleaseGateStatus::Blocked {
            reason: "music acquisition held until exact recording and edition proof".to_string(),
        }
    }

    fn occurrences(
        &self,
        item: &CatalogItem,
        nodes: &[CatalogNode],
    ) -> Result<Vec<CatalogOccurrence>> {
        if item.kind != MediaKind::Music {
            return Err(MonarrError::Policy(format!(
                "expected music catalog item, got '{}'",
                item.kind.as_str()
            )));
        }
        let item_id = item.id.trim();
        if item_id.is_empty() {
            return Err(MonarrError::Policy(
                "music catalog item id must not be empty".to_string(),
            ));
        }
        if !item.monitored {
            return Ok(Vec::new());
        }

        let mut seen_node_ids = HashSet::new();
        let mut seen_positions = HashSet::new();
        let mut out = Vec::new();

        for node in nodes {
            if node.id.trim().is_empty() {
                return Err(MonarrError::Policy(
                    "music catalog node id must not be empty".to_string(),
                ));
            }
            if node.catalog_item_id != item.id {
                return Err(MonarrError::Policy(format!(
                    "music catalog node '{}' belongs to item '{}' instead of '{}'",
                    node.id, node.catalog_item_id, item.id
                )));
            }
            if !seen_node_ids.insert(node.id.as_str()) {
                return Err(MonarrError::Policy(format!(
                    "duplicate music catalog node id '{}'",
                    node.id
                )));
            }
            if node.node_kind != CatalogNodeKind::Track || !node.monitored {
                continue;
            }

            let edition_id = Self::extract_edition_id(node)?;
            let position = Self::extract_positive_index(
                node.index_number,
                "index_number (track position)",
                &node.id,
            )?;
            let medium = Self::extract_positive_index(
                node.secondary_index,
                "secondary_index (medium number)",
                &node.id,
            )?;
            let recording_id = Self::extract_recording_id(node)?;

            if !seen_positions.insert((edition_id.clone(), medium, position)) {
                return Err(MonarrError::Policy(format!(
                    "duplicate music track position {position} on medium {medium} in edition '{edition_id}'"
                )));
            }

            out.push(CatalogOccurrence {
                item_id: item.id.clone(),
                node_id: node.id.clone(),
                edition_id,
                medium,
                position,
                recording_id,
            });
        }

        out.sort_by(|a, b| {
            (
                a.edition_id.as_str(),
                a.medium,
                a.position,
                a.node_id.as_str(),
            )
                .cmp(&(
                    b.edition_id.as_str(),
                    b.medium,
                    b.position,
                    b.node_id.as_str(),
                ))
        });

        Ok(out)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicScanCursor {
    pub after_id: String,
    #[serde(default)]
    pub through_id: Option<String>,
    #[serde(default)]
    pub pages_scanned: u64,
    #[serde(default)]
    pub items_scanned: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MusicScanSummary {
    pub last_scan_at: Option<DateTime<Utc>>,
    pub items_scanned: u64,
    pub complete_items: u64,
    pub incomplete_items: u64,
    pub error_items: u64,
    pub covered_occurrences: u64,
    pub missing_occurrences: u64,
    pub cycle_completed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicPositionObligation {
    pub node_id: String,
    pub edition_id: String,
    pub medium: u32,
    pub position: u32,
    pub title: String,
    pub recording_id: Option<String>,
    pub covered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicCueSheetHold {
    pub relative_path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub referenced_files: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicArtistInspection {
    pub item_id: String,
    pub artist_title: String,
    pub monitored: bool,
    pub obligations: Vec<MusicPositionObligation>,
    pub covered_node_ids: BTreeSet<String>,
    pub missing_node_ids: BTreeSet<String>,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cue_sheet_holds: Vec<MusicCueSheetHold>,
}

impl MusicArtistInspection {
    pub fn has_cue_sheet_holds(&self) -> bool {
        !self.cue_sheet_holds.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicScanPageOutcome {
    pub scanned_item_ids: Vec<String>,
    pub cycle_completed: bool,
    pub cancelled: bool,
}

pub struct MusicCatalogModule {
    db: Database,
    scan_interval: Duration,
    page_size: usize,
}

impl MusicCatalogModule {
    pub fn new(db: Database) -> Self {
        Self {
            db,
            scan_interval: Duration::from_secs(DEFAULT_SCAN_INTERVAL_SECS),
            page_size: DEFAULT_PAGE_SIZE,
        }
    }

    pub fn with_page_size(mut self, page_size: usize) -> Self {
        self.page_size = page_size.clamp(1, MAX_PAGE_SIZE);
        self
    }

    pub fn with_scan_interval(mut self, interval: Duration) -> Self {
        self.scan_interval = interval.max(Duration::from_millis(50));
        self
    }

    pub async fn cursor(&self) -> Result<MusicScanCursor> {
        let Some(val) = self.db.get_kv(MUSIC_CURSOR_KV_KEY).await? else {
            return Ok(MusicScanCursor::default());
        };
        serde_json::from_value(val).map_err(|e| MonarrError::Database(e.to_string()))
    }

    pub async fn summary(&self) -> Result<Option<MusicScanSummary>> {
        let Some(val) = self.db.get_kv(MUSIC_SUMMARY_KV_KEY).await? else {
            return Ok(None);
        };
        serde_json::from_value(val)
            .map(Some)
            .map_err(|e| MonarrError::Database(e.to_string()))
    }

    async fn save_scan_state(
        &self,
        cursor: &MusicScanCursor,
        summary: &MusicScanSummary,
    ) -> Result<()> {
        let cursor_val = json!(cursor);
        let summary_val = json!(summary);
        self.db
            .set_kv_batch(&[
                (MUSIC_CURSOR_KV_KEY, &cursor_val),
                (MUSIC_SUMMARY_KV_KEY, &summary_val),
            ])
            .await
    }

    pub(super) fn validated_relative_path(
        canonical_root: &Path,
        raw_root: &Path,
        file_path: &Path,
    ) -> Option<String> {
        if !raw_root.is_absolute()
            || !file_path.is_absolute()
            || raw_root.components().any(|c| c == Component::ParentDir)
            || file_path.components().any(|c| c == Component::ParentDir)
            || !file_path.starts_with(raw_root)
        {
            return None;
        }
        let meta = std::fs::symlink_metadata(file_path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let canonical_file = std::fs::canonicalize(file_path).ok()?;
        if !canonical_file.starts_with(canonical_root) {
            return None;
        }
        let rel = canonical_file.strip_prefix(canonical_root).ok()?;
        let mut parts = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
                _ => return None,
            }
        }
        if parts.is_empty() {
            return None;
        }
        Some(parts.join("/"))
    }

    /// Inspect a single music artist/catalog item's validated position obligations,
    /// root-relative local paths, and live covered/missing occurrence IDs without
    /// mutating any files or flags.
    pub async fn inspect_artist(&self, item_id: &str) -> Result<MusicArtistInspection> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        if item.kind != MediaKind::Music {
            return Err(MonarrError::Policy(format!(
                "catalog item '{}' is '{}', expected music",
                item.id,
                item.kind.as_str()
            )));
        }

        let nodes = self.db.list_catalog_nodes(&item.id).await?;
        if !item.monitored {
            return Self::inspect_artist_with_evidence(&item, &nodes, &[], &HashMap::new());
        }

        let details = self.db.list_media_file_details_for_item(&item.id).await?;
        let file_ids: Vec<String> = details.iter().map(|d| d.media_file_id.clone()).collect();
        let verified_files = self.db.verified_media_files(&file_ids).await?;

        Self::inspect_artist_with_evidence(&item, &nodes, &details, &verified_files)
    }

    fn parse_cue_referenced_files(cue_path: &Path) -> Result<Vec<String>> {
        use std::io::Read;

        let meta = std::fs::symlink_metadata(cue_path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(MonarrError::Policy(
                "cue sheet must be a regular non-symlink file".into(),
            ));
        }
        if meta.len() > MAX_CUE_FILE_BYTES {
            return Err(MonarrError::Policy(
                "cue sheet exceeds maximum bounded inspection size".into(),
            ));
        }

        let file = std::fs::File::open(cue_path)?;
        let mut raw = Vec::new();
        file.take(MAX_CUE_FILE_BYTES + 1).read_to_end(&mut raw)?;
        if raw.len() as u64 > MAX_CUE_FILE_BYTES {
            return Err(MonarrError::Policy(
                "cue sheet exceeds maximum bounded inspection size".into(),
            ));
        }

        let text = String::from_utf8_lossy(&raw);
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        let mut referenced = BTreeSet::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("FILE"))
                || !trimmed[4..].starts_with(char::is_whitespace)
            {
                continue;
            }
            let after_kw = trimmed[4..].trim_start();
            let extracted = if let Some(rest) = after_kw.strip_prefix('"') {
                rest.split('"').next().map(str::trim)
            } else {
                after_kw.split_whitespace().next().map(str::trim)
            };
            if let Some(target) = extracted.filter(|s| !s.is_empty() && !s.contains('\0')) {
                referenced.insert(target.to_string());
            }
        }
        Ok(referenced.into_iter().collect())
    }

    /// Walk a bounded, canonicalized music directory to surface `.cue` sheets that require
    /// explicit manual review rather than silent splitting or automatic import.
    pub fn detect_cue_sheet_holds(
        raw_root: &Path,
        canonical_root: &Path,
    ) -> Result<Vec<MusicCueSheetHold>> {
        if !raw_root.is_absolute()
            || raw_root.components().any(|c| c == Component::ParentDir)
            || !canonical_root.is_dir()
        {
            return Ok(Vec::new());
        }

        let mut holds = Vec::new();
        let mut stack = vec![(canonical_root.to_path_buf(), 0usize)];
        let mut entries_seen = 0usize;

        'walk: while let Some((dir, depth)) = stack.pop() {
            let Ok(read_dir) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry_res in read_dir {
                entries_seen += 1;
                if entries_seen > MAX_CUE_WALK_ENTRIES {
                    break 'walk;
                }
                let Ok(entry) = entry_res else {
                    continue;
                };
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                let is_cue = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"));
                if meta.file_type().is_symlink() {
                    if is_cue {
                        return Err(MonarrError::Policy(
                            "symlinked cue sheet rejected during music inspection".into(),
                        ));
                    }
                    continue;
                }
                if meta.is_dir() {
                    if depth < MAX_CUE_WALK_DEPTH {
                        if let Ok(canon_dir) = std::fs::canonicalize(&path) {
                            if canon_dir.starts_with(canonical_root) {
                                stack.push((canon_dir, depth + 1));
                            }
                        }
                    }
                    continue;
                }
                if !meta.is_file() || !is_cue {
                    continue;
                }
                let canon_file = std::fs::canonicalize(&path)
                    .map_err(|_| MonarrError::Policy("cue sheet canonicalization failed".into()))?;
                if !canon_file.starts_with(canonical_root) {
                    return Err(MonarrError::Policy(
                        "cue sheet escapes music library root".into(),
                    ));
                }
                let rel = canon_file
                    .strip_prefix(canonical_root)
                    .map_err(|_| MonarrError::Policy("cue sheet outside music root".into()))?;
                let mut parts = Vec::new();
                for comp in rel.components() {
                    match comp {
                        Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
                        _ => {
                            return Err(MonarrError::Policy(
                                "cue sheet has unsafe relative path".into(),
                            ))
                        }
                    }
                }
                if parts.is_empty() {
                    continue;
                }
                let referenced_files = Self::parse_cue_referenced_files(&canon_file)?;
                holds.push(MusicCueSheetHold {
                    relative_path: parts.join("/"),
                    referenced_files,
                    reason: "cue_sheet_requires_manual_review".to_string(),
                });
                if holds.len() >= MAX_CUE_HOLDS {
                    break 'walk;
                }
            }
        }

        holds.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        Ok(holds)
    }

    pub(super) fn inspect_artist_with_evidence(
        item: &CatalogItem,
        nodes: &[CatalogNode],
        details: &[MediaFileDetailsRow],
        verified_files: &HashMap<String, MediaFileEntry>,
    ) -> Result<MusicArtistInspection> {
        if item.kind != MediaKind::Music {
            return Err(MonarrError::Policy(format!(
                "catalog item '{}' is '{}', expected music",
                item.id,
                item.kind.as_str()
            )));
        }

        let occurrences = MusicDomain.occurrences(item, nodes)?;
        let node_by_id: HashMap<&str, &CatalogNode> =
            nodes.iter().map(|n| (n.id.as_str(), n)).collect();

        if !item.monitored {
            return Ok(MusicArtistInspection {
                item_id: item.id.clone(),
                artist_title: item.title.clone(),
                monitored: false,
                obligations: Vec::new(),
                covered_node_ids: BTreeSet::new(),
                missing_node_ids: BTreeSet::new(),
                complete: false,
                cue_sheet_holds: Vec::new(),
            });
        }

        let coverage = CatalogCoverage::from_verified(item, nodes, details, verified_files)?;

        let canonical_root = (!item
            .root_path
            .components()
            .any(|c| c == Component::ParentDir))
        .then(|| std::fs::canonicalize(&item.root_path).ok())
        .flatten();

        let cue_sheet_holds = match canonical_root.as_deref() {
            Some(root_canon) => Self::detect_cue_sheet_holds(&item.root_path, root_canon)?,
            None => Vec::new(),
        };

        let mut path_by_node_id: HashMap<String, String> = HashMap::new();
        if let Some(ref root_canon) = canonical_root {
            for detail in details {
                let Some(file) = verified_files.get(&detail.media_file_id) else {
                    continue;
                };
                if file.catalog_item_id != item.id
                    || !CatalogCoverage::accepts(MediaKind::Music, &file.path)
                {
                    continue;
                }
                let Some(rel_path) =
                    Self::validated_relative_path(root_canon, &item.root_path, &file.path)
                else {
                    continue;
                };
                for node_id in &detail.node_ids {
                    let Some(node) = node_by_id.get(node_id.as_str()) else {
                        continue;
                    };
                    if !CatalogCoverage::detail_matches_node(detail, node) {
                        continue;
                    }
                    path_by_node_id
                        .entry(node_id.clone())
                        .and_modify(|existing| {
                            if rel_path < *existing {
                                *existing = rel_path.clone();
                            }
                        })
                        .or_insert_with(|| rel_path.clone());
                }
            }
        }

        let mut covered_node_ids = BTreeSet::new();
        let mut missing_node_ids = BTreeSet::new();
        let mut obligations = Vec::with_capacity(occurrences.len());

        for occ in occurrences {
            let covered = coverage.covered.contains(&occ.node_id);
            let relative_path = if covered {
                path_by_node_id.get(&occ.node_id).cloned()
            } else {
                None
            };
            if covered {
                covered_node_ids.insert(occ.node_id.clone());
            } else {
                missing_node_ids.insert(occ.node_id.clone());
            }
            obligations.push(MusicPositionObligation {
                title: node_by_id
                    .get(occ.node_id.as_str())
                    .map(|n| n.title.as_str())
                    .unwrap_or_default()
                    .to_string(),
                node_id: occ.node_id,
                edition_id: occ.edition_id,
                medium: occ.medium,
                position: occ.position,
                recording_id: occ.recording_id,
                covered,
                relative_path,
            });
        }

        let complete = missing_node_ids.is_empty() && !covered_node_ids.is_empty();
        Ok(MusicArtistInspection {
            item_id: item.id.clone(),
            artist_title: item.title.clone(),
            monitored: item.monitored,
            obligations,
            covered_node_ids,
            missing_node_ids,
            complete,
            cue_sheet_holds,
        })
    }

    async fn fetch_music_id_page(
        &self,
        after_id: &str,
        through_id: Option<&str>,
    ) -> Result<(Option<String>, Vec<String>)> {
        let after = after_id.to_string();
        let through = through_id.map(ToOwned::to_owned);
        let limit = i64::try_from(self.page_size.max(1)).unwrap_or(DEFAULT_PAGE_SIZE as i64);

        self.db
            .with_conn(move |conn| {
                let bound = match through {
                    Some(b) => Some(b),
                    None => conn
                        .query_row(
                            "SELECT MAX(id) FROM catalog_items WHERE kind = 'music'",
                            [],
                            |r| r.get::<_, Option<String>>(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?,
                };
                let Some(ref upper) = bound else {
                    return Ok((None, Vec::new()));
                };

                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id FROM catalog_items
                         WHERE kind = 'music' AND id > ?1 AND id <= ?2
                         ORDER BY id ASC
                         LIMIT ?3",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![after, upper, limit], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut ids = Vec::new();
                for r in rows {
                    ids.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok((bound, ids))
            })
            .await
    }

    /// Execute one bounded keyset page of the shadow coverage scan, persisting
    /// only the private cursor and summary in `kv_settings`.
    pub async fn scan_next_page(&self, cancel: &CancellationToken) -> Result<MusicScanPageOutcome> {
        if cancel.is_cancelled() {
            return Ok(MusicScanPageOutcome {
                scanned_item_ids: Vec::new(),
                cycle_completed: false,
                cancelled: true,
            });
        }

        let mut cursor = self.cursor().await?;
        let mut summary = if cursor.through_id.is_none() {
            MusicScanSummary::default()
        } else {
            self.summary().await?.unwrap_or_default()
        };

        let (bound, ids) = self
            .fetch_music_id_page(&cursor.after_id, cursor.through_id.as_deref())
            .await?;

        let Some(bound) = bound else {
            let empty_cursor = MusicScanCursor::default();
            summary.last_scan_at = Some(Utc::now());
            summary.cycle_completed = true;
            self.save_scan_state(&empty_cursor, &summary).await?;
            return Ok(MusicScanPageOutcome {
                scanned_item_ids: Vec::new(),
                cycle_completed: true,
                cancelled: false,
            });
        };

        if cursor.through_id.is_none() {
            cursor.through_id = Some(bound.clone());
        }

        let mut scanned_item_ids = Vec::new();
        for id in &ids {
            if cancel.is_cancelled() {
                summary.last_scan_at = Some(Utc::now());
                summary.cycle_completed = false;
                self.save_scan_state(&cursor, &summary).await?;
                return Ok(MusicScanPageOutcome {
                    scanned_item_ids,
                    cycle_completed: false,
                    cancelled: true,
                });
            }

            match self.inspect_artist(id).await {
                Ok(report) => {
                    summary.items_scanned += 1;
                    if report.complete {
                        summary.complete_items += 1;
                    } else if report.monitored && !report.obligations.is_empty() {
                        summary.incomplete_items += 1;
                    }
                    summary.covered_occurrences += report.covered_node_ids.len() as u64;
                    summary.missing_occurrences += report.missing_node_ids.len() as u64;
                }
                Err(err) => {
                    summary.items_scanned += 1;
                    summary.error_items += 1;
                    warn!(item_id = %id, error = %err, "music shadow inspection failed");
                }
            }

            cursor.after_id = id.clone();
            cursor.items_scanned += 1;
            scanned_item_ids.push(id.clone());
        }

        cursor.pages_scanned += 1;
        let cycle_completed = ids.len() < self.page_size || ids.last() == Some(&bound);
        summary.last_scan_at = Some(Utc::now());
        summary.cycle_completed = cycle_completed;

        let next_cursor = if cycle_completed {
            MusicScanCursor::default()
        } else {
            cursor
        };
        self.save_scan_state(&next_cursor, &summary).await?;

        Ok(MusicScanPageOutcome {
            scanned_item_ids,
            cycle_completed,
            cancelled: false,
        })
    }

    pub async fn run_shadow_scan_pass(&self, cancel: &CancellationToken) -> Result<()> {
        loop {
            let outcome = self.scan_next_page(cancel).await?;
            if outcome.cancelled || outcome.cycle_completed {
                return Ok(());
            }
        }
    }
}

#[async_trait]
impl Module for MusicCatalogModule {
    fn id(&self) -> ModuleId {
        ModuleId::MediaMusic
    }

    fn display_name(&self) -> &'static str {
        "Music Catalog (Lidarr)"
    }

    fn description(&self) -> &'static str {
        "Shadow music catalog occurrence validation and coverage inspection"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            if let Err(err) = self.run_shadow_scan_pass(&cancel).await {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                warn!(error = %err, "music shadow coverage scan pass failed");
            }
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = tokio::time::sleep(self.scan_interval) => {}
            }
        }
    }

    async fn health_check(&self) -> Result<String> {
        let summary = self.summary().await?;
        match summary {
            Some(s) => Ok(format!(
                "ok (items_scanned={}, covered={}, missing={})",
                s.items_scanned, s.covered_occurrences, s.missing_occurrences
            )),
            None => Ok("ok (idle)".to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::NodeStatus;
    use monarr_db::{MediaFileDetailsRow, MediaFileEntry};
    use std::fs;
    use std::path::Component;

    fn make_music_item(id: &str, root: &Path, monitored: bool) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.to_string(),
            kind: MediaKind::Music,
            title: format!("Artist {id}"),
            year: Some(2024),
            external_id: None,
            monitored,
            quality_profile: "lossless".to_string(),
            root_path: root.to_path_buf(),
            status: "wanted".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_track_node(
        id: &str,
        item_id: &str,
        edition_id: Option<&str>,
        medium: Option<i32>,
        position: Option<i32>,
        monitored: bool,
        domain_meta: serde_json::Value,
    ) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: item_id.to_string(),
            parent_node_id: edition_id.map(ToOwned::to_owned),
            node_kind: CatalogNodeKind::Track,
            index_number: position,
            secondary_index: medium,
            title: format!("Track {id}"),
            monitored,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn music_occurrences_distinguishes_editions_discs_shared_recording_and_ignores_unmonitored() {
        let item = make_music_item("artist-1", Path::new("/music/artist-1"), true);
        let nodes = vec![
            make_track_node(
                "t-d1-p1",
                &item.id,
                Some("ed-deluxe"),
                Some(1),
                Some(1),
                true,
                json!({ "recording_id": "rec-shared" }),
            ),
            make_track_node(
                "t-d2-p1",
                &item.id,
                Some("ed-deluxe"),
                Some(2),
                Some(1),
                true,
                json!({ "recording_id": "rec-shared" }),
            ),
            make_track_node(
                "t-std-p1",
                &item.id,
                Some("ed-standard"),
                Some(1),
                Some(1),
                true,
                json!({ "recording_id": "rec-shared" }),
            ),
            make_track_node(
                "t-unmonitored",
                &item.id,
                Some("ed-standard"),
                Some(1),
                Some(2),
                false,
                json!({}),
            ),
        ];

        let occs = MusicDomain.occurrences(&item, &nodes).unwrap();
        assert_eq!(occs.len(), 3);
        assert!(occs.iter().all(|o| o.node_id != "t-unmonitored"));
        assert!(occs
            .iter()
            .all(|o| o.recording_id.as_deref() == Some("rec-shared")));
        assert_eq!(occs[0].edition_id, "ed-deluxe");
        assert_eq!(occs[0].medium, 1);
        assert_eq!(occs[1].edition_id, "ed-deluxe");
        assert_eq!(occs[1].medium, 2);
        assert_eq!(occs[2].edition_id, "ed-standard");
        assert_eq!(occs[2].medium, 1);
    }

    #[test]
    fn music_occurrences_rejects_missing_invalid_mismatched_identity_and_duplicate_position() {
        let mut item = make_music_item("artist-1", Path::new("/music/artist-1"), true);

        // Non-music item kind rejected
        item.kind = MediaKind::Movie;
        assert!(MusicDomain.occurrences(&item, &[]).is_err());
        item.kind = MediaKind::Music;

        // Missing parent_node_id (edition)
        let missing_edition =
            make_track_node("t1", &item.id, None, Some(1), Some(1), true, json!({}));
        assert!(MusicDomain.occurrences(&item, &[missing_edition]).is_err());

        // Mismatched domain_meta.edition_id
        let mismatched_edition = make_track_node(
            "t1",
            &item.id,
            Some("ed-1"),
            Some(1),
            Some(1),
            true,
            json!({ "edition_id": "ed-2" }),
        );
        assert!(MusicDomain
            .occurrences(&item, &[mismatched_edition])
            .is_err());

        // Invalid position (0) and missing medium
        let bad_pos = make_track_node(
            "t1",
            &item.id,
            Some("ed-1"),
            Some(1),
            Some(0),
            true,
            json!({}),
        );
        assert!(MusicDomain.occurrences(&item, &[bad_pos]).is_err());
        let missing_med =
            make_track_node("t1", &item.id, Some("ed-1"), None, Some(1), true, json!({}));
        assert!(MusicDomain.occurrences(&item, &[missing_med]).is_err());

        // Invalid recording_id type
        let bad_rec = make_track_node(
            "t1",
            &item.id,
            Some("ed-1"),
            Some(1),
            Some(1),
            true,
            json!({ "recording_id": 123 }),
        );
        assert!(MusicDomain.occurrences(&item, &[bad_rec]).is_err());

        // Mismatched catalog_item_id
        let wrong_owner = make_track_node(
            "t1",
            "other-artist",
            Some("ed-1"),
            Some(1),
            Some(1),
            true,
            json!({}),
        );
        assert!(MusicDomain.occurrences(&item, &[wrong_owner]).is_err());

        // Duplicate (edition_id, medium, position)
        let dup_a = make_track_node(
            "t1",
            &item.id,
            Some("ed-1"),
            Some(1),
            Some(1),
            true,
            json!({}),
        );
        let dup_b = make_track_node(
            "t2",
            &item.id,
            Some("ed-1"),
            Some(1),
            Some(1),
            true,
            json!({}),
        );
        assert!(MusicDomain.occurrences(&item, &[dup_a, dup_b]).is_err());
    }

    #[test]
    fn music_evaluate_candidate_and_release_gate_hold_and_plan_import_path_blocks_traversal() {
        let mut item = make_music_item("artist-1", Path::new("/music"), true);
        item.title = "../../etc/passwd".to_string();
        let node = make_track_node(
            "t1",
            &item.id,
            Some("../ed"),
            Some(1),
            Some(2),
            true,
            json!({}),
        );

        let score = MusicDomain.evaluate_candidate("Artist - Album (2024) FLAC", "lossless", &item);
        assert!(!score.accepted);
        assert!(!score.cutoff_met);

        let gate = MusicDomain.release_gate(&item, Some(&node));
        assert!(matches!(gate, ReleaseGateStatus::Blocked { .. }));

        let planned =
            MusicDomain.plan_import_path(&item, Some(&node), Path::new("/tmp/track.flac"), "FLAC");
        assert!(planned.starts_with(&item.root_path));
        assert!(!planned.components().any(|c| c == Component::ParentDir));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn music_two_disc_same_recording_removing_one_file_marks_only_that_occurrence_missing(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("profile.sqlite"))?;
        let root = dir.path().join("music-library");
        fs::create_dir_all(&root)?;

        let item = make_music_item("artist-2disc", &root, true);
        db.upsert_catalog_item(&item).await?;

        let disc1_node = make_track_node(
            "node-ed1-d1-t1",
            &item.id,
            Some("ed-1"),
            Some(1),
            Some(1),
            true,
            json!({ "recording_id": "mb-rec-shared" }),
        );
        let disc2_node = make_track_node(
            "node-ed1-d2-t1",
            &item.id,
            Some("ed-1"),
            Some(2),
            Some(1),
            true,
            json!({ "recording_id": "mb-rec-shared" }),
        );
        db.upsert_catalog_nodes_batch(&[disc1_node.clone(), disc2_node.clone()])
            .await?;

        let disc1_path = root.join("disc1-track1.flac");
        let disc2_path = root.join("disc2-track1.flac");
        fs::write(&disc1_path, b"disc1-audio")?;
        fs::write(&disc2_path, b"disc2-audio")?;

        let disc1_file =
            MediaFileEntry::discovered(&item.id, disc1_path.clone(), &fs::metadata(&disc1_path)?);
        let disc2_file =
            MediaFileEntry::discovered(&item.id, disc2_path.clone(), &fs::metadata(&disc2_path)?);
        db.register_verified_media(
            std::slice::from_ref(&item),
            vec![disc1_file.clone(), disc2_file.clone()],
        )
        .await?;

        let now = Utc::now();
        for (file, node) in [(&disc1_file, &disc1_node), (&disc2_file, &disc2_node)] {
            db.upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: file.id.clone(),
                node_ids: vec![node.id.clone()],
                quality_json: json!({ "quality": "flac" }),
                custom_formats_json: json!([]),
                release_group: None,
                scene_name: None,
                edition: Some("ed-1".to_string()),
                languages_json: json!([]),
                original_file_path: None,
                updated_at: now,
            })
            .await?;
        }

        let module = MusicCatalogModule::new(db.clone());
        let initial = module.inspect_artist(&item.id).await?;
        assert!(initial.complete);
        assert_eq!(
            initial.covered_node_ids,
            [disc1_node.id.clone(), disc2_node.id.clone()]
                .into_iter()
                .collect()
        );
        assert!(initial.missing_node_ids.is_empty());

        fs::remove_file(&disc2_path)?;

        let after_remove = module.inspect_artist(&item.id).await?;
        assert!(!after_remove.complete);
        assert_eq!(
            after_remove.covered_node_ids,
            [disc1_node.id.clone()].into_iter().collect()
        );
        assert_eq!(
            after_remove.missing_node_ids,
            [disc2_node.id.clone()].into_iter().collect()
        );
        Ok(())
    }

    #[tokio::test]
    async fn music_shadow_scan_cursor_is_bounded_and_resumes_across_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("cursor.sqlite");
        let root = dir.path().join("music");
        fs::create_dir_all(&root)?;

        let db = Database::open(&db_path)?;
        let mut expected_ids = Vec::new();
        for i in 1..=5 {
            let id = format!("artist-{i:02}");
            let item = make_music_item(&id, &root, true);
            db.upsert_catalog_item(&item).await?;
            expected_ids.push(id);
        }

        let cancel = CancellationToken::new();
        let module = MusicCatalogModule::new(db.clone()).with_page_size(2);

        let p1 = module.scan_next_page(&cancel).await?;
        assert_eq!(p1.scanned_item_ids, expected_ids[0..2]);
        assert!(!p1.cycle_completed);
        assert!(!p1.cancelled);

        let persisted = module.cursor().await?;
        assert_eq!(persisted.after_id, "artist-02");
        assert_eq!(persisted.through_id.as_deref(), Some("artist-05"));
        assert_eq!(persisted.pages_scanned, 1);
        drop(module);
        drop(db);

        // Simulate restart with a fresh Database handle and MusicCatalogModule instance.
        let db = Database::open(&db_path)?;
        let restarted = MusicCatalogModule::new(db).with_page_size(2);

        let p2 = restarted.scan_next_page(&cancel).await?;
        assert_eq!(p2.scanned_item_ids, expected_ids[2..4]);
        assert!(!p2.cycle_completed);

        let p3 = restarted.scan_next_page(&cancel).await?;
        assert_eq!(p3.scanned_item_ids, expected_ids[4..5]);
        assert!(p3.cycle_completed);

        let reset = restarted.cursor().await?;
        assert_eq!(reset, MusicScanCursor::default());
        let summary = restarted.summary().await?.unwrap();
        assert_eq!(summary.items_scanned, 5);
        assert!(summary.cycle_completed);

        // Cancellation stops incrementally without advancing cursor.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let p_cancel = restarted.scan_next_page(&cancelled).await?;
        assert!(p_cancel.cancelled);
        assert!(p_cancel.scanned_item_ids.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn music_shadow_scan_trigger_failure_rolls_back_both_keys_and_replays_once() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("atomic-kv.sqlite");
        let root = dir.path().join("music");
        fs::create_dir_all(&root)?;

        let db = Database::open(&db_path)?;
        for i in 1..=3 {
            let item = make_music_item(&format!("artist-{i:02}"), &root, true);
            db.upsert_catalog_item(&item).await?;
        }

        let cancel = CancellationToken::new();
        let module = MusicCatalogModule::new(db.clone()).with_page_size(1);

        // Page 1 persists initial cursor + summary.
        let p1 = module.scan_next_page(&cancel).await?;
        assert_eq!(p1.scanned_item_ids, vec!["artist-01"]);
        assert!(!p1.cycle_completed);
        let cursor_after_p1 = module.cursor().await?;
        let summary_after_p1 = module.summary().await?.unwrap();
        assert_eq!(cursor_after_p1.after_id, "artist-01");
        assert_eq!(cursor_after_p1.pages_scanned, 1);
        assert_eq!(cursor_after_p1.items_scanned, 1);
        assert_eq!(summary_after_p1.items_scanned, 1);

        // Inject a trigger failing the second key (summary) on kv_settings update.
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_music_summary_update
                 BEFORE UPDATE ON kv_settings
                 WHEN NEW.key = 'media_music.shadow_scan.summary.v1'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected summary kv failure');
                 END;
                 CREATE TRIGGER fail_music_summary_insert
                 BEFORE INSERT ON kv_settings
                 WHEN NEW.key = 'media_music.shadow_scan.summary.v1'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected summary kv failure');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

        let err = module.scan_next_page(&cancel).await.unwrap_err();
        assert!(err.to_string().contains("injected summary kv failure"));

        // Neither cursor nor summary advanced.
        assert_eq!(module.cursor().await?, cursor_after_p1);
        assert_eq!(module.summary().await?.unwrap(), summary_after_p1);

        // Remove triggers and replay page 2; count advances exactly once.
        db.with_conn(|conn| {
            conn.execute_batch(
                "DROP TRIGGER fail_music_summary_update;
                 DROP TRIGGER fail_music_summary_insert;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

        let p2 = module.scan_next_page(&cancel).await?;
        assert_eq!(p2.scanned_item_ids, vec!["artist-02"]);
        assert!(!p2.cycle_completed);
        let cursor_after_p2 = module.cursor().await?;
        let summary_after_p2 = module.summary().await?.unwrap();
        assert_eq!(cursor_after_p2.after_id, "artist-02");
        assert_eq!(cursor_after_p2.pages_scanned, 2);
        assert_eq!(cursor_after_p2.items_scanned, 2);
        assert_eq!(summary_after_p2.items_scanned, 2);

        let p3 = module.scan_next_page(&cancel).await?;
        assert_eq!(p3.scanned_item_ids, vec!["artist-03"]);
        assert!(p3.cycle_completed);
        assert_eq!(module.cursor().await?, MusicScanCursor::default());
        assert_eq!(module.summary().await?.unwrap().items_scanned, 3);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn music_inspection_projects_two_editions_discs_duplicate_recording_unavailable_file_and_remains_read_only(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("projection.sqlite"))?;
        let root = dir.path().join("music-library");
        fs::create_dir_all(root.join("ed-deluxe/disc1"))?;
        fs::create_dir_all(root.join("ed-deluxe/disc2"))?;
        fs::create_dir_all(root.join("ed-standard/disc1"))?;

        let item = make_music_item("artist-proj", &root, true);
        db.upsert_catalog_item(&item).await?;

        let n_deluxe_d1 = make_track_node(
            "node-ed-deluxe-d1-t1",
            &item.id,
            Some("ed-deluxe"),
            Some(1),
            Some(1),
            true,
            json!({ "recording_id": "mb-rec-shared", "language": "en" }),
        );
        let n_deluxe_d2 = make_track_node(
            "node-ed-deluxe-d2-t1",
            &item.id,
            Some("ed-deluxe"),
            Some(2),
            Some(1),
            true,
            json!({ "recording_id": "mb-rec-shared", "language": "en" }),
        );
        let n_std_d1 = make_track_node(
            "node-ed-standard-d1-t1",
            &item.id,
            Some("ed-standard"),
            Some(1),
            Some(1),
            true,
            json!({ "recording_id": "mb-rec-shared", "language": "en" }),
        );
        db.upsert_catalog_nodes_batch(&[
            n_std_d1.clone(),
            n_deluxe_d2.clone(),
            n_deluxe_d1.clone(),
        ])
        .await?;

        let p_deluxe_d1 = root.join("ed-deluxe/disc1/01.flac");
        let p_deluxe_d2 = root.join("ed-deluxe/disc2/01.flac");
        let p_std_d1 = root.join("ed-standard/disc1/01.flac");
        fs::write(&p_deluxe_d1, b"deluxe-d1-audio")?;
        fs::write(&p_deluxe_d2, b"deluxe-d2-audio")?;
        fs::write(&p_std_d1, b"std-d1-audio")?;

        let f_deluxe_d1 =
            MediaFileEntry::discovered(&item.id, p_deluxe_d1.clone(), &fs::metadata(&p_deluxe_d1)?);
        let f_deluxe_d2 =
            MediaFileEntry::discovered(&item.id, p_deluxe_d2.clone(), &fs::metadata(&p_deluxe_d2)?);
        let f_std_d1 =
            MediaFileEntry::discovered(&item.id, p_std_d1.clone(), &fs::metadata(&p_std_d1)?);
        db.register_verified_media(
            std::slice::from_ref(&item),
            vec![f_deluxe_d1.clone(), f_deluxe_d2.clone(), f_std_d1.clone()],
        )
        .await?;

        let now = Utc::now();
        for (file, node, edition) in [
            (&f_deluxe_d1, &n_deluxe_d1, "ed-deluxe"),
            (&f_deluxe_d2, &n_deluxe_d2, "ed-deluxe"),
            (&f_std_d1, &n_std_d1, "ed-standard"),
        ] {
            db.upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: file.id.clone(),
                node_ids: vec![node.id.clone()],
                quality_json: json!({ "quality": "flac" }),
                custom_formats_json: json!([]),
                release_group: None,
                scene_name: None,
                edition: Some(edition.to_string()),
                languages_json: json!(["en"]),
                original_file_path: None,
                updated_at: now,
            })
            .await?;
        }

        let module = MusicCatalogModule::new(db.clone());
        let initial = module.inspect_artist(&item.id).await?;
        assert!(initial.complete);
        assert_eq!(initial.obligations.len(), 3);
        assert_eq!(initial.obligations[0].node_id, n_deluxe_d1.id);
        assert_eq!(initial.obligations[0].edition_id, "ed-deluxe");
        assert_eq!(initial.obligations[0].medium, 1);
        assert_eq!(initial.obligations[0].position, 1);
        assert!(initial.obligations[0].covered);
        assert_eq!(
            initial.obligations[0].relative_path.as_deref(),
            Some("ed-deluxe/disc1/01.flac")
        );

        assert_eq!(initial.obligations[1].node_id, n_deluxe_d2.id);
        assert_eq!(initial.obligations[1].edition_id, "ed-deluxe");
        assert_eq!(initial.obligations[1].medium, 2);
        assert_eq!(initial.obligations[1].position, 1);
        assert!(initial.obligations[1].covered);
        assert_eq!(
            initial.obligations[1].relative_path.as_deref(),
            Some("ed-deluxe/disc2/01.flac")
        );

        assert_eq!(initial.obligations[2].node_id, n_std_d1.id);
        assert_eq!(initial.obligations[2].edition_id, "ed-standard");
        assert_eq!(initial.obligations[2].medium, 1);
        assert_eq!(initial.obligations[2].position, 1);
        assert!(initial.obligations[2].covered);
        assert_eq!(
            initial.obligations[2].relative_path.as_deref(),
            Some("ed-standard/disc1/01.flac")
        );

        let root_str = root.to_string_lossy();
        for ob in &initial.obligations {
            let rel = ob.relative_path.as_deref().unwrap();
            assert!(!Path::new(rel).is_absolute());
            assert!(!rel.contains(root_str.as_ref()));
        }

        // Remove one file on disk; only that occurrence becomes unavailable/missing.
        fs::remove_file(&p_deluxe_d2)?;
        let after_remove = module.inspect_artist(&item.id).await?;
        assert!(!after_remove.complete);
        assert!(after_remove.obligations[0].covered);
        assert_eq!(
            after_remove.obligations[0].relative_path.as_deref(),
            Some("ed-deluxe/disc1/01.flac")
        );
        assert!(!after_remove.obligations[1].covered);
        assert_eq!(after_remove.obligations[1].relative_path, None);
        assert!(after_remove.obligations[2].covered);
        assert_eq!(
            after_remove.obligations[2].relative_path.as_deref(),
            Some("ed-standard/disc1/01.flac")
        );
        assert_eq!(
            after_remove.covered_node_ids,
            [n_deluxe_d1.id.clone(), n_std_d1.id.clone()]
                .into_iter()
                .collect()
        );
        assert_eq!(
            after_remove.missing_node_ids,
            [n_deluxe_d2.id.clone()].into_iter().collect()
        );

        // Catalog state and scan/grant state remain unchanged after read-only inspection.
        let stored_item = db.get_catalog_item(&item.id).await?.unwrap();
        assert_eq!(stored_item.root_path, item.root_path);
        assert_eq!(stored_item.status, item.status);
        assert_eq!(db.list_catalog_nodes(&item.id).await?.len(), 3);
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 3);
        assert_eq!(module.cursor().await?, MusicScanCursor::default());
        assert!(module.summary().await?.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn music_inspection_filters_language_edition_and_blocks_symlink_escape() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("filter.sqlite"))?;
        let root = dir.path().join("music-library");
        let outside = dir.path().join("outside");
        fs::create_dir_all(root.join("ed-a"))?;
        fs::create_dir_all(&outside)?;

        let outside_file = outside.join("secret.flac");
        fs::write(&outside_file, b"outside-audio")?;
        std::os::unix::fs::symlink(&outside, root.join("escape-dir"))?;
        let canonical_root = fs::canonicalize(&root)?;
        assert_eq!(
            MusicCatalogModule::validated_relative_path(
                &canonical_root,
                &root,
                &root.join("escape-dir/secret.flac"),
            ),
            None
        );

        let item = make_music_item("artist-filter", &root, true);
        db.upsert_catalog_item(&item).await?;
        let node = make_track_node(
            "node-ed-a-t1",
            &item.id,
            Some("ed-a"),
            Some(1),
            Some(1),
            true,
            json!({ "recording_id": "rec-1", "language": "en" }),
        );
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&node))
            .await?;

        let track_path = root.join("ed-a/01.flac");
        fs::write(&track_path, b"audio-bytes")?;
        let file =
            MediaFileEntry::discovered(&item.id, track_path.clone(), &fs::metadata(&track_path)?);
        db.register_verified_media(std::slice::from_ref(&item), vec![file.clone()])
            .await?;

        // Mismatched edition & language must not cover the node or expose a path.
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: file.id.clone(),
            node_ids: vec![node.id.clone()],
            quality_json: json!({ "quality": "flac" }),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-other".to_string()),
            languages_json: json!(["ja"]),
            original_file_path: None,
            updated_at: Utc::now(),
        })
        .await?;

        let module = MusicCatalogModule::new(db);
        let inspection = module.inspect_artist(&item.id).await?;
        assert!(!inspection.complete);
        assert_eq!(inspection.obligations.len(), 1);
        assert!(!inspection.obligations[0].covered);
        assert_eq!(inspection.obligations[0].relative_path, None);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn music_inspect_artist_with_evidence_matches_inspect_artist_for_monitored_and_unmonitored(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("shared-evidence.sqlite"))?;
        let root = dir.path().join("music-library");
        fs::create_dir_all(root.join("ed-1"))?;

        let monitored = make_music_item("artist-monitored", &root, true);
        let unmonitored = make_music_item("artist-unmonitored", &root, false);
        db.upsert_catalog_item(&monitored).await?;
        db.upsert_catalog_item(&unmonitored).await?;

        let t1 = make_track_node(
            "t1",
            &monitored.id,
            Some("ed-1"),
            Some(1),
            Some(1),
            true,
            json!({ "language": "en" }),
        );
        let t2 = make_track_node(
            "t2",
            &monitored.id,
            Some("ed-1"),
            Some(1),
            Some(2),
            true,
            json!({ "language": "ja" }),
        );
        db.upsert_catalog_nodes_batch(&[t1.clone(), t2.clone()])
            .await?;

        let p1 = root.join("ed-1/01.flac");
        let p2 = root.join("ed-1/02.flac");
        fs::write(&p1, b"audio-1")?;
        fs::write(&p2, b"audio-2")?;
        let f1 = MediaFileEntry::discovered(&monitored.id, p1.clone(), &fs::metadata(&p1)?);
        let f2 = MediaFileEntry::discovered(&monitored.id, p2.clone(), &fs::metadata(&p2)?);
        db.register_verified_media(
            std::slice::from_ref(&monitored),
            vec![f1.clone(), f2.clone()],
        )
        .await?;

        let now = Utc::now();
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: f1.id.clone(),
            node_ids: vec![t1.id.clone()],
            quality_json: json!({ "quality": "flac" }),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-1".to_string()),
            languages_json: json!(["en"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: f2.id.clone(),
            node_ids: vec![t2.id.clone()],
            quality_json: json!({ "quality": "flac" }),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-other".to_string()),
            languages_json: json!(["ja"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        let module = MusicCatalogModule::new(db.clone());
        let expected_monitored = module.inspect_artist(&monitored.id).await?;
        let nodes = db.list_catalog_nodes(&monitored.id).await?;
        let details = db.list_media_file_details_for_item(&monitored.id).await?;
        let file_ids: Vec<String> = details.iter().map(|d| d.media_file_id.clone()).collect();
        let verified = db.verified_media_files(&file_ids).await?;
        let shared_monitored = MusicCatalogModule::inspect_artist_with_evidence(
            &monitored, &nodes, &details, &verified,
        )?;
        assert_eq!(shared_monitored, expected_monitored);
        assert_eq!(
            shared_monitored.covered_node_ids,
            [t1.id.clone()].into_iter().collect()
        );
        assert_eq!(
            shared_monitored.missing_node_ids,
            [t2.id.clone()].into_iter().collect()
        );

        let expected_unmonitored = module.inspect_artist(&unmonitored.id).await?;
        let unmonitored_nodes = db.list_catalog_nodes(&unmonitored.id).await?;
        let shared_unmonitored = MusicCatalogModule::inspect_artist_with_evidence(
            &unmonitored,
            &unmonitored_nodes,
            &[],
            &HashMap::new(),
        )?;
        assert_eq!(shared_unmonitored, expected_unmonitored);
        assert!(!shared_unmonitored.monitored);
        assert!(shared_unmonitored.obligations.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn music_multidisc_shared_recording_independence_and_cue_sheet_hold_visibility(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let root = dir.path().join("music");
        let disc1_dir = root.join("Artist/Deluxe/Disc 01");
        let disc2_dir = root.join("Artist/Deluxe/Disc 02");
        fs::create_dir_all(&disc1_dir)?;
        fs::create_dir_all(&disc2_dir)?;

        let f1_path = disc1_dir.join("01 - Shared.flac");
        let f2_path = disc2_dir.join("01 - Shared.flac");
        fs::write(&f1_path, b"disc1-flac-bytes")?;
        fs::write(&f2_path, b"disc2-flac-bytes")?;

        let artist = make_music_item("artist-cue", &root, true);
        db.upsert_catalog_item(&artist).await?;

        let t_d1 = make_track_node(
            "trk-d1-1",
            &artist.id,
            Some("ed-deluxe"),
            Some(1),
            Some(1),
            true,
            json!({ "edition_id": "ed-deluxe", "recording_id": "rec-shared-99" }),
        );
        let t_d2 = make_track_node(
            "trk-d2-1",
            &artist.id,
            Some("ed-deluxe"),
            Some(2),
            Some(1),
            true,
            json!({ "edition_id": "ed-deluxe", "recording_id": "rec-shared-99" }),
        );
        db.upsert_catalog_nodes_batch(&[t_d1.clone(), t_d2.clone()])
            .await?;

        let mf1 = MediaFileEntry::discovered(&artist.id, f1_path.clone(), &fs::metadata(&f1_path)?);
        let mf2 = MediaFileEntry::discovered(&artist.id, f2_path.clone(), &fs::metadata(&f2_path)?);
        db.register_verified_media(
            std::slice::from_ref(&artist),
            vec![mf1.clone(), mf2.clone()],
        )
        .await?;

        let now = Utc::now();
        for (mf_id, node_id) in [
            (mf1.id.clone(), t_d1.id.clone()),
            (mf2.id.clone(), t_d2.id.clone()),
        ] {
            db.upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: mf_id,
                node_ids: vec![node_id],
                quality_json: json!({ "quality": "flac" }),
                custom_formats_json: json!([]),
                release_group: None,
                scene_name: None,
                edition: Some("ed-deluxe".into()),
                languages_json: json!([]),
                original_file_path: None,
                updated_at: now,
            })
            .await?;
        }

        let module = MusicCatalogModule::new(db.clone());
        let both_present = module.inspect_artist(&artist.id).await?;
        assert!(both_present.complete);
        assert_eq!(both_present.covered_node_ids.len(), 2);
        assert!(both_present.missing_node_ids.is_empty());
        assert!(!both_present.has_cue_sheet_holds());

        // Deleting disc 2's file reopens ONLY disc 2 even though both discs share recording_id.
        fs::remove_file(&f2_path)?;
        let disc2_missing = module.inspect_artist(&artist.id).await?;
        assert!(!disc2_missing.complete);
        assert_eq!(
            disc2_missing.covered_node_ids,
            [t_d1.id.clone()].into_iter().collect()
        );
        assert_eq!(
            disc2_missing.missing_node_ids,
            [t_d2.id.clone()].into_iter().collect()
        );
        assert_eq!(
            disc2_missing
                .obligations
                .iter()
                .find(|o| o.node_id == t_d1.id)
                .and_then(|o| o.relative_path.as_deref()),
            Some("Artist/Deluxe/Disc 01/01 - Shared.flac")
        );

        // A `.cue` sheet in the album directory surfaces an explicit hold without mutating files.
        let cue_path = disc1_dir.join("Disc01.cue");
        fs::write(
            &cue_path,
            b"FILE \"01 - Shared.flac\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
        )?;
        let with_cue = module.inspect_artist(&artist.id).await?;
        assert!(with_cue.has_cue_sheet_holds());
        assert_eq!(with_cue.cue_sheet_holds.len(), 1);
        assert_eq!(
            with_cue.cue_sheet_holds[0].relative_path,
            "Artist/Deluxe/Disc 01/Disc01.cue"
        );
        assert_eq!(
            with_cue.cue_sheet_holds[0].referenced_files,
            vec!["01 - Shared.flac".to_string()]
        );
        assert_eq!(
            with_cue.cue_sheet_holds[0].reason,
            "cue_sheet_requires_manual_review"
        );

        // Symlinked cue sheet pointing outside the library root fails closed.
        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.cue");
            fs::write(&outside, b"FILE \"secret.flac\" WAVE\n")?;
            fs::remove_file(&cue_path)?;
            std::os::unix::fs::symlink(&outside, &cue_path)?;
            assert!(matches!(
                module.inspect_artist(&artist.id).await,
                Err(MonarrError::Policy(_))
            ));
        }

        Ok(())
    }

    #[test]
    fn music_shared_decision_context_enforces_edition_recording_duplicate_hold_and_surface_parity()
    {
        let now = Utc::now();
        let artist = make_music_item("artist-ctx-1", Path::new("/music"), true);
        let release_id = "11111111-1111-1111-1111-111111111111";
        let rec_id = "22222222-2222-2222-2222-222222222222";
        let ftrack_id = "33333333-3333-3333-3333-333333333333";

        let edition = CatalogNode {
            id: "ed-us".to_string(),
            catalog_item_id: artist.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: None,
            secondary_index: None,
            title: "US Deluxe".to_string(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(10)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({
                "provider": "musicbrainz",
                "foreign_release_id": release_id,
            }),
            created_at: now,
            updated_at: now,
        };
        let mut target_track = make_track_node(
            "trk-1",
            &artist.id,
            Some("ed-us"),
            Some(1),
            Some(1),
            true,
            json!({
                "edition_id": "ed-us",
                "recording_id": rec_id,
                "foreign_track_id": ftrack_id,
            }),
        );
        target_track.title = "Shared Title".to_string();

        let mut duplicate_sibling = make_track_node(
            "trk-2",
            &artist.id,
            Some("ed-us"),
            Some(2),
            Some(1),
            true,
            json!({ "edition_id": "ed-us" }),
        );
        duplicate_sibling.title = "Shared Title".to_string();

        let siblings = vec![target_track.clone(), duplicate_sibling.clone()];
        let eval_ctx = |surface: MusicDecisionSurface,
                        ed: Option<&str>,
                        rec: Option<&str>,
                        ft: Option<&str>,
                        qual: &str,
                        node: &CatalogNode| {
            MusicDomain.evaluate_with_context(&MusicDecisionContext {
                item: &artist,
                target_node: node,
                edition_node: Some(&edition),
                sibling_nodes: &siblings,
                candidate_title: "Artist - Shared Title [FLAC]",
                candidate_edition_id: ed,
                candidate_recording_id: rec,
                candidate_release_track_id: ft,
                candidate_quality: qual,
                profile: "lossless-flac",
                now,
                surface,
            })
        };

        // 1. Exact edition + recording + foreign track proof passes identically across UI, API, Scheduler.
        let ui = eval_ctx(
            MusicDecisionSurface::Ui,
            Some(release_id),
            Some(rec_id),
            Some(ftrack_id),
            "flac",
            &target_track,
        );
        let api = eval_ctx(
            MusicDecisionSurface::Api,
            Some(release_id),
            Some(rec_id),
            Some(ftrack_id),
            "flac",
            &target_track,
        );
        let sched = eval_ctx(
            MusicDecisionSurface::Scheduler,
            Some(release_id),
            Some(rec_id),
            Some(ftrack_id),
            "flac",
            &target_track,
        );
        assert!(ui.accepted && ui.cutoff_met && ui.total_score == 1000);
        assert_eq!(ui.accepted, api.accepted);
        assert_eq!(ui.total_score, api.total_score);
        assert_eq!(ui.reasons, api.reasons);
        assert_eq!(ui.accepted, sched.accepted);
        assert_eq!(ui.total_score, sched.total_score);
        assert_eq!(ui.reasons, sched.reasons);

        // 2. Wrong edition is rejected fail-closed.
        let wrong_ed = eval_ctx(
            MusicDecisionSurface::Scheduler,
            Some("99999999-9999-9999-9999-999999999999"),
            Some(rec_id),
            Some(ftrack_id),
            "flac",
            &target_track,
        );
        assert!(!wrong_ed.accepted);
        assert!(wrong_ed.reasons[0].contains("wrong edition"));

        // 3. Duplicate track title without canonical recording_id proof is held (`soularr.match`).
        let dup_held = eval_ctx(
            MusicDecisionSurface::Scheduler,
            Some("ed-us"),
            None,
            None,
            "flac",
            &duplicate_sibling,
        );
        assert!(!dup_held.accepted);
        assert!(dup_held.reasons[0].contains("duplicate track title"));

        // 4. Lossy format rejected under lossless profile.
        let lossy = eval_ctx(
            MusicDecisionSurface::Ui,
            Some(release_id),
            Some(rec_id),
            Some(ftrack_id),
            "mp3",
            &target_track,
        );
        assert!(!lossy.accepted);
        assert!(lossy.reasons[0].contains("lossless"));
    }

    #[tokio::test]
    async fn music_shadow_scan_stable_cursor_under_deletes_inserts_and_two_restarts() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("music-stable-cursor.sqlite");
        let root = dir.path().join("music");
        fs::create_dir_all(&root)?;

        {
            let db = Database::open(&db_path)?;
            for id in ["artist-01", "artist-02", "artist-03", "artist-04"] {
                let item = make_music_item(id, &root, true);
                db.upsert_catalog_item(&item).await?;
                let track = make_track_node(
                    &format!("trk-{id}"),
                    id,
                    Some("ed-1"),
                    Some(1),
                    Some(1),
                    true,
                    json!({ "edition_id": "ed-1", "recording_id": format!("rec-{id}") }),
                );
                db.upsert_catalog_node(&track).await?;
            }

            let cancel = CancellationToken::new();
            let mod1 = MusicCatalogModule::new(db.clone()).with_page_size(2);
            let p1 = mod1.scan_next_page(&cancel).await?;
            assert_eq!(p1.scanned_item_ids, vec!["artist-01", "artist-02"]);
            assert!(!p1.cycle_completed);

            // Simulate concurrent delete of upper bound (`artist-04`) and insert of new item (`artist-05`).
            db.delete_catalog_item("artist-04").await?;
            let added = make_music_item("artist-05", &root, true);
            db.upsert_catalog_item(&added).await?;
            db.upsert_catalog_node(&make_track_node(
                "trk-artist-05",
                "artist-05",
                Some("ed-1"),
                Some(1),
                Some(1),
                true,
                json!({ "edition_id": "ed-1", "recording_id": "rec-artist-05" }),
            ))
            .await?;
        }

        // Restart 1: finishes remaining in-bound item (`artist-03`) cleanly without looping or skipping.
        {
            let db = Database::open(&db_path)?;
            let cancel = CancellationToken::new();
            let mod2 = MusicCatalogModule::new(db).with_page_size(2);
            let p2 = mod2.scan_next_page(&cancel).await?;
            assert_eq!(p2.scanned_item_ids, vec!["artist-03"]);
            assert!(p2.cycle_completed);
            assert_eq!(mod2.cursor().await?, MusicScanCursor::default());
        }

        // Restart 2: new cycle picks up the newly inserted `artist-05` cleanly.
        {
            let db = Database::open(&db_path)?;
            let cancel = CancellationToken::new();
            let mod3 = MusicCatalogModule::new(db).with_page_size(2);
            let p3 = mod3.scan_next_page(&cancel).await?;
            assert_eq!(p3.scanned_item_ids, vec!["artist-01", "artist-02"]);
            assert!(!p3.cycle_completed);
            let p4 = mod3.scan_next_page(&cancel).await?;
            assert_eq!(p4.scanned_item_ids, vec!["artist-03", "artist-05"]);
            assert!(p4.cycle_completed);
        }

        Ok(())
    }

    #[test]
    fn as06_parse_cue_referenced_files_handles_multibyte_utf8_and_bom() {
        let dir = tempfile::tempdir().unwrap();
        let cue = dir.path().join("album.cue");
        std::fs::write(
            &cue,
            "\u{FEFF}日本語トラック\nREM COMMENT \"テスト\"\nFILE \"01.flac\" WAVE\n  TRACK 01 AUDIO\n",
        )
        .unwrap();
        let files = MusicCatalogModule::parse_cue_referenced_files(&cue).unwrap();
        assert_eq!(files, vec!["01.flac".to_string()]);
    }
}
