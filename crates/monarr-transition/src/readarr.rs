//! Read-only Readarr native catalog projection for P11.
//!
//! Canonicalizes a validated `monarr.readarr.edition-preview.v1` payload via
//! `stage_edition_preview_to_shadow_catalog` on a fresh in-memory SQLite connection,
//! then projects unmonitored `CatalogItem` (per `(source_instance, source_work_id, medium)`)
//! and `CatalogNode` (per explicit edition) records with zero filesystem writes,
//! zero download grants, and explicit static holds for unresolved, ambiguous,
//! conflicting, or unsafe metadata.

use crate::harvesters::stage_edition_preview_to_shadow_catalog;
use chrono::{DateTime, Utc};
use monarr_core::{
    is_restricted_catalog_component, is_restricted_catalog_path, CatalogItem, CatalogNode,
    CatalogNodeKind, MediaKind, MonarrError, NodeStatus, Result,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const HOLD_MISSING_LANGUAGE: &str = "missing_language";
const HOLD_MISSING_WORK: &str = "missing_work";
const HOLD_MISSING_WORK_TITLE: &str = "missing_work_title";
const HOLD_MISSING_OR_AMBIGUOUS_MEDIUM: &str = "missing_or_ambiguous_medium";
const HOLD_MISSING_OR_AMBIGUOUS_NARRATOR: &str = "missing_or_ambiguous_narrator";
const HOLD_CONFLICTING_EDITION_PAYLOAD: &str = "conflicting_edition_payload";
const HOLD_CONFLICTING_WORK_METADATA: &str = "conflicting_work_metadata";
const HOLD_UNSAFE_METADATA: &str = "unsafe_metadata";
const HOLD_HELD_UNASSIGNED_ROOT: &str = "held_unassigned_root";

const UNKNOWN: &str = "unknown";
const NOT_APPLICABLE: &str = "not_applicable";
const MAX_LANGUAGE_CHARS: usize = 32;

/// Deterministic, unmonitored native catalog projection from a validated Readarr edition preview.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadarrProjection {
    pub items: Vec<CatalogItem>,
    pub nodes: Vec<CatalogNode>,
    pub holds: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ReadarrMedium {
    Ebook,
    Audiobook,
}

impl ReadarrMedium {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ebook => "ebook",
            Self::Audiobook => "audiobook",
        }
    }

    fn media_kind(self) -> MediaKind {
        match self {
            Self::Ebook => MediaKind::Book,
            Self::Audiobook => MediaKind::Audiobook,
        }
    }
}

struct ShadowEditionRow {
    entry_key: String,
    source_instance: String,
    source_work_id: i64,
    source_edition_id: i64,
    language_key: String,
    language: Option<String>,
    narration: String,
    work_present: bool,
    foreign_work_id: Option<String>,
    work_title: Option<String>,
    foreign_edition_id: Option<String>,
    edition_title: Option<String>,
    format: Option<String>,
    is_ebook: Option<bool>,
    monitored: Option<bool>,
    isbn13: Option<String>,
    asin: Option<String>,
    entry_json: String,
}

struct AcceptedEdition {
    work_id: i64,
    edition_id: i64,
    language_key: String,
    language: String,
    medium: ReadarrMedium,
    narrator: Option<String>,
    work_title: String,
    foreign_work_id: Option<String>,
    foreign_edition_id: Option<String>,
    edition_title: String,
    format: Option<String>,
    isbn13: Option<String>,
    asin: Option<String>,
    source_monitored: Option<bool>,
    file_evidence: String,
}

