use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, CatalogNodeKind, CatalogOccurrence,
    DomainScoreResult, ExternalIdRef, MediaKind, Module, ModuleId, MonarrError, ReleaseGateStatus,
    Result, SearchQuery,
};
use monarr_db::rusqlite::params;
use monarr_db::{CatalogCoverage, Database};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::warn;

#[cfg_attr(
    not(all(feature = "media-books", feature = "media-illustrated")),
    allow(dead_code)
)]
const DEFAULT_SCAN_INTERVAL_SECS: u64 = 300;
#[cfg_attr(
    not(all(feature = "media-books", feature = "media-illustrated")),
    allow(dead_code)
)]
const DEFAULT_PAGE_SIZE: usize = 64;
#[cfg_attr(
    not(all(feature = "media-books", feature = "media-illustrated")),
    allow(dead_code)
)]
const MAX_PAGE_SIZE: usize = 500;

#[cfg_attr(
    not(all(feature = "media-books", feature = "media-illustrated")),
    allow(dead_code)
)]
const BOOKS_CURSOR_KV_KEY: &str = "media_books.shadow_scan.cursor.v1";
#[cfg_attr(
    not(all(feature = "media-books", feature = "media-illustrated")),
    allow(dead_code)
)]
const BOOKS_SUMMARY_KV_KEY: &str = "media_books.shadow_scan.summary.v1";
#[cfg_attr(
    not(all(feature = "media-books", feature = "media-illustrated")),
    allow(dead_code)
)]
const ILLUSTRATED_CURSOR_KV_KEY: &str = "media_illustrated.shadow_scan.cursor.v1";
#[cfg_attr(
    not(all(feature = "media-books", feature = "media-illustrated")),
    allow(dead_code)
)]
const ILLUSTRATED_SUMMARY_KV_KEY: &str = "media_illustrated.shadow_scan.summary.v1";

#[cfg_attr(
    not(all(feature = "media-books", feature = "media-illustrated")),
    allow(dead_code)
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadingScope {
    Books,
    Illustrated,
}

impl ReadingScope {
    const fn module_id(self) -> ModuleId {
        match self {
            Self::Books => ModuleId::MediaBooks,
            Self::Illustrated => ModuleId::MediaIllustrated,
        }
    }

    const fn display_name(self) -> &'static str {
        match self {
            Self::Books => "Books & Audiobooks Catalog",
            Self::Illustrated => "Comics & Manga Catalog",
        }
    }

    const fn description(self) -> &'static str {
        match self {
            Self::Books => {
                "Read-only book and audiobook occurrence validation and coverage inspection"
            }
            Self::Illustrated => {
                "Read-only comic and manga occurrence validation and coverage inspection"
            }
        }
    }

    const fn supports_kind(self, kind: MediaKind) -> bool {
        match self {
            Self::Books => matches!(kind, MediaKind::Book | MediaKind::Audiobook),
            Self::Illustrated => matches!(kind, MediaKind::Comic | MediaKind::Manga),
        }
    }

    const fn cursor_kv_key(self) -> &'static str {
        match self {
            Self::Books => BOOKS_CURSOR_KV_KEY,
            Self::Illustrated => ILLUSTRATED_CURSOR_KV_KEY,
        }
    }

    const fn summary_kv_key(self) -> &'static str {
        match self {
            Self::Books => BOOKS_SUMMARY_KV_KEY,
            Self::Illustrated => ILLUSTRATED_SUMMARY_KV_KEY,
        }
    }

    const fn kind_sql_filter(self) -> &'static str {
        match self {
            Self::Books => "kind IN ('book', 'audiobook')",
            Self::Illustrated => "kind IN ('comic', 'manga')",
        }
    }

    fn default_categories(kind: MediaKind) -> Vec<u32> {
        match kind {
            MediaKind::Book => vec![7020],
            MediaKind::Audiobook => vec![3030],
            MediaKind::Comic | MediaKind::Manga => vec![7030],
            _ => Vec::new(),
        }
    }

    const fn default_extension(kind: MediaKind) -> &'static str {
        match kind {
            MediaKind::Book => "epub",
            MediaKind::Audiobook => "m4b",
            MediaKind::Comic | MediaKind::Manga => "cbz",
            _ => "bin",
        }
    }
}

