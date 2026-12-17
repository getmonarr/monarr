use super::{
    detect_catalog_edition, extract_expected_language, is_generic_node_title, meta_bool, meta_str,
    normalize_tokens, tokens_contain,
};
use crate::Language;
use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, MediaKind};
use serde_json::Value;
use std::collections::BTreeMap;

const MAX_IDENTITY_VALUE_LEN: usize = 256;
const MAX_IDENTITY_ARRAY_LEN: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExtractedField {
    Absent,
    Malformed,
    Ambiguous,
    Single(String),
}

fn clean_meta_str<'a>(node: &'a CatalogNode, key: &str) -> Option<&'a str> {
    node.domain_meta
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_musicbrainz_provider(node: &CatalogNode) -> bool {
    clean_meta_str(node, "provider").is_some_and(|p| p.eq_ignore_ascii_case("musicbrainz"))
}

fn is_valid_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn is_valid_bounded_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_IDENTITY_VALUE_LEN
        && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn extract_id_field(
    extra: &BTreeMap<String, String>,
    aliases: &[&str],
    conflict_key: Option<&str>,
    eq_fn: fn(&str, &str) -> bool,
) -> ExtractedField {
    let mut resolved: Option<String> = None;
    for (key, val) in extra {
        let norm_key = key.trim().to_ascii_lowercase();
        if conflict_key.is_some_and(|ck| ck == norm_key) && !val.trim().is_empty() {
            return ExtractedField::Ambiguous;
        }
        if !aliases.iter().any(|&a| a == norm_key) {
            continue;
        }
        let trimmed = val.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_IDENTITY_VALUE_LEN {
            return ExtractedField::Malformed;
        }
        if let Some(ref prev) = resolved {
            if !eq_fn(prev, trimmed) {
                return ExtractedField::Ambiguous;
            }
        } else {
            resolved = Some(trimmed.to_string());
        }
    }
    match resolved {
        Some(s) => ExtractedField::Single(s),
        None => ExtractedField::Absent,
    }
}

fn music_id_conflicts(
    expected: Option<&str>,
    supplied: ExtractedField,
    provider_qualified: bool,
) -> bool {
    let valid_expected = expected
        .filter(|exp| is_valid_bounded_id(exp) && (!provider_qualified || is_valid_uuid(exp)));
    match supplied {
        ExtractedField::Absent => false,
        ExtractedField::Ambiguous => true,
        ExtractedField::Malformed => valid_expected.is_some() || provider_qualified,
        ExtractedField::Single(sup) => {
            if !is_valid_bounded_id(&sup) {
                return valid_expected.is_some() || provider_qualified;
            }
            if let Some(exp) = valid_expected {
                if is_valid_uuid(exp) && !is_valid_uuid(&sup) {
                    return true;
                }
                !exp.eq_ignore_ascii_case(&sup)
            } else {
                provider_qualified && !is_valid_uuid(&sup)
            }
        }
    }
}

fn music_edition_for_target<'a>(
    target: &'a CatalogNode,
    ancestors: &[&'a CatalogNode],
) -> Option<&'a CatalogNode> {
    if target.node_kind == CatalogNodeKind::Edition {
        return Some(target);
    }
    let parent_id = target.parent_node_id.as_deref()?.trim();
    if !parent_id.is_empty() {
        if let Some(ed) = ancestors
            .iter()
            .copied()
            .find(|n| n.id == parent_id && n.node_kind == CatalogNodeKind::Edition)
        {
            return Some(ed);
        }
    }
    ancestors
        .iter()
        .copied()
        .find(|n| n.node_kind == CatalogNodeKind::Edition)
}

