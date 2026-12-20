//! Multi-variant read-only SQLite harvesters for Readarr, Chaptarr, and Listenarr (P11-A).
//!
//! Reuses the strict detached read-only snapshot opener (`SQLITE_OPEN_READ_ONLY |
//! SQLITE_OPEN_NO_MUTEX`, `PRAGMA query_only = ON`, symlink refusal, 16-byte SQLite header check,
//! size cap, sidecar refusal, and bounded row limits). Every optional table and column across
//! Readarr, Chaptarr, and Listenarr is probed via `PRAGMA table_info` before querying so schema
//! differences never panic. Nested or mixed-medium root folders are held unassigned with zero
//! file movement, and emitted payloads plug directly into `stage_edition_preview_to_shadow_catalog`
//! for idempotent second-import replay.

use super::files::{resolve_edition_narration, EditionFileEvidence, FileEvidenceKind};
use super::{
    bounded_slot_fragment, int_at, open_detached_readonly_snapshot, table_columns, text_at,
    validate_source_instance_label, MAX_PREVIEW_EDITIONS, MAX_TEXT_CHARS, PREVIEW_SCHEMA, UNKNOWN,
};
use monarr_core::{MonarrError, Result};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const MAX_ROOT_FOLDERS: usize = 512;
const MAX_MEDIA_FILES_SCAN: usize = 50_000;

const EBOOK_EXTS: &[&str] = &[
    "azw", "azw3", "azw4", "cbr", "cbz", "djvu", "epub", "fb2", "kfx", "lit", "lrf", "mobi", "pdb",
    "pdf", "rtf",
];
const AUDIO_EXTS: &[&str] = &[
    "aac", "aax", "aiff", "flac", "m4a", "m4b", "mp3", "oga", "ogg", "opus", "wav", "wma",
];

/// Supported book & audiobook upstream SQLite database variants for P11-A harvesting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookHarvesterAppKind {
    Readarr,
    Chaptarr,
    Listenarr,
}

impl BookHarvesterAppKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Readarr => "readarr",
            Self::Chaptarr => "chaptarr",
            Self::Listenarr => "listenarr",
        }
    }
}

/// Root-folder safety disposition for P11-A preview. Roots are never auto-assigned or mutated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootAssignmentStatus {
    UnassignedPreview,
    HeldNestedOverlap,
    HeldMixedMedia,
    HeldAmbiguous,
}