/// Canonical edition/format slot classification for books, audiobooks, and illustrated media.
///
/// Keeps ebook (`EPUB` / `PDF`) slots strictly separated from audiobook (`M4B` / `MP3`) slots,
/// and distinguishes single-file `M4B` from multi-file `MP3` editions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingFormatSlot {
    Epub,
    Pdf,
    M4b,
    MultipartMp3,
    Cbz,
    Cbr,
}

impl ReadingFormatSlot {
    pub fn parse_known(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "epub" => Some(Self::Epub),
            "pdf" => Some(Self::Pdf),
            "m4b" => Some(Self::M4b),
            "mp3" | "multipart_mp3" | "multi-file mp3" | "multipart-mp3" => {
                Some(Self::MultipartMp3)
            }
            "cbz" => Some(Self::Cbz),
            "cbr" => Some(Self::Cbr),
            _ => None,
        }
    }

    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        Self::parse_known(ext)
    }

    pub const fn supports_kind(self, kind: MediaKind) -> bool {
        match self {
            Self::Epub | Self::Pdf => matches!(kind, MediaKind::Book),
            Self::M4b | Self::MultipartMp3 => matches!(kind, MediaKind::Audiobook),
            Self::Cbz | Self::Cbr => matches!(kind, MediaKind::Comic | MediaKind::Manga),
        }
    }
}

