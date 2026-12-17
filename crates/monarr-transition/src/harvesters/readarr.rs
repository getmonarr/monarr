//! Read-only Readarr work, edition, file-evidence and narration preview for P11-A.
//!
//! Monarr ships no reference Readarr schema, so this preview reads only columns confirmed by
//! `PRAGMA table_info` on the snapshot. Missing columns stay `unknown` instead of being inferred.
//! Optional legacy `BookFiles` and recognized explicit narrator columns are mapped strictly by
//! exact edition ID; unlinked, unsupported, or conflicting evidence is isolated without
//! assigning roots or matching by title. Entries are keyed by stable source instance, local work
//! ID, local edition ID and language, and nothing is written back to the source.

mod files;
#[allow(dead_code)]
pub mod variants;

#[allow(unused_imports)]
pub use variants::{
    book_app_snapshot_preview, chaptarr_snapshot_preview, listenarr_snapshot_preview,
    BookHarvesterAppKind, RootAssignmentStatus, RootFolderAssessment,
};

use super::{
    bounded_slot_fragment, ensure_disposable_staging_conn_safe, ensure_snapshot_disk_headroom,
    sqlite_sidecar_path, table_columns, write_staging_purpose_marker, HarvestOutput,
    MAX_SNAPSHOT_DB_BYTES,
};
use crate::types::DiscoveredApp;
use files::{
    read_book_files_evidence, resolve_edition_narration, BookFilesReport, BookFilesSchemaStatus,
    FileEvidenceKind, EXPLICIT_EDITION_NARRATOR_COLUMNS,
};
use monarr_core::{MonarrError, Result};
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::{ErrorKind, Read};
use std::path::Path;
use tempfile::TempDir;

/// `DiscoveredApp::metadata` key holding the preview.
pub(crate) const PREVIEW_METADATA_KEY: &str = "readarr_edition_preview";
const PREVIEW_SCHEMA: &str = "monarr.readarr.edition-preview.v1";
/// Upper bound on edition rows read from one snapshot.
pub(crate) const MAX_PREVIEW_EDITIONS: usize = 5_000;
const MAX_TEXT_CHARS: usize = 256;
const MAX_SOURCE_INSTANCE_LEN: usize = 64;
const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const MIN_SQLITE_DB_BYTES: u64 = 100;
const UNKNOWN: &str = "unknown";
const RESOLVED: &str = "resolved";
const UNRESOLVED: &str = "unresolved";

const SHADOW_CATALOG_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS shadow_readarr_editions (
        entry_key TEXT PRIMARY KEY,
        source_instance TEXT NOT NULL,
        source_work_id INTEGER NOT NULL,
        source_edition_id INTEGER NOT NULL,
        language_key TEXT NOT NULL,
        language TEXT,
        narration TEXT NOT NULL,
        resolution_status TEXT NOT NULL,
        work_present INTEGER NOT NULL,
        foreign_work_id TEXT,
        work_title TEXT,
        foreign_edition_id TEXT,
        edition_title TEXT,
        format TEXT,
        is_ebook INTEGER,
        monitored INTEGER,
        isbn13 TEXT,
        asin TEXT,
        entry_json TEXT NOT NULL,
        UNIQUE (source_instance, source_work_id, source_edition_id, language_key)
    );
    CREATE TABLE IF NOT EXISTS shadow_readarr_conflicts (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        entry_key TEXT NOT NULL,
        source_instance TEXT NOT NULL,
        source_work_id INTEGER NOT NULL,
        source_edition_id INTEGER NOT NULL,
        language_key TEXT NOT NULL,
        reason TEXT NOT NULL,
        existing_entry_json TEXT NOT NULL,
        incoming_entry_json TEXT NOT NULL,
        UNIQUE (entry_key, incoming_entry_json)
    );
";

/// Counts from staging a validated Readarr edition preview into a disposable SQLite shadow catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReadarrShadowStageOutcome {
    pub source_instance: String,
    pub total_entries: usize,
    pub inserted_editions: usize,
    pub unchanged_editions: usize,
    pub conflicts_held: usize,
    pub unresolved_editions: usize,
}

// Optional columns, each read only when `PRAGMA table_info` lists it. Order fixes SELECT positions.
const BOOK_COLUMNS: [(&str, &str); 2] = [
    ("foreignbookid", "foreign_work_id"),
    ("title", "work_title"),
];
const EDITION_COLUMNS: [(&str, &str); 8] = [
    ("foreigneditionid", "foreign_edition_id"),
    ("title", "edition_title"),
    ("language", "language"),
    ("format", "format"),
    ("isebook", "is_ebook"),
    ("monitored", "monitored"),
    ("isbn13", "isbn13"),
    ("asin", "asin"),
];
const BOOL_COLUMNS: [&str; 2] = ["isebook", "monitored"];
const FIRST_BOOK_COLUMN: usize = 3;
const FIRST_EDITION_COLUMN: usize = FIRST_BOOK_COLUMN + BOOK_COLUMNS.len();

#[derive(Default)]
struct PreviewRows {
    entries: Vec<Value>,
    works: BTreeSet<i64>,
    total: i64,
    skipped_rows: usize,
    duplicate_keys: usize,
    truncated: bool,
    linked_editions: usize,
    ebook_editions: usize,
    audiobook_editions: usize,
    mixed_conflicting_editions: usize,
    unsupported_files: usize,
    unlinked_files: usize,
}

/// Attach the bounded edition preview to a Readarr app harvested from a read-only snapshot.
pub(super) fn attach_edition_preview(
    app: &mut DiscoveredApp,
    conn: &Connection,
    out: &mut HarvestOutput,
) {
    let (preview, warning) = build_edition_preview(app, conn, MAX_PREVIEW_EDITIONS);
    if let Some(warning) = warning {
        out.warnings.push(format!("{} {warning}", app.name));
    }
    app.metadata
        .insert(PREVIEW_METADATA_KEY.to_string(), preview);
}

/// Build a Readarr edition preview directly from a strictly detached, read-only SQLite snapshot
/// file using an explicit stable `source_instance` label and no config directory.
///
/// Rejects invalid source labels, symlinks, non-regular/missing/oversized/truncated files, and any
/// SQLite sidecar files (`-wal`, `-shm`, `-journal`). Copies the snapshot into an isolated
/// temporary directory before opening it read-only (`PRAGMA query_only = ON`, `PRAGMA quick_check(1)`),
/// and fails closed on unverified schemas, query errors, or truncated previews.
pub fn readarr_snapshot_preview(snapshot: &Path, source_instance: &str) -> Result<Value> {
    validate_source_instance_label(source_instance)?;
    let (_tmp, conn) = open_detached_readonly_snapshot(snapshot)?;
    let (preview, _warning) = build_edition_preview_for_instance(
        source_instance,
        "explicit_source_instance",
        source_instance,
        &conn,
        MAX_PREVIEW_EDITIONS,
    );

    let status = preview
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if status != "ok" {
        let reason = preview
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("Readarr snapshot preview failed");
        return Err(MonarrError::Policy(format!(
            "Readarr snapshot preview {status}: {reason}"
        )));
    }
    if preview.get("truncated").and_then(Value::as_bool) != Some(false) {
        return Err(MonarrError::Policy(
            "Readarr snapshot preview truncated at edition limit".to_string(),
        ));
    }

    Ok(preview)
}

fn validate_source_instance_label(source_instance: &str) -> Result<()> {
    let valid_len = (1..=MAX_SOURCE_INSTANCE_LEN).contains(&source_instance.len());
    let valid_chars = source_instance
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid_len || !valid_chars {
        return Err(MonarrError::Policy(
            "source_instance must be 1-64 ASCII alphanumeric, '_' or '-' characters".to_string(),
        ));
    }
    Ok(())
}