impl RootAssignmentStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnassignedPreview => "unassigned_preview",
            Self::HeldNestedOverlap => "held_nested_overlap",
            Self::HeldMixedMedia => "held_mixed_media",
            Self::HeldAmbiguous => "held_ambiguous",
        }
    }

    pub const fn is_held(self) -> bool {
        !matches!(self, Self::UnassignedPreview)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootFolderAssessment {
    pub root_id: i64,
    pub normalized_root: String,
    pub status: RootAssignmentStatus,
    pub assigned: bool,
    pub reason: Option<String>,
    pub ebook_editions: usize,
    pub audiobook_editions: usize,
}

#[derive(Debug, Default)]
struct AuthorInfo {
    name: Option<String>,
    foreign_author_id: Option<String>,
    root_folder_path: Option<String>,
}

#[derive(Debug, Default)]
struct MediaFileSummary {
    evidence: EditionFileEvidence,
    part_numbers: BTreeSet<i64>,
    declared_part_count: Option<i64>,
    root_paths: BTreeSet<String>,
}

#[derive(Debug, Default)]
struct MediaFilesScan {
    table_name: Option<&'static str>,
    by_edition: BTreeMap<i64, MediaFileSummary>,
    unlinked_files: usize,
    unsupported_files: usize,
    truncated: bool,
}

/// Build a read-only `monarr.readarr.edition-preview.v1`-compatible preview directly from a
/// detached SQLite snapshot for **Readarr**, **Chaptarr**, or **Listenarr**.
///
/// Enforces read-only isolation (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`,
/// `PRAGMA query_only = ON`, symlink refusal, 16-byte SQLite header verification, size cap, and
/// sidecar refusal), preserves work -> edition -> language -> ISBN/ASIN -> narrator/abridgement/part
/// relationships, holds nested/mixed root folders unassigned with zero file movement, and fails
/// closed on unverified schemas or truncated previews.
pub fn book_app_snapshot_preview(
    app_kind: BookHarvesterAppKind,
    snapshot: &Path,
    source_instance: &str,
) -> Result<Value> {
    validate_source_instance_label(source_instance)?;
    let (_tmp, conn) = open_detached_readonly_snapshot(snapshot)?;
    let preview =
        build_variant_preview_from_conn(app_kind, source_instance, &conn, MAX_PREVIEW_EDITIONS)?;

    let status = preview
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if status != "ok" {
        let reason = preview
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("book app snapshot preview failed");
        return Err(MonarrError::Policy(format!(
            "{} snapshot preview {status}: {reason}",
            app_kind.as_str()
        )));
    }
    if preview.get("truncated").and_then(Value::as_bool) != Some(false) {
        return Err(MonarrError::Policy(format!(
            "{} snapshot preview truncated at edition limit",
            app_kind.as_str()
        )));
    }
    Ok(preview)
}

/// Convenience detached read-only snapshot preview for Chaptarr databases.
pub fn chaptarr_snapshot_preview(snapshot: &Path, source_instance: &str) -> Result<Value> {
    book_app_snapshot_preview(BookHarvesterAppKind::Chaptarr, snapshot, source_instance)
}

/// Convenience detached read-only snapshot preview for Listenarr databases.
pub fn listenarr_snapshot_preview(snapshot: &Path, source_instance: &str) -> Result<Value> {
    book_app_snapshot_preview(BookHarvesterAppKind::Listenarr, snapshot, source_instance)
}

struct VariantSchema {
    work_table: Option<&'static str>,
    work_cols: BTreeSet<String>,
    edition_table: &'static str,
    edition_cols: BTreeSet<String>,
    /// True when a Listenarr-style database stores editions directly on a single table
    /// (`Audiobooks` or `Works`) without a separate child `Editions`/`Narrations` table.
    single_table_mode: bool,
    work_fk_col: Option<&'static str>,
}

fn detect_variant_schema(
    app_kind: BookHarvesterAppKind,
    conn: &Connection,
) -> Result<VariantSchema> {
    let work_candidates: &[&str] = match app_kind {
        BookHarvesterAppKind::Readarr => &["Books"],
        BookHarvesterAppKind::Chaptarr => &["Books", "Works"],
        BookHarvesterAppKind::Listenarr => &["Works", "Audiobooks", "Books"],
    };
    let edition_candidates: &[&str] = match app_kind {
        BookHarvesterAppKind::Readarr => &["Editions"],
        BookHarvesterAppKind::Chaptarr => &["Editions", "Narrations"],
        BookHarvesterAppKind::Listenarr => &["Editions", "Narrations", "Releases"],
    };

    let work_found = work_candidates.iter().copied().find_map(|tbl| {
        let cols = table_columns(conn, tbl);
        cols.contains("id").then_some((tbl, cols))
    });
    let edition_found = edition_candidates.iter().copied().find_map(|tbl| {
        let cols = table_columns(conn, tbl);
        if !cols.contains("id") {
            return None;
        }
        let fk = ["bookid", "workid", "audiobookid"]
            .into_iter()
            .find(|c| cols.contains(*c))?;
        Some((tbl, cols, fk))
    });

    if let (Some((wt, wc)), Some((et, ec, fk))) = (work_found, edition_found) {
        return Ok(VariantSchema {
            work_table: Some(wt),
            work_cols: wc,
            edition_table: et,
            edition_cols: ec,
            single_table_mode: false,
            work_fk_col: Some(fk),
        });
    }

    // Listenarr (and flat audiobook exports) may store work + narration directly in `Audiobooks`
    // or `Works` without a separate `Editions` child table.
    if app_kind == BookHarvesterAppKind::Listenarr {
        for tbl in ["Audiobooks", "Works"] {
            let cols = table_columns(conn, tbl);
            if cols.contains("id") && cols.contains("title") {
                return Ok(VariantSchema {
                    work_table: None,
                    work_cols: BTreeSet::new(),
                    edition_table: tbl,
                    edition_cols: cols,
                    single_table_mode: true,
                    work_fk_col: None,
                });
            }
        }
    }

    Err(MonarrError::Policy(format!(
        "{} snapshot lacks verified work/edition schema tables",
        app_kind.as_str()
    )))
}

struct AuthorMaps {
    by_author_id: BTreeMap<i64, AuthorInfo>,
    by_metadata_id: BTreeMap<i64, AuthorInfo>,
}

impl AuthorMaps {
    fn get_for_author_id(&self, id: i64) -> Option<&AuthorInfo> {
        self.by_author_id
            .get(&id)
            .or_else(|| self.by_metadata_id.get(&id))
    }
}

fn load_authors(conn: &Connection) -> AuthorMaps {
    let mut by_metadata_id: BTreeMap<i64, AuthorInfo> = BTreeMap::new();
    let mut by_author_id: BTreeMap<i64, AuthorInfo> = BTreeMap::new();

    // First load `AuthorMetadata` (Readarr/Chaptarr canonical author metadata table).
    let am_cols = table_columns(conn, "AuthorMetadata");
    if am_cols.contains("id") {
        let name_col = ["name", "sortname", "title"]
            .into_iter()
            .find(|c| am_cols.contains(*c))
            .unwrap_or("NULL");
        let fid_col = ["foreignauthorid", "externalid", "asin"]
            .into_iter()
            .find(|c| am_cols.contains(*c))
            .unwrap_or("NULL");
        let sql = format!(
            "SELECT id, {name_col}, {fid_col} FROM AuthorMetadata ORDER BY id LIMIT {MAX_PREVIEW_EDITIONS}"
        );
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(row)) = rows.next() {
                    if let Some(id) = int_at(row, 0) {
                        by_metadata_id.insert(
                            id,
                            AuthorInfo {
                                name: text_at(row, 1),
                                foreign_author_id: text_at(row, 2),
                                root_folder_path: None,
                            },
                        );
                    }
                }
            }
        }
    }

    // Also load `Authors` (links `AuthorMetadataId` -> `RootFolderPath`/`Path`, or direct `Name`).
    let a_cols = table_columns(conn, "Authors");
    if a_cols.contains("id") {
        let meta_id_col = if a_cols.contains("authormetadataid") {
            "authormetadataid"
        } else {
            "NULL"
        };
        let name_col = ["name", "authorname", "sortname"]
            .into_iter()
            .find(|c| a_cols.contains(*c))
            .unwrap_or("NULL");
        let fid_col = ["foreignauthorid", "externalid"]
            .into_iter()
            .find(|c| a_cols.contains(*c))
            .unwrap_or("NULL");
        let root_col = ["rootfolderpath", "path"]
            .into_iter()
            .find(|c| a_cols.contains(*c))
            .unwrap_or("NULL");
        let sql = format!(
            "SELECT id, {meta_id_col}, {name_col}, {fid_col}, {root_col} \
             FROM Authors ORDER BY id LIMIT {MAX_PREVIEW_EDITIONS}"
        );
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(row)) = rows.next() {
                    let Some(author_id) = int_at(row, 0) else {
                        continue;
                    };
                    let meta_id = int_at(row, 1);
                    let direct_name = text_at(row, 2);
                    let direct_fid = text_at(row, 3);
                    let root_path = text_at(row, 4).and_then(|p| normalize_root_path(&p));

                    let inherited = meta_id.and_then(|mid| by_metadata_id.get(&mid));
                    let info = AuthorInfo {
                        name: direct_name.or_else(|| inherited.and_then(|i| i.name.clone())),
                        foreign_author_id: direct_fid
                            .or_else(|| inherited.and_then(|i| i.foreign_author_id.clone())),
                        root_folder_path: root_path.clone(),
                    };
                    if let Some(meta_entry) = meta_id.and_then(|mid| by_metadata_id.get_mut(&mid)) {
                        if meta_entry.root_folder_path.is_none() {
                            meta_entry.root_folder_path = root_path;
                        }
                    }
                    by_author_id.entry(author_id).or_insert(info);
                }
            }
        }
    }

    AuthorMaps {
        by_author_id,
        by_metadata_id,
    }
}

struct NarratorMaps {
    by_edition_id: BTreeMap<i64, BTreeSet<String>>,
    by_work_id: BTreeMap<i64, BTreeSet<String>>,
}

fn load_narrators_by_edition(app_kind: BookHarvesterAppKind, conn: &Connection) -> NarratorMaps {
    let mut by_edition_id: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
    let mut by_work_id: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
    // Preserve strict Readarr rule: only Chaptarr & Listenarr use auxiliary Narrators join tables.
    if app_kind == BookHarvesterAppKind::Readarr {
        return NarratorMaps {
            by_edition_id,
            by_work_id,
        };
    }

    let narr_cols = table_columns(conn, "Narrators");
    if !narr_cols.contains("id") {
        return NarratorMaps {
            by_edition_id,
            by_work_id,
        };
    }
    let name_col = ["name", "narratorname", "fullname"]
        .into_iter()
        .find(|c| narr_cols.contains(*c));
    let Some(name_col) = name_col else {
        return NarratorMaps {
            by_edition_id,
            by_work_id,
        };
    };

    for (join_table, fk_col, is_work_key) in [
        ("EditionNarrators", "editionid", false),
        ("NarrationNarrators", "narrationid", false),
        ("AudiobookNarrators", "audiobookid", false),
        ("BookNarrators", "bookid", true),
    ] {
        let j_cols = table_columns(conn, join_table);
        if j_cols.contains(fk_col) && j_cols.contains("narratorid") {
            let sql = format!(
                "SELECT j.{fk_col}, n.{name_col} \
                 FROM {join_table} j \
                 JOIN Narrators n ON n.id = j.narratorid \
                 ORDER BY j.{fk_col}, n.id \
                 LIMIT {MAX_MEDIA_FILES_SCAN}"
            );
            if let Ok(mut stmt) = conn.prepare(&sql) {
                if let Ok(mut rows) = stmt.query([]) {
                    while let Ok(Some(row)) = rows.next() {
                        if let (Some(fk_id), Some(name)) = (int_at(row, 0), text_at(row, 1)) {
                            let map = if is_work_key {
                                &mut by_work_id
                            } else {
                                &mut by_edition_id
                            };
                            map.entry(fk_id).or_default().insert(name);
                        }
                    }
                }
            }
        }
    }
    NarratorMaps {
        by_edition_id,
        by_work_id,
    }
}

