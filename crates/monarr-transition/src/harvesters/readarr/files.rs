//! Read-only legacy `BookFiles` and explicit narrator evidence for Readarr P11-A previews.
//!
//! Only reads columns confirmed by `PRAGMA table_info`, maps files strictly by exact
//! `BookFiles.EditionId = Editions.Id`, never stores or logs private paths, and isolates
//! unlinked, unsupported, or conflicting evidence without assigning roots or matching by title.

use super::{int_at, table_columns, text_at, MAX_TEXT_CHARS, UNKNOWN};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const EBOOK_EXTENSIONS: &[&str] = &[
    "azw", "azw3", "azw4", "cbr", "cbz", "djvu", "epub", "fb2", "kfx", "lit", "lrf", "mobi", "pdb",
    "pdf", "rtf",
];

const AUDIOBOOK_EXTENSIONS: &[&str] = &[
    "aac", "aax", "aiff", "flac", "m4a", "m4b", "mp3", "oga", "ogg", "opus", "wav", "wma",
];

/// Recognized explicit narrator columns on `Editions` (excluding unverified `Narrator`).
pub(super) const EXPLICIT_EDITION_NARRATOR_COLUMNS: &[&str] =
    &["narration", "narratorname", "narratedby"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BookFilesSchemaStatus {
    Absent,
    Unsupported,
    Verified,
}

impl BookFilesSchemaStatus {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Unsupported => "unsupported",
            Self::Verified => "verified",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileEvidenceKind {
    None,
    Ebook,
    Audiobook,
    MixedConflicting,
    Unsupported,
}

impl FileEvidenceKind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Ebook => "ebook",
            Self::Audiobook => "audiobook",
            Self::MixedConflicting => "mixed_conflicting",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct EditionFileEvidence {
    pub ebook_files: usize,
    pub audiobook_files: usize,
    pub unsupported_files: usize,
    pub narrators: BTreeSet<String>,
}

const MAX_BOOK_FILES_SCAN: usize = 50_000;

#[derive(Debug)]
pub(super) struct BookFilesReport {
    pub schema_status: BookFilesSchemaStatus,
    pub has_narrator_column: bool,
    pub unlinked_files: usize,
    pub unsupported_files: usize,
    pub truncated: bool,
    pub by_edition: BTreeMap<i64, EditionFileEvidence>,
}

impl Default for BookFilesReport {
    fn default() -> Self {
        Self {
            schema_status: BookFilesSchemaStatus::Absent,
            has_narrator_column: false,
            unlinked_files: 0,
            unsupported_files: 0,
            truncated: false,
            by_edition: BTreeMap::new(),
        }
    }
}

pub(super) fn read_book_files_evidence(
    conn: &Connection,
) -> std::result::Result<BookFilesReport, String> {
    let cols = table_columns(conn, "BookFiles");
    if cols.is_empty() {
        return Ok(BookFilesReport::default());
    }

    let path_col = ["path", "relativepath"]
        .into_iter()
        .find(|c| cols.contains(*c));
    let narrator_col = ["narration", "narrator"]
        .into_iter()
        .find(|c| cols.contains(*c));

    if !cols.contains("id")
        || !cols.contains("editionid")
        || (path_col.is_none() && narrator_col.is_none())
    {
        return Ok(BookFilesReport {
            schema_status: BookFilesSchemaStatus::Unsupported,
            has_narrator_column: narrator_col.is_some(),
            ..BookFilesReport::default()
        });
    }

    let mut report = BookFilesReport {
        schema_status: BookFilesSchemaStatus::Verified,
        has_narrator_column: narrator_col.is_some(),
        ..BookFilesReport::default()
    };

    let path_expr = path_col.map_or_else(|| "NULL".to_string(), |c| format!("bf.{c}"));
    let narrator_expr = narrator_col.map_or_else(|| "NULL".to_string(), |c| format!("bf.{c}"));
    let sql = format!(
        "SELECT bf.editionid, {path_expr}, {narrator_expr}, e.id \
         FROM BookFiles bf \
         LEFT JOIN Editions e ON e.id = bf.editionid \
         ORDER BY bf.id \
         LIMIT {}",
        MAX_BOOK_FILES_SCAN + 1
    );

    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let mut seen_rows = 0usize;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        if seen_rows == MAX_BOOK_FILES_SCAN {
            report.truncated = true;
            break;
        }
        seen_rows += 1;
        let (Some(edition_id), Some(_)) = (int_at(row, 0), int_at(row, 3)) else {
            report.unlinked_files += 1;
            continue;
        };

        let entry = report.by_edition.entry(edition_id).or_default();
        if let Some(has_path) = classify_row_extension(row, 1, entry) {
            if !has_path {
                entry.unsupported_files += 1;
                report.unsupported_files += 1;
            }
        }
        if let Some(narrator) = text_at(row, 2) {
            let trimmed: String = narrator.chars().take(MAX_TEXT_CHARS).collect();
            if !trimmed.is_empty() {
                entry.narrators.insert(trimmed);
            }
        }
    }

    Ok(report)
}

/// Inspect only the file extension from a path column without retaining or logging the path.
/// Returns `None` when the column is `NULL` or empty, `Some(true)` for a recognized ebook or
/// audiobook extension, and `Some(false)` for an unsupported or missing extension.
fn classify_row_extension(
    row: &Row<'_>,
    idx: usize,
    entry: &mut EditionFileEvidence,
) -> Option<bool> {
    let raw = match row.get_ref(idx).ok()? {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok()?.trim(),
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) | ValueRef::Blob(_) => {
            return None
        }
    };
    if raw.is_empty() {
        return None;
    }

    let ext = Path::new(raw)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.trim().to_ascii_lowercase());

    match ext.as_deref() {
        Some(e) if EBOOK_EXTENSIONS.contains(&e) => {
            entry.ebook_files += 1;
            Some(true)
        }
        Some(e) if AUDIOBOOK_EXTENSIONS.contains(&e) => {
            entry.audiobook_files += 1;
            Some(true)
        }
        _ => Some(false),
    }
}