fn open_detached_readonly_snapshot(snapshot: &Path) -> Result<(TempDir, Connection)> {
    if snapshot.as_os_str().is_empty() {
        return Err(MonarrError::Policy(
            "Readarr snapshot path must not be empty".to_string(),
        ));
    }

    let meta = match std::fs::symlink_metadata(snapshot) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(MonarrError::NotFound(
                "Readarr snapshot file not found".to_string(),
            ));
        }
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() {
        return Err(MonarrError::Policy(
            "refusing symlinked Readarr snapshot file".to_string(),
        ));
    }
    if !meta.file_type().is_file() {
        return Err(MonarrError::Policy(
            "Readarr snapshot path must be a regular file".to_string(),
        ));
    }

    let expected_len = meta.len();
    if expected_len < MIN_SQLITE_DB_BYTES {
        return Err(MonarrError::Parse(
            "Readarr snapshot file is empty or truncated".to_string(),
        ));
    }
    if expected_len > MAX_SNAPSHOT_DB_BYTES {
        return Err(MonarrError::Parse(
            "Readarr snapshot file exceeds 512 MiB cap".to_string(),
        ));
    }

    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sqlite_sidecar_path(snapshot, suffix);
        match std::fs::symlink_metadata(&sidecar) {
            Ok(_) => {
                return Err(MonarrError::Policy(format!(
                    "refusing non-detached Readarr snapshot with '{suffix}' sidecar"
                )));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }

    let tmp = TempDir::new()?;
    ensure_snapshot_disk_headroom(tmp.path(), expected_len)?;
    let dst_db = tmp.path().join("snapshot.db");

    {
        let src_file = std::fs::File::open(snapshot)?;
        let mut bounded_reader = src_file.take(MAX_SNAPSHOT_DB_BYTES.saturating_add(1));
        let mut dst_file = std::fs::File::create(&dst_db)?;
        let copied = std::io::copy(&mut bounded_reader, &mut dst_file)?;
        if copied != expected_len
            || !(MIN_SQLITE_DB_BYTES..=MAX_SNAPSHOT_DB_BYTES).contains(&copied)
        {
            return Err(MonarrError::Parse(
                "Readarr snapshot size changed or was truncated during isolated copy".to_string(),
            ));
        }
    }

    let mut header = [0u8; 16];
    std::fs::File::open(&dst_db)?.read_exact(&mut header)?;
    if &header != SQLITE_HEADER_MAGIC {
        return Err(MonarrError::Parse(
            "Readarr snapshot is not a valid SQLite database".to_string(),
        ));
    }

    let conn = Connection::open_with_flags(
        &dst_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| MonarrError::Database(format!("open isolated Readarr snapshot: {e}")))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|e| MonarrError::Database(format!("snapshot query_only failed: {e}")))?;

    let mut stmt = conn
        .prepare("PRAGMA quick_check(1)")
        .map_err(|e| MonarrError::Database(format!("snapshot quick_check prepare failed: {e}")))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| MonarrError::Database(format!("snapshot quick_check query failed: {e}")))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| MonarrError::Database(format!("snapshot quick_check read failed: {e}")))?;
    if rows.len() != 1 || rows[0] != "ok" {
        return Err(MonarrError::Database(
            "Readarr snapshot failed PRAGMA quick_check(1)".to_string(),
        ));
    }
    drop(stmt);

    Ok((tmp, conn))
}

fn build_edition_preview(
    app: &DiscoveredApp,
    conn: &Connection,
    limit: usize,
) -> (Value, Option<String>) {
    let (source_instance, basis) = stable_source_instance(app);
    build_edition_preview_for_instance(&source_instance, basis, &app.id, conn, limit)
}

fn build_edition_preview_for_instance(
    source_instance: &str,
    basis: &str,
    source_app_id: &str,
    conn: &Connection,
    limit: usize,
) -> (Value, Option<String>) {
    let book_cols = table_columns(conn, "Books");
    let edition_cols = table_columns(conn, "Editions");
    let edition_narrator_col = EXPLICIT_EDITION_NARRATOR_COLUMNS
        .iter()
        .copied()
        .find(|c| edition_cols.contains(*c));

    let verified =
        book_cols.contains("id") && edition_cols.contains("id") && edition_cols.contains("bookid");
    let book_files = if verified {
        read_book_files_evidence(conn)
    } else {
        Ok(BookFilesReport::default())
    };

    let mut columns = Map::new();
    for (column, field) in BOOK_COLUMNS {
        columns.insert(field.into(), json!(column_status(&book_cols, column)));
    }
    for (column, field) in EDITION_COLUMNS {
        columns.insert(field.into(), json!(column_status(&edition_cols, column)));
    }

    let (book_files_status, has_verified_narrator) = match &book_files {
        Ok(report) => (
            report.schema_status.as_str(),
            edition_narrator_col.is_some()
                || (report.schema_status == BookFilesSchemaStatus::Verified
                    && report.has_narrator_column),
        ),
        Err(_) => (
            BookFilesSchemaStatus::Unsupported.as_str(),
            edition_narrator_col.is_some(),
        ),
    };
    columns.insert(
        "narrator".into(),
        json!(if has_verified_narrator {
            "verified"
        } else {
            "unsupported"
        }),
    );
    columns.insert("book_files".into(), json!(book_files_status));

    let result = if verified {
        match book_files {
            Ok(report) => read_entries(
                conn,
                source_instance,
                &book_cols,
                &edition_cols,
                edition_narrator_col,
                &report,
                limit,
            ),
            Err(err) => Err(err),
        }
    } else {
        Err("snapshot lacks verified Books.Id, Editions.Id and Editions.BookId columns".into())
    };

    let (status, reason, rows) = match result {
        Ok(rows) => ("ok", None, rows),
        Err(reason) if verified => ("error", Some(reason), PreviewRows::default()),
        Err(reason) => ("unsupported", Some(reason), PreviewRows::default()),
    };
    let warning = match (&reason, rows.truncated) {
        (Some(reason), _) => Some(format!("Readarr edition preview {status}: {reason}")),
        (None, true) => Some(format!(
            "Readarr edition preview truncated at {limit} of {} editions",
            rows.total
        )),
        (None, false) => None,
    };
    let preview = json!({
        "schema": PREVIEW_SCHEMA,
        "status": status,
        "reason": reason,
        "source_instance": source_instance,
        "source_instance_basis": basis,
        "source_app_id": source_app_id,
        "read_only": true,
        "row_limit": limit,
        "source_edition_count": rows.total,
        "entry_count": rows.entries.len(),
        "work_count": rows.works.len(),
        "truncated": rows.truncated,
        "skipped_rows": rows.skipped_rows,
        "duplicate_keys": rows.duplicate_keys,
        "columns": columns,
        "file_evidence": {
            "status": book_files_status,
            "linked_editions": rows.linked_editions,
            "ebook_editions": rows.ebook_editions,
            "audiobook_editions": rows.audiobook_editions,
            "mixed_conflicting_editions": rows.mixed_conflicting_editions,
            "unsupported_files": rows.unsupported_files,
            "unlinked_files": rows.unlinked_files,
        },
        "entries": rows.entries,
    });
    (preview, warning)
}

fn read_entries(
    conn: &Connection,
    source_instance: &str,
    book_cols: &BTreeSet<String>,
    edition_cols: &BTreeSet<String>,
    edition_narrator_col: Option<&str>,
    book_files: &BookFilesReport,
    limit: usize,
) -> std::result::Result<PreviewRows, String> {
    let pick = |alias: &str, cols: &BTreeSet<String>, column: &str| {
        if cols.contains(column) {
            format!("{alias}.{column}")
        } else {
            "NULL".to_string()
        }
    };
    let mut select = vec![
        "e.id".to_string(),
        "e.bookid".to_string(),
        "b.id".to_string(),
    ];
    select.extend(BOOK_COLUMNS.iter().map(|(c, _)| pick("b", book_cols, c)));
    select.extend(
        EDITION_COLUMNS
            .iter()
            .map(|(c, _)| pick("e", edition_cols, c)),
    );
    select.push(edition_narrator_col.map_or_else(|| "NULL".to_string(), |c| format!("e.{c}")));
    // Monitored editions first so truncation keeps wanted editions. Ties stay deterministic.
    let monitored_first = if edition_cols.contains("monitored") {
        "COALESCE(e.monitored, 0) DESC, "
    } else {
        ""
    };
    let sql = format!(
        "SELECT {} FROM Editions e LEFT JOIN Books b ON b.id = e.bookid \
         ORDER BY {monitored_first}e.bookid, e.id LIMIT ?1",
        select.join(", ")
    );
    let fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);

    let mut rows_out = PreviewRows {
        total: conn
            .query_row("SELECT COUNT(*) FROM Editions", [], |r| r.get::<_, i64>(0))
            .map_err(|e| e.to_string())?,
        unsupported_files: book_files.unsupported_files,
        unlinked_files: book_files.unlinked_files,
        ..PreviewRows::default()
    };
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let mut rows = stmt.query([fetch]).map_err(|e| e.to_string())?;
    let mut keys = BTreeSet::new();
    let mut read = 0usize;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        if read == limit {
            rows_out.truncated = true;
            break;
        }
        read += 1;
        let (Some(edition_id), Some(work_id)) = (int_at(row, 0), int_at(row, 1)) else {
            rows_out.skipped_rows += 1;
            continue;
        };

        let mut entry = Map::new();
        for (offset, (_, field)) in BOOK_COLUMNS.iter().enumerate() {
            entry.insert(
                (*field).into(),
                json!(text_at(row, FIRST_BOOK_COLUMN + offset)),
            );
        }
        for (offset, (column, field)) in EDITION_COLUMNS.iter().enumerate() {
            let idx = FIRST_EDITION_COLUMN + offset;
            let value = if BOOL_COLUMNS.contains(column) {
                json!(int_at(row, idx).map(|v| v != 0))
            } else {
                json!(text_at(row, idx))
            };
            entry.insert((*field).into(), value);
        }

        let language_key = entry
            .get("language")
            .and_then(Value::as_str)
            .map_or_else(|| UNKNOWN.to_string(), |l| bounded_slot_fragment(l, 32));
        let key =
            format!("{source_instance}/work/{work_id}/edition/{edition_id}/lang/{language_key}");
        if !keys.insert(key.clone()) {
            rows_out.duplicate_keys += 1;
            continue;
        }
        let is_ebook = entry.get("is_ebook").and_then(Value::as_bool);
        let explicit_edition_narrator = text_at(row, FIRST_EDITION_COLUMN + EDITION_COLUMNS.len());
        let file_ev = book_files.by_edition.get(&edition_id);
        if file_ev.is_some() {
            rows_out.linked_editions += 1;
        }
        let (ev_kind, narration) =
            resolve_edition_narration(is_ebook, explicit_edition_narrator.as_deref(), file_ev);
        match ev_kind {
            FileEvidenceKind::Ebook => rows_out.ebook_editions += 1,
            FileEvidenceKind::Audiobook => rows_out.audiobook_editions += 1,
            FileEvidenceKind::MixedConflicting => rows_out.mixed_conflicting_editions += 1,
            FileEvidenceKind::None | FileEvidenceKind::Unsupported => {}
        }
        entry.insert("key".into(), json!(key));
        entry.insert("source_work_id".into(), json!(work_id));
        entry.insert("source_edition_id".into(), json!(edition_id));
        entry.insert("work_present".into(), json!(int_at(row, 2).is_some()));
        entry.insert("narration".into(), json!(narration));
        entry.insert("file_evidence".into(), json!(ev_kind.as_str()));
        rows_out.works.insert(work_id);
        rows_out.entries.push(Value::Object(entry));
    }
    Ok(rows_out)
}