fn scan_media_files(
    conn: &Connection,
    edition_table: &str,
    valid_edition_ids: &BTreeSet<i64>,
) -> std::result::Result<MediaFilesScan, String> {
    let candidates: &[(&str, &[&str])] = &[
        ("BookFiles", &["editionid", "bookid"]),
        (
            "AudioFiles",
            &[
                "editionid",
                "narrationid",
                "audiobookid",
                "workid",
                "bookid",
            ],
        ),
        ("MediaFiles", &["editionid", "audiobookid", "bookid"]),
    ];

    let found = candidates.iter().find_map(|(tbl, fk_opts)| {
        let cols = table_columns(conn, tbl);
        if !cols.contains("id") {
            return None;
        }
        let fk = fk_opts.iter().copied().find(|c| cols.contains(*c))?;
        let path_col = ["path", "relativepath", "filepath"]
            .into_iter()
            .find(|c| cols.contains(*c));
        let narrator_col = ["narration", "narrator", "narratorname"]
            .into_iter()
            .find(|c| cols.contains(*c));
        if path_col.is_none() && narrator_col.is_none() {
            return None;
        }
        Some((*tbl, cols, fk, path_col, narrator_col))
    });

    let Some((tbl, cols, fk_col, path_col, narrator_col)) = found else {
        return Ok(MediaFilesScan::default());
    };

    let part_col = ["part", "partnumber", "tracknumber"]
        .into_iter()
        .find(|c| cols.contains(*c));
    let part_count_col = ["partcount", "totalparts"]
        .into_iter()
        .find(|c| cols.contains(*c));
    let root_col = ["rootfolderpath", "rootpath"]
        .into_iter()
        .find(|c| cols.contains(*c));

    let path_expr = path_col.map_or_else(|| "NULL".to_string(), |c| format!("f.{c}"));
    let narrator_expr = narrator_col.map_or_else(|| "NULL".to_string(), |c| format!("f.{c}"));
    let part_expr = part_col.map_or_else(|| "NULL".to_string(), |c| format!("f.{c}"));
    let part_count_expr = part_count_col.map_or_else(|| "NULL".to_string(), |c| format!("f.{c}"));
    let root_expr = root_col.map_or_else(|| "NULL".to_string(), |c| format!("f.{c}"));

    let fetch_limit = i64::try_from(MAX_MEDIA_FILES_SCAN.saturating_add(1)).unwrap_or(i64::MAX);
    let sql = format!(
        "SELECT f.{fk_col}, {path_expr}, {narrator_expr}, {part_expr}, {part_count_expr}, {root_expr}, e.id \
         FROM {tbl} f \
         LEFT JOIN {edition_table} e ON e.id = f.{fk_col} \
         ORDER BY f.id LIMIT ?1"
    );

    let mut scan = MediaFilesScan {
        table_name: Some(tbl),
        ..MediaFilesScan::default()
    };

    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let mut rows = stmt.query([fetch_limit]).map_err(|e| e.to_string())?;
    let mut count = 0usize;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        if count == MAX_MEDIA_FILES_SCAN {
            scan.truncated = true;
            break;
        }
        count += 1;

        let fk_id = int_at(row, 0);
        let joined_id = int_at(row, 6);
        let Some(ed_id) = fk_id.filter(|id| joined_id.is_some() || valid_edition_ids.contains(id))
        else {
            scan.unlinked_files += 1;
            continue;
        };

        let summary = scan.by_edition.entry(ed_id).or_default();
        if classify_path_extension(row, 1, &mut summary.evidence) == Some(false) {
            summary.evidence.unsupported_files += 1;
            scan.unsupported_files += 1;
        }
        if let Some(narr) = text_at(row, 2) {
            let trimmed: String = narr.chars().take(MAX_TEXT_CHARS).collect();
            if !trimmed.is_empty() {
                summary.evidence.narrators.insert(trimmed);
            }
        }
        if let Some(p) = int_at(row, 3).filter(|&v| v > 0) {
            summary.part_numbers.insert(p);
        }
        if let Some(pc) = int_at(row, 4).filter(|&v| v > 0) {
            summary.declared_part_count = Some(
                summary
                    .declared_part_count
                    .map_or(pc, |existing| existing.max(pc)),
            );
        }
        if let Some(rp) = text_at(row, 5).and_then(|p| normalize_root_path(&p)) {
            summary.root_paths.insert(rp);
        } else if let Some(parent_root) = extract_root_hint_from_path(row, 1) {
            summary.root_paths.insert(parent_root);
        }
    }

    Ok(scan)
}

fn classify_path_extension(
    row: &Row<'_>,
    idx: usize,
    evidence: &mut EditionFileEvidence,
) -> Option<bool> {
    let raw = match row.get_ref(idx).ok()? {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok()?.trim(),
        _ => return None,
    };
    if raw.is_empty() {
        return None;
    }
    let ext = Path::new(raw)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.trim().to_ascii_lowercase());
    match ext.as_deref() {
        Some(e) if EBOOK_EXTS.contains(&e) => {
            evidence.ebook_files += 1;
            Some(true)
        }
        Some(e) if AUDIO_EXTS.contains(&e) => {
            evidence.audiobook_files += 1;
            Some(true)
        }
        _ => Some(false),
    }
}

fn extract_root_hint_from_path(row: &Row<'_>, idx: usize) -> Option<String> {
    let raw = match row.get_ref(idx).ok()? {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok()?.trim(),
        _ => return None,
    };
    if raw.starts_with('/') {
        let p = Path::new(raw);
        let parent = p.parent()?;
        normalize_root_path(&parent.to_string_lossy())
    } else {
        None
    }
}

fn load_declared_root_folders(conn: &Connection) -> Vec<(i64, String)> {
    let cols = table_columns(conn, "RootFolders");
    if !cols.contains("id") || !cols.contains("path") {
        return Vec::new();
    }
    let sql = format!("SELECT id, path FROM RootFolders ORDER BY id LIMIT {MAX_ROOT_FOLDERS}");
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(row)) = rows.next() {
                if let (Some(id), Some(raw_path)) = (int_at(row, 0), text_at(row, 1)) {
                    if let Some(norm) = normalize_root_path(&raw_path) {
                        out.push((id, norm));
                    }
                }
            }
        }
    }
    out
}

/// Pure lexical normalization for root path overlap detection (never touches disk or symlinks).
fn normalize_root_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let is_abs = trimmed.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return None,
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return is_abs.then(|| "/".to_string());
    }
    if is_abs {
        Some(format!("/{}", parts.join("/")))
    } else {
        Some(parts.join("/"))
    }
}

fn path_is_nested_under(parent: &str, child: &str) -> bool {
    if parent == child {
        return false;
    }
    if parent == "/" {
        return child.starts_with('/') && child.len() > 1;
    }
    child
        .strip_prefix(parent)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn match_best_root<'a>(path: &str, roots: &'a [(i64, String)]) -> Option<&'a str> {
    roots
        .iter()
        .filter(|(_, root)| path == root || path_is_nested_under(root, path))
        .max_by_key(|(_, root)| root.len())
        .map(|(_, root)| root.as_str())
}