/// Project a validated `monarr.readarr.edition-preview.v1` JSON payload into unmonitored
/// native `CatalogItem` and `CatalogNode` records without touching disk or issuing grants.
pub fn project_readarr_preview(
    preview: &Value,
    root: &Path,
    projected_at: DateTime<Utc>,
) -> Result<ReadarrProjection> {
    validate_proposed_root(root)?;
    if preview.get("read_only").and_then(Value::as_bool) != Some(true) {
        return Err(MonarrError::Policy(
            "refusing to project non-read-only Readarr edition preview".into(),
        ));
    }
    if preview.get("truncated").and_then(Value::as_bool) == Some(true) {
        return Err(MonarrError::Policy(
            "refusing to project truncated Readarr edition preview".into(),
        ));
    }
    if preview
        .pointer("/file_evidence/truncated")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Err(MonarrError::Policy(
            "refusing to project Readarr edition preview with truncated file evidence".into(),
        ));
    }

    let mut shadow_conn = Connection::open_in_memory().map_err(|e| {
        MonarrError::Database(format!("open in-memory Readarr shadow catalog: {e}"))
    })?;
    let stage_outcome = stage_edition_preview_to_shadow_catalog(&mut shadow_conn, preview)?;
    validate_source_instance(&stage_outcome.source_instance)?;

    let mut holds: BTreeMap<String, usize> = BTreeMap::new();
    if stage_outcome.conflicts_held > 0 {
        record_hold(
            &mut holds,
            HOLD_CONFLICTING_EDITION_PAYLOAD,
            stage_outcome.conflicts_held,
        );
    }

    let conflicting_keys = load_conflicting_keys(&shadow_conn)?;
    let shadow_rows = load_shadow_editions(&shadow_conn)?;

    let mut accepted_by_item: BTreeMap<(String, i64, ReadarrMedium), Vec<AcceptedEdition>> =
        BTreeMap::new();

    for row in shadow_rows {
        if conflicting_keys.contains(&row.entry_key) {
            continue;
        }
        match validate_shadow_row(row) {
            Ok(accepted) => {
                accepted_by_item
                    .entry((
                        stage_outcome.source_instance.clone(),
                        accepted.work_id,
                        accepted.medium,
                    ))
                    .or_default()
                    .push(accepted);
            }
            Err(reason) => record_hold(&mut holds, reason, 1),
        }
    }

    let mut items = Vec::new();
    let mut nodes = Vec::new();

    for ((source_instance, work_id, medium), editions) in accepted_by_item {
        let Some(first) = editions.first() else {
            continue;
        };
        let work_title = &first.work_title;
        let foreign_work_id = &first.foreign_work_id;
        let work_conflict = editions
            .iter()
            .any(|e| &e.work_title != work_title || &e.foreign_work_id != foreign_work_id);
        if work_conflict {
            record_hold(&mut holds, HOLD_CONFLICTING_WORK_METADATA, editions.len());
            continue;
        }

        let work_id_str = work_id.to_string();
        let item_id = stable_id(
            "readarr-work",
            &[&source_instance, &work_id_str, medium.as_str()],
        );
        let source_monitored = aggregate_source_monitored(&editions);
        let source_status = source_status_label(source_monitored);

        items.push(CatalogItem {
            id: item_id.clone(),
            kind: medium.media_kind(),
            title: work_title.clone(),
            year: None,
            external_id: foreign_work_id
                .as_ref()
                .map(|fid| format!("readarr_work:{fid}")),
            monitored: false,
            quality_profile: String::new(),
            root_path: root.to_path_buf(),
            status: "unmonitored".to_string(),
            metadata_json: json!({
                "provider": "readarr",
                "source_instance": source_instance,
                "source_work_id": work_id,
                "foreign_work_id": foreign_work_id,
                "medium": medium.as_str(),
                "read_only": true,
                "retired_source": true,
                "zero_traffic_boundary": true,
                "source_monitored": source_monitored,
                "source_status": source_status,
            }),
            created_at: projected_at,
            updated_at: projected_at,
        });

        for edition in editions {
            let edition_id_str = edition.edition_id.to_string();
            let node_id = stable_id(
                "readarr-edition",
                &[
                    &source_instance,
                    &work_id_str,
                    medium.as_str(),
                    &edition_id_str,
                    &edition.language_key,
                ],
            );
            let edition_source_status = source_status_label(edition.source_monitored);
            nodes.push(CatalogNode {
                id: node_id,
                catalog_item_id: item_id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Edition,
                index_number: None,
                secondary_index: None,
                title: edition.edition_title,
                monitored: false,
                air_or_release_at: None,
                status: NodeStatus::Unmonitored,
                cutoff_met: false,
                domain_meta: json!({
                    "provider": "readarr",
                    "source_instance": source_instance,
                    "source_work_id": edition.work_id,
                    "source_edition_id": edition.edition_id,
                    "edition_id": edition.edition_id,
                    "foreign_edition_id": edition.foreign_edition_id,
                    "medium": medium.as_str(),
                    "language": edition.language,
                    "narrator": edition.narrator,
                    "format": edition.format,
                    "isbn13": edition.isbn13,
                    "asin": edition.asin,
                    "source_monitored": edition.source_monitored,
                    "source_status": edition_source_status,
                    "file_evidence": edition.file_evidence,
                    "read_only": true,
                }),
                created_at: projected_at,
                updated_at: projected_at,
            });
        }
    }

    Ok(ReadarrProjection {
        items,
        nodes,
        holds,
    })
}

