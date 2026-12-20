//! Read-only offline importer and isolated preview staging for Kapowarr and manga snapshots (P12-A).
//!
//! Accepts only explicit offline snapshot inputs (`monarr.illustrated.snapshot.v1`) with
//! `read_only = true`—never makes live network calls and never assumes unverified upstream SQLite
//! schemas. Identities are source-qualified by `(source_kind, source_instance, run_id, item_kind,
//! source_item_id, number, language, translation)` so equal titles, annuals vs issues, `1` vs `1A`,
//! decimal chapters (`10.5` vs `10`), multiple translations, and reused IDs across sources never
//! collide. Staging into a disposable SQLite preview is idempotent on replay and preserves existing
//! entries and user overrides on conflict.

use super::{
    bounded_slot_fragment, ensure_disposable_staging_conn_safe, open_regular_no_symlink,
    open_sqlite_snapshot_with_warning, read_file_bounded_no_symlink, write_staging_purpose_marker,
    MAX_SNAPSHOT_DB_BYTES,
};
use monarr_core::{MonarrError, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

const SNAPSHOT_SCHEMA: &str = "monarr.illustrated.snapshot.v1";
const PREVIEW_SCHEMA: &str = "monarr.illustrated.preview.v1";
pub(crate) const MAX_PREVIEW_ITEMS: usize = 5_000;
const MAX_SNAPSHOT_JSON_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TEXT_CHARS: usize = 256;
const UNKNOWN: &str = "unknown";
const RESOLVED: &str = "resolved";
const UNRESOLVED: &str = "unresolved";

const SHADOW_ILLUSTRATED_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS shadow_illustrated_entries (
        entry_key TEXT PRIMARY KEY,
        source_kind TEXT NOT NULL,
        source_instance TEXT NOT NULL,
        source_run_id TEXT NOT NULL,
        source_item_id TEXT NOT NULL,
        item_kind TEXT NOT NULL,
        item_number TEXT NOT NULL,
        language_key TEXT NOT NULL,
        translation_key TEXT NOT NULL,
        language TEXT,
        translation TEXT,
        resolution_status TEXT NOT NULL,
        run_present INTEGER NOT NULL,
        run_title TEXT,
        run_year INTEGER,
        foreign_run_id TEXT,
        item_title TEXT,
        foreign_item_id TEXT,
        monitored INTEGER,
        user_override INTEGER NOT NULL DEFAULT 0,
        override_note TEXT,
        entry_json TEXT NOT NULL,
        UNIQUE (
            source_kind, source_instance, source_run_id,
            item_kind, source_item_id, item_number,
            language_key, translation_key
        )
    );
    CREATE TABLE IF NOT EXISTS shadow_illustrated_conflicts (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        entry_key TEXT NOT NULL,
        source_kind TEXT NOT NULL,
        source_instance TEXT NOT NULL,
        source_run_id TEXT NOT NULL,
        source_item_id TEXT NOT NULL,
        reason TEXT NOT NULL,
        existing_entry_json TEXT NOT NULL,
        incoming_entry_json TEXT NOT NULL,
        UNIQUE (entry_key, incoming_entry_json)
    );
";

/// Explicit offline source kind for illustrated snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IllustratedSourceKind {
    Kapowarr,
    Manga,
}

impl IllustratedSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kapowarr => "kapowarr",
            Self::Manga => "manga",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "kapowarr" => Some(Self::Kapowarr),
            "manga" => Some(Self::Manga),
            _ => None,
        }
    }
}

/// Publication/issue/chapter kind within a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IllustratedItemKind {
    Publication,
    Issue,
    Annual,
    Chapter,
    Volume,
    Special,
}

impl IllustratedItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Publication => "publication",
            Self::Issue => "issue",
            Self::Annual => "annual",
            Self::Chapter => "chapter",
            Self::Volume => "volume",
            Self::Special => "special",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "publication" => Some(Self::Publication),
            "issue" => Some(Self::Issue),
            "annual" => Some(Self::Annual),
            "chapter" => Some(Self::Chapter),
            "volume" => Some(Self::Volume),
            "special" => Some(Self::Special),
            _ => None,
        }
    }
}

/// Explicit offline snapshot input shape (`monarr.illustrated.snapshot.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IllustratedSnapshotInput {
    pub schema: String,
    pub source_kind: IllustratedSourceKind,
    pub source_instance: String,
    #[serde(default = "default_true")]
    pub read_only: bool,
    #[serde(default)]
    pub runs: Vec<IllustratedRunInput>,
    #[serde(default)]
    pub items: Vec<IllustratedItemInput>,
}

/// One comic volume/series or manga publication run in an offline snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IllustratedRunInput {
    pub run_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub year: Option<i64>,
    #[serde(default)]
    pub foreign_run_id: Option<String>,
}

/// One publication, issue, annual, or chapter entry in an offline snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IllustratedItemInput {
    pub source_item_id: String,
    pub run_id: String,
    pub item_kind: IllustratedItemKind,
    pub number: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub translation: Option<String>,
    #[serde(default)]
    pub monitored: Option<bool>,
    #[serde(default)]
    pub foreign_item_id: Option<String>,
}

/// Counts from staging an illustrated preview into a disposable SQLite shadow catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IllustratedShadowStageOutcome {
    pub source_kind: String,
    pub source_instance: String,
    pub total_entries: usize,
    pub inserted_entries: usize,
    pub unchanged_entries: usize,
    pub conflicts_held: usize,
    pub overrides_preserved: usize,
    pub unresolved_entries: usize,
}

fn default_true() -> bool {
    true
}

/// Read-only import of an explicit offline Kapowarr JSON snapshot file.
pub fn import_kapowarr_snapshot_file(path: &Path) -> Result<Value> {
    let input = read_snapshot_file(path)?;
    import_kapowarr_snapshot(&input)
}

/// Read-only import of an explicit offline manga JSON snapshot file.
pub fn import_manga_snapshot_file(path: &Path) -> Result<Value> {
    let input = read_snapshot_file(path)?;
    import_manga_snapshot(&input)
}

/// Build a bounded read-only preview from an explicit offline Kapowarr snapshot.
pub fn import_kapowarr_snapshot(input: &IllustratedSnapshotInput) -> Result<Value> {
    import_illustrated_snapshot(input, IllustratedSourceKind::Kapowarr)
}

/// Build a bounded read-only preview from an explicit offline manga snapshot.
pub fn import_manga_snapshot(input: &IllustratedSnapshotInput) -> Result<Value> {
    import_illustrated_snapshot(input, IllustratedSourceKind::Manga)
}

/// Stage an explicit offline Kapowarr snapshot into a disposable SQLite preview catalog.
pub fn stage_kapowarr_snapshot_to_shadow_catalog(
    shadow_conn: &mut Connection,
    input: &IllustratedSnapshotInput,
) -> Result<IllustratedShadowStageOutcome> {
    let preview = import_kapowarr_snapshot(input)?;
    stage_illustrated_preview_to_shadow_catalog(shadow_conn, &preview)
}

/// Stage an explicit offline manga snapshot into a disposable SQLite preview catalog.
pub fn stage_manga_snapshot_to_shadow_catalog(
    shadow_conn: &mut Connection,
    input: &IllustratedSnapshotInput,
) -> Result<IllustratedShadowStageOutcome> {
    let preview = import_manga_snapshot(input)?;
    stage_illustrated_preview_to_shadow_catalog(shadow_conn, &preview)
}

fn read_snapshot_file(path: &Path) -> Result<IllustratedSnapshotInput> {
    let raw = read_file_bounded_no_symlink(path, MAX_SNAPSHOT_JSON_BYTES as usize)?;
    serde_json::from_str(&raw).map_err(|e| {
        MonarrError::Parse(format!(
            "parse illustrated snapshot '{}': {e}",
            path.display()
        ))
    })
}

fn import_illustrated_snapshot(
    input: &IllustratedSnapshotInput,
    expected_kind: IllustratedSourceKind,
) -> Result<Value> {
    if input.schema.trim() != SNAPSHOT_SCHEMA {
        return Err(MonarrError::Policy(format!(
            "unsupported illustrated snapshot schema '{}'",
            input.schema
        )));
    }
    if !input.read_only {
        return Err(MonarrError::Policy(
            "illustrated snapshot must declare read_only = true".into(),
        ));
    }
    if input.source_kind != expected_kind {
        return Err(MonarrError::Policy(format!(
            "illustrated snapshot source_kind '{}' does not match expected '{}'",
            input.source_kind.as_str(),
            expected_kind.as_str()
        )));
    }
    let source_instance = clean_required(&input.source_instance, "source_instance")?;
    let source_kind = input.source_kind.as_str();

    let mut runs_by_id: BTreeMap<String, &IllustratedRunInput> = BTreeMap::new();
    for run in &input.runs {
        if let Some(id) = clean_opt(&run.run_id) {
            runs_by_id.entry(id).or_insert(run);
        }
    }

    let mut items: Vec<&IllustratedItemInput> = input.items.iter().collect();
    items.sort_by(|a, b| {
        b.monitored
            .unwrap_or(false)
            .cmp(&a.monitored.unwrap_or(false))
            .then_with(|| a.run_id.cmp(&b.run_id))
            .then_with(|| a.item_kind.cmp(&b.item_kind))
            .then_with(|| a.number.cmp(&b.number))
            .then_with(|| a.source_item_id.cmp(&b.source_item_id))
            .then_with(|| a.language.cmp(&b.language))
            .then_with(|| a.translation.cmp(&b.translation))
    });

    let mut entries = Vec::new();
    let mut distinct_runs = BTreeSet::new();
    let mut keys = BTreeSet::new();
    let mut skipped_rows = 0usize;
    let mut duplicate_keys = 0usize;
    let mut truncated = false;

    for item in items {
        if entries.len() == MAX_PREVIEW_ITEMS {
            truncated = true;
            break;
        }
        let (Some(run_id), Some(item_id), Some(number)) = (
            clean_opt(&item.run_id),
            clean_opt(&item.source_item_id),
            clean_opt(&item.number),
        ) else {
            skipped_rows += 1;
            continue;
        };

        let language = item.language.as_deref().and_then(clean_opt);
        let translation = item.translation.as_deref().and_then(clean_opt);
        let key = build_entry_key(
            source_kind,
            &source_instance,
            &run_id,
            item.item_kind.as_str(),
            &item_id,
            &number,
            language.as_deref(),
            translation.as_deref(),
        );
        if !keys.insert(key.clone()) {
            duplicate_keys += 1;
            continue;
        }

        let run = runs_by_id.get(&run_id).copied();
        let run_present = run.is_some();
        let run_title = run.and_then(|r| r.title.as_deref().and_then(clean_opt));
        let run_year = run.and_then(|r| r.year);
        let foreign_run_id = run.and_then(|r| r.foreign_run_id.as_deref().and_then(clean_opt));
        let item_title = item.title.as_deref().and_then(clean_opt);
        let foreign_item_id = item.foreign_item_id.as_deref().and_then(clean_opt);

        distinct_runs.insert(run_id.clone());
        entries.push(json!({
            "key": key,
            "source_kind": source_kind,
            "source_instance": source_instance,
            "source_run_id": run_id,
            "source_item_id": item_id,
            "item_kind": item.item_kind.as_str(),
            "item_number": number,
            "language": language,
            "translation": translation,
            "run_present": run_present,
            "run_title": run_title,
            "run_year": run_year,
            "foreign_run_id": foreign_run_id,
            "item_title": item_title,
            "foreign_item_id": foreign_item_id,
            "monitored": item.monitored,
        }));
    }

    Ok(json!({
        "schema": PREVIEW_SCHEMA,
        "status": "ok",
        "reason": Value::Null,
        "source_kind": source_kind,
        "source_instance": source_instance,
        "read_only": true,
        "row_limit": MAX_PREVIEW_ITEMS,
        "source_item_count": input.items.len(),
        "entry_count": entries.len(),
        "run_count": distinct_runs.len(),
        "truncated": truncated,
        "skipped_rows": skipped_rows,
        "duplicate_keys": duplicate_keys,
        "entries": entries,
    }))
}