/// Enforce edition/format slot separation between ebook (`EPUB`/`PDF`), audiobook
/// (`M4B`/`multipart MP3`), and illustrated (`CBZ`/`CBR`) slots.
pub fn validate_format_slot_separation(
    kind: MediaKind,
    format_meta: Option<&str>,
    source_path: Option<&Path>,
) -> Result<Option<ReadingFormatSlot>> {
    let meta_slot = format_meta.and_then(ReadingFormatSlot::parse_known);
    let path_slot = source_path.and_then(ReadingFormatSlot::from_path);

    if let Some(slot) = meta_slot {
        if !slot.supports_kind(kind) {
            return Err(MonarrError::Policy(format!(
                "edition format slot '{slot:?}' is incompatible with catalog kind '{}'",
                kind.as_str()
            )));
        }
    }
    if let Some(slot) = path_slot {
        if !slot.supports_kind(kind) {
            return Err(MonarrError::Policy(format!(
                "file format slot '{slot:?}' is incompatible with catalog kind '{}'",
                kind.as_str()
            )));
        }
    }
    if let (Some(expected), Some(actual)) = (meta_slot, path_slot) {
        if expected != actual {
            return Err(MonarrError::Policy(format!(
                "file format slot '{actual:?}' conflicts with edition format slot '{expected:?}'"
            )));
        }
    }
    Ok(meta_slot.or(path_slot))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadingDomain {
    scope: ReadingScope,
}

impl ReadingDomain {
    #[cfg(feature = "media-books")]
    pub const fn books() -> Self {
        Self {
            scope: ReadingScope::Books,
        }
    }

    #[cfg(feature = "media-illustrated")]
    pub const fn illustrated() -> Self {
        Self {
            scope: ReadingScope::Illustrated,
        }
    }

    /// Evaluate a reading release gate against an immutable [`ReadingDecisionContext`].
    pub fn release_gate_with_context(&self, ctx: &ReadingDecisionContext<'_>) -> ReleaseGateStatus {
        if !self.scope.supports_kind(ctx.item.kind) {
            return ReleaseGateStatus::Blocked {
                reason: format!(
                    "catalog item kind '{}' is incompatible with {}",
                    ctx.item.kind.as_str(),
                    self.scope.module_id()
                ),
            };
        }
        release_gate_reading_with_context(ctx)
    }

    /// Evaluate a reading candidate against an immutable [`ReadingDecisionContext`] with
    /// identical results across UI, API, and scheduler surfaces.
    pub fn evaluate_with_context(&self, ctx: &ReadingDecisionContext<'_>) -> DomainScoreResult {
        if !self.scope.supports_kind(ctx.item.kind) {
            return DomainScoreResult {
                accepted: false,
                total_score: 0,
                cutoff_met: false,
                quality_label: "unknown".to_string(),
                reasons: vec![format!(
                    "catalog item kind '{}' is incompatible with {}",
                    ctx.item.kind.as_str(),
                    self.scope.module_id()
                )],
            };
        }
        evaluate_reading_with_context(ctx)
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

    fn safe_extension(source_path: &Path, kind: MediaKind) -> String {
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            ReadingScope::default_extension(kind).to_string()
        } else {
            ext
        }
    }

    fn extract_optional_meta_str(
        node: &CatalogNode,
        key: &str,
        label: &str,
    ) -> Result<Option<String>> {
        let Some(raw) = node.domain_meta.get(key) else {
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
                MonarrError::Policy(format!("reading node '{}' has invalid {label}", node.id))
            })?;
        Ok(Some(s.to_string()))
    }

    fn extract_edition_id(
        node: &CatalogNode,
        nodes_by_id: &HashMap<&str, &CatalogNode>,
    ) -> Result<String> {
        let meta_edition_id =
            Self::extract_optional_meta_str(node, "edition_id", "domain_meta.edition_id")?;
        let meta_edition = Self::extract_optional_meta_str(node, "edition", "domain_meta.edition")?;

        if let (Some(ref a), Some(ref b)) = (&meta_edition_id, &meta_edition) {
            if a != b {
                return Err(MonarrError::Policy(format!(
                    "reading node '{}' has ambiguous edition_id ('{a}') vs edition ('{b}')",
                    node.id
                )));
            }
        }

        if let Some(editions) = node.domain_meta.get("editions").filter(|v| !v.is_null()) {
            return Err(MonarrError::Policy(format!(
                "reading node '{}' has ambiguous domain_meta.editions ({editions})",
                node.id
            )));
        }

        let parent_edition = node
            .parent_node_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|pid| {
                nodes_by_id
                    .get(pid)
                    .filter(|p| p.node_kind == CatalogNodeKind::Edition)
                    .map(|_| pid.to_string())
            });

        let resolved_meta = meta_edition_id.or(meta_edition);
        if let (Some(ref m), Some(ref p)) = (&resolved_meta, &parent_edition) {
            if m != p {
                return Err(MonarrError::Policy(format!(
                    "reading node '{}' edition_id ('{m}') conflicts with parent edition ('{p}')",
                    node.id
                )));
            }
        }

        resolved_meta.or(parent_edition).ok_or_else(|| {
            MonarrError::Policy(format!(
                "reading node '{}' missing edition identity",
                node.id
            ))
        })
    }

    fn validate_language_identity(node: &CatalogNode) -> Result<Option<String>> {
        let lang = Self::extract_optional_meta_str(node, "language", "domain_meta.language")?;
        if let Some(langs) = node.domain_meta.get("languages").filter(|v| !v.is_null()) {
            let arr = langs.as_array().ok_or_else(|| {
                MonarrError::Policy(format!(
                    "reading node '{}' has invalid domain_meta.languages",
                    node.id
                ))
            })?;
            if arr.len() > 1 {
                return Err(MonarrError::Policy(format!(
                    "reading node '{}' has ambiguous domain_meta.languages",
                    node.id
                )));
            }
            if let Some(first) = arr.first() {
                let first_str = first
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        MonarrError::Policy(format!(
                            "reading node '{}' has invalid entry in domain_meta.languages",
                            node.id
                        ))
                    })?;
                if let Some(ref expected) = lang {
                    if !expected.eq_ignore_ascii_case(first_str) {
                        return Err(MonarrError::Policy(format!(
                            "reading node '{}' language mismatch ('{expected}' vs '{first_str}')",
                            node.id
                        )));
                    }
                }
            }
        }
        Ok(lang)
    }

    fn extract_positive_index(
        value: Option<i32>,
        default_if_none: Option<u32>,
        label: &str,
        node_id: &str,
    ) -> Result<u32> {
        let Some(raw) = value else {
            return default_if_none.ok_or_else(|| {
                MonarrError::Policy(format!("reading node '{node_id}' missing {label}"))
            });
        };
        if raw <= 0 {
            return Err(MonarrError::Policy(format!(
                "reading node '{node_id}' has invalid {label} ({raw})"
            )));
        }
        u32::try_from(raw).map_err(|_| {
            MonarrError::Policy(format!(
                "reading node '{node_id}' {label} out of range ({raw})"
            ))
        })
    }
}