fn validate_proposed_root(root: &Path) -> Result<()> {
    if root.as_os_str().is_empty() || root.to_string_lossy().contains('\0') {
        return Err(MonarrError::Policy(
            "proposed Readarr catalog root path is invalid".into(),
        ));
    }
    if is_restricted_catalog_path(root) {
        return Err(MonarrError::Policy("catalog scope unavailable".into()));
    }
    Ok(())
}

fn validate_source_instance(source_instance: &str) -> Result<()> {
    if source_instance.is_empty()
        || !source_instance.is_ascii()
        || source_instance.chars().any(char::is_control)
        || source_instance.contains("://")
        || source_instance.contains(['/', '\\', '@', '?', '#'])
        || source_instance.contains("..")
        || is_restricted_catalog_component(source_instance)
    {
        return Err(MonarrError::Policy(
            "invalid Readarr source_instance identifier".into(),
        ));
    }
    Ok(())
}

fn load_conflicting_keys(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut stmt = conn
        .prepare("SELECT DISTINCT entry_key FROM shadow_readarr_conflicts")
        .map_err(|e| MonarrError::Database(format!("query Readarr shadow conflicts: {e}")))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| MonarrError::Database(format!("iterate Readarr shadow conflicts: {e}")))?;
    let mut keys = BTreeSet::new();
    for key in rows {
        keys.insert(
            key.map_err(|e| MonarrError::Database(format!("read Readarr conflict key: {e}")))?,
        );
    }
    Ok(keys)
}

fn load_shadow_editions(conn: &Connection) -> Result<Vec<ShadowEditionRow>> {
    let mut stmt = conn
        .prepare(
            "SELECT entry_key, source_instance, source_work_id, source_edition_id,
                    language_key, language, narration, work_present,
                    foreign_work_id, work_title, foreign_edition_id, edition_title,
                    format, is_ebook, monitored, isbn13, asin, entry_json
             FROM shadow_readarr_editions
             ORDER BY source_instance, source_work_id, source_edition_id, language_key, entry_key",
        )
        .map_err(|e| MonarrError::Database(format!("query Readarr shadow editions: {e}")))?;

    let rows = stmt
        .query_map([], |r| {
            Ok(ShadowEditionRow {
                entry_key: r.get(0)?,
                source_instance: r.get(1)?,
                source_work_id: r.get(2)?,
                source_edition_id: r.get(3)?,
                language_key: r.get(4)?,
                language: r.get(5)?,
                narration: r.get(6)?,
                work_present: r.get::<_, i64>(7)? != 0,
                foreign_work_id: r.get(8)?,
                work_title: r.get(9)?,
                foreign_edition_id: r.get(10)?,
                edition_title: r.get(11)?,
                format: r.get(12)?,
                is_ebook: r.get::<_, Option<i64>>(13)?.map(|v| v != 0),
                monitored: r.get::<_, Option<i64>>(14)?.map(|v| v != 0),
                isbn13: r.get(15)?,
                asin: r.get(16)?,
                entry_json: r.get(17)?,
            })
        })
        .map_err(|e| MonarrError::Database(format!("iterate Readarr shadow editions: {e}")))?;

    let mut out = Vec::new();
    for row in rows {
        out.push(
            row.map_err(|e| MonarrError::Database(format!("read Readarr shadow edition: {e}")))?,
        );
    }
    Ok(out)
}