struct ValidatedPreview<'a> {
    source_instance: String,
    entries: Vec<(ValidatedEntry, &'a Value)>,
}

struct ValidatedEntry {
    key: String,
    source_work_id: i64,
    source_edition_id: i64,
    language_key: String,
    language: Option<String>,
    narration: String,
    resolution_status: &'static str,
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

/// Offline step: stage the validated `readarr_edition_preview` attached to `app` into a
/// caller-provided disposable SQLite shadow catalog inside a single transaction.
///
/// Never opens any source database for write and never touches the daemon DB or production
/// migrations.
pub fn stage_app_edition_preview_to_shadow_catalog(
    shadow_conn: &mut Connection,
    app: &DiscoveredApp,
) -> Result<ReadarrShadowStageOutcome> {
    let preview = app.metadata.get(PREVIEW_METADATA_KEY).ok_or_else(|| {
        MonarrError::NotFound(format!(
            "discovered app '{}' has no '{}' metadata preview",
            app.id, PREVIEW_METADATA_KEY
        ))
    })?;
    stage_edition_preview_to_shadow_catalog(shadow_conn, preview)
}

/// Offline step: stage a validated Readarr edition preview JSON payload into a caller-provided
/// disposable SQLite shadow catalog inside a single transaction.
///
/// Preserves identity per source instance, work, edition, and language; keeps missing language,
/// missing narration, or missing work rows `unresolved`; treats exact replays as idempotent; and
/// holds conflicting payloads in `shadow_readarr_conflicts` without overwriting known editions.
pub fn stage_edition_preview_to_shadow_catalog(
    shadow_conn: &mut Connection,
    preview: &Value,
) -> Result<ReadarrShadowStageOutcome> {
    let validated = parse_validated_preview(preview)?;
    ensure_disposable_staging_conn_safe(shadow_conn)?;
    let total_entries = validated.entries.len();

    let tx = shadow_conn.transaction().map_err(|e| {
        MonarrError::Database(format!("begin Readarr shadow catalog transaction: {e}"))
    })?;
    write_staging_purpose_marker(&tx)?;
    tx.execute_batch(SHADOW_CATALOG_SCHEMA).map_err(|e| {
        MonarrError::Database(format!("initialize Readarr shadow catalog schema: {e}"))
    })?;

    let mut outcome = ReadarrShadowStageOutcome {
        source_instance: validated.source_instance.clone(),
        total_entries,
        inserted_editions: 0,
        unchanged_editions: 0,
        conflicts_held: 0,
        unresolved_editions: 0,
    };

    for (entry, raw_entry) in &validated.entries {
        if entry.resolution_status == UNRESOLVED {
            outcome.unresolved_editions += 1;
        }
        let existing_json: Option<String> = tx
            .query_row(
                "SELECT entry_json FROM shadow_readarr_editions WHERE entry_key = ?1",
                params![&entry.key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| {
                MonarrError::Database(format!(
                    "query Readarr shadow catalog for '{}': {e}",
                    entry.key
                ))
            })?;

        if let Some(existing_json) = existing_json {
            let existing_value: Value = serde_json::from_str(&existing_json).map_err(|e| {
                MonarrError::Parse(format!(
                    "parse existing Readarr shadow entry '{}': {e}",
                    entry.key
                ))
            })?;
            if existing_value == **raw_entry {
                outcome.unchanged_editions += 1;
            } else {
                tx.execute(
                    "INSERT OR IGNORE INTO shadow_readarr_conflicts (
                        entry_key, source_instance, source_work_id, source_edition_id,
                        language_key, reason, existing_entry_json, incoming_entry_json
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        &entry.key,
                        &validated.source_instance,
                        entry.source_work_id,
                        entry.source_edition_id,
                        &entry.language_key,
                        "conflicting edition payload for existing source edition key",
                        &existing_json,
                        &entry.entry_json,
                    ],
                )
                .map_err(|e| {
                    MonarrError::Database(format!(
                        "record Readarr shadow conflict for '{}': {e}",
                        entry.key
                    ))
                })?;
                outcome.conflicts_held += 1;
            }
            continue;
        }

        tx.execute(
            "INSERT INTO shadow_readarr_editions (
                entry_key, source_instance, source_work_id, source_edition_id,
                language_key, language, narration, resolution_status, work_present,
                foreign_work_id, work_title, foreign_edition_id, edition_title,
                format, is_ebook, monitored, isbn13, asin, entry_json
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19
            )",
            params![
                &entry.key,
                &validated.source_instance,
                entry.source_work_id,
                entry.source_edition_id,
                &entry.language_key,
                entry.language.as_deref(),
                &entry.narration,
                entry.resolution_status,
                i64::from(entry.work_present),
                entry.foreign_work_id.as_deref(),
                entry.work_title.as_deref(),
                entry.foreign_edition_id.as_deref(),
                entry.edition_title.as_deref(),
                entry.format.as_deref(),
                entry.is_ebook.map(i64::from),
                entry.monitored.map(i64::from),
                entry.isbn13.as_deref(),
                entry.asin.as_deref(),
                &entry.entry_json,
            ],
        )
        .map_err(|e| {
            MonarrError::Database(format!(
                "insert Readarr shadow edition '{}': {e}",
                entry.key
            ))
        })?;
        outcome.inserted_editions += 1;
    }

    tx.commit().map_err(|e| {
        MonarrError::Database(format!("commit Readarr shadow catalog transaction: {e}"))
    })?;
    Ok(outcome)
}

fn parse_validated_preview<'a>(preview: &'a Value) -> Result<ValidatedPreview<'a>> {
    let obj = preview.as_object().ok_or_else(|| {
        MonarrError::Parse("Readarr edition preview must be a JSON object".into())
    })?;
    let schema = req_str_field(obj, "schema")?;
    if schema != PREVIEW_SCHEMA {
        return Err(MonarrError::Policy(format!(
            "unsupported Readarr edition preview schema '{schema}'"
        )));
    }
    if !req_bool_field(obj, "read_only")? {
        return Err(MonarrError::Policy(
            "Readarr edition preview must declare read_only = true".into(),
        ));
    }
    let status = req_str_field(obj, "status")?;
    if status != "ok" {
        let reason = obj
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("preview status is not ok");
        return Err(MonarrError::Policy(format!(
            "refusing to stage Readarr edition preview with status '{status}': {reason}"
        )));
    }
    let source_instance = req_str_field(obj, "source_instance")?;
    let raw_entries = obj
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            MonarrError::Parse("Readarr edition preview missing 'entries' array".into())
        })?;

    let mut entries = Vec::with_capacity(raw_entries.len());
    for raw_entry in raw_entries {
        entries.push((
            parse_validated_entry(&source_instance, raw_entry)?,
            raw_entry,
        ));
    }
    Ok(ValidatedPreview {
        source_instance,
        entries,
    })
}