fn has_music_identity_conflict(
    target: &CatalogNode,
    ancestors: &[&CatalogNode],
    extra: &BTreeMap<String, String>,
    is_pack: bool,
) -> bool {
    const RECORDING_ALIASES: &[&str] = &[
        "recording_id",
        "recordingid",
        "musicbrainz_recording_id",
        "musicbrainzrecordingid",
        "mb_recording_id",
        "mbrecordingid",
    ];
    const TRACK_ALIASES: &[&str] = &[
        "foreign_track_id",
        "foreigntrackid",
        "release_track_id",
        "musicbrainz_track_id",
        "musicbrainztrackid",
        "mb_track_id",
        "mbtrackid",
        "musicbrainz_releasetrackid",
        "musicbrainz_release_track_id",
        "track_mbid",
    ];
    const RELEASE_ALIASES: &[&str] = &[
        "foreign_release_id",
        "foreignreleaseid",
        "musicbrainz_release_id",
        "musicbrainzreleaseid",
        "mb_release_id",
        "mbreleaseid",
        "musicbrainz_albumid",
        "release_mbid",
    ];

    let edition = music_edition_for_target(target, ancestors);
    let provider_qualified =
        is_musicbrainz_provider(target) || edition.is_some_and(is_musicbrainz_provider);

    let (expected_recording_id, expected_foreign_track_id) =
        if !is_pack && target.node_kind == CatalogNodeKind::Track {
            (
                clean_meta_str(target, "recording_id"),
                clean_meta_str(target, "foreign_track_id"),
            )
        } else {
            (None, None)
        };
    let expected_foreign_release_id =
        edition.and_then(|ed| clean_meta_str(ed, "foreign_release_id"));

    let eq_ci = |a: &str, b: &str| a.eq_ignore_ascii_case(b);

    let sup_rec = extract_id_field(
        extra,
        RECORDING_ALIASES,
        Some("conflict_recording_id"),
        eq_ci,
    );
    if music_id_conflicts(
        expected_recording_id,
        sup_rec,
        provider_qualified && !is_pack && target.node_kind == CatalogNodeKind::Track,
    ) {
        return true;
    }

    let sup_trk = extract_id_field(
        extra,
        TRACK_ALIASES,
        Some("conflict_foreign_track_id"),
        eq_ci,
    );
    if music_id_conflicts(
        expected_foreign_track_id,
        sup_trk,
        provider_qualified && !is_pack && target.node_kind == CatalogNodeKind::Track,
    ) {
        return true;
    }

    let sup_rel = extract_id_field(
        extra,
        RELEASE_ALIASES,
        Some("conflict_foreign_release_id"),
        eq_ci,
    );
    if music_id_conflicts(expected_foreign_release_id, sup_rel, provider_qualified) {
        return true;
    }

    false
}