fn validate_shadow_row(
    row: ShadowEditionRow,
) -> std::result::Result<AcceptedEdition, &'static str> {
    if row.source_work_id <= 0 || row.source_edition_id <= 0 {
        return Err(HOLD_UNSAFE_METADATA);
    }
    validate_source_instance(&row.source_instance).map_err(|_| HOLD_UNSAFE_METADATA)?;

    if !row.work_present {
        return Err(HOLD_MISSING_WORK);
    }

    let raw_entry: Value =
        serde_json::from_str(&row.entry_json).map_err(|_| HOLD_UNSAFE_METADATA)?;
    if raw_entry.get("root_assignment").and_then(Value::as_str) == Some("held_unassigned") {
        return Err(HOLD_HELD_UNASSIGNED_ROOT);
    }
    let file_evidence = raw_entry
        .get("file_evidence")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .to_string();

    if has_unsafe_text(Some(&row.narration))
        || has_unsafe_text(row.work_title.as_deref())
        || has_unsafe_text(row.edition_title.as_deref())
        || has_unsafe_text(row.format.as_deref())
        || has_unsafe_text(row.foreign_work_id.as_deref())
        || has_unsafe_text(row.foreign_edition_id.as_deref())
        || has_unsafe_text(Some(&file_evidence))
    {
        return Err(HOLD_UNSAFE_METADATA);
    }

    let Some(language) = row
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(HOLD_MISSING_LANGUAGE);
    };
    if !is_safe_language_tag(language) {
        return Err(HOLD_UNSAFE_METADATA);
    }

    let Some(work_title) = row
        .work_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Err(HOLD_MISSING_WORK_TITLE);
    };

    let isbn13 = match row.isbn13.as_deref() {
        Some(raw) => Some(validate_isbn13(raw).ok_or(HOLD_UNSAFE_METADATA)?),
        None => None,
    };
    let asin = match row.asin.as_deref() {
        Some(raw) => Some(validate_asin(raw).ok_or(HOLD_UNSAFE_METADATA)?),
        None => None,
    };

    let (medium, narrator) =
        resolve_medium_and_narrator(row.is_ebook, row.narration.trim(), file_evidence.as_str())?;

    let edition_title = row
        .edition_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| work_title.clone(), str::to_string);

    Ok(AcceptedEdition {
        work_id: row.source_work_id,
        edition_id: row.source_edition_id,
        language_key: row.language_key,
        language: language.to_string(),
        medium,
        narrator,
        work_title,
        foreign_work_id: row.foreign_work_id,
        foreign_edition_id: row.foreign_edition_id,
        edition_title,
        format: row.format,
        isbn13,
        asin,
        source_monitored: row.monitored,
        file_evidence,
    })
}

fn resolve_medium_and_narrator(
    is_ebook: Option<bool>,
    narration: &str,
    file_evidence: &str,
) -> std::result::Result<(ReadarrMedium, Option<String>), &'static str> {
    if file_evidence == "mixed_conflicting" {
        return Err(HOLD_MISSING_OR_AMBIGUOUS_MEDIUM);
    }

    match is_ebook {
        Some(true) => {
            if file_evidence == "audiobook" || narration != NOT_APPLICABLE {
                return Err(HOLD_MISSING_OR_AMBIGUOUS_MEDIUM);
            }
            Ok((ReadarrMedium::Ebook, None))
        }
        Some(false) => {
            if file_evidence == "ebook" {
                return Err(HOLD_MISSING_OR_AMBIGUOUS_MEDIUM);
            }
            if narration.is_empty() || narration == UNKNOWN || narration == NOT_APPLICABLE {
                return Err(HOLD_MISSING_OR_AMBIGUOUS_NARRATOR);
            }
            Ok((ReadarrMedium::Audiobook, Some(narration.to_string())))
        }
        None => Err(HOLD_MISSING_OR_AMBIGUOUS_MEDIUM),
    }
}

fn has_unsafe_text(value: Option<&str>) -> bool {
    let Some(s) = value else {
        return false;
    };
    s.chars().any(|c| c.is_control() || c == '\0')
}

fn is_safe_language_tag(lang: &str) -> bool {
    !lang.is_empty()
        && lang.len() <= MAX_LANGUAGE_CHARS
        && lang
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn validate_isbn13(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|&c| c != '-' && c != ' ')
        .collect();
    if cleaned.len() != 13
        || !cleaned.bytes().all(|b| b.is_ascii_digit())
        || !(cleaned.starts_with("978") || cleaned.starts_with("979"))
    {
        return None;
    }
    let checksum: u32 = cleaned
        .bytes()
        .enumerate()
        .map(|(idx, b)| {
            let digit = u32::from(b - b'0');
            if idx % 2 == 0 {
                digit
            } else {
                digit * 3
            }
        })
        .sum();
    if checksum.is_multiple_of(10) {
        Some(cleaned)
    } else {
        None
    }
}