fn assess_root_folders(
    declared_roots: &[(i64, String)],
    root_media_counts: &BTreeMap<String, (usize, usize)>,
) -> Vec<RootFolderAssessment> {
    let mut by_norm_count: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, norm) in declared_roots {
        *by_norm_count.entry(norm.as_str()).or_default() += 1;
    }

    let mut assessments = Vec::with_capacity(declared_roots.len());
    for (root_id, norm) in declared_roots {
        let (ebooks, audios) = root_media_counts.get(norm).copied().unwrap_or((0, 0));
        let is_duplicate = by_norm_count.get(norm.as_str()).copied().unwrap_or(0) > 1;
        let has_nested_conflict = declared_roots.iter().any(|(_, other)| {
            path_is_nested_under(norm, other) || path_is_nested_under(other, norm)
        });
        let is_mixed_media = ebooks > 0 && audios > 0;

        let (status, reason) = if is_duplicate {
            (
                RootAssignmentStatus::HeldAmbiguous,
                Some("duplicate root folder path declared in source snapshot".to_string()),
            )
        } else if has_nested_conflict {
            (
                RootAssignmentStatus::HeldNestedOverlap,
                Some("nested or overlapping root folder held unassigned to prevent scan ownership collision".to_string()),
            )
        } else if is_mixed_media {
            (
                RootAssignmentStatus::HeldMixedMedia,
                Some(
                    "mixed ebook and audiobook root folder held unassigned without file movement"
                        .to_string(),
                ),
            )
        } else {
            (RootAssignmentStatus::UnassignedPreview, None)
        };

        assessments.push(RootFolderAssessment {
            root_id: *root_id,
            normalized_root: norm.clone(),
            status,
            assigned: false,
            reason,
            ebook_editions: ebooks,
            audiobook_editions: audios,
        });
    }
    assessments
}

fn normalize_abridgement(raw: Option<&str>, abridged_bool: Option<bool>) -> &'static str {
    if let Some(s) = raw {
        let low = s.trim().to_ascii_lowercase();
        if low.contains("dramatiz") || low.contains("full cast") || low.contains("full-cast") {
            return "dramatized";
        }
        if low == "unabridged" || low.contains("unabridged") {
            return "unabridged";
        }
        if low == "abridged" || low.contains("abridged") {
            return "abridged";
        }
    }
    match abridged_bool {
        Some(true) => "abridged",
        Some(false) => "unabridged",
        None => UNKNOWN,
    }
}

fn is_audio_format_hint(format: Option<&str>) -> bool {
    format.is_some_and(|f| {
        let low = f.trim().to_ascii_lowercase();
        low.contains("audio")
            || low.contains("audible")
            || low.contains("m4b")
            || low.contains("mp3")
            || low.contains("narrat")
    })
}