/// Resolve edition narration and file-evidence classification from `IsEbook`, optional explicit
/// edition narrator, and exact-ID-mapped `BookFiles` evidence.
pub(super) fn resolve_edition_narration(
    is_ebook: Option<bool>,
    explicit_edition_narrator: Option<&str>,
    file_evidence: Option<&EditionFileEvidence>,
) -> (FileEvidenceKind, String) {
    let ebook_files = file_evidence.map_or(0, |f| f.ebook_files);
    let audiobook_files = file_evidence.map_or(0, |f| f.audiobook_files);
    let unsupported_files = file_evidence.map_or(0, |f| f.unsupported_files);

    let mut narrators = BTreeSet::new();
    if let Some(n) = explicit_edition_narrator
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        narrators.insert(n.to_string());
    }
    if let Some(f) = file_evidence {
        for n in &f.narrators {
            narrators.insert(n.clone());
        }
    }

    let mixed_media = ((is_ebook == Some(true) || ebook_files > 0) && audiobook_files > 0)
        || (is_ebook == Some(false) && ebook_files > 0);
    let conflicting_narrator = narrators.len() > 1
        || ((is_ebook == Some(true) || ebook_files > 0) && !narrators.is_empty());

    if mixed_media || conflicting_narrator {
        return (FileEvidenceKind::MixedConflicting, UNKNOWN.to_string());
    }

    if is_ebook == Some(true) || ebook_files > 0 {
        let kind = if ebook_files > 0 {
            FileEvidenceKind::Ebook
        } else {
            FileEvidenceKind::None
        };
        return (kind, "not_applicable".to_string());
    }

    let kind = if audiobook_files > 0 {
        FileEvidenceKind::Audiobook
    } else if unsupported_files > 0 {
        FileEvidenceKind::Unsupported
    } else {
        FileEvidenceKind::None
    };

    let narration = narrators
        .into_iter()
        .next()
        .unwrap_or_else(|| UNKNOWN.to_string());
    (kind, narration)
}