fn parse_validated_entry(source_instance: &str, raw_entry: &Value) -> Result<ValidatedEntry> {
    let obj = raw_entry.as_object().ok_or_else(|| {
        MonarrError::Parse("Readarr edition preview entry must be a JSON object".into())
    })?;
    let key = req_str_field(obj, "key")?;
    let source_work_id = req_i64_field(obj, "source_work_id")?;
    let source_edition_id = req_i64_field(obj, "source_edition_id")?;
    let work_present = req_bool_field(obj, "work_present")?;
    let narration = req_str_field(obj, "narration")?;
    let language = opt_str_field(obj, "language")?;
    let language_key = language
        .as_deref()
        .map_or_else(|| UNKNOWN.to_string(), |l| bounded_slot_fragment(l, 32));
    let expected_key = format!(
        "{source_instance}/work/{source_work_id}/edition/{source_edition_id}/lang/{language_key}"
    );
    if key != expected_key {
        return Err(MonarrError::Policy(format!(
            "Readarr edition preview entry key '{key}' does not match expected '{expected_key}'"
        )));
    }

    let resolution_status = if language.is_none() || narration == UNKNOWN || !work_present {
        UNRESOLVED
    } else {
        RESOLVED
    };
    let entry_json = serde_json::to_string(raw_entry)
        .map_err(|e| MonarrError::Parse(format!("serialize Readarr preview entry '{key}': {e}")))?;

    Ok(ValidatedEntry {
        key,
        source_work_id,
        source_edition_id,
        language_key,
        language,
        narration,
        resolution_status,
        work_present,
        foreign_work_id: opt_str_field(obj, "foreign_work_id")?,
        work_title: opt_str_field(obj, "work_title")?,
        foreign_edition_id: opt_str_field(obj, "foreign_edition_id")?,
        edition_title: opt_str_field(obj, "edition_title")?,
        format: opt_str_field(obj, "format")?,
        is_ebook: opt_bool_field(obj, "is_ebook")?,
        monitored: opt_bool_field(obj, "monitored")?,
        isbn13: opt_str_field(obj, "isbn13")?,
        asin: opt_str_field(obj, "asin")?,
        entry_json,
    })
}

fn req_str_field(obj: &Map<String, Value>, field: &str) -> Result<String> {
    obj.get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| MonarrError::Parse(format!("Readarr preview missing string '{field}'")))
}

fn req_i64_field(obj: &Map<String, Value>, field: &str) -> Result<i64> {
    obj.get(field)
        .and_then(Value::as_i64)
        .ok_or_else(|| MonarrError::Parse(format!("Readarr preview missing integer '{field}'")))
}

fn req_bool_field(obj: &Map<String, Value>, field: &str) -> Result<bool> {
    obj.get(field)
        .and_then(Value::as_bool)
        .ok_or_else(|| MonarrError::Parse(format!("Readarr preview missing boolean '{field}'")))
}

fn opt_str_field(obj: &Map<String, Value>, field: &str) -> Result<Option<String>> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
        }
        Some(_) => Err(MonarrError::Parse(format!(
            "Readarr preview field '{field}' must be string or null"
        ))),
    }
}

fn opt_bool_field(obj: &Map<String, Value>, field: &str) -> Result<Option<bool>> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(MonarrError::Parse(format!(
            "Readarr preview field '{field}' must be boolean or null"
        ))),
    }
}

/// Identity for one Readarr instance that survives rediscovery. Discovery IDs depend on scan
/// order, so the canonical database path is hashed instead. API keys are never used.
fn stable_source_instance(app: &DiscoveredApp) -> (String, &'static str) {
    let kind = app.kind.as_str();
    let (basis, label) = match (app.db_file.as_deref(), app.config_dir.as_deref()) {
        (Some(db), _) => (db, "db_path"),
        (None, Some(dir)) => (dir, "config_dir"),
        (None, None) => {
            return (
                format!("{kind}-app-{}", bounded_slot_fragment(&app.id, 48)),
                "app_id",
            )
        }
    };
    let canonical = std::fs::canonicalize(basis).unwrap_or_else(|_| basis.to_path_buf());
    let digest = fnv1a64(canonical.to_string_lossy().as_bytes());
    (format!("{kind}-{digest:016x}"), label)
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn column_status(cols: &BTreeSet<String>, column: &str) -> &'static str {
    if cols.contains(column) {
        "verified"
    } else {
        UNKNOWN
    }
}

fn text_at(row: &Row<'_>, idx: usize) -> Option<String> {
    let raw = match row.get_ref(idx).ok()? {
        ValueRef::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        ValueRef::Integer(v) => v.to_string(),
        ValueRef::Real(v) => v.to_string(),
        ValueRef::Null | ValueRef::Blob(_) => return None,
    };
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.chars().take(MAX_TEXT_CHARS).collect())
}

