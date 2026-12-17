//! Offline typed readback contract for reader adapter observations.
//!
//! Parses untrusted `serde_json::Value` payloads from synthetic Komga,
//! Audiobookshelf, and Calibre readbacks against explicitly pinned identity,
//! owner-context, and progress expectations. Performs no network I/O, no
//! filesystem access, and no progress mutations; denied, ambiguous, malformed,
//! or unavailable inputs remain unresolved (`false`).

use serde::Serialize;
use serde_json::{Map, Value};

/// Explicitly pinned identity, owner-context, and progress expectation for
/// offline reader readback verification.
#[derive(Clone, Serialize)]
pub enum ReaderExpectation {
    Komga {
        library: String,
        series: String,
        book: String,
        page_count: u32,
        saved_page: u32,
    },
    Audiobookshelf {
        library: String,
        item: String,
        duration_ms: u64,
        progress_ms: u64,
    },
    Calibre {
        book_id: u64,
        identifier_key: String,
        identifier_value: String,
        format: String,
    },
}

impl ReaderExpectation {
    /// Returns `true` when all pinned identifiers are canonical and numeric
    /// counts, durations, and progress values are internally consistent.
    pub(crate) fn is_valid(&self) -> bool {
        match self {
            Self::Komga {
                library,
                series,
                book,
                page_count,
                saved_page,
            } => {
                is_canonical_identifier(library)
                    && is_canonical_identifier(series)
                    && is_canonical_identifier(book)
                    && *page_count > 0
                    && *saved_page > 0
                    && *saved_page <= *page_count
            }
            Self::Audiobookshelf {
                library,
                item,
                duration_ms,
                progress_ms,
            } => {
                is_canonical_identifier(library)
                    && is_canonical_identifier(item)
                    && *duration_ms > 0
                    && *progress_ms <= *duration_ms
            }
            Self::Calibre {
                book_id,
                identifier_key,
                identifier_value,
                format,
            } => {
                *book_id > 0
                    && is_canonical_identifier(identifier_key)
                    && is_canonical_identifier(identifier_value)
                    && is_canonical_identifier(format)
                    && !format.contains(['/', '\\', '.'])
                    && !format.chars().any(char::is_whitespace)
            }
        }
    }

    /// Verifies that an untrusted readback payload (`primary`, plus `progress`
    /// when the adapter separates item and progress endpoints) matches this
    /// pinned expectation with strict identity, duration, and completion checks.
    pub fn matches_readback(&self, primary: &Value, progress: Option<&Value>) -> bool {
        if !self.is_valid() {
            return false;
        }
        match self {
            Self::Komga {
                library,
                series,
                book,
                page_count,
                saved_page,
            } => {
                if progress.is_some() {
                    return false;
                }
                matches_komga(primary, library, series, book, *page_count, *saved_page)
            }
            Self::Audiobookshelf {
                library,
                item,
                duration_ms,
                progress_ms,
            } => {
                let Some(progress_val) = progress else {
                    return false;
                };
                matches_audiobookshelf(
                    primary,
                    progress_val,
                    library,
                    item,
                    *duration_ms,
                    *progress_ms,
                )
            }
            Self::Calibre {
                book_id,
                identifier_key,
                identifier_value,
                format,
            } => {
                if progress.is_some() {
                    return false;
                }
                matches_calibre(primary, *book_id, identifier_key, identifier_value, format)
            }
        }
    }
}

pub(crate) fn is_canonical_identifier(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.chars().any(char::is_control)
}

fn is_nonblank(value: &str) -> bool {
    !value.trim().is_empty()
}

fn matches_nonblank_str(obj: &Map<String, Value>, key: &str, expected: &str) -> bool {
    is_nonblank(expected)
        && obj
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|actual| is_nonblank(actual) && actual == expected)
}

fn exact_u32(val: Option<&Value>) -> Option<u32> {
    val?.as_u64().and_then(|n| u32::try_from(n).ok())
}

fn seconds_to_ms(val: Option<&Value>) -> Option<u64> {
    let seconds = val?.as_f64()?;
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    let ms = (seconds * 1000.0).round();
    if !ms.is_finite() || ms < 0.0 || ms > (u64::MAX as f64) {
        return None;
    }
    Some(ms as u64)
}