fn validate_asin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 10 && trimmed.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(trimmed.to_ascii_uppercase())
    } else {
        None
    }
}

fn aggregate_source_monitored(editions: &[AcceptedEdition]) -> Option<bool> {
    if editions.iter().any(|e| e.source_monitored == Some(true)) {
        Some(true)
    } else if editions.iter().any(|e| e.source_monitored == Some(false)) {
        Some(false)
    } else {
        None
    }
}

fn source_status_label(monitored: Option<bool>) -> &'static str {
    match monitored {
        Some(true) => "wanted",
        Some(false) => "unmonitored",
        None => UNKNOWN,
    }
}

fn record_hold(holds: &mut BTreeMap<String, usize>, reason: &'static str, count: usize) {
    if count > 0 {
        *holds.entry(reason.to_string()).or_default() += count;
    }
}

/// Deterministic 128-bit domain-separated FNV-1a identifier.
fn stable_id(prefix: &str, parts: &[&str]) -> String {
    let h1 = fnv1a64_parts(0xcbf2_9ce4_8422_2325, prefix, parts);
    let h2 = fnv1a64_parts(0x9e37_79b9_7f4a_7c15, prefix, parts);
    format!("{prefix}-{h1:016x}{h2:016x}")
}

fn fnv1a64_parts(seed: u64, prefix: &str, parts: &[&str]) -> u64 {
    let mut hash = seed;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    };
    feed(prefix.as_bytes());
    for part in parts {
        feed(&(part.len() as u64).to_le_bytes());
        feed(part.as_bytes());
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use tempfile::tempdir;

    fn fixed_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 13, 12, 0, 0).unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn preview_entry(
        source_instance: &str,
        work_id: i64,
        edition_id: i64,
        language: Option<&str>,
        narration: &str,
        work_present: bool,
        work_title: Option<&str>,
        edition_title: Option<&str>,
        is_ebook: Option<bool>,
        monitored: Option<bool>,
        isbn13: Option<&str>,
        asin: Option<&str>,
        file_evidence: &str,
    ) -> Value {
        let lang_key = language.unwrap_or("unknown");
        json!({
            "key": format!("{source_instance}/work/{work_id}/edition/{edition_id}/lang/{lang_key}"),
            "source_work_id": work_id,
            "source_edition_id": edition_id,
            "work_present": work_present,
            "foreign_work_id": format!("gr-{work_id}"),
            "work_title": work_title,
            "foreign_edition_id": format!("ed-{edition_id}"),
            "edition_title": edition_title,
            "language": language,
            "format": if is_ebook == Some(true) { Some("Kindle Edition") } else { Some("Audible Audio") },
            "is_ebook": is_ebook,
            "monitored": monitored,
            "isbn13": isbn13,
            "asin": asin,
            "narration": narration,
            "file_evidence": file_evidence,
        })
    }

    fn preview_envelope(source_instance: &str, entries: Vec<Value>) -> Value {
        json!({
            "schema": "monarr.readarr.edition-preview.v1",
            "status": "ok",
            "reason": null,
            "source_instance": source_instance,
            "read_only": true,
            "truncated": false,
            "entries": entries,
        })
    }

    #[test]
    fn repeated_projection_is_deterministic_and_unmonitored() {
        let dir = tempdir().unwrap();
        let proposed_root = dir.path().join("library");
        let preview = preview_envelope(
            "readarr-main",
            vec![
                preview_entry(
                    "readarr-main",
                    10,
                    100,
                    Some("eng"),
                    "not_applicable",
                    true,
                    Some("Hyperion"),
                    Some("Hyperion (Kindle)"),
                    Some(true),
                    Some(true),
                    Some("978-0553283686"),
                    None,
                    "ebook",
                ),
                preview_entry(
                    "readarr-main",
                    20,
                    200,
                    Some("eng"),
                    "Victor Bevine",
                    true,
                    Some("The Fall of Hyperion"),
                    Some("The Fall of Hyperion (Audio)"),
                    Some(false),
                    Some(true),
                    None,
                    Some("b002v5d7s2"),
                    "audiobook",
                ),
            ],
        );

        let first = project_readarr_preview(&preview, &proposed_root, fixed_time()).unwrap();
        let second = project_readarr_preview(&preview, &proposed_root, fixed_time()).unwrap();

        assert!(
            !proposed_root.exists(),
            "projector must not touch filesystem"
        );
        assert!(first.holds.is_empty());
        assert_eq!(first.items.len(), 2);
        assert_eq!(first.nodes.len(), 2);
        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(&second).unwrap()
        );

        for item in &first.items {
            assert!(!item.monitored);
            assert_eq!(item.status, "unmonitored");
            assert_eq!(item.root_path, proposed_root);
            assert_eq!(item.metadata_json["source_monitored"], true);
            assert_eq!(item.metadata_json["source_status"], "wanted");
        }
        for node in &first.nodes {
            assert!(!node.monitored);
            assert_eq!(node.status, NodeStatus::Unmonitored);
            assert_eq!(node.node_kind, CatalogNodeKind::Edition);
            assert_eq!(node.domain_meta["source_monitored"], true);
            assert_eq!(node.domain_meta["source_status"], "wanted");
        }
    }

    #[test]
    fn projects_two_editions_same_work_separates_media_and_preserves_audiobook_narrations() {
        let root = Path::new("/proposed/library");
        let preview = preview_envelope(
            "readarr-main",
            vec![
                preview_entry(
                    "readarr-main",
                    1,
                    10,
                    Some("eng"),
                    "not_applicable",
                    true,
                    Some("Dune"),
                    Some("Dune (English)"),
                    Some(true),
                    Some(false),
                    Some("978-0441172719"),
                    None,
                    "ebook",
                ),
                preview_entry(
                    "readarr-main",
                    1,
                    11,
                    Some("ger"),
                    "not_applicable",
                    true,
                    Some("Dune"),
                    Some("Der Wuestenplanet"),
                    Some(true),
                    Some(true),
                    Some("9783453186835"),
                    None,
                    "none",
                ),
                preview_entry(
                    "readarr-main",
                    1,
                    12,
                    Some("eng"),
                    "Scott Brick",
                    true,
                    Some("Dune"),
                    Some("Dune (Unabridged)"),
                    Some(false),
                    Some(true),
                    None,
                    Some("B000R34YKC"),
                    "audiobook",
                ),
                // Distinct work with identical title must never be merged by title.
                preview_entry(
                    "readarr-main",
                    2,
                    20,
                    Some("eng"),
                    "not_applicable",
                    true,
                    Some("Dune"),
                    Some("Dune (Other Work)"),
                    Some(true),
                    Some(false),
                    None,
                    None,
                    "none",
                ),
            ],
        );

        let proj = project_readarr_preview(&preview, root, fixed_time()).unwrap();
        assert!(proj.holds.is_empty(), "{:?}", proj.holds);
        assert_eq!(proj.items.len(), 3);
        assert_eq!(proj.nodes.len(), 4);

        let item_ids: BTreeSet<&str> = proj.items.iter().map(|i| i.id.as_str()).collect();
        let node_ids: BTreeSet<&str> = proj.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(item_ids.len(), 3);
        assert_eq!(node_ids.len(), 4);

        let ebook_w1 = proj
            .items
            .iter()
            .find(|i| i.kind == MediaKind::Book && i.metadata_json["source_work_id"] == 1)
            .unwrap();
        let audio_w1 = proj
            .items
            .iter()
            .find(|i| i.kind == MediaKind::Audiobook && i.metadata_json["source_work_id"] == 1)
            .unwrap();
        assert_ne!(ebook_w1.id, audio_w1.id);

        let w1_ebook_nodes: Vec<&CatalogNode> = proj
            .nodes
            .iter()
            .filter(|n| n.catalog_item_id == ebook_w1.id)
            .collect();
        assert_eq!(w1_ebook_nodes.len(), 2);
        assert_eq!(w1_ebook_nodes[0].domain_meta["language"], "eng");
        assert_eq!(w1_ebook_nodes[0].domain_meta["edition_id"], 10);
        assert_eq!(w1_ebook_nodes[0].domain_meta["isbn13"], "9780441172719");
        assert!(w1_ebook_nodes[0].domain_meta["narrator"].is_null());
        assert_eq!(w1_ebook_nodes[1].domain_meta["language"], "ger");
        assert_eq!(w1_ebook_nodes[1].domain_meta["edition_id"], 11);

        let audio_node = proj
            .nodes
            .iter()
            .find(|n| n.catalog_item_id == audio_w1.id)
            .unwrap();
        assert_eq!(audio_node.domain_meta["narrator"], "Scott Brick");
        assert_eq!(audio_node.domain_meta["asin"], "B000R34YKC");
        assert_eq!(audio_node.domain_meta["language"], "eng");
    }

    #[test]
    fn holds_unresolved_missing_medium_narrator_and_unsafe_metadata() {
        let root = Path::new("/proposed/library");
        let preview = preview_envelope(
            "readarr-main",
            vec![
                // Missing language
                preview_entry(
                    "readarr-main",
                    1,
                    1,
                    None,
                    "not_applicable",
                    true,
                    Some("Work 1"),
                    Some("Ed 1"),
                    Some(true),
                    Some(false),
                    None,
                    None,
                    "none",
                ),
                // Missing work
                preview_entry(
                    "readarr-main",
                    2,
                    2,
                    Some("eng"),
                    "not_applicable",
                    false,
                    Some("Work 2"),
                    Some("Ed 2"),
                    Some(true),
                    Some(false),
                    None,
                    None,
                    "none",
                ),
                // Missing medium
                preview_entry(
                    "readarr-main",
                    3,
                    3,
                    Some("eng"),
                    "unknown",
                    true,
                    Some("Work 3"),
                    Some("Ed 3"),
                    None,
                    Some(false),
                    None,
                    None,
                    "none",
                ),
                // Mixed conflicting medium
                preview_entry(
                    "readarr-main",
                    4,
                    4,
                    Some("eng"),
                    "unknown",
                    true,
                    Some("Work 4"),
                    Some("Ed 4"),
                    Some(true),
                    Some(false),
                    None,
                    None,
                    "mixed_conflicting",
                ),
                // Audiobook missing narrator
                preview_entry(
                    "readarr-main",
                    5,
                    5,
                    Some("eng"),
                    "unknown",
                    true,
                    Some("Work 5"),
                    Some("Ed 5"),
                    Some(false),
                    Some(false),
                    None,
                    None,
                    "audiobook",
                ),
                // Unsafe ISBN-13
                preview_entry(
                    "readarr-main",
                    6,
                    6,
                    Some("eng"),
                    "not_applicable",
                    true,
                    Some("Work 6"),
                    Some("Ed 6"),
                    Some(true),
                    Some(false),
                    Some("not-an-isbn"),
                    None,
                    "none",
                ),
                // Control character in title
                preview_entry(
                    "readarr-main",
                    7,
                    7,
                    Some("eng"),
                    "not_applicable",
                    true,
                    Some("Work 7"),
                    Some("Bad\u{0007}Title"),
                    Some(true),
                    Some(false),
                    None,
                    None,
                    "none",
                ),
            ],
        );

        let proj = project_readarr_preview(&preview, root, fixed_time()).unwrap();
        assert!(proj.items.is_empty());
        assert!(proj.nodes.is_empty());
        assert_eq!(proj.holds.get(HOLD_MISSING_LANGUAGE), Some(&1));
        assert_eq!(proj.holds.get(HOLD_MISSING_WORK), Some(&1));
        assert_eq!(proj.holds.get(HOLD_MISSING_OR_AMBIGUOUS_MEDIUM), Some(&2));
        assert_eq!(proj.holds.get(HOLD_MISSING_OR_AMBIGUOUS_NARRATOR), Some(&1));
        assert_eq!(proj.holds.get(HOLD_UNSAFE_METADATA), Some(&2));
    }

    #[test]
    fn holds_conflicting_edition_payloads_and_fails_closed_on_invalid_inputs() {
        let root = Path::new("/proposed/library");
        let conflicting = preview_envelope(
            "readarr-main",
            vec![
                preview_entry(
                    "readarr-main",
                    1,
                    10,
                    Some("eng"),
                    "not_applicable",
                    true,
                    Some("Work 1"),
                    Some("Original Title"),
                    Some(true),
                    Some(false),
                    None,
                    None,
                    "none",
                ),
                preview_entry(
                    "readarr-main",
                    1,
                    10,
                    Some("eng"),
                    "not_applicable",
                    true,
                    Some("Work 1"),
                    Some("Conflicting Title"),
                    Some(true),
                    Some(false),
                    None,
                    None,
                    "none",
                ),
            ],
        );

        let proj = project_readarr_preview(&conflicting, root, fixed_time()).unwrap();
        assert!(proj.items.is_empty());
        assert!(proj.nodes.is_empty());
        assert_eq!(proj.holds.get(HOLD_CONFLICTING_EDITION_PAYLOAD), Some(&1));

        let mut truncated = preview_envelope("readarr-main", vec![]);
        truncated["truncated"] = json!(true);
        assert!(project_readarr_preview(&truncated, root, fixed_time()).is_err());

        let empty_ok = preview_envelope("readarr-main", vec![]);
        assert!(
            project_readarr_preview(&empty_ok, Path::new("/data/adult/books"), fixed_time())
                .is_err()
        );
    }

    #[test]
    fn holds_invalid_isbn13_check_digit() {
        let root = Path::new("/proposed/library");
        let preview = preview_envelope(
            "readarr-main",
            vec![preview_entry(
                "readarr-main",
                2,
                207,
                Some("eng"),
                "not_applicable",
                true,
                Some("Work 2"),
                Some("Invalid ISBN Control"),
                Some(true),
                Some(true),
                Some("9780306406150"),
                None,
                "none",
            )],
        );

        let proj = project_readarr_preview(&preview, root, fixed_time()).unwrap();
        assert!(proj.items.is_empty());
        assert!(proj.nodes.is_empty());
        assert_eq!(proj.holds.get(HOLD_UNSAFE_METADATA), Some(&1));
    }

    #[test]
    fn readarr_retired_zero_traffic_boundary_rejects_live_urls_and_separates_ebook_from_audio() {
        let root = Path::new("/proposed/library");

        // Non-read-only preview envelope is refused fail-closed.
        let mut non_ro = preview_envelope("readarr-retired", vec![]);
        non_ro["read_only"] = json!(false);
        assert!(matches!(
            project_readarr_preview(&non_ro, root, fixed_time()),
            Err(MonarrError::Policy(_))
        ));

        // Live endpoint URLs or credentials in source_instance are refused fail-closed.
        for bad_instance in [
            "http://127.0.0.1:8787",
            "https://readarr.local/api/v1?apikey=secret",
            "user:pass@readarr",
            "../readarr-escape",
        ] {
            let env = preview_envelope(bad_instance, vec![]);
            assert!(
                matches!(
                    project_readarr_preview(&env, root, fixed_time()),
                    Err(MonarrError::Policy(_))
                ),
                "expected detached source_instance rejection for {bad_instance:?}"
            );
        }

        // Detached retired import separates ebook and audiobook items with zero-traffic markers.
        let env = preview_envelope(
            "readarr-retired-snapshot",
            vec![
                preview_entry(
                    "readarr-retired-snapshot",
                    7,
                    701,
                    Some("eng"),
                    "not_applicable",
                    true,
                    Some("Shared Work"),
                    Some("EPUB Edition"),
                    Some(true),
                    Some(true),
                    Some("9780306406157"),
                    None,
                    "ebook",
                ),
                preview_entry(
                    "readarr-retired-snapshot",
                    7,
                    702,
                    Some("eng"),
                    "Narrator One",
                    true,
                    Some("Shared Work"),
                    Some("M4B Narration"),
                    Some(false),
                    Some(true),
                    None,
                    Some("B000000702"),
                    "audiobook",
                ),
            ],
        );
        let proj = project_readarr_preview(&env, root, fixed_time()).unwrap();
        assert_eq!(proj.items.len(), 2);
        assert_eq!(proj.nodes.len(), 2);
        assert!(proj.holds.is_empty());
        assert!(proj.items.iter().all(|i| !i.monitored
            && i.metadata_json["read_only"] == json!(true)
            && i.metadata_json["retired_source"] == json!(true)
            && i.metadata_json["zero_traffic_boundary"] == json!(true)));
        let kinds: BTreeSet<&str> = proj.items.iter().map(|i| i.kind.as_str()).collect();
        assert_eq!(kinds, BTreeSet::from(["audiobook", "book"]));
    }
}