fn int_at(row: &Row<'_>, idx: usize) -> Option<i64> {
    match row.get_ref(idx).ok()? {
        ValueRef::Integer(v) => Some(v),
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok()?.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harvesters::{harvest_servarr, CrossSecretHint};
    use crate::types::{AuthHarvestStatus, DiscoverySource, UpstreamAppKind};
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    // Fixture-only schemas built from the probed column subset. They do not claim that any
    // Readarr release ships exactly these columns.
    const EBOOK_FIXTURE: &str = "
        CREATE TABLE Books (Id INTEGER PRIMARY KEY, ForeignBookId TEXT, Title TEXT);
        CREATE TABLE Editions (Id INTEGER PRIMARY KEY, BookId INTEGER NOT NULL,
            ForeignEditionId TEXT, Title TEXT, Language TEXT, Format TEXT, IsEbook INTEGER,
            Isbn13 TEXT, Asin TEXT);
        INSERT INTO Books VALUES (1, 'gr-100', 'Shared Title'), (2, 'gr-200', 'Shared Title');
        INSERT INTO Editions VALUES
            (10, 1, 'ed-10', 'Shared Title', 'eng', 'Kindle Edition', 1, '9780000000001', NULL),
            (11, 1, 'ed-11', 'Geteilter Titel', 'ger', 'Kindle Edition', 1, '9780000000002', NULL),
            (12, 2, 'ed-12', 'Shared Title', 'eng', 'Kindle Edition', 1, NULL, NULL);";
    // Reduced schema without Language. Work 1 and editions 10 to 12 deliberately reuse IDs.
    const AUDIO_FIXTURE: &str = "
        CREATE TABLE Books (Id INTEGER PRIMARY KEY, ForeignBookId TEXT, Title TEXT);
        CREATE TABLE Editions (Id INTEGER PRIMARY KEY, BookId INTEGER NOT NULL,
            ForeignEditionId TEXT, Title TEXT, Format TEXT, IsEbook INTEGER, Asin TEXT);
        INSERT INTO Books VALUES (1, 'gr-100', 'Shared Title');
        INSERT INTO Editions VALUES
            (10, 1, 'ed-a1', 'Shared Title', 'Audible Audio', 0, 'B000000001'),
            (11, 1, 'ed-a2', 'Shared Title', 'Audible Audio', 0, 'B000000002'),
            (12, 99, 'ed-a3', 'Orphan', 'Audible Audio', 0, NULL);";

    fn fixture_dir(root: &Path, name: &str, sql: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        Connection::open(dir.join("readarr.db"))
            .unwrap()
            .execute_batch(sql)
            .unwrap();
        dir
    }

    fn readarr_app(id: &str, config_dir: Option<PathBuf>) -> DiscoveredApp {
        let kind = UpstreamAppKind::Readarr;
        DiscoveredApp {
            id: id.to_string(),
            kind,
            name: format!("Readarr {id}"),
            family: kind.family(),
            sources: vec![DiscoverySource::LocalFilesystem],
            url: None,
            candidate_urls: Vec::new(),
            url_base: None,
            port: None,
            reachable: false,
            container_id: None,
            container_name: None,
            container_image: None,
            container_running: None,
            compose_file: None,
            compose_service: None,
            unraid_template: None,
            config_dir,
            config_file: None,
            db_file: None,
            mounts: Vec::new(),
            root_folders: Vec::new(),
            download_dirs: Vec::new(),
            username: None,
            vault_slots: Vec::new(),
            auth_status: AuthHarvestStatus::NoAuthRequired,
            recommended_modules: kind.recommended_modules().to_vec(),
            notes: Vec::new(),
            metadata: BTreeMap::new(),
        }
    }

    fn harvest_preview(id: &str, dir: &Path) -> Value {
        let mut app = readarr_app(id, Some(dir.to_path_buf()));
        let mut out = HarvestOutput::default();
        let mut cross: Vec<CrossSecretHint> = Vec::new();
        harvest_servarr(&mut app, &mut out, &mut cross);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        app.metadata
            .remove(PREVIEW_METADATA_KEY)
            .expect("Readarr harvest attaches an edition preview")
    }

    fn entries(preview: &Value) -> &[Value] {
        preview["entries"].as_array().expect("entries array")
    }

    fn dir_state(dir: &Path) -> Vec<(OsString, Vec<u8>)> {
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

    fn under<'a>(
        catalog: &'a BTreeMap<String, Value>,
        prefix: &'a str,
    ) -> impl Iterator<Item = &'a Value> + 'a {
        catalog
            .iter()
            .filter(move |(k, _)| k.starts_with(prefix))
            .map(|(_, e)| e)
    }

    #[test]
    fn reused_ids_across_instances_stay_distinct_and_second_import_adds_zero_rows() {
        let root = TempDir::new().unwrap();
        let ebook = fixture_dir(root.path(), "ebook", EBOOK_FIXTURE);
        let audio = fixture_dir(root.path(), "audio", AUDIO_FIXTURE);
        let before = (dir_state(&ebook), dir_state(&audio));

        // Disposable catalog keyed by preview key. Discovery IDs swap on the second pass to prove
        // the source instance does not depend on discovery order.
        let mut catalog: BTreeMap<String, Value> = BTreeMap::new();
        let mut instances: Vec<Vec<String>> = Vec::new();
        let mut audio_preview = Value::Null;
        for (pass, (ebook_id, audio_id)) in
            [("readarr", "readarr-8787"), ("readarr-8787", "readarr")]
                .into_iter()
                .enumerate()
        {
            let mut added = 0usize;
            let mut pass_instances = Vec::new();
            for (id, dir) in [(ebook_id, &ebook), (audio_id, &audio)] {
                let preview = harvest_preview(id, dir);
                assert_eq!(preview["status"], "ok");
                assert_eq!(preview["truncated"], false);
                pass_instances.push(preview["source_instance"].as_str().unwrap().to_string());
                for entry in entries(&preview) {
                    let key = entry["key"].as_str().unwrap().to_string();
                    match catalog.get(&key) {
                        Some(existing) => {
                            assert_eq!(existing, entry, "repeat import changed {key}")
                        }
                        None => {
                            catalog.insert(key, entry.clone());
                            added += 1;
                        }
                    }
                }
                if dir == &audio {
                    audio_preview = preview;
                }
            }
            assert_ne!(pass_instances[0], pass_instances[1]);
            assert_eq!(
                added,
                if pass == 0 { 6 } else { 0 },
                "pass {pass} added rows"
            );
            instances.push(pass_instances);
        }
        assert_eq!(instances[0], instances[1], "source instance must be stable");
        let ebook_prefix = format!("{}/", instances[0][0]);
        let audio_prefix = format!("{}/", instances[0][1]);

        // Reused work and edition IDs from two instances never collide.
        let reused = catalog
            .values()
            .filter(|e| e["source_work_id"] == 1 && e["source_edition_id"] == 10)
            .count();
        assert_eq!(reused, 2);

        // Two translations of one work remain separate editions keyed by language.
        let ebook_work = format!("{ebook_prefix}work/1/");
        let languages: BTreeSet<&str> = under(&catalog, &ebook_work)
            .filter_map(|e| e["language"].as_str())
            .collect();
        assert_eq!(languages, BTreeSet::from(["eng", "ger"]));
        assert!(catalog.contains_key(&format!("{ebook_prefix}work/1/edition/11/lang/ger")));

        // Equal titles on different works are never merged.
        let shared_title_works: BTreeSet<i64> = under(&catalog, &ebook_prefix)
            .filter(|e| e["work_title"] == "Shared Title")
            .filter_map(|e| e["source_work_id"].as_i64())
            .collect();
        assert_eq!(shared_title_works, BTreeSet::from([1, 2]));
        assert!(under(&catalog, &ebook_prefix).all(|e| e["narration"] == "not_applicable"));

        // Two audio editions of one work stay distinct while narrator and language stay unknown.
        let audio_key = format!("{audio_prefix}work/1/");
        let audio_work: Vec<&Value> = under(&catalog, &audio_key).collect();
        assert_eq!(audio_work.len(), 2);
        for e in audio_work {
            assert_eq!(e["narration"], "unknown");
            assert!(e["language"].is_null());
            assert!(e["key"].as_str().unwrap().ends_with("/lang/unknown"));
        }
        assert_eq!(audio_preview["columns"]["language"], "unknown");
        assert_eq!(audio_preview["columns"]["narrator"], "unsupported");
        let orphan = &catalog[&format!("{audio_prefix}work/99/edition/12/lang/unknown")];
        assert_eq!(orphan["work_present"], false);

        // Snapshot reads leave every source file and directory listing untouched.
        assert_eq!((dir_state(&ebook), dir_state(&audio)), before);
    }

    #[test]
    fn preview_refuses_unverified_schema_and_bounds_rows() {
        let app = readarr_app("readarr", None);

        let bare = Connection::open_in_memory().unwrap();
        bare.execute_batch("CREATE TABLE Books (Id INTEGER PRIMARY KEY, Title TEXT);")
            .unwrap();
        let (preview, warning) = build_edition_preview(&app, &bare, MAX_PREVIEW_EDITIONS);
        assert_eq!(preview["status"], "unsupported");
        assert!(entries(&preview).is_empty());
        assert!(warning.is_some_and(|w| w.contains("unsupported")));

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(EBOOK_FIXTURE).unwrap();
        let (preview, warning) = build_edition_preview(&app, &conn, 2);
        assert_eq!(entries(&preview).len(), 2);
        assert_eq!(preview["truncated"], true);
        assert_eq!(preview["source_edition_count"], 3);
        assert!(warning.is_some_and(|w| w.contains("truncated at 2 of 3")));
    }

    #[test]
    fn distinct_same_language_editions_and_unverified_narrator_stay_unmerged() {
        let app = readarr_app("readarr", None);
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE Books (Id INTEGER PRIMARY KEY, ForeignBookId TEXT, Title TEXT);
             CREATE TABLE Editions (Id INTEGER PRIMARY KEY, BookId INTEGER NOT NULL,
                 ForeignEditionId TEXT, Title TEXT, Language TEXT, Format TEXT, IsEbook INTEGER,
                 Isbn13 TEXT, Asin TEXT, Narrator TEXT);
             INSERT INTO Books VALUES (1, 'gr-500', 'The Odyssey');
             INSERT INTO Editions VALUES
                 (10, 1, 'ed-trans-a', 'The Odyssey', 'eng', 'Paperback', 1, '9780140268867', NULL, NULL),
                 (11, 1, 'ed-trans-b', 'The Odyssey', 'eng', 'Hardcover', 1, '9780393089059', NULL, NULL),
                 (12, 1, 'ed-audio-1', 'The Odyssey', 'eng', 'Audiobook', 0, NULL, 'B000000099', 'Ian McKellen');",
        )
        .unwrap();

        let (preview, warning) = build_edition_preview(&app, &conn, MAX_PREVIEW_EDITIONS);
        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(preview["status"], "ok");
        assert_eq!(preview["read_only"], true);
        assert_eq!(preview["work_count"], 1);
        assert_eq!(preview["entry_count"], 3);
        assert_eq!(preview["columns"]["narrator"], "unsupported");

        let rows = entries(&preview);
        let keys: BTreeSet<&str> = rows.iter().filter_map(|e| e["key"].as_str()).collect();
        assert_eq!(keys.len(), 3);
        assert_eq!(rows[0]["narration"], "not_applicable");
        assert_eq!(rows[1]["narration"], "not_applicable");
        assert_ne!(rows[0]["foreign_edition_id"], rows[1]["foreign_edition_id"]);
        assert_ne!(rows[0]["isbn13"], rows[1]["isbn13"]);
        // Unverified Narrator column is never inferred into preview narration.
        assert_eq!(rows[2]["source_edition_id"], 12);
        assert_eq!(rows[2]["narration"], "unknown");
    }

    #[test]
    fn ambiguous_alias_and_missing_identity_are_safely_refused() {
        let app = readarr_app("readarr", None);

        let missing_book_id = Connection::open_in_memory().unwrap();
        missing_book_id
            .execute_batch(
                "CREATE TABLE Books (Id INTEGER PRIMARY KEY, Title TEXT);
                 CREATE TABLE Editions (Id INTEGER PRIMARY KEY, Title TEXT, Language TEXT);",
            )
            .unwrap();
        let (preview, warning) =
            build_edition_preview(&app, &missing_book_id, MAX_PREVIEW_EDITIONS);
        assert_eq!(preview["status"], "unsupported");
        assert!(entries(&preview).is_empty());
        assert!(warning.is_some_and(|w| w.contains("unsupported")));

        let ambiguous = Connection::open_in_memory().unwrap();
        ambiguous
            .execute_batch(
                "CREATE TABLE Books (Id INTEGER PRIMARY KEY, Title TEXT);
                 CREATE TABLE Editions (Id TEXT, BookId INTEGER, Title TEXT, Language TEXT);
                 INSERT INTO Books VALUES (1, 'Shared Work');
                 INSERT INTO Editions VALUES
                     ('10', 1, 'Edition A', 'eng'),
                     ('10', 1, 'Edition A Alias', 'eng'),
                     (NULL, 1, 'Missing Id', 'eng'),
                     ('not-an-int', 1, 'Bad Id', 'eng'),
                     ('11', NULL, 'Missing BookId', 'eng');",
            )
            .unwrap();
        let (preview, warning) = build_edition_preview(&app, &ambiguous, MAX_PREVIEW_EDITIONS);
        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(preview["status"], "ok");
        assert_eq!(preview["source_edition_count"], 5);
        assert_eq!(preview["entry_count"], 1);
        assert_eq!(preview["duplicate_keys"], 1);
        assert_eq!(preview["skipped_rows"], 3);
        assert_eq!(entries(&preview)[0]["edition_title"], "Edition A");
    }

    #[test]
    fn stage_two_synthetic_snapshots_twice_into_disposable_sqlite_catalog_is_idempotent() {
        let root = TempDir::new().unwrap();
        let ebook = fixture_dir(root.path(), "ebook", EBOOK_FIXTURE);
        let audio = fixture_dir(root.path(), "audio", AUDIO_FIXTURE);
        let before = (dir_state(&ebook), dir_state(&audio));

        let shadow_dir = TempDir::new().unwrap();
        let mut shadow_conn =
            Connection::open(shadow_dir.path().join("shadow_catalog.db")).unwrap();

        let mut instances_by_pass: Vec<Vec<String>> = Vec::new();
        for (pass, (ebook_id, audio_id)) in
            [("readarr", "readarr-8787"), ("readarr-8787", "readarr")]
                .into_iter()
                .enumerate()
        {
            let mut pass_instances = Vec::new();
            for (id, dir) in [(ebook_id, &ebook), (audio_id, &audio)] {
                let mut app = readarr_app(id, Some(dir.to_path_buf()));
                let mut out = HarvestOutput::default();
                let mut cross: Vec<CrossSecretHint> = Vec::new();
                harvest_servarr(&mut app, &mut out, &mut cross);
                assert!(out.warnings.is_empty(), "{:?}", out.warnings);

                let outcome = stage_app_edition_preview_to_shadow_catalog(&mut shadow_conn, &app)
                    .expect("staging validated Readarr preview must succeed");
                assert_eq!(outcome.total_entries, 3);
                assert_eq!(outcome.conflicts_held, 0);
                if pass == 0 {
                    assert_eq!(outcome.inserted_editions, 3);
                    assert_eq!(outcome.unchanged_editions, 0);
                } else {
                    assert_eq!(outcome.inserted_editions, 0);
                    assert_eq!(outcome.unchanged_editions, 3);
                }
                if dir == &audio {
                    assert_eq!(outcome.unresolved_editions, 3);
                } else {
                    assert_eq!(outcome.unresolved_editions, 0);
                }
                pass_instances.push(outcome.source_instance);
            }
            assert_ne!(pass_instances[0], pass_instances[1]);
            let total_rows: i64 = shadow_conn
                .query_row("SELECT COUNT(*) FROM shadow_readarr_editions", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(total_rows, 6, "pass {pass} edition row count");
            let conflict_rows: i64 = shadow_conn
                .query_row("SELECT COUNT(*) FROM shadow_readarr_conflicts", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(conflict_rows, 0);
            instances_by_pass.push(pass_instances);
        }
        assert_eq!(instances_by_pass[0], instances_by_pass[1]);
        let ebook_instance = &instances_by_pass[0][0];
        let audio_instance = &instances_by_pass[0][1];

        // Reused work_id=1 and edition_id=10 from both instances remain distinct rows.
        let reused_count: i64 = shadow_conn
            .query_row(
                "SELECT COUNT(*) FROM shadow_readarr_editions
                 WHERE source_work_id = 1 AND source_edition_id = 10",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reused_count, 2);

        // Equal titles on different works remain separate.
        let distinct_shared_works: i64 = shadow_conn
            .query_row(
                "SELECT COUNT(DISTINCT source_work_id) FROM shadow_readarr_editions
                 WHERE source_instance = ?1 AND work_title = 'Shared Title'",
                params![ebook_instance],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(distinct_shared_works, 2);

        // Two translations of one work remain distinct rows keyed by language.
        let ger_status: String = shadow_conn
            .query_row(
                "SELECT resolution_status FROM shadow_readarr_editions
                 WHERE source_instance = ?1 AND source_work_id = 1 AND source_edition_id = 11 AND language = 'ger'",
                params![ebook_instance],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ger_status, "resolved");

        // Missing language/narration and orphan work rows remain unresolved.
        let audio_unresolved: i64 = shadow_conn
            .query_row(
                "SELECT COUNT(*) FROM shadow_readarr_editions
                 WHERE source_instance = ?1 AND language IS NULL AND narration = 'unknown'
                   AND resolution_status = 'unresolved'",
                params![audio_instance],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(audio_unresolved, 3);

        // Source snapshots remain completely untouched.
        assert_eq!((dir_state(&ebook), dir_state(&audio)), before);
    }

    #[test]
    fn stage_holds_conflicting_edition_without_overwriting_and_refuses_unverified_preview() {
        let app = readarr_app("readarr", None);
        let mut shadow_conn = Connection::open_in_memory().unwrap();

        // Unverified preview is refused before creating or mutating shadow tables.
        let bare = Connection::open_in_memory().unwrap();
        bare.execute_batch("CREATE TABLE Books (Id INTEGER PRIMARY KEY, Title TEXT);")
            .unwrap();
        let (unsupported_preview, _) = build_edition_preview(&app, &bare, MAX_PREVIEW_EDITIONS);
        assert!(
            stage_edition_preview_to_shadow_catalog(&mut shadow_conn, &unsupported_preview)
                .is_err()
        );

        let src = Connection::open_in_memory().unwrap();
        src.execute_batch(EBOOK_FIXTURE).unwrap();
        let (mut preview, _) = build_edition_preview(&app, &src, MAX_PREVIEW_EDITIONS);

        let first = stage_edition_preview_to_shadow_catalog(&mut shadow_conn, &preview).unwrap();
        assert_eq!(first.inserted_editions, 3);
        assert_eq!(first.conflicts_held, 0);

        // Mutate an already-staged edition to simulate a conflicting payload for the same key.
        let entries_arr = preview["entries"].as_array_mut().unwrap();
        let target_key = entries_arr[0]["key"].as_str().unwrap().to_string();
        let original_title = entries_arr[0]["edition_title"]
            .as_str()
            .unwrap()
            .to_string();
        entries_arr[0]["edition_title"] = json!("Conflicting Edition Title");

        let conflict_pass =
            stage_edition_preview_to_shadow_catalog(&mut shadow_conn, &preview).unwrap();
        assert_eq!(conflict_pass.inserted_editions, 0);
        assert_eq!(conflict_pass.unchanged_editions, 2);
        assert_eq!(conflict_pass.conflicts_held, 1);

        // Replaying the same conflict does not duplicate the conflict row.
        let conflict_replay =
            stage_edition_preview_to_shadow_catalog(&mut shadow_conn, &preview).unwrap();
        assert_eq!(conflict_replay.conflicts_held, 1);

        let stored_title: String = shadow_conn
            .query_row(
                "SELECT edition_title FROM shadow_readarr_editions WHERE entry_key = ?1",
                params![&target_key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored_title, original_title);

        let conflict_count: i64 = shadow_conn
            .query_row(
                "SELECT COUNT(*) FROM shadow_readarr_conflicts WHERE entry_key = ?1",
                params![&target_key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(conflict_count, 1);
    }

    #[test]
    fn stage_rejects_unrelated_database_without_mutating_existing_data_or_bytes() {
        let root = TempDir::new().unwrap();
        let ebook = fixture_dir(root.path(), "ebook", EBOOK_FIXTURE);
        let mut app = readarr_app("readarr", Some(ebook));
        let mut out = HarvestOutput::default();
        let mut cross: Vec<CrossSecretHint> = Vec::new();
        harvest_servarr(&mut app, &mut out, &mut cross);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        let preview = app
            .metadata
            .get(PREVIEW_METADATA_KEY)
            .expect("Readarr harvest attaches an edition preview");

        let unrelated_path = root.path().join("unrelated_prod.db");
        {
            let unrelated_conn = Connection::open(&unrelated_path).unwrap();
            unrelated_conn
                .execute_batch(
                    "CREATE TABLE production_like (id INTEGER PRIMARY KEY, note TEXT NOT NULL);
                     INSERT INTO production_like VALUES (1, 'keep-intact');",
                )
                .unwrap();
        }
        let bytes_before = std::fs::read(&unrelated_path).unwrap();

        let mut unrelated_conn = Connection::open(&unrelated_path).unwrap();
        assert!(crate::harvesters::stage_edition_preview_to_shadow_catalog(
            &mut unrelated_conn,
            preview
        )
        .is_err());
        assert!(
            crate::harvesters::stage_app_edition_preview_to_shadow_catalog(
                &mut unrelated_conn,
                &app,
            )
            .is_err()
        );
        drop(unrelated_conn);

        assert_eq!(std::fs::read(&unrelated_path).unwrap(), bytes_before);
        for suffix in ["-journal", "-wal", "-shm"] {
            assert!(!crate::harvesters::sqlite_sidecar_path(&unrelated_path, suffix).exists());
        }

        let verify_conn = Connection::open(&unrelated_path).unwrap();
        let kept: String = verify_conn
            .query_row("SELECT note FROM production_like WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(kept, "keep-intact");
        let shadow_tables: i64 = verify_conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name LIKE 'shadow_readarr_%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(shadow_tables, 0);
    }

    #[test]
    fn stage_mixed_libraries_with_book_files_and_two_narrations_twice_is_idempotent() {
        const MIXED_BOOK_FILES_FIXTURE: &str = "
            CREATE TABLE Books (Id INTEGER PRIMARY KEY, ForeignBookId TEXT, Title TEXT);
            CREATE TABLE Editions (Id INTEGER PRIMARY KEY, BookId INTEGER NOT NULL,
                ForeignEditionId TEXT, Title TEXT, Language TEXT, Format TEXT, IsEbook INTEGER);
            CREATE TABLE BookFiles (Id INTEGER PRIMARY KEY, EditionId INTEGER, Path TEXT, Narrator TEXT);
            INSERT INTO Books VALUES (1, 'gr-700', 'Shared Title');
            INSERT INTO Editions VALUES
                (10, 1, 'ed-eb-en', 'Shared Title', 'eng', 'Legacy', NULL),
                (11, 1, 'ed-eb-de', 'Geteilter Titel', 'ger', 'Legacy', NULL),
                (12, 1, 'ed-au-1', 'Shared Title', 'eng', 'Legacy', NULL),
                (13, 1, 'ed-au-2', 'Shared Title', 'eng', 'Legacy', NULL),
                (14, 1, 'ed-mix', 'Shared Title', 'eng', 'Legacy', NULL),
                (15, 1, 'ed-unsup', 'Shared Title', 'eng', 'Legacy', NULL);
            INSERT INTO BookFiles VALUES
                (1, 10, '/private/library/Shared Title/book.epub', NULL),
                (2, 11, '/private/library/Geteilter Titel/buch.EPUB', NULL),
                (3, 12, '/private/library/Shared Title/part1.m4b', 'Narrator Alpha'),
                (4, 12, '/private/library/Shared Title/part2.m4b', 'Narrator Alpha'),
                (5, 13, '/private/library/Shared Title/full.m4b', 'Narrator Beta'),
                (6, 14, '/private/library/Shared Title/conflict.epub', NULL),
                (7, 14, '/private/library/Shared Title/conflict.m4b', NULL),
                (8, 15, '/private/library/Shared Title/notes.txt', NULL),
                (9, NULL, '/private/library/orphan_null.m4b', 'Ghost Narrator'),
                (10, 9999, '/private/library/orphan_missing.epub', NULL);";

        const LEGACY_REUSED_FIXTURE: &str = "
            CREATE TABLE Books (Id INTEGER PRIMARY KEY, ForeignBookId TEXT, Title TEXT);
            CREATE TABLE Editions (Id INTEGER PRIMARY KEY, BookId INTEGER NOT NULL,
                ForeignEditionId TEXT, Title TEXT, Format TEXT, IsEbook INTEGER);
            INSERT INTO Books VALUES (1, 'gr-700', 'Shared Title');
            INSERT INTO Editions VALUES
                (10, 1, 'ed-legacy-10', 'Shared Title', 'Audiobook', 0);";

        let root = TempDir::new().unwrap();
        let mixed = fixture_dir(root.path(), "mixed", MIXED_BOOK_FILES_FIXTURE);
        let legacy = fixture_dir(root.path(), "legacy", LEGACY_REUSED_FIXTURE);
        let before = (dir_state(&mixed), dir_state(&legacy));

        let shadow_dir = TempDir::new().unwrap();
        let mut shadow_conn =
            Connection::open(shadow_dir.path().join("shadow_catalog.db")).unwrap();

        let mut instances_by_pass: Vec<Vec<String>> = Vec::new();
        for (pass, (mixed_id, legacy_id)) in
            [("readarr", "readarr-8787"), ("readarr-8787", "readarr")]
                .into_iter()
                .enumerate()
        {
            let mut pass_instances = Vec::new();
            for (id, dir, expected_total, expected_unresolved) in [
                (mixed_id, &mixed, 6usize, 2usize),
                (legacy_id, &legacy, 1usize, 1usize),
            ] {
                let mut app = readarr_app(id, Some(dir.to_path_buf()));
                let mut out = HarvestOutput::default();
                let mut cross: Vec<CrossSecretHint> = Vec::new();
                harvest_servarr(&mut app, &mut out, &mut cross);
                assert!(out.warnings.is_empty(), "{:?}", out.warnings);
                assert!(
                    app.root_folders.is_empty(),
                    "preview must never assign a root"
                );

                let preview = app.metadata.get(PREVIEW_METADATA_KEY).unwrap();
                let preview_str = preview.to_string();
                assert!(!preview_str.contains("/private/library"));
                if dir == &mixed {
                    assert_eq!(preview["columns"]["book_files"], "verified");
                    assert_eq!(preview["columns"]["narrator"], "verified");
                    assert_eq!(preview["file_evidence"]["ebook_editions"], 2);
                    assert_eq!(preview["file_evidence"]["audiobook_editions"], 2);
                    assert_eq!(preview["file_evidence"]["mixed_conflicting_editions"], 1);
                    assert_eq!(preview["file_evidence"]["unsupported_files"], 1);
                    assert_eq!(preview["file_evidence"]["unlinked_files"], 2);
                } else {
                    assert_eq!(preview["columns"]["book_files"], "absent");
                    assert_eq!(preview["columns"]["narrator"], "unsupported");
                }

                let outcome = stage_app_edition_preview_to_shadow_catalog(&mut shadow_conn, &app)
                    .expect("staging mixed Readarr preview must succeed");
                assert_eq!(outcome.total_entries, expected_total);
                assert_eq!(outcome.unresolved_editions, expected_unresolved);
                assert_eq!(outcome.conflicts_held, 0);
                if pass == 0 {
                    assert_eq!(outcome.inserted_editions, expected_total);
                    assert_eq!(outcome.unchanged_editions, 0);
                } else {
                    assert_eq!(outcome.inserted_editions, 0);
                    assert_eq!(outcome.unchanged_editions, expected_total);
                }
                pass_instances.push(outcome.source_instance);
            }
            let total_rows: i64 = shadow_conn
                .query_row("SELECT COUNT(*) FROM shadow_readarr_editions", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(total_rows, 7, "pass {pass} total rows");
            instances_by_pass.push(pass_instances);
        }

        assert_eq!(instances_by_pass[0], instances_by_pass[1]);
        let mixed_instance = &instances_by_pass[0][0];

        // Source-local reused IDs (work=1, edition=10) remain distinct across both instances.
        let reused_count: i64 = shadow_conn
            .query_row(
                "SELECT COUNT(*) FROM shadow_readarr_editions
                 WHERE source_work_id = 1 AND source_edition_id = 10",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reused_count, 2);

        // Same-title translations and two narrations for equal language stay distinct and resolved.
        let narrations: Vec<String> = {
            let mut stmt = shadow_conn
                .prepare(
                    "SELECT narration FROM shadow_readarr_editions
                     WHERE source_instance = ?1 AND source_edition_id IN (12, 13)
                       AND language = 'eng' AND resolution_status = 'resolved'
                     ORDER BY source_edition_id",
                )
                .unwrap();
            stmt.query_map(params![mixed_instance], |r| r.get(0))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(narrations, vec!["Narrator Alpha", "Narrator Beta"]);

        let ger_narration: String = shadow_conn
            .query_row(
                "SELECT narration FROM shadow_readarr_editions
                 WHERE source_instance = ?1 AND source_edition_id = 11
                   AND language = 'ger' AND resolution_status = 'resolved'",
                params![mixed_instance],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ger_narration, "not_applicable");

        // Mixed conflicting and unsupported file evidence remain isolated as unknown/unresolved.
        let isolated_unresolved: i64 = shadow_conn
            .query_row(
                "SELECT COUNT(*) FROM shadow_readarr_editions
                 WHERE source_instance = ?1 AND source_edition_id IN (14, 15)
                   AND narration = 'unknown' AND resolution_status = 'unresolved'",
                params![mixed_instance],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(isolated_unresolved, 2);

        assert_eq!((dir_state(&mixed), dir_state(&legacy)), before);
    }

    #[test]
    fn book_files_unsupported_schema_and_explicit_edition_narration_stay_safe() {
        let app = readarr_app("readarr", None);

        // BookFiles lacking EditionId is isolated as unsupported while editions remain compatible.
        let bad_book_files = Connection::open_in_memory().unwrap();
        bad_book_files
            .execute_batch(
                "CREATE TABLE Books (Id INTEGER PRIMARY KEY, Title TEXT);
                 CREATE TABLE Editions (Id INTEGER PRIMARY KEY, BookId INTEGER NOT NULL,
                     Title TEXT, Language TEXT, IsEbook INTEGER, Narration TEXT);
                 CREATE TABLE BookFiles (Id INTEGER PRIMARY KEY, Path TEXT);
                 INSERT INTO Books VALUES (1, 'Dune');
                 INSERT INTO Editions VALUES
                     (10, 1, 'Dune', 'eng', 0, 'Scott Brick'),
                     (11, 1, 'Dune', 'eng', 0, NULL);
                 INSERT INTO BookFiles VALUES (1, '/ignored/by_title/Dune.epub');",
            )
            .unwrap();

        let (preview, warning) = build_edition_preview(&app, &bad_book_files, MAX_PREVIEW_EDITIONS);
        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(preview["status"], "ok");
        assert_eq!(preview["columns"]["book_files"], "unsupported");
        assert_eq!(preview["columns"]["narrator"], "verified");
        let rows = entries(&preview);
        assert_eq!(rows[0]["narration"], "Scott Brick");
        assert_eq!(rows[1]["narration"], "unknown");

        // IsEbook = 1 with audiobook file extension is isolated as mixed_conflicting + unknown.
        let mismatch = Connection::open_in_memory().unwrap();
        mismatch
            .execute_batch(
                "CREATE TABLE Books (Id INTEGER PRIMARY KEY, Title TEXT);
                 CREATE TABLE Editions (Id INTEGER PRIMARY KEY, BookId INTEGER NOT NULL,
                     Title TEXT, Language TEXT, IsEbook INTEGER);
                 CREATE TABLE BookFiles (Id INTEGER PRIMARY KEY, EditionId INTEGER, Path TEXT);
                 INSERT INTO Books VALUES (1, 'Mismatch');
                 INSERT INTO Editions VALUES (10, 1, 'Mismatch', 'eng', 1);
                 INSERT INTO BookFiles VALUES (1, 10, '/library/Mismatch.m4b');",
            )
            .unwrap();

        let (preview, warning) = build_edition_preview(&app, &mismatch, MAX_PREVIEW_EDITIONS);
        assert!(warning.is_none(), "{warning:?}");
        let rows = entries(&preview);
        assert_eq!(rows[0]["narration"], "unknown");
        assert_eq!(rows[0]["file_evidence"], "mixed_conflicting");
    }

    #[test]
    fn snapshot_preview_uses_explicit_source_instance_independent_of_path_and_never_writes() {
        let root = TempDir::new().unwrap();
        let dir_a = fixture_dir(root.path(), "alpha_dir", EBOOK_FIXTURE);
        let dir_b = fixture_dir(root.path(), "nested/beta_dir", EBOOK_FIXTURE);
        let path_a = dir_a.join("readarr.db");
        let path_b = dir_b.join("detached_copy.sqlite");
        std::fs::rename(dir_b.join("readarr.db"), &path_b).unwrap();

        let before_a = dir_state(&dir_a);
        let before_b = dir_state(&dir_b);

        let preview_a = readarr_snapshot_preview(&path_a, "readarr_main-01")
            .expect("detached snapshot preview should succeed");
        let preview_b = readarr_snapshot_preview(&path_b, "readarr_main-01")
            .expect("detached snapshot preview at different path should succeed");

        assert_eq!(preview_a, preview_b);
        assert_eq!(preview_a["source_instance"], "readarr_main-01");
        assert_eq!(preview_a["read_only"], true);
        assert_eq!(preview_a["status"], "ok");
        assert_eq!(preview_a["truncated"], false);
        assert_eq!(preview_a["entry_count"], 3);
        for entry in entries(&preview_a) {
            assert!(entry["key"]
                .as_str()
                .unwrap()
                .starts_with("readarr_main-01/work/"));
        }

        assert_eq!(dir_state(&dir_a), before_a);
        assert_eq!(dir_state(&dir_b), before_b);
        for path in [&path_a, &path_b] {
            for suffix in ["-wal", "-shm", "-journal"] {
                assert!(!sqlite_sidecar_path(path, suffix).exists());
            }
        }
    }

    #[test]
    fn snapshot_preview_rejects_invalid_source_instance_labels() {
        let root = TempDir::new().unwrap();
        let dir = fixture_dir(root.path(), "valid", EBOOK_FIXTURE);
        let db = dir.join("readarr.db");

        let max_len_label = "a".repeat(64);
        let too_long_label = "a".repeat(65);
        for invalid in [
            "",
            too_long_label.as_str(),
            "readarr/main",
            "readarr\\main",
            "../readarr",
            "user:pass@readarr",
            "http://localhost",
            "readarr.db",
            "readarr main",
        ] {
            assert!(
                readarr_snapshot_preview(&db, invalid).is_err(),
                "expected invalid source_instance '{invalid}' to be rejected"
            );
        }

        for valid in ["a", "A_b-09", max_len_label.as_str()] {
            let preview = readarr_snapshot_preview(&db, valid)
                .unwrap_or_else(|e| panic!("expected '{valid}' to be accepted: {e}"));
            assert_eq!(preview["source_instance"], valid);
        }
    }

    #[test]
    fn snapshot_preview_rejects_missing_non_regular_sidecars_tamper_and_unknown_schema() {
        let root = TempDir::new().unwrap();

        // Missing file
        assert!(readarr_snapshot_preview(&root.path().join("missing.db"), "readarr-1").is_err());

        // Directory (non-regular)
        let dir_only = root.path().join("dir_only");
        std::fs::create_dir_all(&dir_only).unwrap();
        assert!(readarr_snapshot_preview(&dir_only, "readarr-1").is_err());

        // Symlink
        #[cfg(unix)]
        {
            let target_dir = fixture_dir(root.path(), "sym_target", EBOOK_FIXTURE);
            let link_path = root.path().join("symlink.db");
            std::os::unix::fs::symlink(target_dir.join("readarr.db"), &link_path).unwrap();
            assert!(readarr_snapshot_preview(&link_path, "readarr-1").is_err());
        }

        // Sidecars (-wal, -shm, -journal)
        for suffix in ["-wal", "-shm", "-journal"] {
            let dir = fixture_dir(root.path(), &format!("sidecar_{suffix}"), EBOOK_FIXTURE);
            let db = dir.join("readarr.db");
            let sidecar = sqlite_sidecar_path(&db, suffix);
            std::fs::write(&sidecar, b"").unwrap();
            let before = dir_state(&dir);
            assert!(
                readarr_snapshot_preview(&db, "readarr-1").is_err(),
                "expected sidecar '{suffix}' to be rejected"
            );
            assert_eq!(dir_state(&dir), before);
        }

        // Tampered / non-SQLite / truncated file
        let bad_bytes = root.path().join("tampered.db");
        std::fs::write(&bad_bytes, vec![0x55u8; 256]).unwrap();
        assert!(readarr_snapshot_preview(&bad_bytes, "readarr-1").is_err());

        let truncated_db = root.path().join("truncated.db");
        let valid_dir = fixture_dir(root.path(), "for_truncate", EBOOK_FIXTURE);
        let mut bytes = std::fs::read(valid_dir.join("readarr.db")).unwrap();
        bytes.truncate(128);
        std::fs::write(&truncated_db, &bytes).unwrap();
        assert!(readarr_snapshot_preview(&truncated_db, "readarr-1").is_err());

        // Unknown schema fails closed
        let unknown_dir = fixture_dir(
            root.path(),
            "unknown_schema",
            "CREATE TABLE unrelated (id INTEGER PRIMARY KEY, name TEXT);",
        );
        let before_unknown = dir_state(&unknown_dir);
        assert!(readarr_snapshot_preview(&unknown_dir.join("readarr.db"), "readarr-1").is_err());
        assert_eq!(dir_state(&unknown_dir), before_unknown);
    }
}