fn build_variant_preview_from_conn(
    app_kind: BookHarvesterAppKind,
    source_instance: &str,
    conn: &Connection,
    limit: usize,
) -> Result<Value> {
    let schema = detect_variant_schema(app_kind, conn)?;
    let authors = load_authors(conn);
    let declared_roots = load_declared_root_folders(conn);
    let aux_narrators = load_narrators_by_edition(app_kind, conn);

    let pick = |alias: &str, cols: &BTreeSet<String>, candidates: &[&str]| -> String {
        candidates
            .iter()
            .copied()
            .find(|c| cols.contains(*c))
            .map_or_else(|| "NULL".to_string(), |c| format!("{alias}.{c}"))
    };

    let ed_narrator_candidates: &[&str] = match app_kind {
        BookHarvesterAppKind::Readarr => &["narration", "narratorname", "narratedby"],
        BookHarvesterAppKind::Chaptarr | BookHarvesterAppKind::Listenarr => &[
            "narration",
            "narratorname",
            "narratedby",
            "narrator",
            "narrators",
        ],
    };

    let mut valid_edition_ids = BTreeSet::new();
    let count_sql = format!("SELECT COUNT(*) FROM {}", schema.edition_table);
    let total_editions: i64 = conn
        .query_row(&count_sql, [], |r| r.get(0))
        .map_err(|e| MonarrError::Database(format!("count editions: {e}")))?;

    let fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let monitored_order = if schema.edition_cols.contains("monitored") {
        "COALESCE(e.monitored, 0) DESC, "
    } else {
        ""
    };

    let (select_sql, work_present_always_true) = if schema.single_table_mode {
        let cols = &schema.edition_cols;
        let sql = format!(
            "SELECT e.id, e.id, e.id, \
                {f_work}, {w_title}, {w_author_id}, \
                {f_ed}, {e_title}, {lang}, {fmt}, {is_eb}, {mon}, {isbn}, {asin}, \
                {narr}, {abr_text}, {abr_bool}, {parts}, {root_col} \
             FROM {et} e \
             ORDER BY {monitored_order}e.id LIMIT ?1",
            et = schema.edition_table,
            f_work = pick("e", cols, &["foreignworkid", "foreignbookid", "externalid"]),
            w_title = pick("e", cols, &["worktitle", "title"]),
            w_author_id = pick("e", cols, &["authormetadataid", "authorid"]),
            f_ed = pick(
                "e",
                cols,
                &["foreigneditionid", "externaleditionid", "asin"]
            ),
            e_title = pick("e", cols, &["editiontitle", "title"]),
            lang = pick("e", cols, &["language", "lang"]),
            fmt = pick("e", cols, &["format", "mediaformat"]),
            is_eb = pick("e", cols, &["isebook"]),
            mon = pick("e", cols, &["monitored"]),
            isbn = pick("e", cols, &["isbn13", "isbn"]),
            asin = pick("e", cols, &["asin"]),
            narr = pick("e", cols, ed_narrator_candidates),
            abr_text = pick("e", cols, &["abridgement", "abridgment", "editiontype"]),
            abr_bool = pick("e", cols, &["abridged", "isabridged"]),
            parts = pick("e", cols, &["partcount", "totalparts"]),
            root_col = pick("e", cols, &["rootfolderpath", "rootpath"]),
        );
        (sql, true)
    } else {
        let wt = schema.work_table.expect("work table checked");
        let fk = schema.work_fk_col.expect("work fk checked");
        let wc = &schema.work_cols;
        let ec = &schema.edition_cols;
        let sql = format!(
            "SELECT e.id, e.{fk}, w.id, \
                {f_work}, {w_title}, {w_author_id}, \
                {f_ed}, {e_title}, {lang}, {fmt}, {is_eb}, {mon}, {isbn}, {asin}, \
                {narr}, {abr_text}, {abr_bool}, {parts}, {root_col} \
             FROM {et} e \
             LEFT JOIN {wt} w ON w.id = e.{fk} \
             ORDER BY {monitored_order}e.{fk}, e.id LIMIT ?1",
            et = schema.edition_table,
            f_work = pick("w", wc, &["foreignbookid", "foreignworkid", "externalid"]),
            w_title = pick("w", wc, &["title"]),
            w_author_id = pick("w", wc, &["authormetadataid", "authorid"]),
            f_ed = pick("e", ec, &["foreigneditionid", "externaleditionid"]),
            e_title = pick("e", ec, &["title"]),
            lang = pick("e", ec, &["language", "lang"]),
            fmt = pick("e", ec, &["format", "mediaformat"]),
            is_eb = pick("e", ec, &["isebook"]),
            mon = pick("e", ec, &["monitored"]),
            isbn = pick("e", ec, &["isbn13", "isbn"]),
            asin = pick("e", ec, &["asin"]),
            narr = pick("e", ec, ed_narrator_candidates),
            abr_text = pick("e", ec, &["abridgement", "abridgment", "editiontype"]),
            abr_bool = pick("e", ec, &["abridged", "isabridged"]),
            parts = pick("e", ec, &["partcount", "totalparts"]),
            root_col = pick("e", ec, &["rootfolderpath", "rootpath"]),
        );
        (sql, false)
    };

    struct RawVariantRow {
        edition_id: i64,
        work_id: i64,
        work_present: bool,
        foreign_work_id: Option<String>,
        work_title: Option<String>,
        author_id: Option<i64>,
        foreign_edition_id: Option<String>,
        edition_title: Option<String>,
        language: Option<String>,
        format: Option<String>,
        is_ebook: Option<bool>,
        monitored: Option<bool>,
        isbn13: Option<String>,
        asin: Option<String>,
        explicit_narrator: Option<String>,
        abridgement_raw: Option<String>,
        abridged_bool: Option<bool>,
        declared_parts: Option<i64>,
        direct_root: Option<String>,
    }

    let mut raw_rows = Vec::new();
    let mut skipped_rows = 0usize;
    let mut truncated = false;
    {
        let mut stmt = conn
            .prepare(&select_sql)
            .map_err(|e| MonarrError::Database(format!("prepare variant query: {e}")))?;
        let mut rows = stmt
            .query([fetch])
            .map_err(|e| MonarrError::Database(format!("query variant editions: {e}")))?;
        let mut read = 0usize;
        while let Some(row) = rows
            .next()
            .map_err(|e| MonarrError::Database(format!("read variant edition row: {e}")))?
        {
            if read == limit {
                truncated = true;
                break;
            }
            read += 1;
            let (Some(edition_id), Some(work_id)) = (int_at(row, 0), int_at(row, 1)) else {
                skipped_rows += 1;
                continue;
            };
            valid_edition_ids.insert(edition_id);
            raw_rows.push(RawVariantRow {
                edition_id,
                work_id,
                work_present: work_present_always_true || int_at(row, 2).is_some(),
                foreign_work_id: text_at(row, 3),
                work_title: text_at(row, 4),
                author_id: int_at(row, 5),
                foreign_edition_id: text_at(row, 6),
                edition_title: text_at(row, 7),
                language: text_at(row, 8),
                format: text_at(row, 9),
                is_ebook: int_at(row, 10).map(|v| v != 0),
                monitored: int_at(row, 11).map(|v| v != 0),
                isbn13: text_at(row, 12),
                asin: text_at(row, 13),
                explicit_narrator: text_at(row, 14),
                abridgement_raw: text_at(row, 15),
                abridged_bool: int_at(row, 16).map(|v| v != 0),
                declared_parts: int_at(row, 17).filter(|&v| v > 0),
                direct_root: text_at(row, 18).and_then(|p| normalize_root_path(&p)),
            });
        }
    }

    let media_scan = scan_media_files(conn, schema.edition_table, &valid_edition_ids)
        .map_err(MonarrError::Database)?;
    if media_scan.truncated {
        return Err(MonarrError::Policy(format!(
            "{} snapshot media file scan exceeded row limit; refusing truncated variant preview",
            app_kind.as_str()
        )));
    }

    // First pass: resolve media classification & root folder medium counts so mixed/nested roots
    // are held unassigned before assembling final entries.
    let mut root_media_counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    type ResolvedVariantRow = (
        FileEvidenceKind,
        String,
        Option<bool>,
        BTreeSet<String>,
        Option<usize>,
    );
    let mut resolved_per_row: Vec<ResolvedVariantRow> = Vec::with_capacity(raw_rows.len());

    for row in &raw_rows {
        let file_summary = media_scan.by_edition.get(&row.edition_id);
        let mut merged_evidence = EditionFileEvidence::default();
        if let Some(fs) = file_summary {
            merged_evidence.ebook_files = fs.evidence.ebook_files;
            merged_evidence.audiobook_files = fs.evidence.audiobook_files;
            merged_evidence.unsupported_files = fs.evidence.unsupported_files;
            merged_evidence.narrators = fs.evidence.narrators.clone();
        }
        if let Some(extra_narrs) = aux_narrators.by_edition_id.get(&row.edition_id) {
            for n in extra_narrs {
                merged_evidence.narrators.insert(n.clone());
            }
        }
        if let Some(extra_narrs) = aux_narrators.by_work_id.get(&row.work_id) {
            for n in extra_narrs {
                merged_evidence.narrators.insert(n.clone());
            }
        }
        let has_evidence = file_summary.is_some() || !merged_evidence.narrators.is_empty();

        // Listenarr is audiobook-first when `IsEbook` is omitted and no ebook files exist.
        let effective_is_ebook = row.is_ebook.or_else(|| {
            if merged_evidence.ebook_files == 0
                && (app_kind == BookHarvesterAppKind::Listenarr
                    || is_audio_format_hint(row.format.as_deref()))
            {
                Some(false)
            } else {
                None
            }
        });

        let (ev_kind, narration) = resolve_edition_narration(
            effective_is_ebook,
            row.explicit_narrator.as_deref(),
            has_evidence.then_some(&merged_evidence),
        );

        let mut associated_roots = BTreeSet::new();
        if let Some(ref dr) = row.direct_root {
            if let Some(matched) = match_best_root(dr, &declared_roots) {
                associated_roots.insert(matched.to_string());
            } else {
                associated_roots.insert(dr.clone());
            }
        }
        if let Some(author_root) = row
            .author_id
            .and_then(|aid| authors.get_for_author_id(aid))
            .and_then(|a| a.root_folder_path.as_deref())
        {
            if let Some(matched) = match_best_root(author_root, &declared_roots) {
                associated_roots.insert(matched.to_string());
            } else {
                associated_roots.insert(author_root.to_string());
            }
        }
        if let Some(fs) = file_summary {
            for fp in &fs.root_paths {
                if let Some(matched) = match_best_root(fp, &declared_roots) {
                    associated_roots.insert(matched.to_string());
                }
            }
        }

        for r in &associated_roots {
            let entry = root_media_counts.entry(r.clone()).or_default();
            if effective_is_ebook == Some(true) || ev_kind == FileEvidenceKind::Ebook {
                entry.0 += 1;
            }
            if effective_is_ebook == Some(false) || ev_kind == FileEvidenceKind::Audiobook {
                entry.1 += 1;
            }
        }

        let part_count = file_summary
            .and_then(|fs| {
                let from_parts = (!fs.part_numbers.is_empty()).then_some(fs.part_numbers.len());
                let from_files =
                    (fs.evidence.audiobook_files > 0).then_some(fs.evidence.audiobook_files);
                let from_decl = fs.declared_part_count.and_then(|v| usize::try_from(v).ok());
                from_decl.or(from_parts).or(from_files)
            })
            .or_else(|| row.declared_parts.and_then(|v| usize::try_from(v).ok()));

        resolved_per_row.push((
            ev_kind,
            narration,
            effective_is_ebook,
            associated_roots,
            part_count,
        ));
    }

    let root_assessments = assess_root_folders(&declared_roots, &root_media_counts);
    let held_roots: BTreeMap<&str, &RootFolderAssessment> = root_assessments
        .iter()
        .filter(|a| a.status.is_held())
        .map(|a| (a.normalized_root.as_str(), a))
        .collect();

    let mut entries = Vec::with_capacity(raw_rows.len());
    let mut keys = BTreeSet::new();
    let mut works = BTreeSet::new();
    let mut duplicate_keys = 0usize;
    let mut linked_editions = 0usize;
    let mut ebook_editions = 0usize;
    let mut audiobook_editions = 0usize;
    let mut mixed_conflicting_editions = 0usize;
    let mut held_root_editions = 0usize;

    for (row, (ev_kind, narration, effective_is_ebook, assoc_roots, part_count)) in
        raw_rows.into_iter().zip(resolved_per_row)
    {
        let language_key = row
            .language
            .as_deref()
            .map_or_else(|| UNKNOWN.to_string(), |l| bounded_slot_fragment(l, 32));
        let key = format!(
            "{source_instance}/work/{}/edition/{}/lang/{language_key}",
            row.work_id, row.edition_id
        );
        if !keys.insert(key.clone()) {
            duplicate_keys += 1;
            continue;
        }
        if media_scan.by_edition.contains_key(&row.edition_id) {
            linked_editions += 1;
        }
        match ev_kind {
            FileEvidenceKind::Ebook => ebook_editions += 1,
            FileEvidenceKind::Audiobook => audiobook_editions += 1,
            FileEvidenceKind::MixedConflicting => mixed_conflicting_editions += 1,
            FileEvidenceKind::None | FileEvidenceKind::Unsupported => {}
        }

        let (root_assignment, root_hold_reason) = if assoc_roots.len() > 1 {
            held_root_editions += 1;
            (
                "held_unassigned",
                Some("edition associated with multiple conflicting root folders".to_string()),
            )
        } else if let Some(held) = assoc_roots
            .iter()
            .find_map(|r| held_roots.get(r.as_str()).copied())
        {
            held_root_editions += 1;
            ("held_unassigned", held.reason.clone())
        } else {
            ("unassigned_preview", None)
        };

        let author = row.author_id.and_then(|aid| authors.get_for_author_id(aid));
        let abridgement = normalize_abridgement(row.abridgement_raw.as_deref(), row.abridged_bool);

        let mut obj = Map::new();
        obj.insert("key".into(), json!(key));
        obj.insert("source_app".into(), json!(app_kind.as_str()));
        obj.insert("source_work_id".into(), json!(row.work_id));
        obj.insert("source_edition_id".into(), json!(row.edition_id));
        obj.insert("work_present".into(), json!(row.work_present));
        obj.insert("foreign_work_id".into(), json!(row.foreign_work_id));
        obj.insert("work_title".into(), json!(row.work_title));
        obj.insert(
            "author_name".into(),
            json!(author.and_then(|a| a.name.clone())),
        );
        obj.insert(
            "foreign_author_id".into(),
            json!(author.and_then(|a| a.foreign_author_id.clone())),
        );
        obj.insert("foreign_edition_id".into(), json!(row.foreign_edition_id));
        obj.insert("edition_title".into(), json!(row.edition_title));
        obj.insert("language".into(), json!(row.language));
        obj.insert("format".into(), json!(row.format));
        obj.insert("is_ebook".into(), json!(effective_is_ebook));
        obj.insert("monitored".into(), json!(row.monitored));
        obj.insert("isbn13".into(), json!(row.isbn13));
        obj.insert("asin".into(), json!(row.asin));
        obj.insert("narration".into(), json!(narration));
        obj.insert("abridgement".into(), json!(abridgement));
        obj.insert("part_count".into(), json!(part_count));
        obj.insert("file_evidence".into(), json!(ev_kind.as_str()));
        obj.insert("root_assignment".into(), json!(root_assignment));
        obj.insert("root_hold_reason".into(), json!(root_hold_reason));

        works.insert(row.work_id);
        entries.push(Value::Object(obj));
    }

    let held_root_count = root_assessments
        .iter()
        .filter(|r| r.status.is_held())
        .count();
    Ok(json!({
        "schema": PREVIEW_SCHEMA,
        "status": "ok",
        "reason": Value::Null,
        "source_app": app_kind.as_str(),
        "source_instance": source_instance,
        "source_instance_basis": "explicit_source_instance",
        "source_app_id": source_instance,
        "read_only": true,
        "files_moved": 0,
        "row_limit": limit,
        "source_edition_count": total_editions,
        "entry_count": entries.len(),
        "work_count": works.len(),
        "truncated": truncated,
        "skipped_rows": skipped_rows,
        "duplicate_keys": duplicate_keys,
        "file_evidence": {
            "table": media_scan.table_name,
            "linked_editions": linked_editions,
            "ebook_editions": ebook_editions,
            "audiobook_editions": audiobook_editions,
            "mixed_conflicting_editions": mixed_conflicting_editions,
            "unsupported_files": media_scan.unsupported_files,
            "unlinked_files": media_scan.unlinked_files,
            "truncated": media_scan.truncated,
        },
        "root_folders": {
            "total": root_assessments.len(),
            "held_unassigned": held_root_count,
            "held_editions": held_root_editions,
            "assessments": root_assessments,
        },
        "entries": entries,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harvesters::readarr::stage_edition_preview_to_shadow_catalog;
    use std::ffi::OsString;
    use tempfile::TempDir;

    fn snapshot_dir_state(dir: &Path) -> Vec<(OsString, Vec<u8>)> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (e.file_name(), std::fs::read(e.path()).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    fn write_sqlite_fixture(path: &Path, sql: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(sql).unwrap();
    }

    #[test]
    fn readarr_chaptarr_listenarr_readonly_extraction_preserves_variant_relationships_and_never_writes(
    ) {
        let root = TempDir::new().unwrap();

        // 1) Readarr fixture (AuthorMetadata + Books + Editions + BookFiles + RootFolders).
        let readarr_dir = root.path().join("readarr");
        let readarr_db = readarr_dir.join("readarr.db");
        write_sqlite_fixture(
            &readarr_db,
            "CREATE TABLE AuthorMetadata (Id INTEGER PRIMARY KEY, ForeignAuthorId TEXT, Name TEXT);
             CREATE TABLE Authors (Id INTEGER PRIMARY KEY, AuthorMetadataId INTEGER, RootFolderPath TEXT);
             CREATE TABLE RootFolders (Id INTEGER PRIMARY KEY, Path TEXT);
             CREATE TABLE Books (Id INTEGER PRIMARY KEY, ForeignBookId TEXT, Title TEXT, AuthorMetadataId INTEGER);
             CREATE TABLE Editions (Id INTEGER PRIMARY KEY, BookId INTEGER NOT NULL, ForeignEditionId TEXT,
                 Title TEXT, Language TEXT, Format TEXT, IsEbook INTEGER, Monitored INTEGER,
                 Isbn13 TEXT, Asin TEXT, Narration TEXT, Abridgement TEXT);
             CREATE TABLE BookFiles (Id INTEGER PRIMARY KEY, EditionId INTEGER, Path TEXT, Part INTEGER);
             INSERT INTO RootFolders VALUES (1, '/library/ebooks'), (2, '/library/audiobooks');
             INSERT INTO AuthorMetadata VALUES (7, 'ol-author-7', 'Ursula K. Le Guin');
             INSERT INTO Authors VALUES (7, 7, '/library/ebooks');
             INSERT INTO Books VALUES (1, 'ol-work-1', 'A Wizard of Earthsea', 7);
             INSERT INTO Editions VALUES
                 (10, 1, 'ed-eb-en', 'A Wizard of Earthsea', 'eng', 'EPUB', 1, 1, '9780547773742', NULL, NULL, NULL),
                 (11, 1, 'ed-eb-de', 'Erdsee', 'ger', 'EPUB', 1, 1, '9783492266680', NULL, NULL, NULL),
                 (12, 1, 'ed-au-en', 'A Wizard of Earthsea', 'eng', 'M4B', 0, 1, NULL, 'B008505123', 'Rob Inglis', 'Unabridged');
             INSERT INTO BookFiles VALUES
                 (1, 10, '/library/ebooks/earthsea.epub', NULL),
                 (2, 12, '/library/audiobooks/earthsea_part1.m4b', 1),
                 (3, 12, '/library/audiobooks/earthsea_part2.m4b', 2);",
        );

        // 2) Chaptarr fixture (Works + Editions + Narrators/EditionNarrators + AudioFiles).
        let chaptarr_dir = root.path().join("chaptarr");
        let chaptarr_db = chaptarr_dir.join("chaptarr.db");
        write_sqlite_fixture(
            &chaptarr_db,
            "CREATE TABLE AuthorMetadata (Id INTEGER PRIMARY KEY, ForeignAuthorId TEXT, Name TEXT);
             CREATE TABLE Works (Id INTEGER PRIMARY KEY, ForeignWorkId TEXT, Title TEXT, AuthorMetadataId INTEGER);
             CREATE TABLE Editions (Id INTEGER PRIMARY KEY, WorkId INTEGER NOT NULL, ForeignEditionId TEXT,
                 Title TEXT, Language TEXT, Format TEXT, IsEbook INTEGER, Monitored INTEGER,
                 Isbn13 TEXT, Asin TEXT, Abridged INTEGER, PartCount INTEGER);
             CREATE TABLE Narrators (Id INTEGER PRIMARY KEY, Name TEXT);
             CREATE TABLE EditionNarrators (EditionId INTEGER NOT NULL, NarratorId INTEGER NOT NULL);
             CREATE TABLE AudioFiles (Id INTEGER PRIMARY KEY, EditionId INTEGER, Path TEXT, PartNumber INTEGER);
             INSERT INTO AuthorMetadata VALUES (1, 'chap-auth-1', 'Frank Herbert');
             INSERT INTO Works VALUES (1, 'chap-work-1', 'Dune', 1);
             INSERT INTO Editions VALUES
                 (10, 1, 'chap-ed-1', 'Dune (Full Cast)', 'eng', 'M4B', 0, 1, NULL, 'B000R34YKC', 0, 3),
                 (11, 1, 'chap-ed-2', 'Dune (Abridged)', 'eng', 'MP3', 0, 1, NULL, 'B000ABRIDG', 1, 1);
             INSERT INTO Narrators VALUES (1, 'Scott Brick'), (2, 'George Guidall');
             INSERT INTO EditionNarrators VALUES (10, 1), (11, 2);
             INSERT INTO AudioFiles VALUES
                 (1, 10, '/audio/dune/01.m4b', 1),
                 (2, 10, '/audio/dune/02.m4b', 2),
                 (3, 10, '/audio/dune/03.m4b', 3),
                 (4, 11, '/audio/dune-abr/01.mp3', 1);",
        );

        // 3) Listenarr fixture (flat Audiobooks table + AudioFiles, no separate Editions table).
        let listenarr_dir = root.path().join("listenarr");
        let listenarr_db = listenarr_dir.join("listenarr.db");
        write_sqlite_fixture(
            &listenarr_db,
            "CREATE TABLE Authors (Id INTEGER PRIMARY KEY, Name TEXT, ForeignAuthorId TEXT);
             CREATE TABLE Audiobooks (Id INTEGER PRIMARY KEY, AuthorId INTEGER, Title TEXT,
                 Language TEXT, Format TEXT, Asin TEXT, Narrator TEXT, Abridgement TEXT, Monitored INTEGER);
             CREATE TABLE AudioFiles (Id INTEGER PRIMARY KEY, AudiobookId INTEGER, Path TEXT, TrackNumber INTEGER);
             INSERT INTO Authors VALUES (4, 'Andy Weir', 'listen-auth-4');
             INSERT INTO Audiobooks VALUES
                 (1, 4, 'Project Hail Mary', 'eng', 'M4B', 'B08G9PRS1K', 'Ray Porter', 'Unabridged', 1);
             INSERT INTO AudioFiles VALUES
                 (1, 1, '/listen/phm/part01.mp3', 1),
                 (2, 1, '/listen/phm/part02.mp3', 2);",
        );

        let before = (
            snapshot_dir_state(&readarr_dir),
            snapshot_dir_state(&chaptarr_dir),
            snapshot_dir_state(&listenarr_dir),
        );

        let r_prev =
            book_app_snapshot_preview(BookHarvesterAppKind::Readarr, &readarr_db, "readarr-main")
                .unwrap();
        assert_eq!(r_prev["source_app"], "readarr");
        assert_eq!(r_prev["read_only"], true);
        assert_eq!(r_prev["files_moved"], 0);
        assert_eq!(r_prev["entry_count"], 3);
        let r_entries = r_prev["entries"].as_array().unwrap();
        assert_eq!(r_entries[0]["author_name"], "Ursula K. Le Guin");
        assert_eq!(r_entries[2]["narration"], "Rob Inglis");
        assert_eq!(r_entries[2]["abridgement"], "unabridged");
        assert_eq!(r_entries[2]["part_count"], 2);

        let c_prev = chaptarr_snapshot_preview(&chaptarr_db, "chaptarr-01").unwrap();
        assert_eq!(c_prev["source_app"], "chaptarr");
        assert_eq!(c_prev["entry_count"], 2);
        let c_entries = c_prev["entries"].as_array().unwrap();
        assert_eq!(c_entries[0]["author_name"], "Frank Herbert");
        assert_eq!(c_entries[0]["narration"], "Scott Brick");
        assert_eq!(c_entries[0]["abridgement"], "unabridged");
        assert_eq!(c_entries[0]["part_count"], 3);
        assert_eq!(c_entries[1]["narration"], "George Guidall");
        assert_eq!(c_entries[1]["abridgement"], "abridged");
        assert_eq!(c_entries[1]["part_count"], 1);

        let l_prev = listenarr_snapshot_preview(&listenarr_db, "listenarr-01").unwrap();
        assert_eq!(l_prev["source_app"], "listenarr");
        assert_eq!(l_prev["entry_count"], 1);
        let l_entries = l_prev["entries"].as_array().unwrap();
        assert_eq!(l_entries[0]["author_name"], "Andy Weir");
        assert_eq!(l_entries[0]["narration"], "Ray Porter");
        assert_eq!(l_entries[0]["abridgement"], "unabridged");
        assert_eq!(l_entries[0]["is_ebook"], false);
        assert_eq!(l_entries[0]["asin"], "B08G9PRS1K");
        assert_eq!(l_entries[0]["part_count"], 2);

        // Source directories must remain byte-for-byte untouched with zero sidecars created.
        assert_eq!(snapshot_dir_state(&readarr_dir), before.0);
        assert_eq!(snapshot_dir_state(&chaptarr_dir), before.1);
        assert_eq!(snapshot_dir_state(&listenarr_dir), before.2);

        // Symlink and non-SQLite header refusal enforced across Chaptarr & Listenarr too.
        #[cfg(unix)]
        {
            let link = root.path().join("chaptarr-link.db");
            std::os::unix::fs::symlink(&chaptarr_db, &link).unwrap();
            assert!(chaptarr_snapshot_preview(&link, "chaptarr-sym").is_err());
        }
        let bad_hdr = root.path().join("not-sqlite.db");
        std::fs::write(&bad_hdr, vec![0xAAu8; 256]).unwrap();
        assert!(listenarr_snapshot_preview(&bad_hdr, "listenarr-bad").is_err());
    }

    #[test]
    fn book_app_harvester_holds_nested_and_mixed_roots_unassigned_without_moving_files() {
        let root = TempDir::new().unwrap();
        let db_path = root.path().join("conflicted.db");
        write_sqlite_fixture(
            &db_path,
            "CREATE TABLE RootFolders (Id INTEGER PRIMARY KEY, Path TEXT);
             CREATE TABLE Books (Id INTEGER PRIMARY KEY, Title TEXT);
             CREATE TABLE Editions (Id INTEGER PRIMARY KEY, BookId INTEGER NOT NULL, Title TEXT,
                 Language TEXT, IsEbook INTEGER, Narration TEXT, RootFolderPath TEXT);
             CREATE TABLE BookFiles (Id INTEGER PRIMARY KEY, EditionId INTEGER, Path TEXT);
             INSERT INTO RootFolders VALUES
                 (1, '/media/reading'),
                 (2, '/media/reading/audiobooks'),
                 (3, '/media/mixed');
             INSERT INTO Books VALUES (1, 'Nested Work'), (2, 'Mixed Work');
             INSERT INTO Editions VALUES
                 (10, 1, 'Nested Ebook', 'eng', 1, NULL, '/media/reading'),
                 (11, 1, 'Nested Audio', 'eng', 0, 'Narrator One', '/media/reading/audiobooks'),
                 (20, 2, 'Mixed Ebook', 'eng', 1, NULL, '/media/mixed'),
                 (21, 2, 'Mixed Audio', 'eng', 0, 'Narrator Two', '/media/mixed');
             INSERT INTO BookFiles VALUES
                 (1, 10, '/media/reading/nested.epub'),
                 (2, 11, '/media/reading/audiobooks/nested.m4b'),
                 (3, 20, '/media/mixed/book.epub'),
                 (4, 21, '/media/mixed/book.m4b');",
        );

        let before = snapshot_dir_state(root.path());
        let preview = chaptarr_snapshot_preview(&db_path, "chaptarr-roots").unwrap();
        assert_eq!(preview["files_moved"], 0);
        assert_eq!(preview["root_folders"]["total"], 3);
        assert_eq!(preview["root_folders"]["held_unassigned"], 3);
        assert_eq!(preview["root_folders"]["held_editions"], 4);

        let assessments = preview["root_folders"]["assessments"].as_array().unwrap();
        assert_eq!(assessments[0]["status"], "held_nested_overlap");
        assert_eq!(assessments[0]["assigned"], false);
        assert_eq!(assessments[1]["status"], "held_nested_overlap");
        assert_eq!(assessments[1]["assigned"], false);
        assert_eq!(assessments[2]["status"], "held_mixed_media");
        assert_eq!(assessments[2]["assigned"], false);

        for entry in preview["entries"].as_array().unwrap() {
            assert_eq!(entry["root_assignment"], "held_unassigned");
            assert!(entry["root_hold_reason"].as_str().is_some());
        }
        assert_eq!(snapshot_dir_state(root.path()), before);
    }

    #[test]
    fn book_app_harvester_second_import_replay_is_idempotent_across_readarr_chaptarr_listenarr() {
        let root = TempDir::new().unwrap();
        let r_db = root.path().join("r.db");
        let c_db = root.path().join("c.db");
        let l_db = root.path().join("l.db");

        // Deliberately reuse Work ID = 1 and Edition ID = 10 across all three instances.
        write_sqlite_fixture(
            &r_db,
            "CREATE TABLE Books (Id INTEGER PRIMARY KEY, Title TEXT);
             CREATE TABLE Editions (Id INTEGER PRIMARY KEY, BookId INTEGER, Title TEXT, Language TEXT, IsEbook INTEGER, Isbn13 TEXT);
             INSERT INTO Books VALUES (1, 'Shared Work');
             INSERT INTO Editions VALUES (10, 1, 'Shared Work Ebook', 'eng', 1, '9780000000010');",
        );
        write_sqlite_fixture(
            &c_db,
            "CREATE TABLE Works (Id INTEGER PRIMARY KEY, Title TEXT);
             CREATE TABLE Editions (Id INTEGER PRIMARY KEY, WorkId INTEGER, Title TEXT, Language TEXT, IsEbook INTEGER, Asin TEXT, Narrator TEXT);
             INSERT INTO Works VALUES (1, 'Shared Work');
             INSERT INTO Editions VALUES (10, 1, 'Shared Work Chaptarr', 'eng', 0, 'B000000010', 'Narrator Alpha');",
        );
        write_sqlite_fixture(
            &l_db,
            "CREATE TABLE Audiobooks (Id INTEGER PRIMARY KEY, Title TEXT, Language TEXT, Asin TEXT, Narrator TEXT);
             INSERT INTO Audiobooks VALUES (1, 'Shared Work', 'eng', 'B000000011', 'Narrator Beta');",
        );

        let previews = [
            book_app_snapshot_preview(BookHarvesterAppKind::Readarr, &r_db, "inst-readarr")
                .unwrap(),
            chaptarr_snapshot_preview(&c_db, "inst-chaptarr").unwrap(),
            listenarr_snapshot_preview(&l_db, "inst-listenarr").unwrap(),
        ];

        let mut shadow = Connection::open_in_memory().unwrap();
        // Pass 1: inserts all 3 distinct per-instance editions with zero conflicts.
        for prev in &previews {
            let out = stage_edition_preview_to_shadow_catalog(&mut shadow, prev).unwrap();
            assert_eq!(out.inserted_editions, 1);
            assert_eq!(out.unchanged_editions, 0);
            assert_eq!(out.conflicts_held, 0);
        }

        // Pass 2: exact replay inserts 0 duplicate rows and 0 conflicts.
        for prev in &previews {
            let out = stage_edition_preview_to_shadow_catalog(&mut shadow, prev).unwrap();
            assert_eq!(out.inserted_editions, 0);
            assert_eq!(out.unchanged_editions, 1);
            assert_eq!(out.conflicts_held, 0);
        }

        let total_rows: i64 = shadow
            .query_row("SELECT COUNT(*) FROM shadow_readarr_editions", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(total_rows, 3);
    }
}