fn normalize_isbn(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(13);
    for ch in raw.trim().chars() {
        if ch == '-' || ch == ' ' {
            continue;
        }
        if out.len() >= 13 {
            return None;
        }
        if ch.is_ascii_digit() {
            out.push(ch);
        } else if (ch == 'x' || ch == 'X') && out.len() == 9 {
            out.push('X');
        } else {
            return None;
        }
    }
    match out.len() {
        10 => {
            if out[..9].bytes().all(|b| b.is_ascii_digit()) {
                Some(out)
            } else {
                None
            }
        }
        13 => {
            if out.bytes().all(|b| b.is_ascii_digit()) {
                Some(out)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn isbn10_to_isbn13(isbn10: &str) -> Option<String> {
    if isbn10.len() != 10 || !isbn10[..9].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut digits = [0u8; 13];
    digits[0] = 9;
    digits[1] = 7;
    digits[2] = 8;
    for (i, b) in isbn10.as_bytes()[..9].iter().enumerate() {
        digits[3 + i] = b - b'0';
    }
    let sum: u32 = digits[..12]
        .iter()
        .enumerate()
        .map(|(i, &d)| u32::from(d) * if i % 2 == 0 { 1 } else { 3 })
        .sum();
    digits[12] = ((10 - (sum % 10)) % 10) as u8;
    Some(digits.iter().map(|d| char::from(b'0' + d)).collect())
}

fn isbn_matches(a: &str, b: &str) -> bool {
    let (Some(na), Some(nb)) = (normalize_isbn(a), normalize_isbn(b)) else {
        return false;
    };
    if na == nb {
        return true;
    }
    match (na.len(), nb.len()) {
        (10, 13) => isbn10_to_isbn13(&na).is_some_and(|conv| conv == nb),
        (13, 10) => isbn10_to_isbn13(&nb).is_some_and(|conv| conv == na),
        _ => false,
    }
}

fn is_valid_asin(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() == 10 && trimmed.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn parse_language_lenient(raw: &str) -> Language {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Language::Unknown;
    }
    let direct = Language::from_name(trimmed);
    if direct != Language::Unknown {
        return direct;
    }
    if let Some((primary, _)) = trimmed.split_once(['-', '_']) {
        return Language::from_name(primary);
    }
    Language::Unknown
}

fn normalize_medium_token(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace(['-', '_', ' '], "")
}

fn medium_conflicts_with_kind(kind: MediaKind, norm: &str) -> bool {
    match kind {
        MediaKind::Book => matches!(
            norm,
            "audiobook"
                | "audiobooks"
                | "audio"
                | "spoken"
                | "spokenword"
                | "m4b"
                | "mp3"
                | "m4a"
                | "aac"
                | "ogg"
                | "opus"
                | "flac"
                | "music"
                | "comic"
                | "comics"
                | "manga"
                | "cbz"
                | "cbr"
                | "cb7"
                | "cbt"
                | "video"
                | "movie"
                | "tv"
        ),
        MediaKind::Audiobook => matches!(
            norm,
            "ebook"
                | "ebooks"
                | "epub"
                | "azw3"
                | "mobi"
                | "pdf"
                | "djvu"
                | "fb2"
                | "kindle"
                | "comic"
                | "comics"
                | "manga"
                | "cbz"
                | "cbr"
                | "cb7"
                | "cbt"
                | "video"
                | "movie"
                | "tv"
        ),
        _ => false,
    }
}

fn canonical_medium_group(norm: &str) -> Option<&'static str> {
    match norm {
        "book" | "books" | "ebook" | "ebooks" | "text" | "epub" | "azw3" | "mobi" | "pdf"
        | "djvu" | "fb2" | "kindle" => Some("ebook"),
        "audiobook" | "audiobooks" | "audio" | "spoken" | "spokenword" | "m4b" | "mp3" | "m4a"
        | "aac" | "ogg" | "opus" | "flac" => Some("audiobook"),
        "comic" | "comics" | "cbz" | "cbr" | "cb7" | "cbt" => Some("comic"),
        "manga" => Some("manga"),
        "music" => Some("music"),
        "video" | "movie" | "tv" => Some("video"),
        _ => None,
    }
}

fn parse_bool_str(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn has_book_or_audiobook_identity_conflict(
    item: &CatalogItem,
    target: &CatalogNode,
    ancestors: &[&CatalogNode],
    extra: &BTreeMap<String, String>,
    user_invoked_search: bool,
) -> bool {
    const ISBN_ALIASES: &[&str] = &[
        "isbn",
        "isbn10",
        "isbn_10",
        "isbn-10",
        "isbn13",
        "isbn_13",
        "isbn-13",
        "edition_isbn",
        "editionisbn",
    ];
    const ASIN_ALIASES: &[&str] = &[
        "asin",
        "edition_asin",
        "editionasin",
        "audible_asin",
        "amazon_asin",
    ];
    const EDITION_ID_ALIASES: &[&str] = &[
        "edition_id",
        "foreign_edition_id",
        "openlibrary_edition_id",
        "goodreads_edition_id",
        "audible_edition_id",
        "hardcover_edition_id",
    ];
    const MEDIUM_ALIASES: &[&str] = &[
        "medium",
        "media",
        "media_type",
        "media_kind",
        "format",
        "content_type",
    ];
    const LANG_ALIASES: &[&str] = &[
        "language",
        "lang",
        "original_language",
        "audio_language",
        "text_language",
    ];

    // 1. ISBN check
    let expected_isbn =
        meta_str(item, target, ancestors, ISBN_ALIASES).filter(|s| normalize_isbn(s).is_some());
    match extract_id_field(extra, ISBN_ALIASES, Some("conflict_isbn"), isbn_matches) {
        ExtractedField::Absent => {}
        ExtractedField::Ambiguous => return true,
        ExtractedField::Malformed => {
            if expected_isbn.is_some() {
                return true;
            }
        }
        ExtractedField::Single(sup) => {
            if normalize_isbn(&sup).is_none() {
                if expected_isbn.is_some() {
                    return true;
                }
            } else if let Some(exp) = expected_isbn {
                if !isbn_matches(exp, &sup) {
                    return true;
                }
            }
        }
    }

    // 2. ASIN check
    let expected_asin =
        meta_str(item, target, ancestors, ASIN_ALIASES).filter(|s| is_valid_asin(s));
    let eq_ci = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    match extract_id_field(extra, ASIN_ALIASES, Some("conflict_asin"), eq_ci) {
        ExtractedField::Absent => {}
        ExtractedField::Ambiguous => return true,
        ExtractedField::Malformed => {
            if expected_asin.is_some() {
                return true;
            }
        }
        ExtractedField::Single(sup) => {
            if !is_valid_asin(&sup) {
                if expected_asin.is_some() {
                    return true;
                }
            } else if let Some(exp) = expected_asin {
                if !exp.eq_ignore_ascii_case(&sup) {
                    return true;
                }
            }
        }
    }

    // 3. Explicit known Edition ID check (never treat generic keys like id/guid/release_id as edition ID)
    let expected_edition_id =
        meta_str(item, target, ancestors, EDITION_ID_ALIASES).filter(|s| is_valid_bounded_id(s));
    match extract_id_field(extra, EDITION_ID_ALIASES, None, eq_ci) {
        ExtractedField::Absent => {}
        ExtractedField::Ambiguous => return true,
        ExtractedField::Malformed => {
            if expected_edition_id.is_some() {
                return true;
            }
        }
        ExtractedField::Single(sup) => {
            if !is_valid_bounded_id(&sup) {
                if expected_edition_id.is_some() {
                    return true;
                }
            } else if let Some(exp) = expected_edition_id {
                if !exp.eq_ignore_ascii_case(&sup) {
                    return true;
                }
            }
        }
    }

    // 4. Medium check
    let expected_medium = meta_str(
        item,
        target,
        ancestors,
        &["medium", "media", "media_type", "media_kind"],
    )
    .map(normalize_medium_token);
    let eq_medium = |a: &str, b: &str| {
        let na = normalize_medium_token(a);
        let nb = normalize_medium_token(b);
        match (canonical_medium_group(&na), canonical_medium_group(&nb)) {
            (Some(ga), Some(gb)) => ga == gb,
            _ => na == nb,
        }
    };
    match extract_id_field(extra, MEDIUM_ALIASES, Some("conflict_medium"), eq_medium) {
        ExtractedField::Absent => {}
        ExtractedField::Malformed | ExtractedField::Ambiguous => return true,
        ExtractedField::Single(sup) => {
            let norm = normalize_medium_token(&sup);
            if norm.is_empty() || medium_conflicts_with_kind(item.kind, &norm) {
                return true;
            }
            if let Some(ref exp_norm) = expected_medium {
                if let (Some(eg), Some(sg)) = (
                    canonical_medium_group(exp_norm),
                    canonical_medium_group(&norm),
                ) {
                    if eg != sg {
                        return true;
                    }
                }
            }
        }
    }

    // 5. Language check
    let expected_language = extract_expected_language(item, target, ancestors);
    let mut supplied_langs: Vec<Language> = Vec::new();
    let mut has_single_lang_conflict = false;
    let mut prev_single_lang: Option<Language> = None;

    for (key, val) in extra {
        let norm_key = key.trim().to_ascii_lowercase();
        if norm_key == "conflict_language" && !val.trim().is_empty() {
            return true;
        }
        if LANG_ALIASES.iter().any(|&a| a == norm_key) {
            let parsed = parse_language_lenient(val);
            if parsed == Language::Unknown {
                if expected_language.is_some() {
                    return true;
                }
                continue;
            }
            if let Some(prev) = prev_single_lang {
                if prev != parsed {
                    has_single_lang_conflict = true;
                }
            } else {
                prev_single_lang = Some(parsed);
            }
            if !supplied_langs.contains(&parsed) {
                supplied_langs.push(parsed);
            }
        } else if norm_key == "languages" {
            let parts: Vec<&str> = val
                .split([',', ';'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() || parts.len() > MAX_IDENTITY_ARRAY_LEN {
                if expected_language.is_some() {
                    return true;
                }
                continue;
            }
            for raw in parts {
                let parsed = parse_language_lenient(raw);
                if parsed == Language::Unknown {
                    if expected_language.is_some() {
                        return true;
                    }
                    continue;
                }
                if !supplied_langs.contains(&parsed) {
                    supplied_langs.push(parsed);
                }
            }
        }
    }

    if has_single_lang_conflict {
        return true;
    }

    if let Some(exp_lang) = expected_language {
        if !matches!(
            exp_lang,
            Language::Any | Language::Original | Language::Unknown
        ) && !supplied_langs.is_empty()
        {
            if !user_invoked_search {
                if !supplied_langs.contains(&exp_lang)
                    || !supplied_langs.iter().all(|&l| l == exp_lang)
                {
                    return true;
                }
            } else if !supplied_langs.contains(&exp_lang)
                && !supplied_langs.contains(&Language::Multi)
            {
                return true;
            }
        }
    }

    // 6. Audiobook abridged boolean & edition label check when explicitly supplied
    if item.kind == MediaKind::Audiobook {
        if let Some(exp_abridged) = meta_bool(item, target, ancestors, &["abridged"]) {
            if let Some(val) = extra.iter().find_map(|(k, v)| {
                k.trim()
                    .eq_ignore_ascii_case("abridged")
                    .then_some(v.trim())
                    .filter(|s| !s.is_empty())
            }) {
                let Some(sup_abridged) = parse_bool_str(val) else {
                    return true;
                };
                if sup_abridged != exp_abridged {
                    return true;
                }
            }
        }
    }

    let expected_edition = meta_str(item, target, ancestors, &["edition", "edition_name"])
        .map(ToOwned::to_owned)
        .or_else(|| {
            if target.node_kind == CatalogNodeKind::Edition {
                detect_catalog_edition(&target.title)
            } else {
                None
            }
        });
    if let Some(exp_ed) = expected_edition.filter(|e| !is_generic_node_title(e)) {
        let eq_ed = |a: &str, b: &str| {
            let ta = normalize_tokens(a);
            let tb = normalize_tokens(b);
            !ta.is_empty()
                && !tb.is_empty()
                && (tokens_contain(&ta, &tb) || tokens_contain(&tb, &ta))
        };
        match extract_id_field(extra, &["edition", "edition_name"], None, eq_ed) {
            ExtractedField::Absent => {}
            ExtractedField::Malformed | ExtractedField::Ambiguous => return true,
            ExtractedField::Single(sup_ed) => {
                let exp_t = normalize_tokens(&exp_ed);
                let sup_t = normalize_tokens(&sup_ed);
                if !exp_t.is_empty()
                    && !sup_t.is_empty()
                    && !tokens_contain(&sup_t, &exp_t)
                    && !tokens_contain(&exp_t, &sup_t)
                {
                    return true;
                }
            }
        }
    }

    false
}

pub(super) fn candidate_extra_conflicts(
    item: &CatalogItem,
    target: &CatalogNode,
    ancestors: &[&CatalogNode],
    extra: &BTreeMap<String, String>,
    user_invoked_search: bool,
    is_pack: bool,
) -> bool {
    if extra.is_empty() {
        return false;
    }
    match item.kind {
        MediaKind::Music => has_music_identity_conflict(target, ancestors, extra, is_pack),
        MediaKind::Book | MediaKind::Audiobook => has_book_or_audiobook_identity_conflict(
            item,
            target,
            ancestors,
            extra,
            user_invoked_search,
        ),
        _ => false,
    }
}