fn lossless_slot_fragment(raw: &str, max_len: usize) -> String {
    let base = bounded_slot_fragment(raw, max_len);
    if base == raw {
        return base;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in raw.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let suffix = format!("{:08x}", (hash ^ (hash >> 32)) as u32);
    let prefix_budget = max_len.saturating_sub(suffix.len() + 1);
    let prefix = base
        .get(..prefix_budget)
        .unwrap_or(&base)
        .trim_end_matches('-');
    if prefix.is_empty() {
        suffix
    } else {
        format!("{prefix}-{suffix}")
    }
}

#[allow(clippy::too_many_arguments)]
fn build_entry_key(
    source_kind: &str,
    source_instance: &str,
    run_id: &str,
    item_kind: &str,
    source_item_id: &str,
    item_number: &str,
    language: Option<&str>,
    translation: Option<&str>,
) -> String {
    let inst_key = lossless_slot_fragment(source_instance, 48);
    let run_key = lossless_slot_fragment(run_id, 48);
    let item_key = lossless_slot_fragment(source_item_id, 48);
    let num_key = lossless_slot_fragment(item_number, 32);
    let lang_key = language.map_or_else(|| UNKNOWN.to_string(), |l| lossless_slot_fragment(l, 32));
    let trans_key =
        translation.map_or_else(|| UNKNOWN.to_string(), |t| lossless_slot_fragment(t, 32));
    format!(
        "{source_kind}/{inst_key}/run/{run_key}/item/{item_kind}/{item_key}/num/{num_key}/lang/{lang_key}/trans/{trans_key}"
    )
}

/// Offline step: stage a validated illustrated preview JSON payload into a caller-provided
/// disposable SQLite shadow catalog inside a single transaction.
///
/// Preserves source-qualified run, publication/issue/chapter, and language/translation identities;
/// keeps missing language, missing translation, or missing run metadata `unresolved`; treats exact
/// replays as idempotent; holds conflicting payloads in `shadow_illustrated_conflicts`; and never
/// overwrites existing entries or rows marked `user_override != 0`.
pub fn stage_illustrated_preview_to_shadow_catalog(
    shadow_conn: &mut Connection,
    preview: &Value,
) -> Result<IllustratedShadowStageOutcome> {
    let validated = parse_validated_preview(preview)?;
    ensure_disposable_staging_conn_safe(shadow_conn)?;
    let total_entries = validated.entries.len();

    let tx = shadow_conn.transaction().map_err(|e| {
        MonarrError::Database(format!("begin illustrated shadow catalog transaction: {e}"))
    })?;
    write_staging_purpose_marker(&tx)?;
    tx.execute_batch(SHADOW_ILLUSTRATED_SCHEMA).map_err(|e| {
        MonarrError::Database(format!("initialize illustrated shadow catalog schema: {e}"))
    })?;

    let mut outcome = IllustratedShadowStageOutcome {
        source_kind: validated.source_kind.as_str().to_string(),
        source_instance: validated.source_instance.clone(),
        total_entries,
        inserted_entries: 0,
        unchanged_entries: 0,
        conflicts_held: 0,
        overrides_preserved: 0,
        unresolved_entries: 0,
    };

    for (entry, raw_entry) in &validated.entries {
        if entry.resolution_status == UNRESOLVED {
            outcome.unresolved_entries += 1;
        }
        let existing: Option<(String, i64)> = tx
            .query_row(
                "SELECT entry_json, user_override FROM shadow_illustrated_entries WHERE entry_key = ?1",
                params![&entry.key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| {
                MonarrError::Database(format!(
                    "query illustrated shadow catalog for '{}': {e}",
                    entry.key
                ))
            })?;

        if let Some((existing_json, user_override)) = existing {
            let existing_value: Value = serde_json::from_str(&existing_json).map_err(|e| {
                MonarrError::Parse(format!(
                    "parse existing illustrated shadow entry '{}': {e}",
                    entry.key
                ))
            })?;
            let differs = existing_value != **raw_entry;
            if user_override != 0 {
                outcome.overrides_preserved += 1;
                if differs {
                    insert_conflict(
                        &tx,
                        &validated,
                        entry,
                        "user override preserved; incoming payload conflicts",
                        &existing_json,
                    )?;
                    outcome.conflicts_held += 1;
                }
            } else if !differs {
                outcome.unchanged_entries += 1;
            } else {
                insert_conflict(
                    &tx,
                    &validated,
                    entry,
                    "conflicting payload for existing source-qualified key",
                    &existing_json,
                )?;
                outcome.conflicts_held += 1;
            }
            continue;
        }

        tx.execute(
            "INSERT INTO shadow_illustrated_entries (
                entry_key, source_kind, source_instance, source_run_id, source_item_id,
                item_kind, item_number, language_key, translation_key, language, translation,
                resolution_status, run_present, run_title, run_year, foreign_run_id,
                item_title, foreign_item_id, monitored, user_override, override_note, entry_json
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10, ?11,
                ?12, ?13, ?14, ?15, ?16,
                ?17, ?18, ?19, 0, NULL, ?20
            )",
            params![
                &entry.key,
                validated.source_kind.as_str(),
                &validated.source_instance,
                &entry.source_run_id,
                &entry.source_item_id,
                entry.item_kind.as_str(),
                &entry.item_number,
                &entry.language_key,
                &entry.translation_key,
                entry.language.as_deref(),
                entry.translation.as_deref(),
                entry.resolution_status,
                i64::from(entry.run_present),
                entry.run_title.as_deref(),
                entry.run_year,
                entry.foreign_run_id.as_deref(),
                entry.item_title.as_deref(),
                entry.foreign_item_id.as_deref(),
                entry.monitored.map(i64::from),
                &entry.entry_json,
            ],
        )
        .map_err(|e| {
            MonarrError::Database(format!(
                "insert illustrated shadow entry '{}': {e}",
                entry.key
            ))
        })?;
        outcome.inserted_entries += 1;
    }

    tx.commit().map_err(|e| {
        MonarrError::Database(format!(
            "commit illustrated shadow catalog transaction: {e}"
        ))
    })?;
    Ok(outcome)
}

fn insert_conflict(
    tx: &rusqlite::Transaction<'_>,
    validated: &ValidatedPreview<'_>,
    entry: &ValidatedEntry,
    reason: &str,
    existing_json: &str,
) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO shadow_illustrated_conflicts (
            entry_key, source_kind, source_instance, source_run_id, source_item_id,
            reason, existing_entry_json, incoming_entry_json
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            &entry.key,
            validated.source_kind.as_str(),
            &validated.source_instance,
            &entry.source_run_id,
            &entry.source_item_id,
            reason,
            existing_json,
            &entry.entry_json,
        ],
    )
    .map_err(|e| {
        MonarrError::Database(format!(
            "record illustrated shadow conflict for '{}': {e}",
            entry.key
        ))
    })?;
    Ok(())
}

struct ValidatedPreview<'a> {
    source_kind: IllustratedSourceKind,
    source_instance: String,
    entries: Vec<(ValidatedEntry, &'a Value)>,
}

struct ValidatedEntry {
    key: String,
    source_run_id: String,
    source_item_id: String,
    item_kind: IllustratedItemKind,
    item_number: String,
    language_key: String,
    translation_key: String,
    language: Option<String>,
    translation: Option<String>,
    resolution_status: &'static str,
    run_present: bool,
    run_title: Option<String>,
    run_year: Option<i64>,
    foreign_run_id: Option<String>,
    item_title: Option<String>,
    foreign_item_id: Option<String>,
    monitored: Option<bool>,
    entry_json: String,
}

fn parse_validated_preview<'a>(preview: &'a Value) -> Result<ValidatedPreview<'a>> {
    let obj = preview
        .as_object()
        .ok_or_else(|| MonarrError::Parse("illustrated preview must be a JSON object".into()))?;
    let schema = req_str_field(obj, "schema")?;
    if schema != PREVIEW_SCHEMA {
        return Err(MonarrError::Policy(format!(
            "unsupported illustrated preview schema '{schema}'"
        )));
    }
    if !req_bool_field(obj, "read_only")? {
        return Err(MonarrError::Policy(
            "illustrated preview must declare read_only = true".into(),
        ));
    }
    let status = req_str_field(obj, "status")?;
    if status != "ok" {
        let reason = obj
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("preview status is not ok");
        return Err(MonarrError::Policy(format!(
            "refusing to stage illustrated preview with status '{status}': {reason}"
        )));
    }
    let kind_raw = req_str_field(obj, "source_kind")?;
    let source_kind = IllustratedSourceKind::parse(&kind_raw).ok_or_else(|| {
        MonarrError::Policy(format!("unsupported illustrated source_kind '{kind_raw}'"))
    })?;
    let source_instance = req_str_field(obj, "source_instance")?;
    let raw_entries = obj
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| MonarrError::Parse("illustrated preview missing 'entries' array".into()))?;

    let mut entries = Vec::with_capacity(raw_entries.len());
    for raw_entry in raw_entries {
        entries.push((
            parse_validated_entry(source_kind, &source_instance, raw_entry)?,
            raw_entry,
        ));
    }
    Ok(ValidatedPreview {
        source_kind,
        source_instance,
        entries,
    })
}