fn matches_komga(
    primary: &Value,
    library: &str,
    series: &str,
    book: &str,
    page_count: u32,
    saved_page: u32,
) -> bool {
    if page_count == 0 || saved_page == 0 || saved_page > page_count {
        return false;
    }
    let Some(root) = primary.as_object() else {
        return false;
    };
    if !matches_nonblank_str(root, "id", book)
        || !matches_nonblank_str(root, "libraryId", library)
        || !matches_nonblank_str(root, "seriesId", series)
    {
        return false;
    }
    let Some(media) = root.get("media").and_then(Value::as_object) else {
        return false;
    };
    if exact_u32(media.get("pagesCount")) != Some(page_count) {
        return false;
    }
    let Some(read_progress) = root.get("readProgress").and_then(Value::as_object) else {
        return false;
    };
    if exact_u32(read_progress.get("page")) != Some(saved_page) {
        return false;
    }
    let Some(completed) = read_progress.get("completed").and_then(Value::as_bool) else {
        return false;
    };
    completed == (saved_page == page_count)
}

fn matches_audiobookshelf(
    primary: &Value,
    progress: &Value,
    library: &str,
    item: &str,
    duration_ms: u64,
    progress_ms: u64,
) -> bool {
    if duration_ms == 0 || progress_ms > duration_ms {
        return false;
    }
    let (Some(item_obj), Some(progress_obj)) = (primary.as_object(), progress.as_object()) else {
        return false;
    };
    if !matches_nonblank_str(item_obj, "id", item)
        || !matches_nonblank_str(item_obj, "libraryId", library)
        || !matches_nonblank_str(progress_obj, "libraryItemId", item)
    {
        return false;
    }
    let Some(media) = item_obj.get("media").and_then(Value::as_object) else {
        return false;
    };
    if seconds_to_ms(media.get("duration")) != Some(duration_ms) {
        return false;
    }
    if seconds_to_ms(progress_obj.get("duration")) != Some(duration_ms) {
        return false;
    }
    if seconds_to_ms(progress_obj.get("currentTime")) != Some(progress_ms) {
        return false;
    }
    let Some(is_finished) = progress_obj.get("isFinished").and_then(Value::as_bool) else {
        return false;
    };
    is_finished == (progress_ms == duration_ms)
}

fn matches_calibre(
    primary: &Value,
    book_id: u64,
    identifier_key: &str,
    identifier_value: &str,
    format: &str,
) -> bool {
    if book_id == 0
        || !is_nonblank(identifier_key)
        || !is_nonblank(identifier_value)
        || !is_nonblank(format)
        || format.contains(['/', '\\', '.'])
    {
        return false;
    }
    match primary {
        Value::Array(records) => {
            let mut matched: Option<&Map<String, Value>> = None;
            for record in records {
                let Some(obj) = record.as_object() else {
                    return false;
                };
                if obj.get("id").and_then(Value::as_u64) == Some(book_id) {
                    if matched.is_some() {
                        return false;
                    }
                    matched = Some(obj);
                }
            }
            matched.is_some_and(|obj| {
                matches_calibre_record(obj, book_id, identifier_key, identifier_value, format)
            })
        }
        Value::Object(obj) => {
            matches_calibre_record(obj, book_id, identifier_key, identifier_value, format)
        }
        _ => false,
    }
}

fn matches_calibre_record(
    obj: &Map<String, Value>,
    book_id: u64,
    identifier_key: &str,
    identifier_value: &str,
    format: &str,
) -> bool {
    if obj.get("id").and_then(Value::as_u64) != Some(book_id) {
        return false;
    }
    let Some(identifiers) = obj.get("identifiers").and_then(Value::as_object) else {
        return false;
    };
    if !matches_nonblank_str(identifiers, identifier_key, identifier_value) {
        return false;
    }
    let Some(formats) = obj.get("formats").and_then(Value::as_array) else {
        return false;
    };
    let mut found_format = false;
    for entry in formats {
        let Some(s) = entry.as_str() else {
            return false;
        };
        if !is_nonblank(s) {
            return false;
        }
        if format_matches(s, format) {
            found_format = true;
        }
    }
    found_format
}