impl ArrCatalogDomain for ReadingDomain {
    fn meta(&self) -> ArrModuleMeta {
        let target_id = self.scope.module_id();
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == target_id)
            .expect("reading domain metadata registered")
    }

    fn build_search_queries(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        _ids: &[ExternalIdRef],
    ) -> Vec<SearchQuery> {
        if !self.scope.supports_kind(item.kind) || !item.monitored {
            return Vec::new();
        }
        let title = item.title.trim();
        if title.is_empty() {
            return Vec::new();
        }
        if let Some(n) = node {
            if n.catalog_item_id != item.id
                || !n.monitored
                || !CatalogCoverage::occurrence(item.kind, n)
            {
                return Vec::new();
            }
        }
        let text = match node.map(|n| n.title.trim()).filter(|t| !t.is_empty()) {
            Some(node_title) if !node_title.eq_ignore_ascii_case(title) => {
                format!("{title} {node_title}")
            }
            _ => title.to_string(),
        };
        vec![SearchQuery {
            text: Some(text),
            kind: Some(item.kind),
            categories: ReadingScope::default_categories(item.kind),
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
                "reading automatic acquisition is disabled; candidate held until explicit occurrence and edition proof".to_string(),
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
        let title_dir = Self::safe_segment(&item.title, "Unknown Title");
        let edition_dir = node
            .and_then(|n| {
                n.domain_meta
                    .get("edition_id")
                    .and_then(|v| v.as_str())
                    .or(n.parent_node_id.as_deref())
            })
            .map(|e| Self::safe_segment(e, "Default Edition"))
            .unwrap_or_else(|| "Default Edition".to_string());
        let volume = node
            .and_then(|n| n.secondary_index)
            .filter(|&v| v > 0)
            .unwrap_or(1);
        let position = node
            .and_then(|n| n.index_number)
            .filter(|&p| p > 0)
            .unwrap_or(1);
        let node_title = node
            .map(|n| Self::safe_segment(&n.title, "Entry"))
            .unwrap_or_else(|| "Entry".to_string());
        let safe_quality = Self::safe_segment(quality_label, "Unknown");
        let ext = Self::safe_extension(source_path, item.kind);

        item.root_path
            .join(title_dir)
            .join(edition_dir)
            .join(format!("Vol {volume:02}"))
            .join(format!(
                "{position:03} - {node_title} [{safe_quality}].{ext}"
            ))
    }

    fn release_gate(&self, _item: &CatalogItem, _node: Option<&CatalogNode>) -> ReleaseGateStatus {
        ReleaseGateStatus::Blocked {
            reason: "reading automatic acquisition is disabled; held until explicit occurrence and edition proof".to_string(),
        }
    }

    fn occurrences(
        &self,
        item: &CatalogItem,
        nodes: &[CatalogNode],
    ) -> Result<Vec<CatalogOccurrence>> {
        if !CatalogCoverage::supports(item.kind) || !self.scope.supports_kind(item.kind) {
            return Err(MonarrError::Policy(format!(
                "unexpected catalog item kind '{}' for {}",
                item.kind.as_str(),
                self.scope.module_id()
            )));
        }
        if item.id.trim().is_empty() {
            return Err(MonarrError::Policy(
                "reading catalog item id must not be empty".to_string(),
            ));
        }
        if !item.monitored {
            return Ok(Vec::new());
        }

        let mut seen_node_ids = HashSet::with_capacity(nodes.len());
        let mut nodes_by_id = HashMap::with_capacity(nodes.len());
        for node in nodes {
            if node.id.trim().is_empty() {
                return Err(MonarrError::Policy(
                    "reading catalog node id must not be empty".to_string(),
                ));
            }
            if node.catalog_item_id != item.id {
                return Err(MonarrError::Policy(format!(
                    "reading catalog node '{}' belongs to item '{}' instead of '{}'",
                    node.id, node.catalog_item_id, item.id
                )));
            }
            if !seen_node_ids.insert(node.id.as_str()) {
                return Err(MonarrError::Policy(format!(
                    "duplicate reading catalog node id '{}'",
                    node.id
                )));
            }
            nodes_by_id.insert(node.id.as_str(), node);
        }

        let mut seen_positions = HashSet::new();
        let mut out = Vec::new();

        for node in nodes {
            if !node.monitored || !CatalogCoverage::occurrence(item.kind, node) {
                continue;
            }
            CatalogCoverage::validate_targets(item, nodes, std::slice::from_ref(&node.id))?;
            let edition_id = Self::extract_edition_id(node, &nodes_by_id)?;
            let _language = Self::validate_language_identity(node)?;
            let format_meta =
                Self::extract_optional_meta_str(node, "format", "domain_meta.format")?;
            let _slot = validate_format_slot_separation(item.kind, format_meta.as_deref(), None)?;

            let default_pos = (item.kind == MediaKind::Book).then_some(1);
            let position = Self::extract_positive_index(
                node.index_number,
                default_pos,
                "index_number",
                &node.id,
            )?;
            let medium = Self::extract_positive_index(
                node.secondary_index,
                Some(1),
                "secondary_index",
                &node.id,
            )?;

            if !seen_positions.insert((edition_id.clone(), medium, position)) {
                return Err(MonarrError::Policy(format!(
                    "duplicate reading occurrence position {position} on medium {medium} in edition '{edition_id}'"
                )));
            }

            out.push(CatalogOccurrence {
                item_id: item.id.clone(),
                node_id: node.id.clone(),
                edition_id,
                medium,
                position,
                recording_id: Self::extract_optional_meta_str(
                    node,
                    "revision",
                    "domain_meta.revision",
                )?,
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
pub struct ReadingScanCursor {
    pub after_id: String,
    #[serde(default)]
    pub through_id: Option<String>,
    #[serde(default)]
    pub pages_scanned: u64,
    #[serde(default)]
    pub items_scanned: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadingKindProgress {
    pub items_scanned: u64,
    pub complete_items: u64,
    pub incomplete_items: u64,
    pub error_items: u64,
    pub covered_occurrences: u64,
    pub missing_occurrences: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadingScanSummary {
    pub last_scan_at: Option<DateTime<Utc>>,
    pub items_scanned: u64,
    pub complete_items: u64,
    pub incomplete_items: u64,
    pub error_items: u64,
    pub covered_occurrences: u64,
    pub missing_occurrences: u64,
    pub cycle_completed: bool,
    #[serde(default)]
    pub by_kind: BTreeMap<String, ReadingKindProgress>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingOccurrenceObligation {
    pub node_id: String,
    pub edition_id: String,
    pub medium: u32,
    pub position: u32,
    pub title: String,
    pub covered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingItemInspection {
    pub item_id: String,
    pub kind: MediaKind,
    pub title: String,
    pub monitored: bool,
    pub obligations: Vec<ReadingOccurrenceObligation>,
    pub covered_node_ids: BTreeSet<String>,
    pub missing_node_ids: BTreeSet<String>,
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadingScanPageOutcome {
    pub scanned_item_ids: Vec<String>,
    pub cycle_completed: bool,
    pub cancelled: bool,
}

pub struct ReadingCatalogModule {
    scope: ReadingScope,
    domain: ReadingDomain,
    db: Database,
    scan_interval: Duration,
    page_size: usize,
}

impl ReadingCatalogModule {
    #[cfg(feature = "media-books")]
    pub fn books(db: Database) -> Self {
        Self {
            scope: ReadingScope::Books,
            domain: ReadingDomain::books(),
            db,
            scan_interval: Duration::from_secs(DEFAULT_SCAN_INTERVAL_SECS),
            page_size: DEFAULT_PAGE_SIZE,
        }
    }

    #[cfg(feature = "media-illustrated")]
    pub fn illustrated(db: Database) -> Self {
        Self {
            scope: ReadingScope::Illustrated,
            domain: ReadingDomain::illustrated(),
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

    pub async fn cursor(&self) -> Result<ReadingScanCursor> {
        let Some(val) = self.db.get_kv(self.scope.cursor_kv_key()).await? else {
            return Ok(ReadingScanCursor::default());
        };
        serde_json::from_value(val).map_err(|e| MonarrError::Database(e.to_string()))
    }

    pub async fn summary(&self) -> Result<Option<ReadingScanSummary>> {
        let Some(val) = self.db.get_kv(self.scope.summary_kv_key()).await? else {
            return Ok(None);
        };
        serde_json::from_value(val)
            .map(Some)
            .map_err(|e| MonarrError::Database(e.to_string()))
    }

    async fn save_scan_state(
        &self,
        cursor: &ReadingScanCursor,
        summary: &ReadingScanSummary,
    ) -> Result<()> {
        let cursor_val = json!(cursor);
        let summary_val = json!(summary);
        self.db
            .set_kv_batch(&[
                (self.scope.cursor_kv_key(), &cursor_val),
                (self.scope.summary_kv_key(), &summary_val),
            ])
            .await
    }

    fn validated_relative_path(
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

    /// Inspect a single reading catalog item's validated occurrence obligations,
    /// root-relative local paths, and live covered/missing occurrence IDs without
    /// mutating any files, catalog rows, or flags.
    pub async fn inspect_item(&self, item_id: &str) -> Result<ReadingItemInspection> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        if !CatalogCoverage::supports(item.kind) || !self.scope.supports_kind(item.kind) {
            return Err(MonarrError::Policy(format!(
                "catalog item '{}' has kind '{}', incompatible with {}",
                item.id,
                item.kind.as_str(),
                self.scope.module_id()
            )));
        }

        let nodes = self.db.list_catalog_nodes(&item.id).await?;
        let occurrences = self.domain.occurrences(&item, &nodes)?;
        let node_by_id: HashMap<&str, &CatalogNode> =
            nodes.iter().map(|n| (n.id.as_str(), n)).collect();

        if !item.monitored {
            return Ok(ReadingItemInspection {
                item_id: item.id,
                kind: item.kind,
                title: item.title,
                monitored: false,
                obligations: Vec::new(),
                covered_node_ids: BTreeSet::new(),
                missing_node_ids: BTreeSet::new(),
                complete: false,
            });
        }

        let details = self.db.list_media_file_details_for_item(&item.id).await?;
        let file_ids: Vec<String> = details.iter().map(|d| d.media_file_id.clone()).collect();
        let verified_files = self.db.verified_media_files(&file_ids).await?;
        let coverage = CatalogCoverage::from_verified(&item, &nodes, &details, &verified_files)?;

        let canonical_root = (!item
            .root_path
            .components()
            .any(|c| c == Component::ParentDir))
        .then(|| std::fs::canonicalize(&item.root_path).ok())
        .flatten();

        let mut path_by_node_id: HashMap<String, String> = HashMap::new();
        if let Some(ref root_canon) = canonical_root {
            for detail in &details {
                let Some(file) = verified_files.get(&detail.media_file_id) else {
                    continue;
                };
                if file.catalog_item_id != item.id
                    || !CatalogCoverage::accepts(item.kind, &file.path)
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
            obligations.push(ReadingOccurrenceObligation {
                title: node_by_id
                    .get(occ.node_id.as_str())
                    .map(|n| n.title.as_str())
                    .unwrap_or_default()
                    .to_string(),
                node_id: occ.node_id,
                edition_id: occ.edition_id,
                medium: occ.medium,
                position: occ.position,
                covered,
                relative_path,
            });
        }

        let complete = missing_node_ids.is_empty() && !covered_node_ids.is_empty();
        Ok(ReadingItemInspection {
            item_id: item.id,
            kind: item.kind,
            title: item.title,
            monitored: item.monitored,
            obligations,
            covered_node_ids,
            missing_node_ids,
            complete,
        })
    }

    async fn fetch_item_page(
        &self,
        after_id: &str,
        through_id: Option<&str>,
    ) -> Result<(Option<String>, Vec<(String, MediaKind)>)> {
        let after = after_id.to_string();
        let through = through_id.map(ToOwned::to_owned);
        let limit = i64::try_from(self.page_size.max(1)).unwrap_or(DEFAULT_PAGE_SIZE as i64);
        let filter = self.scope.kind_sql_filter();

        self.db
            .with_conn(move |conn| {
                let bound = match through {
                    Some(b) => Some(b),
                    None => conn
                        .query_row(
                            &format!("SELECT MAX(id) FROM catalog_items WHERE {filter}"),
                            [],
                            |r| r.get::<_, Option<String>>(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?,
                };
                let Some(ref upper) = bound else {
                    return Ok((None, Vec::new()));
                };

                let mut stmt = conn
                    .prepare_cached(&format!(
                        "SELECT id, kind FROM catalog_items
                         WHERE {filter} AND id > ?1 AND id <= ?2
                         ORDER BY id ASC
                         LIMIT ?3"
                    ))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![after, upper, limit], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut items = Vec::new();
                for r in rows {
                    let (id, kind_raw) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                    let kind = MediaKind::parse(&kind_raw).ok_or_else(|| {
                        MonarrError::Database(format!("invalid catalog_items kind '{kind_raw}'"))
                    })?;
                    items.push((id, kind));
                }
                Ok((bound, items))
            })
            .await
    }

    /// Execute one bounded keyset page of the read-only shadow coverage scan,
    /// persisting only the domain-scoped cursor and summary in `kv_settings`.
    pub async fn scan_next_page(
        &self,
        cancel: &CancellationToken,
    ) -> Result<ReadingScanPageOutcome> {
        if cancel.is_cancelled() {
            return Ok(ReadingScanPageOutcome {
                scanned_item_ids: Vec::new(),
                cycle_completed: false,
                cancelled: true,
            });
        }

        let mut cursor = self.cursor().await?;
        let mut summary = if cursor.through_id.is_none() {
            ReadingScanSummary::default()
        } else {
            self.summary().await?.unwrap_or_default()
        };

        let (bound, items) = self
            .fetch_item_page(&cursor.after_id, cursor.through_id.as_deref())
            .await?;

        let Some(bound) = bound else {
            let empty_cursor = ReadingScanCursor::default();
            summary.last_scan_at = Some(Utc::now());
            summary.cycle_completed = true;
            self.save_scan_state(&empty_cursor, &summary).await?;
            return Ok(ReadingScanPageOutcome {
                scanned_item_ids: Vec::new(),
                cycle_completed: true,
                cancelled: false,
            });
        };

        if cursor.through_id.is_none() {
            cursor.through_id = Some(bound.clone());
        }

        let mut scanned_item_ids = Vec::with_capacity(items.len());
        for (id, kind) in &items {
            if cancel.is_cancelled() {
                summary.last_scan_at = Some(Utc::now());
                summary.cycle_completed = false;
                self.save_scan_state(&cursor, &summary).await?;
                return Ok(ReadingScanPageOutcome {
                    scanned_item_ids,
                    cycle_completed: false,
                    cancelled: true,
                });
            }

            let kind_entry = summary
                .by_kind
                .entry(kind.as_str().to_string())
                .or_default();

            match self.inspect_item(id).await {
                Ok(report) => {
                    summary.items_scanned += 1;
                    kind_entry.items_scanned += 1;
                    if report.complete {
                        summary.complete_items += 1;
                        kind_entry.complete_items += 1;
                    } else if report.monitored && !report.obligations.is_empty() {
                        summary.incomplete_items += 1;
                        kind_entry.incomplete_items += 1;
                    }
                    let covered = report.covered_node_ids.len() as u64;
                    let missing = report.missing_node_ids.len() as u64;
                    summary.covered_occurrences += covered;
                    summary.missing_occurrences += missing;
                    kind_entry.covered_occurrences += covered;
                    kind_entry.missing_occurrences += missing;
                }
                Err(err) => {
                    summary.items_scanned += 1;
                    summary.error_items += 1;
                    kind_entry.items_scanned += 1;
                    kind_entry.error_items += 1;
                    warn!(
                        module = %self.scope.module_id(),
                        item_id = %id,
                        error = %err,
                        "reading shadow inspection failed"
                    );
                }
            }

            cursor.after_id = id.clone();
            cursor.items_scanned += 1;
            scanned_item_ids.push(id.clone());
        }

        cursor.pages_scanned += 1;
        let cycle_completed =
            items.len() < self.page_size || items.last().map(|(id, _)| id) == Some(&bound);
        summary.last_scan_at = Some(Utc::now());
        summary.cycle_completed = cycle_completed;

        let next_cursor = if cycle_completed {
            ReadingScanCursor::default()
        } else {
            cursor
        };
        self.save_scan_state(&next_cursor, &summary).await?;

        Ok(ReadingScanPageOutcome {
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
impl Module for ReadingCatalogModule {
    fn id(&self) -> ModuleId {
        self.scope.module_id()
    }

    fn display_name(&self) -> &'static str {
        self.scope.display_name()
    }

    fn description(&self) -> &'static str {
        self.scope.description()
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
                warn!(
                    module = %self.scope.module_id(),
                    error = %err,
                    "reading shadow coverage scan pass failed"
                );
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

pub mod variants;
pub use variants::{
    apply_metadata_refresh_to_node_meta, evaluate_reading_with_context, evaluate_variant_match,
    filter_author_follow_releases, merge_metadata_refresh_preserving_overrides,
    normalize_language_code, normalize_narrator_name, reconcile_detached_reading_import,
    release_gate_reading_with_context, request_is_satisfied_by_available,
    variant_target_from_catalog_node, AbridgementKind, AuthorFollowFilterDecision,
    AuthorFollowPolicy, AuthorWorkRelease, DetachedReadingImportSummary,
    DetachedReadingSourceRecord, MergedEditionMetadata, MetadataOverrideConflict,
    ReadingDecisionContext, ReadingDecisionSurface, ReadingMedium, ReadingUserOverrides,
    ReadingVariantCandidate, ReadingVariantMatchResult, ReadingVariantTarget,
    RefreshedEditionMetadata, VariantMismatchReason,
};

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "media-books", unix))]
mod regression_tests {
    use super::*;
    use monarr_core::NodeStatus;
    use monarr_db::{MediaFileDetailsRow, MediaFileEntry};
    use std::fs;

    #[tokio::test]
    async fn inspect_item_uses_shared_verified_coverage_and_detail_matching() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("reading-inspect.sqlite"))?;
        let root = dir.path().join("books");
        fs::create_dir_all(&root)?;

        let now = Utc::now();
        let item = CatalogItem {
            id: "book-shared-1".to_string(),
            kind: MediaKind::Book,
            title: "Shared Coverage Book".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: root.clone(),
            status: "wanted".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await?;

        let matching_node = CatalogNode {
            id: "ed-en".to_string(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "English Edition".to_string(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({ "edition_id": "ed-en", "language": "en" }),
            created_at: now,
            updated_at: now,
        };
        let mismatched_node = CatalogNode {
            id: "ed-fr".to_string(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(2),
            secondary_index: None,
            title: "French Edition".to_string(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({ "edition_id": "ed-fr", "language": "fr" }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(&[matching_node.clone(), mismatched_node.clone()])
            .await?;

        let en_path = root.join("book-en.epub");
        let fr_wrong_path = root.join("book-fr-wrong.epub");
        fs::write(&en_path, b"epub-en")?;
        fs::write(&fr_wrong_path, b"epub-fr-wrong")?;

        let en_file =
            MediaFileEntry::discovered(&item.id, en_path.clone(), &fs::metadata(&en_path)?);
        let fr_wrong_file = MediaFileEntry::discovered(
            &item.id,
            fr_wrong_path.clone(),
            &fs::metadata(&fr_wrong_path)?,
        );
        db.register_verified_media(
            std::slice::from_ref(&item),
            vec![en_file.clone(), fr_wrong_file.clone()],
        )
        .await?;

        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: en_file.id,
            node_ids: vec![matching_node.id.clone()],
            quality_json: json!({ "quality": "epub" }),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-en".to_string()),
            languages_json: json!(["en"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: fr_wrong_file.id,
            node_ids: vec![mismatched_node.id.clone()],
            quality_json: json!({ "quality": "epub" }),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: Some("ed-en".to_string()),
            languages_json: json!(["en"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        let inspection = ReadingCatalogModule::books(db)
            .inspect_item(&item.id)
            .await?;
        assert!(!inspection.complete);
        assert_eq!(
            inspection.covered_node_ids,
            BTreeSet::from(["ed-en".to_string()])
        );
        assert_eq!(
            inspection.missing_node_ids,
            BTreeSet::from(["ed-fr".to_string()])
        );

        let en_occ = inspection
            .obligations
            .iter()
            .find(|o| o.node_id == "ed-en")
            .unwrap();
        assert!(en_occ.covered);
        assert_eq!(en_occ.relative_path.as_deref(), Some("book-en.epub"));

        let fr_occ = inspection
            .obligations
            .iter()
            .find(|o| o.node_id == "ed-fr")
            .unwrap();
        assert!(!fr_occ.covered);
        assert_eq!(fr_occ.relative_path, None);
        Ok(())
    }
}