fn parse_validated_entry(
    source_kind: IllustratedSourceKind,
    source_instance: &str,
    raw_entry: &Value,
) -> Result<ValidatedEntry> {
    let obj = raw_entry.as_object().ok_or_else(|| {
        MonarrError::Parse("illustrated preview entry must be a JSON object".into())
    })?;
    let key = req_str_field(obj, "key")?;
    let entry_kind = req_str_field(obj, "source_kind")?;
    if entry_kind != source_kind.as_str() {
        return Err(MonarrError::Policy(format!(
            "illustrated preview entry source_kind '{entry_kind}' mismatches '{}'",
            source_kind.as_str()
        )));
    }
    let entry_instance = req_str_field(obj, "source_instance")?;
    if entry_instance != source_instance {
        return Err(MonarrError::Policy(format!(
            "illustrated preview entry source_instance '{entry_instance}' mismatches '{source_instance}'"
        )));
    }
    let source_run_id = req_str_field(obj, "source_run_id")?;
    let source_item_id = req_str_field(obj, "source_item_id")?;
    let item_kind_raw = req_str_field(obj, "item_kind")?;
    let item_kind = IllustratedItemKind::parse(&item_kind_raw)
        .ok_or_else(|| MonarrError::Parse(format!("unsupported item_kind '{item_kind_raw}'")))?;
    let item_number = req_str_field(obj, "item_number")?;
    let run_present = req_bool_field(obj, "run_present")?;
    let language = opt_str_field(obj, "language")?;
    let translation = opt_str_field(obj, "translation")?;
    let language_key = language
        .as_deref()
        .map_or_else(|| UNKNOWN.to_string(), |l| lossless_slot_fragment(l, 32));
    let translation_key = translation
        .as_deref()
        .map_or_else(|| UNKNOWN.to_string(), |t| lossless_slot_fragment(t, 32));

    let expected_key = build_entry_key(
        source_kind.as_str(),
        source_instance,
        &source_run_id,
        item_kind.as_str(),
        &source_item_id,
        &item_number,
        language.as_deref(),
        translation.as_deref(),
    );
    if key != expected_key {
        return Err(MonarrError::Policy(format!(
            "illustrated preview entry key '{key}' does not match expected '{expected_key}'"
        )));
    }

    let missing_translation = source_kind == IllustratedSourceKind::Manga && translation.is_none();
    let resolution_status = if language.is_none() || missing_translation || !run_present {
        UNRESOLVED
    } else {
        RESOLVED
    };
    let entry_json = serde_json::to_string(raw_entry).map_err(|e| {
        MonarrError::Parse(format!("serialize illustrated preview entry '{key}': {e}"))
    })?;

    Ok(ValidatedEntry {
        key,
        source_run_id,
        source_item_id,
        item_kind,
        item_number,
        language_key,
        translation_key,
        language,
        translation,
        resolution_status,
        run_present,
        run_title: opt_str_field(obj, "run_title")?,
        run_year: opt_i64_field(obj, "run_year")?,
        foreign_run_id: opt_str_field(obj, "foreign_run_id")?,
        item_title: opt_str_field(obj, "item_title")?,
        foreign_item_id: opt_str_field(obj, "foreign_item_id")?,
        monitored: opt_bool_field(obj, "monitored")?,
        entry_json,
    })
}

fn clean_required(raw: &str, field: &str) -> Result<String> {
    clean_opt(raw)
        .ok_or_else(|| MonarrError::Parse(format!("illustrated snapshot missing '{field}'")))
}

fn clean_opt(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.chars().take(MAX_TEXT_CHARS).collect())
}

fn req_str_field(obj: &Map<String, Value>, field: &str) -> Result<String> {
    obj.get(field)
        .and_then(Value::as_str)
        .and_then(clean_opt)
        .ok_or_else(|| MonarrError::Parse(format!("illustrated preview missing string '{field}'")))
}

fn req_bool_field(obj: &Map<String, Value>, field: &str) -> Result<bool> {
    obj.get(field)
        .and_then(Value::as_bool)
        .ok_or_else(|| MonarrError::Parse(format!("illustrated preview missing boolean '{field}'")))
}

fn opt_str_field(obj: &Map<String, Value>, field: &str) -> Result<Option<String>> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(clean_opt(s)),
        Some(_) => Err(MonarrError::Parse(format!(
            "illustrated preview field '{field}' must be string or null"
        ))),
    }
}

fn opt_i64_field(obj: &Map<String, Value>, field: &str) -> Result<Option<i64>> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_i64().map(Some).ok_or_else(|| {
            MonarrError::Parse(format!(
                "illustrated preview field '{field}' must be an integer"
            ))
        }),
        Some(_) => Err(MonarrError::Parse(format!(
            "illustrated preview field '{field}' must be integer or null"
        ))),
    }
}

fn opt_bool_field(obj: &Map<String, Value>, field: &str) -> Result<Option<bool>> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(MonarrError::Parse(format!(
            "illustrated preview field '{field}' must be boolean or null"
        ))),
    }
}

// ============================================================================
// P12-A Read-Only SQLite Extractors (Kapowarr, Mylar3, Suwayomi, Kaizoku)
// ============================================================================

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Supported upstream illustrated library managers for detached read-only SQLite extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IllustratedManagerKind {
    Kapowarr,
    Mylar3,
    Suwayomi,
    Kaizoku,
}

impl IllustratedManagerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kapowarr => "kapowarr",
            Self::Mylar3 => "mylar3",
            Self::Suwayomi => "suwayomi",
            Self::Kaizoku => "kaizoku",
        }
    }

    pub fn source_kind(self) -> IllustratedSourceKind {
        match self {
            Self::Kapowarr | Self::Mylar3 => IllustratedSourceKind::Kapowarr,
            Self::Suwayomi | Self::Kaizoku => IllustratedSourceKind::Manga,
        }
    }
}

/// Extracted comic volume/series or manga publication run from an upstream SQLite database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedIllustratedSeries {
    pub source_run_id: String,
    pub title: String,
    pub year: Option<i64>,
    pub foreign_run_id: Option<String>,
    pub monitored: bool,
    pub root_path: Option<String>,
    pub source_provider: Option<String>,
}

/// Extracted issue, annual, volume, or chapter unit from an upstream SQLite database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedIllustratedUnit {
    pub source_item_id: String,
    pub source_run_id: String,
    pub item_kind: IllustratedItemKind,
    pub number: String,
    pub title: Option<String>,
    pub language: Option<String>,
    pub translation: Option<String>,
    pub monitored: bool,
    pub downloaded: bool,
    pub read: Option<bool>,
    pub foreign_item_id: Option<String>,
    pub file_path: Option<String>,
}

/// Complete read-only transition extraction result for an upstream illustrated SQLite database.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedIllustratedLibrary {
    pub manager: IllustratedManagerKind,
    pub source_instance: String,
    pub read_only: bool,
    pub root_paths: Vec<String>,
    pub series: Vec<ExtractedIllustratedSeries>,
    pub units: Vec<ExtractedIllustratedUnit>,
    pub truncated: bool,
}

#[allow(dead_code)]
impl ExtractedIllustratedLibrary {
    /// Project this extracted SQLite library into Monarr's canonical `monarr.illustrated.snapshot.v1`
    /// transition schema for idempotent preview and shadow staging.
    pub fn to_snapshot_input(&self) -> IllustratedSnapshotInput {
        let runs = self
            .series
            .iter()
            .map(|s| IllustratedRunInput {
                run_id: s.source_run_id.clone(),
                title: Some(s.title.clone()),
                year: s.year,
                foreign_run_id: s.foreign_run_id.clone(),
            })
            .collect();
        let items = self
            .units
            .iter()
            .map(|u| IllustratedItemInput {
                source_item_id: u.source_item_id.clone(),
                run_id: u.source_run_id.clone(),
                item_kind: u.item_kind,
                number: u.number.clone(),
                title: u.title.clone(),
                language: u.language.clone(),
                translation: u.translation.clone(),
                monitored: Some(u.monitored),
                foreign_item_id: u.foreign_item_id.clone(),
            })
            .collect();

        IllustratedSnapshotInput {
            schema: SNAPSHOT_SCHEMA.to_string(),
            source_kind: self.manager.source_kind(),
            source_instance: self.source_instance.clone(),
            read_only: true,
            runs,
            items,
        }
    }
}

fn validate_sqlite_source_instance(source_instance: &str) -> Result<String> {
    let cleaned = clean_required(source_instance, "source_instance")?;
    if !cleaned.is_ascii()
        || cleaned.contains("://")
        || cleaned.contains(['/', '\\', '@', '?', '#'])
        || cleaned.contains("..")
    {
        return Err(MonarrError::Policy(
            "illustrated SQLite extraction requires a detached source_instance without URLs or traversal"
                .into(),
        ));
    }
    Ok(cleaned)
}

fn open_illustrated_sqlite_ro(path: &Path) -> Result<(tempfile::TempDir, Connection)> {
    let (mut file, meta) = open_regular_no_symlink(path)?;
    if meta.len() < SQLITE_MAGIC.len() as u64 || meta.len() > MAX_SNAPSHOT_DB_BYTES {
        return Err(MonarrError::Parse(format!(
            "illustrated SQLite database '{}' size {} is out of bounds",
            path.display(),
            meta.len()
        )));
    }
    let mut header = [0u8; 16];
    file.read_exact(&mut header)?;
    if &header != SQLITE_MAGIC {
        return Err(MonarrError::Parse(format!(
            "file '{}' is not a valid SQLite 3 database",
            path.display()
        )));
    }
    drop(file);

    let Some((tmp, conn, _warning)) = open_sqlite_snapshot_with_warning(path)? else {
        return Err(MonarrError::NotFound(format!(
            "illustrated SQLite database '{}' not found",
            path.display()
        )));
    };
    conn.execute_batch(
        "PRAGMA query_only = ON; PRAGMA trusted_schema = OFF; PRAGMA busy_timeout = 1000;",
    )
    .map_err(|e| {
        MonarrError::Database(format!(
            "configure read-only illustrated SQLite '{}': {e}",
            path.display()
        ))
    })?;
    let qc: String = conn
        .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
        .map_err(|e| {
            MonarrError::Database(format!(
                "illustrated SQLite quick_check failed for '{}': {e}",
                path.display()
            ))
        })?;
    if qc != "ok" {
        return Err(MonarrError::Database(format!(
            "illustrated SQLite '{}' failed quick_check(1): {qc}",
            path.display()
        )));
    }
    Ok((tmp, conn))
}

fn sqlite_table_exists(conn: &Connection, table: &str) -> Result<bool> {
    let found: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND lower(name) = lower(?1) LIMIT 1",
            params![table],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(format!("inspect sqlite_master: {e}")))?;
    Ok(found.is_some())
}

fn sqlite_table_columns(conn: &Connection, table: &str) -> Result<BTreeSet<String>> {
    // Only called with static allowlisted table identifiers.
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| MonarrError::Database(format!("inspect columns of '{table}': {e}")))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| MonarrError::Database(format!("read columns of '{table}': {e}")))?;
    let mut cols = BTreeSet::new();
    for col in rows {
        cols.insert(
            col.map_err(|e| MonarrError::Database(e.to_string()))?
                .to_ascii_lowercase(),
        );
    }
    Ok(cols)
}