fn format_matches(entry: &str, expected_format: &str) -> bool {
    if entry.eq_ignore_ascii_case(expected_format) {
        return true;
    }
    let filename = entry.rsplit(['/', '\\']).next().unwrap_or(entry);
    match filename.rsplit_once('.') {
        Some((_, ext)) => !ext.is_empty() && ext.eq_ignore_ascii_case(expected_format),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::ReaderExpectation;
    use serde_json::json;

    #[test]
    fn komga_readback_matches_in_progress_and_completed() {
        let in_progress = ReaderExpectation::Komga {
            library: "lib-1".to_string(),
            series: "ser-1".to_string(),
            book: "book-1".to_string(),
            page_count: 120,
            saved_page: 45,
        };
        let payload = json!({
            "id": "book-1",
            "libraryId": "lib-1",
            "seriesId": "ser-1",
            "media": { "pagesCount": 120 },
            "readProgress": { "page": 45, "completed": false }
        });
        assert!(in_progress.matches_readback(&payload, None));

        let completed = ReaderExpectation::Komga {
            library: "lib-1".to_string(),
            series: "ser-1".to_string(),
            book: "book-1".to_string(),
            page_count: 120,
            saved_page: 120,
        };
        let completed_payload = json!({
            "id": "book-1",
            "libraryId": "lib-1",
            "seriesId": "ser-1",
            "media": { "pagesCount": 120 },
            "readProgress": { "page": 120, "completed": true }
        });
        assert!(completed.matches_readback(&completed_payload, None));
    }

    #[test]
    fn komga_readback_rejects_inconsistent_completion_missing_progress_or_mismatched_owner() {
        let exp = ReaderExpectation::Komga {
            library: "lib-1".to_string(),
            series: "ser-1".to_string(),
            book: "book-1".to_string(),
            page_count: 100,
            saved_page: 100,
        };
        let inconsistent = json!({
            "id": "book-1",
            "libraryId": "lib-1",
            "seriesId": "ser-1",
            "media": { "pagesCount": 100 },
            "readProgress": { "page": 100, "completed": false }
        });
        assert!(!exp.matches_readback(&inconsistent, None));

        let missing_progress = json!({
            "id": "book-1",
            "libraryId": "lib-1",
            "seriesId": "ser-1",
            "media": { "pagesCount": 100 },
            "readProgress": null
        });
        assert!(!exp.matches_readback(&missing_progress, None));

        let wrong_library = json!({
            "id": "book-1",
            "libraryId": "lib-other",
            "seriesId": "ser-1",
            "media": { "pagesCount": 100 },
            "readProgress": { "page": 100, "completed": true }
        });
        assert!(!exp.matches_readback(&wrong_library, None));

        let denied = json!({ "status": 403, "error": "Forbidden" });
        assert!(!exp.matches_readback(&denied, None));
    }

    #[test]
    fn audiobookshelf_readback_matches_with_minimal_rounding_and_strict_finish() {
        let exp = ReaderExpectation::Audiobookshelf {
            library: "abs-lib-1".to_string(),
            item: "li-99".to_string(),
            duration_ms: 3_600_500,
            progress_ms: 1_234_567,
        };
        let primary = json!({
            "id": "li-99",
            "libraryId": "abs-lib-1",
            "media": { "duration": 3600.5 }
        });
        let progress = json!({
            "libraryItemId": "li-99",
            "currentTime": 1234.5674,
            "duration": 3600.5,
            "isFinished": false
        });
        assert!(exp.matches_readback(&primary, Some(&progress)));

        let finished_exp = ReaderExpectation::Audiobookshelf {
            library: "abs-lib-1".to_string(),
            item: "li-99".to_string(),
            duration_ms: 3_600_500,
            progress_ms: 3_600_500,
        };
        let finished_progress = json!({
            "libraryItemId": "li-99",
            "currentTime": 3600.5,
            "duration": 3600.5,
            "isFinished": true
        });
        assert!(finished_exp.matches_readback(&primary, Some(&finished_progress)));
    }

    #[test]
    fn audiobookshelf_readback_rejects_missing_progress_item_mismatch_and_inconsistent_finish() {
        let exp = ReaderExpectation::Audiobookshelf {
            library: "abs-lib-1".to_string(),
            item: "li-99".to_string(),
            duration_ms: 120_000,
            progress_ms: 60_000,
        };
        let primary = json!({
            "id": "li-99",
            "libraryId": "abs-lib-1",
            "media": { "duration": 120.0 }
        });
        assert!(!exp.matches_readback(&primary, None));

        let wrong_item_progress = json!({
            "libraryItemId": "li-other",
            "currentTime": 60.0,
            "duration": 120.0,
            "isFinished": false
        });
        assert!(!exp.matches_readback(&primary, Some(&wrong_item_progress)));

        let premature_finish = json!({
            "libraryItemId": "li-99",
            "currentTime": 60.0,
            "duration": 120.0,
            "isFinished": true
        });
        assert!(!exp.matches_readback(&primary, Some(&premature_finish)));

        let zero_duration = json!({
            "id": "li-99",
            "libraryId": "abs-lib-1",
            "media": { "duration": 0.0 }
        });
        assert!(!exp.matches_readback(&zero_duration, Some(&premature_finish)));
    }

    #[test]
    fn calibre_readback_matches_unique_record_and_rejects_ambiguous_or_mismatched() {
        let exp = ReaderExpectation::Calibre {
            book_id: 42,
            identifier_key: "isbn".to_string(),
            identifier_value: "9780143127550".to_string(),
            format: "epub".to_string(),
        };
        let records = json!([
            {
                "id": 7,
                "formats": ["PDF"],
                "identifiers": { "isbn": "0000000000" }
            },
            {
                "id": 42,
                "formats": ["/calibre/Author/Book (42)/Book - Author.epub"],
                "identifiers": { "isbn": "9780143127550" }
            }
        ]);
        assert!(exp.matches_readback(&records, None));

        let ambiguous = json!([
            {
                "id": 42,
                "formats": ["EPUB"],
                "identifiers": { "isbn": "9780143127550" }
            },
            {
                "id": 42,
                "formats": ["EPUB"],
                "identifiers": { "isbn": "9780143127550" }
            }
        ]);
        assert!(!exp.matches_readback(&ambiguous, None));

        let wrong_identifier = json!([
            {
                "id": 42,
                "formats": ["EPUB"],
                "identifiers": { "isbn": "9780000000000" }
            }
        ]);
        assert!(!exp.matches_readback(&wrong_identifier, None));

        let wrong_format = json!([
            {
                "id": 42,
                "formats": ["PDF"],
                "identifiers": { "isbn": "9780143127550" }
            }
        ]);
        assert!(!exp.matches_readback(&wrong_format, None));
    }

    #[test]
    fn reject_blank_expected_ids_and_unexpected_progress_payloads() {
        let blank_komga = ReaderExpectation::Komga {
            library: "   ".to_string(),
            series: "ser-1".to_string(),
            book: "book-1".to_string(),
            page_count: 10,
            saved_page: 5,
        };
        let komga_payload = json!({
            "id": "book-1",
            "libraryId": "   ",
            "seriesId": "ser-1",
            "media": { "pagesCount": 10 },
            "readProgress": { "page": 5, "completed": false }
        });
        assert!(!blank_komga.matches_readback(&komga_payload, None));

        let valid_komga = ReaderExpectation::Komga {
            library: "lib-1".to_string(),
            series: "ser-1".to_string(),
            book: "book-1".to_string(),
            page_count: 10,
            saved_page: 5,
        };
        let valid_komga_payload = json!({
            "id": "book-1",
            "libraryId": "lib-1",
            "seriesId": "ser-1",
            "media": { "pagesCount": 10 },
            "readProgress": { "page": 5, "completed": false }
        });
        assert!(!valid_komga.matches_readback(&valid_komga_payload, Some(&json!({}))));
    }

    #[test]
    fn reject_uncanonical_identifiers_and_impossible_counts() {
        let uncanonical_komga = ReaderExpectation::Komga {
            library: " lib-1 ".to_string(),
            series: "ser-1".to_string(),
            book: "book-1".to_string(),
            page_count: 10,
            saved_page: 5,
        };
        assert!(!uncanonical_komga.is_valid());
        assert!(!uncanonical_komga.matches_readback(
            &json!({
                "id": "book-1",
                "libraryId": " lib-1 ",
                "seriesId": "ser-1",
                "media": { "pagesCount": 10 },
                "readProgress": { "page": 5, "completed": false }
            }),
            None,
        ));

        let impossible_komga = ReaderExpectation::Komga {
            library: "lib-1".to_string(),
            series: "ser-1".to_string(),
            book: "book-1".to_string(),
            page_count: 10,
            saved_page: 11,
        };
        assert!(!impossible_komga.is_valid());

        let zero_page_komga = ReaderExpectation::Komga {
            library: "lib-1".to_string(),
            series: "ser-1".to_string(),
            book: "book-1".to_string(),
            page_count: 10,
            saved_page: 0,
        };
        assert!(!zero_page_komga.is_valid());

        let control_abs = ReaderExpectation::Audiobookshelf {
            library: "abs-lib-1".to_string(),
            item: "li-99\n".to_string(),
            duration_ms: 1000,
            progress_ms: 500,
        };
        assert!(!control_abs.is_valid());

        let impossible_abs = ReaderExpectation::Audiobookshelf {
            library: "abs-lib-1".to_string(),
            item: "li-99".to_string(),
            duration_ms: 1000,
            progress_ms: 1001,
        };
        assert!(!impossible_abs.is_valid());

        let zero_duration_abs = ReaderExpectation::Audiobookshelf {
            library: "abs-lib-1".to_string(),
            item: "li-99".to_string(),
            duration_ms: 0,
            progress_ms: 0,
        };
        assert!(!zero_duration_abs.is_valid());

        let invalid_calibre_id = ReaderExpectation::Calibre {
            book_id: 0,
            identifier_key: "isbn".to_string(),
            identifier_value: "9780143127550".to_string(),
            format: "epub".to_string(),
        };
        assert!(!invalid_calibre_id.is_valid());

        let invalid_calibre_format = ReaderExpectation::Calibre {
            book_id: 42,
            identifier_key: "isbn".to_string(),
            identifier_value: "9780143127550".to_string(),
            format: "ep ub".to_string(),
        };
        assert!(!invalid_calibre_format.is_valid());
    }
}