fn sanitize_optional_path(raw: Option<String>) -> Option<String> {
    let cleaned = raw?;
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c == '\0') {
        return None;
    }
    Some(trimmed.to_string())
}

fn format_chapter_number(raw: f64) -> String {
    if !raw.is_finite() {
        return "0".to_string();
    }
    if (raw - raw.round()).abs() < 1e-6 {
        format!("{}", raw.round() as i64)
    } else {
        let s = format!("{raw:.4}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Read-only SQLite extractor for **Kapowarr** (`volumes`, `issues`, `root_folders`, optional `issues_files`/`files`).
pub fn extract_kapowarr_sqlite(
    db_path: &Path,
    source_instance: &str,
) -> Result<ExtractedIllustratedLibrary> {
    let instance = validate_sqlite_source_instance(source_instance)?;
    let (_snap_tmp, conn) = open_illustrated_sqlite_ro(db_path)?;

    if !sqlite_table_exists(&conn, "volumes")? || !sqlite_table_exists(&conn, "issues")? {
        return Err(MonarrError::Parse(
            "Kapowarr SQLite missing required 'volumes' or 'issues' tables".into(),
        ));
    }

    let mut root_folder_by_id: BTreeMap<i64, String> = BTreeMap::new();
    let mut root_paths_set: BTreeSet<String> = BTreeSet::new();
    if sqlite_table_exists(&conn, "root_folders")? {
        let mut stmt = conn
            .prepare("SELECT id, folder FROM root_folders ORDER BY id ASC LIMIT ?1")
            .map_err(|e| MonarrError::Database(format!("query kapowarr root_folders: {e}")))?;
        let rows = stmt
            .query_map(params![(MAX_PREVIEW_ITEMS + 1) as i64], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .map_err(|e| MonarrError::Database(format!("iterate kapowarr root_folders: {e}")))?;
        for row in rows {
            let (id, folder) = row.map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some(clean) = sanitize_optional_path(folder) {
                root_paths_set.insert(clean.clone());
                root_folder_by_id.insert(id, clean);
            }
        }
    }

    let vol_cols = sqlite_table_columns(&conn, "volumes")?;
    let has_root_folder = vol_cols.contains("root_folder");
    let has_folder = vol_cols.contains("folder");
    let has_special = vol_cols.contains("special_version");
    let has_cv = vol_cols.contains("comicvine_id");
    let has_year = vol_cols.contains("year");

    let vol_sql = format!(
        "SELECT id, title, {}, {}, monitored, {}, {}, {} FROM volumes ORDER BY id ASC LIMIT ?1",
        if has_cv { "comicvine_id" } else { "NULL" },
        if has_year { "year" } else { "NULL" },
        if has_root_folder {
            "root_folder"
        } else {
            "NULL"
        },
        if has_folder { "folder" } else { "NULL" },
        if has_special {
            "special_version"
        } else {
            "NULL"
        },
    );
    struct KapowarrVolumeRow {
        id: i64,
        title: Option<String>,
        cv_id: Option<i64>,
        year: Option<i64>,
        monitored: Option<i64>,
        root_id: Option<i64>,
        folder: Option<String>,
        special: Option<String>,
    }

    let mut series = Vec::new();
    let mut special_by_vol: BTreeMap<i64, String> = BTreeMap::new();
    let mut truncated = false;
    {
        let mut stmt = conn
            .prepare(&vol_sql)
            .map_err(|e| MonarrError::Database(format!("query kapowarr volumes: {e}")))?;
        let rows = stmt
            .query_map(params![(MAX_PREVIEW_ITEMS + 1) as i64], |r| {
                Ok(KapowarrVolumeRow {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    cv_id: r.get(2)?,
                    year: r.get(3)?,
                    monitored: r.get(4)?,
                    root_id: r.get(5)?,
                    folder: r.get(6)?,
                    special: r.get(7)?,
                })
            })
            .map_err(|e| MonarrError::Database(format!("iterate kapowarr volumes: {e}")))?;
        for row in rows {
            if series.len() >= MAX_PREVIEW_ITEMS {
                truncated = true;
                break;
            }
            let KapowarrVolumeRow {
                id,
                title,
                cv_id,
                year,
                monitored,
                root_id,
                folder,
                special,
            } = row.map_err(|e| MonarrError::Database(e.to_string()))?;
            let title_clean = title
                .as_deref()
                .and_then(clean_opt)
                .unwrap_or_else(|| format!("Volume {id}"));
            let root_path = root_id
                .and_then(|rid| root_folder_by_id.get(&rid).cloned())
                .or_else(|| sanitize_optional_path(folder));
            if let Some(ref rp) = root_path {
                root_paths_set.insert(rp.clone());
            }
            if let Some(sp) = special.as_deref().and_then(clean_opt) {
                special_by_vol.insert(id, sp.to_ascii_lowercase());
            }
            series.push(ExtractedIllustratedSeries {
                source_run_id: id.to_string(),
                title: title_clean,
                year,
                foreign_run_id: cv_id.map(|cv| format!("comicvine:{cv}")),
                monitored: monitored.unwrap_or(0) != 0,
                root_path,
                source_provider: Some("comicvine".to_string()),
            });
        }
    }

    let mut files_by_issue: BTreeMap<i64, String> = BTreeMap::new();
    if sqlite_table_exists(&conn, "issues_files")? && sqlite_table_exists(&conn, "files")? {
        let mut stmt = conn
            .prepare(
                "SELECT ifl.issue_id, f.filepath
                 FROM issues_files ifl
                 INNER JOIN files f ON f.id = ifl.file_id
                 ORDER BY ifl.issue_id ASC LIMIT ?1",
            )
            .map_err(|e| MonarrError::Database(format!("query kapowarr issues_files: {e}")))?;
        let rows = stmt
            .query_map(params![(MAX_PREVIEW_ITEMS + 1) as i64], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .map_err(|e| MonarrError::Database(format!("iterate kapowarr issues_files: {e}")))?;
        for (seen_files, row) in rows.enumerate() {
            if seen_files >= MAX_PREVIEW_ITEMS {
                truncated = true;
                break;
            }
            let (issue_id, filepath) = row.map_err(|e| MonarrError::Database(e.to_string()))?;
            if let Some(fp) = sanitize_optional_path(filepath) {
                files_by_issue.entry(issue_id).or_insert(fp);
            }
        }
    }

    let iss_cols = sqlite_table_columns(&conn, "issues")?;
    let iss_has_cv = iss_cols.contains("comicvine_id");
    let iss_has_title = iss_cols.contains("title");
    let iss_sql = format!(
        "SELECT id, volume_id, issue_number, {}, {}, monitored FROM issues ORDER BY volume_id ASC, id ASC LIMIT ?1",
        if iss_has_cv { "comicvine_id" } else { "NULL" },
        if iss_has_title { "title" } else { "NULL" },
    );
    let mut units = Vec::new();
    {
        let mut stmt = conn
            .prepare(&iss_sql)
            .map_err(|e| MonarrError::Database(format!("query kapowarr issues: {e}")))?;
        let rows = stmt
            .query_map(params![(MAX_PREVIEW_ITEMS + 1) as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                ))
            })
            .map_err(|e| MonarrError::Database(format!("iterate kapowarr issues: {e}")))?;
        for row in rows {
            if units.len() >= MAX_PREVIEW_ITEMS {
                truncated = true;
                break;
            }
            let (id, vol_id, num_opt, cv_id, title, monitored) =
                row.map_err(|e| MonarrError::Database(e.to_string()))?;
            let number = num_opt
                .as_deref()
                .and_then(clean_opt)
                .unwrap_or_else(|| "0".to_string());
            let item_kind = match special_by_vol.get(&vol_id).map(String::as_str) {
                Some(s) if s.contains("annual") => IllustratedItemKind::Annual,
                Some(s) if s.contains("special") || s.contains("one-shot") => {
                    IllustratedItemKind::Special
                }
                _ if number.to_ascii_lowercase().contains("annual") => IllustratedItemKind::Annual,
                _ => IllustratedItemKind::Issue,
            };
            let file_path = files_by_issue.get(&id).cloned();
            units.push(ExtractedIllustratedUnit {
                source_item_id: id.to_string(),
                source_run_id: vol_id.to_string(),
                item_kind,
                number,
                title: title.as_deref().and_then(clean_opt),
                language: Some("en".to_string()),
                translation: None,
                monitored: monitored.unwrap_or(0) != 0,
                downloaded: file_path.is_some(),
                read: None,
                foreign_item_id: cv_id.map(|cv| format!("comicvine:{cv}")),
                file_path,
            });
        }
    }

    Ok(ExtractedIllustratedLibrary {
        manager: IllustratedManagerKind::Kapowarr,
        source_instance: instance,
        read_only: true,
        root_paths: root_paths_set.into_iter().collect(),
        series,
        units,
        truncated,
    })
}

/// Read-only SQLite extractor for **Mylar3** (`comics`, `issues`, optional `annuals`).
pub fn extract_mylar3_sqlite(
    db_path: &Path,
    source_instance: &str,
) -> Result<ExtractedIllustratedLibrary> {
    let instance = validate_sqlite_source_instance(source_instance)?;
    let (_snap_tmp, conn) = open_illustrated_sqlite_ro(db_path)?;

    if !sqlite_table_exists(&conn, "comics")? || !sqlite_table_exists(&conn, "issues")? {
        return Err(MonarrError::Parse(
            "Mylar3 SQLite missing required 'comics' or 'issues' tables".into(),
        ));
    }

    let comic_cols = sqlite_table_columns(&conn, "comics")?;
    let has_year = comic_cols.contains("comicyear");
    let has_status = comic_cols.contains("status");
    let has_location = comic_cols.contains("comiclocation");
    let comic_sql = format!(
        "SELECT ComicID, ComicName, {}, {}, {} FROM comics ORDER BY ComicID ASC LIMIT ?1",
        if has_year { "ComicYear" } else { "NULL" },
        if has_status { "Status" } else { "NULL" },
        if has_location {
            "ComicLocation"
        } else {
            "NULL"
        },
    );

    let mut series = Vec::new();
    let mut root_paths_set = BTreeSet::new();
    let mut truncated = false;
    {
        let mut stmt = conn
            .prepare(&comic_sql)
            .map_err(|e| MonarrError::Database(format!("query mylar3 comics: {e}")))?;
        let rows = stmt
            .query_map(params![(MAX_PREVIEW_ITEMS + 1) as i64], |r| {
                Ok((
                    r.get::<_, rusqlite::types::Value>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<rusqlite::types::Value>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(|e| MonarrError::Database(format!("iterate mylar3 comics: {e}")))?;
        for row in rows {
            if series.len() >= MAX_PREVIEW_ITEMS {
                truncated = true;
                break;
            }
            let (raw_id, name, raw_year, status, location) =
                row.map_err(|e| MonarrError::Database(e.to_string()))?;
            let comic_id = sqlite_value_to_id(&raw_id)?;
            let year = raw_year.and_then(|v| match v {
                rusqlite::types::Value::Integer(n) => Some(n),
                rusqlite::types::Value::Text(s) => s.trim().parse::<i64>().ok(),
                _ => None,
            });
            let monitored = status
                .as_deref()
                .map(|s| !s.eq_ignore_ascii_case("paused") && !s.eq_ignore_ascii_case("ended"))
                .unwrap_or(true);
            let root_path = sanitize_optional_path(location);
            if let Some(ref rp) = root_path {
                root_paths_set.insert(rp.clone());
            }
            series.push(ExtractedIllustratedSeries {
                source_run_id: comic_id.clone(),
                title: name
                    .as_deref()
                    .and_then(clean_opt)
                    .unwrap_or_else(|| format!("Comic {comic_id}")),
                year,
                foreign_run_id: Some(format!("comicvine:{comic_id}")),
                monitored,
                root_path,
                source_provider: Some("comicvine".to_string()),
            });
        }
    }

    let mut units = Vec::new();
    let extract_mylar_table = |table: &str,
                               kind: IllustratedItemKind,
                               units: &mut Vec<ExtractedIllustratedUnit>,
                               truncated: &mut bool|
     -> Result<()> {
        if !sqlite_table_exists(&conn, table)? {
            return Ok(());
        }
        let cols = sqlite_table_columns(&conn, table)?;
        let has_name = cols.contains("issuename");
        let has_status = cols.contains("status");
        let has_loc = cols.contains("location");
        let sql = format!(
            "SELECT IssueID, ComicID, Issue_Number, {}, {}, {} FROM {table} ORDER BY ComicID ASC, IssueID ASC LIMIT ?1",
            if has_name { "IssueName" } else { "NULL" },
            if has_status { "Status" } else { "NULL" },
            if has_loc { "Location" } else { "NULL" },
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| MonarrError::Database(format!("query mylar3 {table}: {e}")))?;
        let rows = stmt
            .query_map(params![(MAX_PREVIEW_ITEMS + 1) as i64], |r| {
                Ok((
                    r.get::<_, rusqlite::types::Value>(0)?,
                    r.get::<_, rusqlite::types::Value>(1)?,
                    r.get::<_, Option<rusqlite::types::Value>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(|e| MonarrError::Database(format!("iterate mylar3 {table}: {e}")))?;
        for row in rows {
            if units.len() >= MAX_PREVIEW_ITEMS {
                *truncated = true;
                break;
            }
            let (raw_id, raw_comic_id, raw_num, title, status, loc) =
                row.map_err(|e| MonarrError::Database(e.to_string()))?;
            let issue_id = sqlite_value_to_id(&raw_id)?;
            let comic_id = sqlite_value_to_id(&raw_comic_id)?;
            let number = raw_num
                .as_ref()
                .and_then(sqlite_value_to_opt_str)
                .and_then(|s| clean_opt(&s))
                .unwrap_or_else(|| "0".to_string());
            let status_low = status
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            let downloaded = matches!(status_low.as_str(), "downloaded" | "archived")
                || sanitize_optional_path(loc.clone()).is_some();
            let monitored = !matches!(status_low.as_str(), "ignored" | "skipped");
            units.push(ExtractedIllustratedUnit {
                source_item_id: issue_id.clone(),
                source_run_id: comic_id,
                item_kind: kind,
                number,
                title: title.as_deref().and_then(clean_opt),
                language: Some("en".to_string()),
                translation: None,
                monitored,
                downloaded,
                read: None,
                foreign_item_id: Some(format!("comicvine:{issue_id}")),
                file_path: sanitize_optional_path(loc),
            });
        }
        Ok(())
    };

    extract_mylar_table(
        "issues",
        IllustratedItemKind::Issue,
        &mut units,
        &mut truncated,
    )?;
    extract_mylar_table(
        "annuals",
        IllustratedItemKind::Annual,
        &mut units,
        &mut truncated,
    )?;

    Ok(ExtractedIllustratedLibrary {
        manager: IllustratedManagerKind::Mylar3,
        source_instance: instance,
        read_only: true,
        root_paths: root_paths_set.into_iter().collect(),
        series,
        units,
        truncated,
    })
}

/// Read-only SQLite extractor for **Suwayomi** (`manga`, `chapter`).
pub fn extract_suwayomi_sqlite(
    db_path: &Path,
    source_instance: &str,
) -> Result<ExtractedIllustratedLibrary> {
    let instance = validate_sqlite_source_instance(source_instance)?;
    let (_snap_tmp, conn) = open_illustrated_sqlite_ro(db_path)?;

    if !sqlite_table_exists(&conn, "manga")? || !sqlite_table_exists(&conn, "chapter")? {
        return Err(MonarrError::Parse(
            "Suwayomi SQLite missing required 'manga' or 'chapter' tables".into(),
        ));
    }

    let manga_cols = sqlite_table_columns(&conn, "manga")?;
    let has_url = manga_cols.contains("url");
    let has_source = manga_cols.contains("source");
    let has_in_lib = manga_cols.contains("in_library");
    let manga_sql = format!(
        "SELECT id, title, {}, {}, {} FROM manga ORDER BY id ASC LIMIT ?1",
        if has_url { "url" } else { "NULL" },
        if has_source { "source" } else { "NULL" },
        if has_in_lib { "in_library" } else { "1" },
    );

    let mut series = Vec::new();
    let mut truncated = false;
    {
        let mut stmt = conn
            .prepare(&manga_sql)
            .map_err(|e| MonarrError::Database(format!("query suwayomi manga: {e}")))?;
        let rows = stmt
            .query_map(params![(MAX_PREVIEW_ITEMS + 1) as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<rusqlite::types::Value>>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                ))
            })
            .map_err(|e| MonarrError::Database(format!("iterate suwayomi manga: {e}")))?;
        for row in rows {
            if series.len() >= MAX_PREVIEW_ITEMS {
                truncated = true;
                break;
            }
            let (id, title, url, source, in_lib) =
                row.map_err(|e| MonarrError::Database(e.to_string()))?;
            let src_str = source.as_ref().and_then(sqlite_value_to_opt_str);
            let foreign_run_id = match (src_str.as_deref(), url.as_deref().and_then(clean_opt)) {
                (Some(s), Some(u)) => Some(format!("suwayomi:{s}:{u}")),
                (None, Some(u)) => Some(format!("suwayomi:{u}")),
                _ => None,
            };
            series.push(ExtractedIllustratedSeries {
                source_run_id: id.to_string(),
                title: title
                    .as_deref()
                    .and_then(clean_opt)
                    .unwrap_or_else(|| format!("Manga {id}")),
                year: None,
                foreign_run_id,
                monitored: in_lib.unwrap_or(0) != 0,
                root_path: None,
                source_provider: src_str,
            });
        }
    }

    let ch_cols = sqlite_table_columns(&conn, "chapter")?;
    let read_col = if ch_cols.contains("is_read") {
        "is_read"
    } else if ch_cols.contains("read") {
        "read"
    } else {
        "NULL"
    };
    let dl_col = if ch_cols.contains("is_downloaded") {
        "is_downloaded"
    } else if ch_cols.contains("downloaded") {
        "downloaded"
    } else {
        "0"
    };
    let scan_col = if ch_cols.contains("scanlator") {
        "scanlator"
    } else {
        "NULL"
    };
    let url_col = if ch_cols.contains("url") {
        "url"
    } else {
        "NULL"
    };
    let ch_sql = format!(
        "SELECT id, manga_id, chapter_number, name, {scan_col}, {dl_col}, {read_col}, {url_col}
         FROM chapter ORDER BY manga_id ASC, id ASC LIMIT ?1"
    );

    struct SuwayomiChapterRow {
        id: i64,
        manga_id: i64,
        ch_num: Option<f64>,
        name: Option<String>,
        scanlator: Option<String>,
        downloaded: Option<i64>,
        read: Option<i64>,
        url: Option<String>,
    }

    let mut units = Vec::new();
    {
        let mut stmt = conn
            .prepare(&ch_sql)
            .map_err(|e| MonarrError::Database(format!("query suwayomi chapter: {e}")))?;
        let rows = stmt
            .query_map(params![(MAX_PREVIEW_ITEMS + 1) as i64], |r| {
                Ok(SuwayomiChapterRow {
                    id: r.get(0)?,
                    manga_id: r.get(1)?,
                    ch_num: r.get(2)?,
                    name: r.get(3)?,
                    scanlator: r.get(4)?,
                    downloaded: r.get(5)?,
                    read: r.get(6)?,
                    url: r.get(7)?,
                })
            })
            .map_err(|e| MonarrError::Database(format!("iterate suwayomi chapter: {e}")))?;
        for row in rows {
            if units.len() >= MAX_PREVIEW_ITEMS {
                truncated = true;
                break;
            }
            let SuwayomiChapterRow {
                id,
                manga_id,
                ch_num,
                name,
                scanlator,
                downloaded,
                read,
                url,
            } = row.map_err(|e| MonarrError::Database(e.to_string()))?;
            let number = ch_num
                .map(format_chapter_number)
                .unwrap_or_else(|| "0".to_string());
            units.push(ExtractedIllustratedUnit {
                source_item_id: id.to_string(),
                source_run_id: manga_id.to_string(),
                item_kind: IllustratedItemKind::Chapter,
                number,
                title: name.as_deref().and_then(clean_opt),
                language: None,
                translation: scanlator.as_deref().and_then(clean_opt),
                monitored: true,
                downloaded: downloaded.unwrap_or(0) != 0,
                read: read.map(|v| v != 0),
                foreign_item_id: url.as_deref().and_then(clean_opt),
                file_path: None,
            });
        }
    }

    Ok(ExtractedIllustratedLibrary {
        manager: IllustratedManagerKind::Suwayomi,
        source_instance: instance,
        read_only: true,
        root_paths: Vec::new(),
        series,
        units,
        truncated,
    })
}

/// Read-only SQLite extractor for **Kaizoku** (`Manga`/`manga`, `Chapter`/`chapter`).
pub fn extract_kaizoku_sqlite(
    db_path: &Path,
    source_instance: &str,
) -> Result<ExtractedIllustratedLibrary> {
    let instance = validate_sqlite_source_instance(source_instance)?;
    let (_snap_tmp, conn) = open_illustrated_sqlite_ro(db_path)?;

    if !sqlite_table_exists(&conn, "Manga")? || !sqlite_table_exists(&conn, "Chapter")? {
        return Err(MonarrError::Parse(
            "Kaizoku SQLite missing required 'Manga' or 'Chapter' tables".into(),
        ));
    }

    let manga_cols = sqlite_table_columns(&conn, "Manga")?;
    let source_col = if manga_cols.contains("source") {
        "source"
    } else {
        "NULL"
    };
    let anilist_col = if manga_cols.contains("anilistid") {
        "anilistId"
    } else if manga_cols.contains("anilist_id") {
        "anilist_id"
    } else {
        "NULL"
    };
    let mal_col = if manga_cols.contains("malid") {
        "malId"
    } else if manga_cols.contains("mal_id") {
        "mal_id"
    } else {
        "NULL"
    };
    let path_col = if manga_cols.contains("path") {
        "path"
    } else if manga_cols.contains("root_path") {
        "root_path"
    } else {
        "NULL"
    };
    let mon_col = if manga_cols.contains("monitored") {
        "monitored"
    } else {
        "1"
    };
    let manga_sql = format!(
        "SELECT id, title, {source_col}, {anilist_col}, {mal_col}, {path_col}, {mon_col}
         FROM Manga ORDER BY id ASC LIMIT ?1"
    );

    let mut series = Vec::new();
    let mut root_paths_set = BTreeSet::new();
    let mut truncated = false;
    {
        let mut stmt = conn
            .prepare(&manga_sql)
            .map_err(|e| MonarrError::Database(format!("query kaizoku Manga: {e}")))?;
        let rows = stmt
            .query_map(params![(MAX_PREVIEW_ITEMS + 1) as i64], |r| {
                Ok((
                    r.get::<_, rusqlite::types::Value>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                ))
            })
            .map_err(|e| MonarrError::Database(format!("iterate kaizoku Manga: {e}")))?;
        for row in rows {
            if series.len() >= MAX_PREVIEW_ITEMS {
                truncated = true;
                break;
            }
            let (raw_id, title, source, anilist_id, mal_id, path, monitored) =
                row.map_err(|e| MonarrError::Database(e.to_string()))?;
            let id = sqlite_value_to_id(&raw_id)?;
            let foreign_run_id = anilist_id
                .map(|a| format!("anilist:{a}"))
                .or_else(|| mal_id.map(|m| format!("mal:{m}")));
            let root_path = sanitize_optional_path(path);
            if let Some(ref rp) = root_path {
                root_paths_set.insert(rp.clone());
            }
            series.push(ExtractedIllustratedSeries {
                source_run_id: id.clone(),
                title: title
                    .as_deref()
                    .and_then(clean_opt)
                    .unwrap_or_else(|| format!("Manga {id}")),
                year: None,
                foreign_run_id,
                monitored: monitored.unwrap_or(1) != 0,
                root_path,
                source_provider: source.as_deref().and_then(clean_opt),
            });
        }
    }

    let ch_cols = sqlite_table_columns(&conn, "Chapter")?;
    let manga_fk = if ch_cols.contains("mangaid") {
        "mangaId"
    } else {
        "manga_id"
    };
    let num_col = if ch_cols.contains("number") {
        "number"
    } else {
        "chapter"
    };
    let title_col = if ch_cols.contains("title") {
        "title"
    } else {
        "NULL"
    };
    let lang_col = if ch_cols.contains("language") {
        "language"
    } else {
        "NULL"
    };
    let scan_col = if ch_cols.contains("scanlator") {
        "scanlator"
    } else {
        "NULL"
    };
    let file_col = if ch_cols.contains("filename") {
        "fileName"
    } else if ch_cols.contains("file_path") {
        "file_path"
    } else {
        "NULL"
    };
    let dl_col = if ch_cols.contains("downloaded") {
        "downloaded"
    } else {
        "NULL"
    };
    let read_col = if ch_cols.contains("read") {
        "read"
    } else {
        "NULL"
    };
    let ch_sql = format!(
        "SELECT id, {manga_fk}, {num_col}, {title_col}, {lang_col}, {scan_col}, {file_col}, {dl_col}, {read_col}
         FROM Chapter ORDER BY {manga_fk} ASC, id ASC LIMIT ?1"
    );

    struct KaizokuChapterRow {
        raw_id: rusqlite::types::Value,
        raw_mid: rusqlite::types::Value,
        raw_num: Option<rusqlite::types::Value>,
        title: Option<String>,
        lang: Option<String>,
        scanlator: Option<String>,
        file_name: Option<String>,
        dl: Option<i64>,
        read: Option<i64>,
    }

    let mut units = Vec::new();
    {
        let mut stmt = conn
            .prepare(&ch_sql)
            .map_err(|e| MonarrError::Database(format!("query kaizoku Chapter: {e}")))?;
        let rows = stmt
            .query_map(params![(MAX_PREVIEW_ITEMS + 1) as i64], |r| {
                Ok(KaizokuChapterRow {
                    raw_id: r.get(0)?,
                    raw_mid: r.get(1)?,
                    raw_num: r.get(2)?,
                    title: r.get(3)?,
                    lang: r.get(4)?,
                    scanlator: r.get(5)?,
                    file_name: r.get(6)?,
                    dl: r.get(7)?,
                    read: r.get(8)?,
                })
            })
            .map_err(|e| MonarrError::Database(format!("iterate kaizoku Chapter: {e}")))?;
        for row in rows {
            if units.len() >= MAX_PREVIEW_ITEMS {
                truncated = true;
                break;
            }
            let KaizokuChapterRow {
                raw_id,
                raw_mid,
                raw_num,
                title,
                lang,
                scanlator,
                file_name,
                dl,
                read,
            } = row.map_err(|e| MonarrError::Database(e.to_string()))?;
            let id = sqlite_value_to_id(&raw_id)?;
            let mid = sqlite_value_to_id(&raw_mid)?;
            let number = raw_num
                .as_ref()
                .and_then(sqlite_value_to_opt_str)
                .and_then(|s| clean_opt(&s))
                .unwrap_or_else(|| "0".to_string());
            let file_path = sanitize_optional_path(file_name);
            let downloaded = dl.map(|v| v != 0).unwrap_or_else(|| file_path.is_some());
            units.push(ExtractedIllustratedUnit {
                source_item_id: id,
                source_run_id: mid,
                item_kind: IllustratedItemKind::Chapter,
                number,
                title: title.as_deref().and_then(clean_opt),
                language: lang.as_deref().and_then(clean_opt),
                translation: scanlator.as_deref().and_then(clean_opt),
                monitored: true,
                downloaded,
                read: read.map(|v| v != 0),
                foreign_item_id: None,
                file_path,
            });
        }
    }

    Ok(ExtractedIllustratedLibrary {
        manager: IllustratedManagerKind::Kaizoku,
        source_instance: instance,
        read_only: true,
        root_paths: root_paths_set.into_iter().collect(),
        series,
        units,
        truncated,
    })
}

fn sqlite_value_to_id(val: &rusqlite::types::Value) -> Result<String> {
    sqlite_value_to_opt_str(val)
        .and_then(|s| clean_opt(&s))
        .ok_or_else(|| MonarrError::Parse("empty or non-scalar SQLite identifier".into()))
}

fn sqlite_value_to_opt_str(val: &rusqlite::types::Value) -> Option<String> {
    match val {
        rusqlite::types::Value::Integer(n) => Some(n.to_string()),
        rusqlite::types::Value::Real(f) => Some(format_chapter_number(*f)),
        rusqlite::types::Value::Text(s) => Some(s.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn kapowarr_fixture(source_instance: &str) -> IllustratedSnapshotInput {
        IllustratedSnapshotInput {
            schema: SNAPSHOT_SCHEMA.into(),
            source_kind: IllustratedSourceKind::Kapowarr,
            source_instance: source_instance.into(),
            read_only: true,
            runs: vec![
                IllustratedRunInput {
                    run_id: "1".into(),
                    title: Some("Shared Title".into()),
                    year: Some(1986),
                    foreign_run_id: Some("cv-100".into()),
                },
                IllustratedRunInput {
                    run_id: "2".into(),
                    title: Some("Shared Title".into()),
                    year: Some(2016),
                    foreign_run_id: Some("cv-200".into()),
                },
            ],
            items: vec![
                IllustratedItemInput {
                    source_item_id: "10".into(),
                    run_id: "1".into(),
                    item_kind: IllustratedItemKind::Issue,
                    number: "1".into(),
                    title: Some("First Printing".into()),
                    language: Some("eng".into()),
                    translation: Some("official".into()),
                    monitored: Some(true),
                    foreign_item_id: Some("cvi-1".into()),
                },
                IllustratedItemInput {
                    source_item_id: "11".into(),
                    run_id: "1".into(),
                    item_kind: IllustratedItemKind::Issue,
                    number: "1A".into(),
                    title: Some("Variant Cover 1A".into()),
                    language: Some("eng".into()),
                    translation: Some("official".into()),
                    monitored: Some(true),
                    foreign_item_id: Some("cvi-1a".into()),
                },
                IllustratedItemInput {
                    source_item_id: "12".into(),
                    run_id: "1".into(),
                    item_kind: IllustratedItemKind::Annual,
                    number: "1".into(),
                    title: Some("Annual #1".into()),
                    language: Some("eng".into()),
                    translation: Some("official".into()),
                    monitored: Some(true),
                    foreign_item_id: Some("cvi-ann-1".into()),
                },
                IllustratedItemInput {
                    source_item_id: "10".into(),
                    run_id: "2".into(),
                    item_kind: IllustratedItemKind::Issue,
                    number: "1".into(),
                    title: Some("Reboot #1".into()),
                    language: Some("eng".into()),
                    translation: Some("official".into()),
                    monitored: Some(true),
                    foreign_item_id: Some("cvi-201".into()),
                },
            ],
        }
    }

    fn manga_fixture(source_instance: &str) -> IllustratedSnapshotInput {
        IllustratedSnapshotInput {
            schema: SNAPSHOT_SCHEMA.into(),
            source_kind: IllustratedSourceKind::Manga,
            source_instance: source_instance.into(),
            read_only: true,
            runs: vec![IllustratedRunInput {
                run_id: "1".into(),
                title: Some("Shared Title".into()),
                year: Some(2020),
                foreign_run_id: Some("md-1".into()),
            }],
            items: vec![
                // Reuses run_id="1" and source_item_id="10" from Kapowarr fixture.
                IllustratedItemInput {
                    source_item_id: "10".into(),
                    run_id: "1".into(),
                    item_kind: IllustratedItemKind::Chapter,
                    number: "10".into(),
                    title: Some("Chapter 10".into()),
                    language: Some("eng".into()),
                    translation: Some("group-alpha".into()),
                    monitored: Some(true),
                    foreign_item_id: Some("ch-10-a".into()),
                },
                IllustratedItemInput {
                    source_item_id: "10".into(),
                    run_id: "1".into(),
                    item_kind: IllustratedItemKind::Chapter,
                    number: "10".into(),
                    title: Some("Chapter 10".into()),
                    language: Some("eng".into()),
                    translation: Some("group-beta".into()),
                    monitored: Some(true),
                    foreign_item_id: Some("ch-10-b".into()),
                },
                IllustratedItemInput {
                    source_item_id: "11".into(),
                    run_id: "1".into(),
                    item_kind: IllustratedItemKind::Chapter,
                    number: "10.5".into(),
                    title: Some("Omake 10.5".into()),
                    language: Some("jpn".into()),
                    translation: Some("raw".into()),
                    monitored: Some(false),
                    foreign_item_id: Some("ch-10.5".into()),
                },
                // Missing translation stays unresolved.
                IllustratedItemInput {
                    source_item_id: "12".into(),
                    run_id: "1".into(),
                    item_kind: IllustratedItemKind::Chapter,
                    number: "11".into(),
                    title: Some("Untranslated".into()),
                    language: Some("jpn".into()),
                    translation: None,
                    monitored: Some(false),
                    foreign_item_id: None,
                },
            ],
        }
    }

    #[test]
    fn stage_kapowarr_and_manga_snapshots_preserves_identities_and_replays_idempotently() {
        let dir = TempDir::new().unwrap();
        let kap_path = dir.path().join("kapowarr_snapshot.json");
        let manga_path = dir.path().join("manga_snapshot.json");

        // Deliberately reuse the same source_instance string across Kapowarr and manga.
        let kap_input = kapowarr_fixture("shared-instance");
        let manga_input = manga_fixture("shared-instance");
        std::fs::write(&kap_path, serde_json::to_vec_pretty(&kap_input).unwrap()).unwrap();
        std::fs::write(
            &manga_path,
            serde_json::to_vec_pretty(&manga_input).unwrap(),
        )
        .unwrap();
        let kap_bytes_before = std::fs::read(&kap_path).unwrap();
        let manga_bytes_before = std::fs::read(&manga_path).unwrap();

        let mut shadow_conn = Connection::open(dir.path().join("shadow_illustrated.db")).unwrap();

        for pass in 0..2 {
            let kap_preview = import_kapowarr_snapshot_file(&kap_path).unwrap();
            let manga_preview = import_manga_snapshot_file(&manga_path).unwrap();

            let kap_out =
                stage_illustrated_preview_to_shadow_catalog(&mut shadow_conn, &kap_preview)
                    .unwrap();
            let manga_out =
                stage_illustrated_preview_to_shadow_catalog(&mut shadow_conn, &manga_preview)
                    .unwrap();

            assert_eq!(kap_out.total_entries, 4);
            assert_eq!(manga_out.total_entries, 4);
            assert_eq!(kap_out.conflicts_held, 0);
            assert_eq!(manga_out.conflicts_held, 0);
            assert_eq!(kap_out.unresolved_entries, 0);
            assert_eq!(manga_out.unresolved_entries, 1);

            if pass == 0 {
                assert_eq!(kap_out.inserted_entries, 4);
                assert_eq!(kap_out.unchanged_entries, 0);
                assert_eq!(manga_out.inserted_entries, 4);
                assert_eq!(manga_out.unchanged_entries, 0);
            } else {
                assert_eq!(kap_out.inserted_entries, 0);
                assert_eq!(kap_out.unchanged_entries, 4);
                assert_eq!(manga_out.inserted_entries, 0);
                assert_eq!(manga_out.unchanged_entries, 4);
            }
        }

        let total_rows: i64 = shadow_conn
            .query_row("SELECT COUNT(*) FROM shadow_illustrated_entries", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(total_rows, 8);

        // Two runs with the same title ("Shared Title") remain separate.
        let kap_runs: i64 = shadow_conn
            .query_row(
                "SELECT COUNT(DISTINCT source_run_id) FROM shadow_illustrated_entries
                 WHERE source_kind = 'kapowarr' AND run_title = 'Shared Title'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kap_runs, 2);

        // Issue 1, Issue 1A, and Annual 1 in the same run remain distinct.
        let run1_numbers: BTreeSet<(String, String)> = {
            let mut stmt = shadow_conn
                .prepare(
                    "SELECT item_kind, item_number FROM shadow_illustrated_entries
                     WHERE source_kind = 'kapowarr' AND source_run_id = '1'",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(std::result::Result::unwrap)
                .collect()
        };
        assert_eq!(
            run1_numbers,
            BTreeSet::from([
                ("issue".to_string(), "1".to_string()),
                ("issue".to_string(), "1A".to_string()),
                ("annual".to_string(), "1".to_string()),
            ])
        );

        // Decimal chapter 10.5 vs 10 and two translations of chapter 10 remain distinct.
        let manga_chapters: BTreeSet<(String, String)> = {
            let mut stmt = shadow_conn
                .prepare(
                    "SELECT item_number, COALESCE(translation, 'none') FROM shadow_illustrated_entries
                     WHERE source_kind = 'manga' AND source_run_id = '1'",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(std::result::Result::unwrap)
                .collect()
        };
        assert_eq!(
            manga_chapters,
            BTreeSet::from([
                ("10".to_string(), "group-alpha".to_string()),
                ("10".to_string(), "group-beta".to_string()),
                ("10.5".to_string(), "raw".to_string()),
                ("11".to_string(), "none".to_string()),
            ])
        );

        // Reused run_id='1' and source_item_id='10' across Kapowarr and manga do not collide.
        let reused_count: i64 = shadow_conn
            .query_row(
                "SELECT COUNT(*) FROM shadow_illustrated_entries
                 WHERE source_instance = 'shared-instance' AND source_run_id = '1' AND source_item_id = '10'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reused_count, 3);

        // Source snapshot files are never modified.
        assert_eq!(std::fs::read(&kap_path).unwrap(), kap_bytes_before);
        assert_eq!(std::fs::read(&manga_path).unwrap(), manga_bytes_before);
    }

    #[test]
    fn stage_holds_conflicts_and_preserves_user_overrides_without_overwriting() {
        let mut shadow_conn = Connection::open_in_memory().unwrap();
        let mut input = kapowarr_fixture("kapowarr-main");
        let first = stage_kapowarr_snapshot_to_shadow_catalog(&mut shadow_conn, &input).unwrap();
        assert_eq!(first.inserted_entries, 4);
        assert_eq!(first.conflicts_held, 0);

        // Simulate a user override on item 10 in run 1, and a conflicting incoming update on item 11.
        shadow_conn
            .execute(
                "UPDATE shadow_illustrated_entries
                 SET user_override = 1, item_title = 'User Override Title', override_note = 'pinned'
                 WHERE source_item_id = '10' AND source_run_id = '1'",
                [],
            )
            .unwrap();

        input.items[0].title = Some("Incoming Overwrite Attempt".into());
        input.items[1].title = Some("Conflicting Variant Title".into());

        let second = stage_kapowarr_snapshot_to_shadow_catalog(&mut shadow_conn, &input).unwrap();
        assert_eq!(second.inserted_entries, 0);
        assert_eq!(second.unchanged_entries, 2);
        assert_eq!(second.overrides_preserved, 1);
        assert_eq!(second.conflicts_held, 2);

        let overridden_title: String = shadow_conn
            .query_row(
                "SELECT item_title FROM shadow_illustrated_entries
                 WHERE source_item_id = '10' AND source_run_id = '1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(overridden_title, "User Override Title");

        let non_overridden_title: String = shadow_conn
            .query_row(
                "SELECT item_title FROM shadow_illustrated_entries
                 WHERE source_item_id = '11' AND source_run_id = '1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(non_overridden_title, "Variant Cover 1A");

        let conflict_count: i64 = shadow_conn
            .query_row(
                "SELECT COUNT(*) FROM shadow_illustrated_conflicts",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(conflict_count, 2);
    }

    #[test]
    fn refuses_mismatched_source_kind_non_readonly_and_unrelated_database() {
        let kap_input = kapowarr_fixture("kapowarr-main");
        assert!(import_manga_snapshot(&kap_input).is_err());

        let mut non_ro = kap_input.clone();
        non_ro.read_only = false;
        assert!(import_kapowarr_snapshot(&non_ro).is_err());

        let dir = TempDir::new().unwrap();
        let prod_db = dir.path().join("unrelated.db");
        {
            let conn = Connection::open(&prod_db).unwrap();
            conn.execute_batch("CREATE TABLE keep_me (id INTEGER PRIMARY KEY);")
                .unwrap();
        }
        let bytes_before = std::fs::read(&prod_db).unwrap();
        let mut conn = Connection::open(&prod_db).unwrap();
        let preview = import_kapowarr_snapshot(&kap_input).unwrap();
        assert!(stage_illustrated_preview_to_shadow_catalog(&mut conn, &preview).is_err());
        drop(conn);
        assert_eq!(std::fs::read(&prod_db).unwrap(), bytes_before);
    }

    #[test]
    fn extract_kapowarr_sqlite_reads_volumes_issues_files_readonly_and_stages() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kapowarr.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 CREATE TABLE root_folders (id INTEGER PRIMARY KEY, folder TEXT NOT NULL);
                 CREATE TABLE volumes (
                     id INTEGER PRIMARY KEY,
                     comicvine_id INTEGER,
                     title TEXT NOT NULL,
                     year INTEGER,
                     monitored INTEGER NOT NULL,
                     root_folder INTEGER,
                     folder TEXT,
                     special_version TEXT
                 );
                 CREATE TABLE issues (
                     id INTEGER PRIMARY KEY,
                     volume_id INTEGER NOT NULL,
                     comicvine_id INTEGER,
                     issue_number TEXT NOT NULL,
                     title TEXT,
                     monitored INTEGER NOT NULL
                 );
                 CREATE TABLE files (id INTEGER PRIMARY KEY, filepath TEXT NOT NULL);
                 CREATE TABLE issues_files (issue_id INTEGER NOT NULL, file_id INTEGER NOT NULL);

                 INSERT INTO root_folders VALUES (1, '/comics/main');
                 INSERT INTO volumes VALUES
                     (10, 4050, 'Starlight', 2024, 1, 1, '/comics/main/Starlight', NULL),
                     (11, 4051, 'Starlight Annuals', 2025, 1, 1, '/comics/main/Starlight Annuals', 'annual');
                 INSERT INTO issues VALUES
                     (100, 10, 9001, '1', 'First Issue', 1),
                     (101, 10, 9002, '1A', 'Variant Cover', 1),
                     (102, 11, 9003, '1', 'Annual One', 0);
                 INSERT INTO files VALUES (500, '/comics/main/Starlight/Starlight 001.cbz');
                 INSERT INTO issues_files VALUES (100, 500);",
            )
            .unwrap();
        }
        let bytes_before = std::fs::read(&db_path).unwrap();

        let extracted = extract_kapowarr_sqlite(&db_path, "kapowarr-prod").unwrap();
        assert_eq!(extracted.manager, IllustratedManagerKind::Kapowarr);
        assert!(extracted.read_only);
        assert!(!extracted.truncated);
        assert_eq!(extracted.series.len(), 2);
        assert_eq!(
            extracted.series[0].foreign_run_id.as_deref(),
            Some("comicvine:4050")
        );
        assert_eq!(extracted.units.len(), 3);
        assert!(extracted.units[0].downloaded);
        assert_eq!(
            extracted.units[0].file_path.as_deref(),
            Some("/comics/main/Starlight/Starlight 001.cbz")
        );
        assert!(!extracted.units[1].downloaded);
        assert_eq!(extracted.units[2].item_kind, IllustratedItemKind::Annual);
        assert!(!extracted.units[2].monitored);

        // Plugs cleanly into Monarr's shadow staging schema with idempotent replay.
        let snapshot = extracted.to_snapshot_input();
        let mut shadow = Connection::open_in_memory().unwrap();
        let first = stage_kapowarr_snapshot_to_shadow_catalog(&mut shadow, &snapshot).unwrap();
        assert_eq!(first.inserted_entries, 3);
        let second = stage_kapowarr_snapshot_to_shadow_catalog(&mut shadow, &snapshot).unwrap();
        assert_eq!(second.inserted_entries, 0);
        assert_eq!(second.unchanged_entries, 3);

        // Source SQLite file is untouched (strict read-only).
        assert_eq!(std::fs::read(&db_path).unwrap(), bytes_before);
    }

    #[test]
    fn extract_mylar3_sqlite_reads_comics_issues_annuals_readonly_and_stages() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("mylar.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 CREATE TABLE comics (
                     ComicID TEXT PRIMARY KEY,
                     ComicName TEXT NOT NULL,
                     ComicYear TEXT,
                     Status TEXT,
                     ComicLocation TEXT
                 );
                 CREATE TABLE issues (
                     IssueID TEXT PRIMARY KEY,
                     ComicID TEXT NOT NULL,
                     Issue_Number TEXT NOT NULL,
                     IssueName TEXT,
                     Status TEXT,
                     Location TEXT
                 );
                 CREATE TABLE annuals (
                     IssueID TEXT PRIMARY KEY,
                     ComicID TEXT NOT NULL,
                     Issue_Number TEXT NOT NULL,
                     IssueName TEXT,
                     Status TEXT,
                     Location TEXT
                 );
                 INSERT INTO comics VALUES ('4050-1', 'Nebula Knights', '2023', 'Active', '/comics/Nebula Knights');
                 INSERT INTO comics VALUES ('4050-2', 'Paused Series', '2020', 'Paused', '/comics/Paused');
                 INSERT INTO issues VALUES ('i-1', '4050-1', '1', 'Genesis', 'Downloaded', '/comics/Nebula Knights/001.cbz');
                 INSERT INTO issues VALUES ('i-2', '4050-1', '1/2', 'Prologue', 'Wanted', NULL);
                 INSERT INTO annuals VALUES ('a-1', '4050-1', '1', 'Summer Annual', 'Wanted', NULL);",
            )
            .unwrap();
        }
        let bytes_before = std::fs::read(&db_path).unwrap();

        let extracted = extract_mylar3_sqlite(&db_path, "mylar3-main").unwrap();
        assert_eq!(extracted.manager, IllustratedManagerKind::Mylar3);
        assert_eq!(extracted.series.len(), 2);
        assert!(extracted.series[0].monitored);
        assert!(!extracted.series[1].monitored);
        assert_eq!(extracted.series[0].year, Some(2023));
        assert_eq!(extracted.units.len(), 3);
        assert!(extracted
            .units
            .iter()
            .any(|u| u.number == "1" && u.downloaded));
        assert!(extracted
            .units
            .iter()
            .any(|u| u.number == "1/2" && !u.downloaded));
        assert!(extracted
            .units
            .iter()
            .any(|u| u.item_kind == IllustratedItemKind::Annual && u.number == "1"));

        let mut shadow = Connection::open_in_memory().unwrap();
        let outcome =
            stage_kapowarr_snapshot_to_shadow_catalog(&mut shadow, &extracted.to_snapshot_input())
                .unwrap();
        assert_eq!(outcome.inserted_entries, 3);
        assert_eq!(std::fs::read(&db_path).unwrap(), bytes_before);
    }

    #[test]
    fn extract_suwayomi_sqlite_reads_manga_chapters_scanlators_read_status_readonly() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("suwayomi.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 CREATE TABLE manga (
                     id INTEGER PRIMARY KEY,
                     url TEXT,
                     title TEXT NOT NULL,
                     source TEXT,
                     in_library INTEGER NOT NULL
                 );
                 CREATE TABLE chapter (
                     id INTEGER PRIMARY KEY,
                     manga_id INTEGER NOT NULL,
                     chapter_number REAL,
                     name TEXT,
                     scanlator TEXT,
                     is_downloaded INTEGER NOT NULL,
                     is_read INTEGER NOT NULL,
                     url TEXT
                 );
                 INSERT INTO manga VALUES (7, '/manga/moonlit', 'Moonlit Blade', 'mangadex', 1);
                 INSERT INTO chapter VALUES
                     (701, 7, 10.0, 'Chapter 10', 'AlphaScans', 1, 1, '/ch/701'),
                     (702, 7, 10.5, 'Bonus 10.5', 'BetaScans', 0, 0, '/ch/702');",
            )
            .unwrap();
        }
        let bytes_before = std::fs::read(&db_path).unwrap();

        let extracted = extract_suwayomi_sqlite(&db_path, "suwayomi-home").unwrap();
        assert_eq!(extracted.manager, IllustratedManagerKind::Suwayomi);
        assert_eq!(extracted.series.len(), 1);
        assert!(extracted.series[0].monitored);
        assert_eq!(
            extracted.series[0].foreign_run_id.as_deref(),
            Some("suwayomi:mangadex:/manga/moonlit")
        );
        assert_eq!(extracted.units.len(), 2);
        assert_eq!(extracted.units[0].number, "10");
        assert_eq!(
            extracted.units[0].translation.as_deref(),
            Some("AlphaScans")
        );
        assert!(extracted.units[0].downloaded);
        assert_eq!(extracted.units[0].read, Some(true));
        assert_eq!(extracted.units[1].number, "10.5");
        assert_eq!(extracted.units[1].read, Some(false));

        let mut shadow = Connection::open_in_memory().unwrap();
        let outcome =
            stage_manga_snapshot_to_shadow_catalog(&mut shadow, &extracted.to_snapshot_input())
                .unwrap();
        assert_eq!(outcome.inserted_entries, 2);
        assert_eq!(std::fs::read(&db_path).unwrap(), bytes_before);
    }

    #[test]
    fn extract_kaizoku_sqlite_reads_manga_chapters_external_ids_readonly() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kaizoku.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 CREATE TABLE Manga (
                     id TEXT PRIMARY KEY,
                     title TEXT NOT NULL,
                     source TEXT,
                     anilistId INTEGER,
                     malId INTEGER,
                     path TEXT,
                     monitored INTEGER
                 );
                 CREATE TABLE Chapter (
                     id TEXT PRIMARY KEY,
                     mangaId TEXT NOT NULL,
                     number TEXT NOT NULL,
                     title TEXT,
                     language TEXT,
                     scanlator TEXT,
                     fileName TEXT,
                     downloaded INTEGER,
                     read INTEGER
                 );
                 INSERT INTO Manga VALUES ('m-1', 'Skyward Drift', 'mangadex', 123456, 654321, '/manga/Skyward Drift', 1);
                 INSERT INTO Chapter VALUES
                     ('c-1', 'm-1', '10', 'Storm Front', 'en', 'Official', 'ch010.cbz', 1, 1),
                     ('c-2', 'm-1', '10.5', 'Interlude', 'es', 'FansubES', NULL, 0, 0);",
            )
            .unwrap();
        }
        let bytes_before = std::fs::read(&db_path).unwrap();

        let extracted = extract_kaizoku_sqlite(&db_path, "kaizoku-archive").unwrap();
        assert_eq!(extracted.manager, IllustratedManagerKind::Kaizoku);
        assert_eq!(
            extracted.root_paths,
            vec!["/manga/Skyward Drift".to_string()]
        );
        assert_eq!(
            extracted.series[0].foreign_run_id.as_deref(),
            Some("anilist:123456")
        );
        assert_eq!(extracted.units.len(), 2);
        assert_eq!(extracted.units[0].language.as_deref(), Some("en"));
        assert_eq!(extracted.units[0].file_path.as_deref(), Some("ch010.cbz"));
        assert!(extracted.units[0].downloaded);
        assert_eq!(extracted.units[0].read, Some(true));
        assert_eq!(extracted.units[1].number, "10.5");
        assert_eq!(extracted.units[1].language.as_deref(), Some("es"));
        assert!(!extracted.units[1].downloaded);

        let mut shadow = Connection::open_in_memory().unwrap();
        let outcome =
            stage_manga_snapshot_to_shadow_catalog(&mut shadow, &extracted.to_snapshot_input())
                .unwrap();
        assert_eq!(outcome.inserted_entries, 2);
        assert_eq!(std::fs::read(&db_path).unwrap(), bytes_before);
    }

    #[test]
    fn illustrated_sqlite_extractors_enforce_readonly_reject_malformed_symlinks_and_missing_tables()
    {
        let dir = TempDir::new().unwrap();

        // Malformed non-SQLite bytes rejected before opening.
        let bad_file = dir.path().join("not-a-db.db");
        std::fs::write(&bad_file, b"not a sqlite database header at all").unwrap();
        assert!(extract_kapowarr_sqlite(&bad_file, "kap-bad").is_err());
        assert!(extract_mylar3_sqlite(&bad_file, "mylar-bad").is_err());
        assert!(extract_suwayomi_sqlite(&bad_file, "suwa-bad").is_err());
        assert!(extract_kaizoku_sqlite(&bad_file, "kai-bad").is_err());

        // Valid SQLite missing required manager tables rejected cleanly.
        let empty_db = dir.path().join("empty.db");
        {
            let conn = Connection::open(&empty_db).unwrap();
            conn.execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY);")
                .unwrap();
        }
        assert!(extract_kapowarr_sqlite(&empty_db, "kap-empty").is_err());
        assert!(extract_mylar3_sqlite(&empty_db, "mylar-empty").is_err());
        assert!(extract_suwayomi_sqlite(&empty_db, "suwa-empty").is_err());
        assert!(extract_kaizoku_sqlite(&empty_db, "kai-empty").is_err());

        // Live URL in source_instance rejected fail-closed.
        assert!(matches!(
            extract_kapowarr_sqlite(&empty_db, "http://127.0.0.1:5656"),
            Err(MonarrError::Policy(_))
        ));

        // Symlinked DB path rejected fail-closed.
        #[cfg(unix)]
        {
            let link = dir.path().join("link.db");
            std::os::unix::fs::symlink(&empty_db, &link).unwrap();
            assert!(matches!(
                extract_kapowarr_sqlite(&link, "kap-sym"),
                Err(MonarrError::Policy(_))
            ));
        }
    }
}
