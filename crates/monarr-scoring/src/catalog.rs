use crate::parser::{has_token, is_hashed_or_obfuscated_title, parse_movie_edition};
use crate::Language;
use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, MonarrError, Result};
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

mod identity;
mod packs;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CatalogAssessment {
    pub(crate) target_revision: String,
    pub(crate) format: String,
    pub(crate) format_allowed: bool,
    pub(crate) title_matched: bool,
    pub(crate) language: Option<Language>,
}

#[cfg(test)]
pub(crate) fn assess(
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
    release_title: &str,
) -> Result<CatalogAssessment> {
    assess_with_invocation(item, nodes, ids, release_title, true)
}

#[cfg(test)]
pub(crate) fn assess_with_invocation(
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
    release_title: &str,
    user_invoked_search: bool,
) -> Result<CatalogAssessment> {
    assess_with_invocation_and_extra(
        item,
        nodes,
        ids,
        release_title,
        user_invoked_search,
        &BTreeMap::new(),
    )
}

pub(crate) fn assess_with_invocation_and_extra(
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
    release_title: &str,
    user_invoked_search: bool,
    extra: &BTreeMap<String, String>,
) -> Result<CatalogAssessment> {
    item.kind.ensure_public_catalog()?;
    if !matches!(
        item.kind,
        MediaKind::Music
            | MediaKind::Book
            | MediaKind::Audiobook
            | MediaKind::Comic
            | MediaKind::Manga
    ) {
        return Err(MonarrError::Policy(format!(
            "catalog assessment does not support media kind '{}'",
            item.kind.as_str()
        )));
    }
    if !item.monitored {
        return Err(MonarrError::Policy(format!(
            "catalog item '{}' is not monitored",
            item.id
        )));
    }
    if ids.is_empty() {
        return Err(MonarrError::Policy(
            "catalog coverage must target at least one node (got 0)".into(),
        ));
    }
    if ids.len() > 1 {
        let mut assessment = packs::assess_pack(item, nodes, ids, release_title)?;
        if assessment.title_matched && !extra.is_empty() {
            if let Ok(parent_id) =
                monarr_db::CatalogCoverage::acquisition_selector(item, nodes, ids)
            {
                if let Some(parent) = nodes.iter().find(|n| n.id == parent_id) {
                    let ancestors = collect_ancestor_chain(parent, nodes);
                    if identity::candidate_extra_conflicts(
                        item,
                        parent,
                        &ancestors,
                        extra,
                        user_invoked_search,
                        true,
                    ) {
                        assessment.title_matched = false;
                    }
                }
            }
        }
        return Ok(assessment);
    }
    let target_id = ids[0].trim();
    if target_id.is_empty() {
        return Err(MonarrError::Policy(
            "catalog coverage target node id cannot be empty".into(),
        ));
    }

    let mut target_matches = nodes.iter().filter(|n| n.id == target_id);
    let target = target_matches.next().ok_or_else(|| {
        MonarrError::NotFound(format!("target catalog node '{target_id}' not found"))
    })?;
    if target_matches.next().is_some() {
        return Err(MonarrError::Policy(format!(
            "duplicate target catalog node '{target_id}'"
        )));
    }

    if target.catalog_item_id != item.id {
        return Err(MonarrError::Policy(format!(
            "target node '{}' is not owned by catalog item '{}'",
            target.id, item.id
        )));
    }
    if !target.monitored {
        return Err(MonarrError::Policy(format!(
            "target node '{}' is not monitored",
            target.id
        )));
    }
    if !target_node_kind_valid(item.kind, target.node_kind) {
        return Err(MonarrError::Policy(format!(
            "node kind '{}' is not a valid target for '{}'",
            target.node_kind.as_str(),
            item.kind.as_str()
        )));
    }

    let ancestors = collect_and_validate_ancestors(item, target, nodes)?;
    let target_revision = compute_target_revision(item, target, &ancestors);
    let expected_language = extract_expected_language(item, target, &ancestors);

    let trimmed = release_title.trim();
    if trimmed.is_empty() || is_hashed_or_obfuscated_title(trimmed) {
        return Ok(CatalogAssessment {
            target_revision,
            format: "unknown".to_string(),
            format_allowed: false,
            title_matched: false,
            language: expected_language,
        });
    }

    let (format, format_allowed) = assess_format(item.kind, &item.quality_profile, trimmed);
    let mut title_matched = assess_title_and_constraints(
        item,
        target,
        nodes,
        &ancestors,
        expected_language,
        trimmed,
        user_invoked_search,
    );
    if title_matched
        && identity::candidate_extra_conflicts(
            item,
            target,
            &ancestors,
            extra,
            user_invoked_search,
            false,
        )
    {
        title_matched = false;
    }

    Ok(CatalogAssessment {
        target_revision,
        format,
        format_allowed,
        title_matched,
        language: expected_language,
    })
}

fn target_node_kind_valid(media_kind: MediaKind, node_kind: CatalogNodeKind) -> bool {
    match media_kind {
        MediaKind::Music => matches!(node_kind, CatalogNodeKind::Track | CatalogNodeKind::Edition),
        MediaKind::Book => matches!(node_kind, CatalogNodeKind::Edition),
        MediaKind::Audiobook => {
            matches!(
                node_kind,
                CatalogNodeKind::Edition | CatalogNodeKind::Chapter
            )
        }
        MediaKind::Comic | MediaKind::Manga => {
            matches!(node_kind, CatalogNodeKind::Issue | CatalogNodeKind::Chapter)
        }
        _ => false,
    }
}

fn collect_and_validate_ancestors<'a>(
    item: &CatalogItem,
    target: &'a CatalogNode,
    nodes: &'a [CatalogNode],
) -> Result<Vec<&'a CatalogNode>> {
    let mut ancestors = Vec::new();
    let mut visited = HashSet::new();
    visited.insert(target.id.as_str());

    let mut next_parent = target.parent_node_id.as_deref();
    while let Some(pid) = next_parent {
        if !visited.insert(pid) {
            return Err(MonarrError::Policy(format!(
                "cycle detected in catalog node hierarchy at '{pid}'"
            )));
        }
        let mut matches = nodes.iter().filter(|n| n.id == pid);
        let Some(parent) = matches.next() else {
            break;
        };
        if matches.next().is_some() {
            return Err(MonarrError::Policy(format!(
                "duplicate parent catalog node '{pid}'"
            )));
        }
        if parent.catalog_item_id != item.id {
            return Err(MonarrError::Policy(format!(
                "parent node '{}' is not owned by catalog item '{}'",
                parent.id, item.id
            )));
        }
        if !parent.monitored {
            return Err(MonarrError::Policy(format!(
                "parent node '{}' is not monitored",
                parent.id
            )));
        }
        ancestors.push(parent);
        next_parent = parent.parent_node_id.as_deref();
    }
    Ok(ancestors)
}

fn canonical_meta_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if matches!(k.as_str(), "created_at" | "updated_at") {
                    continue;
                }
                out.insert(k.clone(), canonical_meta_value(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonical_meta_value).collect()),
        _ => val.clone(),
    }
}

fn compute_target_revision(
    item: &CatalogItem,
    target: &CatalogNode,
    ancestors: &[&CatalogNode],
) -> String {
    fn node_identity(n: &CatalogNode) -> impl serde::Serialize + '_ {
        (
            &n.id,
            &n.catalog_item_id,
            &n.parent_node_id,
            n.node_kind.as_str(),
            n.index_number,
            n.secondary_index,
            &n.title,
            n.monitored,
            canonical_meta_value(&n.domain_meta),
        )
    }
    let ancestor_identities: Vec<_> = ancestors.iter().copied().map(node_identity).collect();
    let payload = (
        "monarr.catalog.target.v1",
        &item.id,
        item.kind.as_str(),
        &item.title,
        item.year,
        &item.external_id,
        item.monitored,
        &item.quality_profile,
        canonical_meta_value(&item.metadata_json),
        node_identity(target),
        ancestor_identities,
    );
    let bytes = serde_json::to_vec(&payload).expect("catalog target identity is JSON-serializable");
    format!("{:x}", Sha256::digest(bytes))
}

fn meta_str<'a>(
    item: &'a CatalogItem,
    target: &'a CatalogNode,
    ancestors: &[&'a CatalogNode],
    keys: &[&str],
) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = target
            .domain_meta
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s);
        }
    }
    for anc in ancestors {
        for key in keys {
            if let Some(s) = anc
                .domain_meta
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s);
            }
        }
    }
    for key in keys {
        if let Some(s) = item
            .metadata_json
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s);
        }
    }
    None
}

fn meta_bool(
    item: &CatalogItem,
    target: &CatalogNode,
    ancestors: &[&CatalogNode],
    keys: &[&str],
) -> Option<bool> {
    for key in keys {
        if let Some(b) = target.domain_meta.get(*key).and_then(Value::as_bool) {
            return Some(b);
        }
    }
    for anc in ancestors {
        for key in keys {
            if let Some(b) = anc.domain_meta.get(*key).and_then(Value::as_bool) {
                return Some(b);
            }
        }
    }
    for key in keys {
        if let Some(b) = item.metadata_json.get(*key).and_then(Value::as_bool) {
            return Some(b);
        }
    }
    None
}

fn meta_i32(node: &CatalogNode, keys: &[&str]) -> Option<i32> {
    for key in keys {
        if let Some(v) = node.domain_meta.get(*key).and_then(Value::as_i64) {
            if let Ok(n) = i32::try_from(v) {
                return Some(n);
            }
        }
    }
    None
}

fn extract_expected_language(
    item: &CatalogItem,
    target: &CatalogNode,
    ancestors: &[&CatalogNode],
) -> Option<Language> {
    let raw = meta_str(
        item,
        target,
        ancestors,
        &["language", "original_language", "lang"],
    )?;
    let parsed = Language::from_name(raw);
    if parsed == Language::Unknown {
        None
    } else {
        Some(parsed)
    }
}

fn re_tv_episode_marker() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:S\d{1,2}E\d{1,3}|\d{1,2}x\d{1,3}|S\d{1,2}(?:[- ]S\d{1,2})?(?:$|[\s._\-\]\)\[]))")
            .unwrap()
    })
}

fn has_tv_or_video_tokens(release_title: &str) -> bool {
    if re_tv_episode_marker().is_match(release_title) {
        return true;
    }
    const VIDEO_TOKENS: &[&str] = &[
        "1080p", "2160p", "720p", "576p", "480p", "4k", "uhd", "hdtv", "web-dl", "webdl", "webrip",
        "web-rip", "bluray", "blu-ray", "remux", "bdrip", "brrip", "dvdrip", "x264", "x265",
        "h264", "h265", "hevc", "av1", "xvid", "mkv", "mp4", "avi", "m4v", "mov", "wmv", "m2ts",
        "hdcam", "telesync", "hdts",
    ];
    VIDEO_TOKENS.iter().any(|tok| has_token(release_title, tok))
}

fn assess_format(kind: MediaKind, quality_profile: &str, release_title: &str) -> (String, bool) {
    if has_tv_or_video_tokens(release_title) {
        return ("video".to_string(), false);
    }

    const ALL_FORMATS: &[&str] = &[
        "flac", "mp3", "m4b", "alac", "wav", "aiff", "aac", "m4a", "ogg", "opus", "wma", "dsd",
        "dsf", "epub", "azw3", "mobi", "pdf", "djvu", "fb2", "cbz", "cbr", "cb7", "cbt",
    ];

    let mut detected: Vec<&'static str> = Vec::new();
    for &fmt in ALL_FORMATS {
        if has_token(release_title, fmt) {
            detected.push(fmt);
        }
    }

    if detected.is_empty() {
        return ("unknown".to_string(), false);
    }
    let fmt = if kind == MediaKind::Audiobook && detected.as_slice() == ["m4b", "aac"] {
        // M4B is an MPEG-4 audiobook container whose audio codec is commonly tagged as AAC.
        "m4b"
    } else if detected.len() > 1 {
        return (detected.join("+"), false);
    } else {
        detected[0]
    };
    let prof = quality_profile.trim().to_ascii_lowercase();

    let allowed = match kind {
        MediaKind::Music => {
            let incompatible_prof = profile_mentions_other_medium(&prof, MediaKind::Music);
            if incompatible_prof {
                false
            } else if fmt == "flac" {
                let lossy_only = prof.contains("mp3") || prof.contains("lossy");
                let requires_24bit = prof.contains("24bit")
                    || prof.contains("24-bit")
                    || prof.contains("hires")
                    || prof.contains("hi-res");
                let has_24bit = has_token(release_title, "24bit")
                    || has_token(release_title, "24-bit")
                    || (has_token(release_title, "flac") && has_token(release_title, "24"))
                    || release_title.to_ascii_lowercase().contains("24/96")
                    || release_title.to_ascii_lowercase().contains("24/192");
                !lossy_only && (!requires_24bit || has_24bit)
            } else if fmt == "mp3" {
                (prof.contains("mp3") || prof.contains("lossy") || prof.contains("v0"))
                    && !prof.contains("lossless")
                    && !prof.contains("flac")
            } else {
                false
            }
        }
        MediaKind::Book => {
            fmt == "epub"
                && !profile_mentions_other_medium(&prof, MediaKind::Book)
                && !prof.contains("azw3")
                && !prof.contains("mobi")
                && !prof.contains("pdf")
        }
        MediaKind::Audiobook => {
            if profile_mentions_other_medium(&prof, MediaKind::Audiobook) {
                false
            } else if fmt == "m4b" {
                !prof.contains("mp3")
            } else if fmt == "mp3" {
                !prof.contains("m4b")
            } else {
                false
            }
        }
        MediaKind::Comic | MediaKind::Manga => {
            fmt == "cbz"
                && !profile_mentions_other_medium(&prof, kind)
                && !prof.contains("cbr")
                && !prof.contains("pdf")
        }
        _ => false,
    };

    (fmt.to_string(), allowed)
}

fn profile_mentions_other_medium(prof: &str, kind: MediaKind) -> bool {
    let video_tokens = [
        "uhd", "remux", "bluray", "blu-ray", "1080p", "2160p", "720p", "anime", "web-dl",
    ];
    if video_tokens.iter().any(|t| prof.contains(t)) {
        return true;
    }
    match kind {
        MediaKind::Music => [
            "epub",
            "ebook",
            "book",
            "m4b",
            "audiobook",
            "cbz",
            "cbr",
            "comic",
            "manga",
        ]
        .iter()
        .any(|t| prof.contains(t)),
        MediaKind::Book => [
            "flac",
            "lossless",
            "music",
            "mp3",
            "m4b",
            "audiobook",
            "cbz",
            "cbr",
            "comic",
            "manga",
        ]
        .iter()
        .any(|t| prof.contains(t)),
        MediaKind::Audiobook => [
            "flac", "lossless", "music", "epub", "ebook", "cbz", "cbr", "comic", "manga",
        ]
        .iter()
        .any(|t| prof.contains(t)),
        MediaKind::Comic | MediaKind::Manga => [
            "flac",
            "lossless",
            "music",
            "mp3",
            "m4b",
            "audiobook",
            "epub",
            "ebook",
            "book",
        ]
        .iter()
        .any(|t| prof.contains(t)),
        _ => true,
    }
}

fn normalize_tokens(text: &str) -> Vec<String> {
    let cleaned = text
        .to_ascii_lowercase()
        .replace(['\'', '’'], "")
        .replace('&', " and ");
    cleaned
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn tokens_contain(haystack: &[String], needle: &[String]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn count_token_occurrences(haystack: &[String], needle: &[String]) -> usize {
    if needle.is_empty() || haystack.len() < needle.len() {
        return 0;
    }
    let mut count = 0;
    let mut i = 0;
    while i + needle.len() <= haystack.len() {
        if &haystack[i..i + needle.len()] == needle {
            count += 1;
            i += needle.len();
        } else {
            i += 1;
        }
    }
    count
}

fn detect_explicit_languages(release_title: &str) -> Vec<Language> {
    let checks: &[(&[&str], Language)] = &[
        (
            &[
                "multi",
                "multilang",
                "dual-audio",
                "dual.audio",
                "dualaudio",
            ],
            Language::Multi,
        ),
        (
            &[
                "french",
                "truefrench",
                "vff",
                "vfq",
                "vfi",
                "vf2",
                "vostfr",
                "fre",
            ],
            Language::French,
        ),
        (&["german", "deutsch", "ger", "gerdub"], Language::German),
        (&["spanish", "castellano", "esp", "spa"], Language::Spanish),
        (&["latino", "spanish.latino"], Language::SpanishLatino),
        (&["italian", "ita"], Language::Italian),
        (&["japanese", "jap", "jpn"], Language::Japanese),
        (&["korean", "kor"], Language::Korean),
        (
            &["chinese", "mandarin", "cantonese", "chs", "cht"],
            Language::Chinese,
        ),
        (&["russian", "rus"], Language::Russian),
        (&["polish", "pol"], Language::Polish),
        (&["portuguese", "por"], Language::Portuguese),
        (&["dublado", "pt-br", "ptbr"], Language::PortugueseBrazil),
        (&["hindi", "hin"], Language::Hindi),
        (&["arabic", "ara"], Language::Arabic),
        (&["dutch", "nld", "flemish"], Language::Dutch),
        (&["swedish", "swe", "swesub"], Language::Swedish),
        (&["norwegian", "nor", "norsub"], Language::Norwegian),
        (&["danish", "dan", "dansub"], Language::Danish),
        (&["finnish", "fin", "finsub"], Language::Finnish),
        (&["turkish", "tur"], Language::Turkish),
        (&["ukrainian", "ukr"], Language::Ukrainian),
        (&["english", "eng"], Language::English),
    ];

    let mut langs = Vec::new();
    for (tokens, lang) in checks {
        if tokens.iter().any(|t| has_token(release_title, t)) && !langs.contains(lang) {
            langs.push(*lang);
        }
    }
    langs
}

fn detect_catalog_edition(text: &str) -> Option<String> {
    if let Some(ed) = parse_movie_edition(text) {
        return Some(ed);
    }
    const EDITION_TABLE: &[(&str, &str)] = &[
        ("deluxe edition", "Deluxe"),
        ("deluxe", "Deluxe"),
        ("omnibus", "Omnibus"),
        ("annotated", "Annotated"),
        ("illustrated", "Illustrated"),
        ("unabridged", "Unabridged"),
        ("abridged", "Abridged"),
        ("standard edition", "Standard"),
        ("japanese edition", "Japanese Edition"),
        ("japan edition", "Japanese Edition"),
        ("uk edition", "UK Edition"),
        ("us edition", "US Edition"),
        ("anniversary edition", "Anniversary"),
        ("expanded edition", "Expanded"),
        ("limited edition", "Limited"),
    ];
    let lower = text.to_ascii_lowercase().replace(['.', '_'], " ");
    for (pat, label) in EDITION_TABLE {
        if has_token(&lower, pat) {
            return Some((*label).to_string());
        }
    }
    None
}

fn is_generic_node_title(title: &str) -> bool {
    let norm = normalize_tokens(title).join(" ");
    matches!(
        norm.as_str(),
        "" | "standard" | "default" | "edition" | "epub" | "cbz" | "m4b" | "mp3" | "flac"
    )
}

fn re_explicit_track() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:track|trk)[\s._-]*(\d{1,3})(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_disc_track() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:D|CD|Disc)[\s._-]*(\d{1,2})[\s._-]*(?:T|Track|-)[\s._-]*(\d{1,3})(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_leading_track() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s._]-[\s._]*)(\d{1,3})(?:[\s._]+-[\s._]*|[\s._]+)[^\d\s._\-]").unwrap()
    })
}

fn re_chapter_num() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(])(?:chapter|chap|ch)[\s._-]*(\d{1,4})(?:$|[\s._\-\]\)\[])",
        )
        .unwrap()
    })
}

fn re_volume_num() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:vol(?:ume)?|v)[\s._-]*(\d{1,3})(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_issue_num() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(#])(?:issue[\s._-]*#?|#)?(\d{1,4})(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_narrated_by() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:narrated|read)[\s._]+by[\s._]+([A-Za-z][A-Za-z\s._'-]{1,48}?)(?:[\[\(\-]|$|\b(?:m4b|mp3|unabridged|abridged)\b)")
            .unwrap()
    })
}

fn check_expected_edition(
    item: &CatalogItem,
    target: &CatalogNode,
    ancestors: &[&CatalogNode],
    release_tokens: &[String],
    release_title: &str,
) -> bool {
    let expected_edition = meta_str(item, target, ancestors, &["edition", "edition_name"])
        .map(ToOwned::to_owned)
        .or_else(|| {
            if target.node_kind == CatalogNodeKind::Edition {
                detect_catalog_edition(&target.title)
            } else {
                None
            }
        });
    if let Some(exp_ed) = expected_edition {
        if !is_generic_node_title(&exp_ed) {
            let exp_t = normalize_tokens(&exp_ed);
            if let Some(rel_ed) = detect_catalog_edition(release_title) {
                let rel_t = normalize_tokens(&rel_ed);
                if !exp_t.is_empty()
                    && !rel_t.is_empty()
                    && !tokens_contain(&rel_t, &exp_t)
                    && !tokens_contain(&exp_t, &rel_t)
                {
                    return false;
                }
            } else if matches!(item.kind, MediaKind::Book | MediaKind::Audiobook)
                && !exp_t.is_empty()
                && !tokens_contain(release_tokens, &exp_t)
            {
                return false;
            }
        }
    }
    true
}

fn check_audiobook_abridged_and_narrator(
    item: &CatalogItem,
    target: &CatalogNode,
    ancestors: &[&CatalogNode],
    release_tokens: &[String],
    release_title: &str,
) -> bool {
    if let Some(abridged) = meta_bool(item, target, ancestors, &["abridged"]) {
        let has_unabridged = has_token(release_title, "unabridged");
        let has_abridged = has_token(release_title, "abridged");
        if !abridged && (has_abridged || !has_unabridged) {
            return false;
        }
        if abridged && (has_unabridged || !has_abridged) {
            return false;
        }
    }
    if let Some(exp_narrator) = meta_str(
        item,
        target,
        ancestors,
        &["narrator", "narrated_by", "narration"],
    ) {
        let exp_t = normalize_tokens(exp_narrator);
        if !exp_t.is_empty() {
            if let Some(cap) = re_narrated_by().captures(release_title) {
                if let Some(found) = cap.get(1).map(|m| m.as_str()) {
                    let found_t = normalize_tokens(found);
                    if !found_t.is_empty()
                        && !tokens_contain(&found_t, &exp_t)
                        && !tokens_contain(&exp_t, &found_t)
                    {
                        return false;
                    }
                }
            } else if !tokens_contain(release_tokens, &exp_t) {
                return false;
            }
        }
    }
    true
}

fn collect_ancestor_chain<'a>(
    node: &'a CatalogNode,
    nodes: &'a [CatalogNode],
) -> Vec<&'a CatalogNode> {
    let mut ancestors = Vec::new();
    let mut visited = HashSet::new();
    visited.insert(node.id.as_str());
    let mut next_parent = node.parent_node_id.as_deref();
    while let Some(pid) = next_parent {
        if !visited.insert(pid) {
            break;
        }
        let Some(parent) = nodes.iter().find(|n| n.id == pid) else {
            break;
        };
        ancestors.push(parent);
        next_parent = parent.parent_node_id.as_deref();
    }
    ancestors
}

fn music_album_title<'a>(
    item: &'a CatalogItem,
    target: &'a CatalogNode,
    ancestors: &[&'a CatalogNode],
) -> Option<&'a str> {
    ancestors
        .iter()
        .find(|n| n.node_kind == CatalogNodeKind::Album)
        .map(|n| n.title.as_str())
        .or_else(|| {
            ancestors
                .first()
                .filter(|n| n.node_kind != CatalogNodeKind::Edition)
                .map(|n| n.title.as_str())
        })
        .or_else(|| {
            meta_str(
                item,
                target,
                ancestors,
                &["album", "album_title", "edition_title"],
            )
        })
}

fn music_edition_label(
    item: &CatalogItem,
    target: &CatalogNode,
    ancestors: &[&CatalogNode],
) -> Option<String> {
    meta_str(item, target, ancestors, &["edition", "edition_name"])
        .map(ToOwned::to_owned)
        .or_else(|| {
            ancestors
                .iter()
                .find(|n| n.node_kind == CatalogNodeKind::Edition)
                .map(|n| n.title.clone())
        })
}

fn release_matches_edition_label(
    release_title: &str,
    release_tokens: &[String],
    label: &str,
) -> bool {
    let rel_ed = detect_catalog_edition(release_title);
    if let Some(exp_ed) = detect_catalog_edition(label) {
        if rel_ed.as_deref() == Some(exp_ed.as_str()) {
            return true;
        }
    }
    if is_generic_node_title(label) {
        let norm = normalize_tokens(label).join(" ");
        return norm == "standard" && rel_ed.as_deref() == Some("Standard");
    }
    let ed_tokens = normalize_tokens(label);
    !ed_tokens.is_empty() && tokens_contain(release_tokens, &ed_tokens)
}

fn release_matches_exact_track_indices(
    release_title: &str,
    exp_disc: Option<i32>,
    exp_track: Option<i32>,
    album_tokens: Option<&[String]>,
) -> bool {
    let Some(et) = exp_track else {
        return false;
    };
    for cap in re_disc_track().captures_iter(release_title) {
        if let (Some(d), Some(t)) = (
            cap.get(1).and_then(|m| m.as_str().parse::<i32>().ok()),
            cap.get(2).and_then(|m| m.as_str().parse::<i32>().ok()),
        ) {
            if exp_disc.is_none_or(|ed| ed == d) && t == et {
                return true;
            }
        }
    }
    for cap in re_explicit_track().captures_iter(release_title) {
        if let Some(t) = cap.get(1).and_then(|m| m.as_str().parse::<i32>().ok()) {
            if t == et {
                return true;
            }
        }
    }
    if let Some(cap) = re_leading_track().captures(release_title) {
        if let Some(t) = cap.get(1).and_then(|m| m.as_str().parse::<i32>().ok()) {
            let is_numeric_album = album_tokens.is_some_and(|at| at == [t.to_string()]);
            if !is_numeric_album && t == et {
                return true;
            }
        }
    }
    false
}

fn music_track_distinguished_from_siblings(
    item: &CatalogItem,
    target: &CatalogNode,
    nodes: &[CatalogNode],
    ancestors: &[&CatalogNode],
    track_tokens: &[String],
    release_tokens: &[String],
    release_title: &str,
) -> bool {
    let target_album_tokens = music_album_title(item, target, ancestors)
        .map(normalize_tokens)
        .filter(|tk| !tk.is_empty());
    let target_edition = music_edition_label(item, target, ancestors);
    let target_track = target
        .index_number
        .or_else(|| meta_i32(target, &["track_number", "position"]));
    let target_disc = target
        .secondary_index
        .or_else(|| meta_i32(target, &["medium", "disc_number"]));

    for other in nodes {
        if other.id == target.id
            || other.catalog_item_id != item.id
            || other.node_kind != CatalogNodeKind::Track
        {
            continue;
        }
        if normalize_tokens(&other.title) != track_tokens {
            continue;
        }

        let other_ancestors = collect_ancestor_chain(other, nodes);
        let other_album_tokens = music_album_title(item, other, &other_ancestors)
            .map(normalize_tokens)
            .filter(|tk| !tk.is_empty());
        let album_distinguished = match (&target_album_tokens, &other_album_tokens) {
            (Some(ta), Some(oa)) if ta != oa => {
                tokens_contain(release_tokens, ta) && !tokens_contain(release_tokens, oa)
            }
            (Some(ta), None) => tokens_contain(release_tokens, ta),
            _ => false,
        };
        if album_distinguished {
            continue;
        }

        let other_edition = music_edition_label(item, other, &other_ancestors);
        let edition_distinguished = match (&target_edition, &other_edition) {
            (Some(te), Some(oe)) if normalize_tokens(te) != normalize_tokens(oe) => {
                release_matches_edition_label(release_title, release_tokens, te)
                    && !release_matches_edition_label(release_title, release_tokens, oe)
            }
            (Some(te), None) => release_matches_edition_label(release_title, release_tokens, te),
            _ => false,
        };
        if edition_distinguished {
            continue;
        }

        let other_track = other
            .index_number
            .or_else(|| meta_i32(other, &["track_number", "position"]));
        let other_disc = other
            .secondary_index
            .or_else(|| meta_i32(other, &["medium", "disc_number"]));
        let index_distinguished = (target_disc, target_track) != (other_disc, other_track)
            && release_matches_exact_track_indices(
                release_title,
                target_disc,
                target_track,
                target_album_tokens.as_deref(),
            )
            && !release_matches_exact_track_indices(
                release_title,
                other_disc,
                other_track,
                other_album_tokens.as_deref(),
            );
        if index_distinguished {
            continue;
        }

        return false;
    }

    true
}

fn re_release_year() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s._\-\[\(])(19\d{2}|20\d{2})(?:$|[\s._\-\]\)\[])").unwrap()
    })
}

fn re_issue_span() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(#])(?:issues?|iss|chapters?|chap|ch|nos?\.?|#)?[\s._-]*(\d{1,4})[\s._]*(?:-|–|to)[\s._]*#?(\d{1,4})(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_of_total() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(#])(\d{1,4})[\s._]*(?:\(|\[)?of[\s._]*(\d{1,4})(?:\)|\])?(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_ratio() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|[\s._\-\[\(])\d+\s*:\s*\d+(?:$|[\s._\-\]\)\[])").unwrap())
}

fn re_explicit_comic_num() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:(?:issues?|iss|chapters?|chap|ch|nos?\.?)[\s._-]*#?|#)(\d{1,4})(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_bare_number() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|[\s._\-\[\(])(\d{1,4})(?:$|[\s._\-\]\)\[])").unwrap())
}

fn core_match_range(m: regex::Match<'_>) -> std::ops::Range<usize> {
    let is_delim =
        |c: char| c.is_whitespace() || matches!(c, '.' | '_' | '-' | '[' | ']' | '(' | ')');
    let s = m.as_str();
    let trim_start = s.len() - s.trim_start_matches(is_delim).len();
    let trim_end = s.len() - s.trim_end_matches(is_delim).len();
    let start = m.start() + trim_start;
    let end = m.end().saturating_sub(trim_end);
    if start < end {
        start..end
    } else {
        m.range()
    }
}

fn captures_iter_sharing_delims<'a>(re: &'a Regex, text: &'a str) -> Vec<regex::Captures<'a>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        let Some(cap) = re.captures_at(text, pos) else {
            break;
        };
        let Some(full) = cap.get(0) else {
            break;
        };
        let core = core_match_range(full);
        let next_pos = if core.end > pos && core.end < full.end() {
            core.end
        } else if full.end() > pos {
            full.end()
        } else {
            pos + text[pos..].chars().next().map_or(1, char::len_utf8)
        };
        out.push(cap);
        pos = next_pos;
    }
    out
}

fn ranges_overlap(a: &std::ops::Range<usize>, b: &std::ops::Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

fn slice_after_item_title<'a>(release_title: &'a str, item_tokens: &[String]) -> Option<&'a str> {
    if item_tokens.is_empty() {
        return None;
    }
    let mut spans: Vec<(usize, String)> = Vec::new();
    let mut cur_tok = String::new();
    let mut cur_end = 0usize;
    for (idx, ch) in release_title.char_indices() {
        if ch.is_ascii_alphanumeric() {
            cur_tok.push(ch.to_ascii_lowercase());
            cur_end = idx + ch.len_utf8();
        } else if ch == '\'' || ch == '’' {
            if !cur_tok.is_empty() {
                cur_end = idx + ch.len_utf8();
            }
        } else {
            if !cur_tok.is_empty() {
                spans.push((cur_end, std::mem::take(&mut cur_tok)));
            }
            if ch == '&' {
                spans.push((idx + ch.len_utf8(), "and".to_string()));
            }
        }
    }
    if !cur_tok.is_empty() {
        spans.push((cur_end, cur_tok));
    }
    spans
        .windows(item_tokens.len())
        .find(|w| w.iter().map(|(_, t)| t).eq(item_tokens.iter()))
        .map(|w| &release_title[w.last().unwrap().0..])
}

fn check_strict_language_evidence(
    item: &CatalogItem,
    target: &CatalogNode,
    nodes: &[CatalogNode],
    expected_language: Option<Language>,
    release_title: &str,
) -> bool {
    let explicit_langs = detect_explicit_languages(release_title);
    if let Some(exp_lang) = expected_language {
        if !matches!(
            exp_lang,
            Language::Any | Language::Original | Language::Unknown
        ) {
            return explicit_langs.contains(&exp_lang)
                && explicit_langs.iter().all(|l| *l == exp_lang);
        }
    }
    let has_lang_siblings = nodes.iter().any(|n| {
        n.id != target.id
            && n.catalog_item_id == item.id
            && extract_expected_language(item, n, &collect_ancestor_chain(n, nodes)).is_some_and(
                |l| !matches!(l, Language::Any | Language::Original | Language::Unknown),
            )
    });
    !has_lang_siblings
}

fn assess_book_strict(
    item: &CatalogItem,
    target: &CatalogNode,
    nodes: &[CatalogNode],
    ancestors: &[&CatalogNode],
    after_item: &str,
    after_tokens: &[String],
) -> bool {
    let target_ed = meta_str(item, target, ancestors, &["edition", "edition_name"])
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| target.title.clone());
    let exp_t = normalize_tokens(&target_ed);

    if let Some(rel_ed) = detect_catalog_edition(after_item) {
        if is_generic_node_title(&target_ed) {
            if rel_ed != "Standard" {
                return false;
            }
        } else {
            let rel_t = normalize_tokens(&rel_ed);
            if !exp_t.is_empty()
                && !rel_t.is_empty()
                && !tokens_contain(&rel_t, &exp_t)
                && !tokens_contain(&exp_t, &rel_t)
            {
                return false;
            }
        }
    }

    let siblings: Vec<&CatalogNode> = nodes
        .iter()
        .filter(|n| {
            n.id != target.id
                && n.catalog_item_id == item.id
                && n.node_kind == CatalogNodeKind::Edition
        })
        .collect();

    if !siblings.is_empty() {
        if exp_t.is_empty() || !tokens_contain(after_tokens, &exp_t) {
            return false;
        }
        let target_lang = extract_expected_language(item, target, ancestors);
        for sib in siblings {
            let sib_ed =
                meta_str(item, sib, &[], &["edition", "edition_name"]).unwrap_or(&sib.title);
            let sib_t = normalize_tokens(sib_ed);
            if sib_t == exp_t {
                let sib_lang =
                    extract_expected_language(item, sib, &collect_ancestor_chain(sib, nodes));
                if target_lang.is_none() || sib_lang == target_lang {
                    return false;
                }
            } else if !sib_t.is_empty()
                && tokens_contain(after_tokens, &sib_t)
                && !tokens_contain(&exp_t, &sib_t)
            {
                return false;
            }
        }
    } else if !is_generic_node_title(&target.title) {
        let target_t = normalize_tokens(&target.title);
        if !target_t.is_empty() && !tokens_contain(after_tokens, &target_t) {
            return false;
        }
    }
    true
}

fn is_distinct_edition_node_title(title: &str, item_tokens: &[String]) -> bool {
    !is_generic_node_title(title) && normalize_tokens(title) != item_tokens
}

fn audiobook_edition_label(
    item: &CatalogItem,
    node: &CatalogNode,
    ancestors: &[&CatalogNode],
) -> Option<String> {
    meta_str(item, node, ancestors, &["edition", "edition_name"])
        .map(ToOwned::to_owned)
        .or_else(|| {
            let item_tokens = normalize_tokens(&item.title);
            if node.node_kind == CatalogNodeKind::Edition
                && is_distinct_edition_node_title(&node.title, &item_tokens)
            {
                Some(node.title.clone())
            } else {
                ancestors
                    .iter()
                    .find(|n| {
                        n.node_kind == CatalogNodeKind::Edition
                            && is_distinct_edition_node_title(&n.title, &item_tokens)
                    })
                    .map(|n| n.title.clone())
            }
        })
}

struct StrictReleaseSlice<'a> {
    after_item: &'a str,
    after_tokens: &'a [String],
    release_tokens: &'a [String],
    release_title: &'a str,
}

fn assess_audiobook_strict(
    item: &CatalogItem,
    target: &CatalogNode,
    nodes: &[CatalogNode],
    ancestors: &[&CatalogNode],
    release: &StrictReleaseSlice<'_>,
) -> bool {
    let StrictReleaseSlice {
        after_item,
        after_tokens,
        release_tokens,
        release_title,
    } = *release;
    if !check_audiobook_abridged_and_narrator(
        item,
        target,
        ancestors,
        release_tokens,
        release_title,
    ) {
        return false;
    }

    let target_ed = audiobook_edition_label(item, target, ancestors);
    if let Some(ref ed) = target_ed {
        let ed_t = normalize_tokens(ed);
        if !ed_t.is_empty() && !tokens_contain(after_tokens, &ed_t) {
            return false;
        }
    }
    if let Some(rel_ed) = detect_catalog_edition(after_item) {
        if let Some(ref ed) = target_ed {
            let exp_t = normalize_tokens(ed);
            let rel_t = normalize_tokens(&rel_ed);
            if !exp_t.is_empty()
                && !rel_t.is_empty()
                && !tokens_contain(&rel_t, &exp_t)
                && !tokens_contain(&exp_t, &rel_t)
            {
                return false;
            }
        } else if rel_ed != "Standard" {
            return false;
        }
    }

    let mut found_chs: Vec<i32> = Vec::new();
    if target.node_kind == CatalogNodeKind::Chapter {
        if re_issue_span().is_match(after_item) || re_of_total().is_match(after_item) {
            return false;
        }
        found_chs = captures_iter_sharing_delims(re_chapter_num(), after_item)
            .into_iter()
            .filter_map(|c| c.get(1)?.as_str().parse::<i32>().ok())
            .collect();
        let target_t = normalize_tokens(&target.title);
        let target_ok = !is_generic_node_title(&target.title)
            && !target_t.is_empty()
            && tokens_contain(after_tokens, &target_t);

        if let Some(exp_ch) = target.index_number {
            if !found_chs.is_empty() {
                if found_chs.iter().any(|&c| c != exp_ch) {
                    return false;
                }
            } else if !target_ok {
                return false;
            }
        } else if !found_chs.is_empty() || !target_ok {
            return false;
        }
    }

    let target_lang = extract_expected_language(item, target, ancestors);
    let target_abr = meta_bool(item, target, ancestors, &["abridged"]);
    let target_nar = meta_str(
        item,
        target,
        ancestors,
        &["narrator", "narrated_by", "narration"],
    )
    .map(normalize_tokens);
    let target_t = normalize_tokens(&target.title);

    for other in nodes {
        if other.id == target.id
            || other.catalog_item_id != item.id
            || other.node_kind != target.node_kind
        {
            continue;
        }
        let other_t = normalize_tokens(&other.title);
        let same_title = other_t == target_t;
        let same_index = target.index_number.is_some() && other.index_number == target.index_number;
        if !same_title && !same_index {
            continue;
        }

        let other_ancestors = collect_ancestor_chain(other, nodes);
        let other_lang = extract_expected_language(item, other, &other_ancestors);
        if target_lang.is_some() && other_lang != target_lang {
            continue;
        }

        let other_ed = audiobook_edition_label(item, other, &other_ancestors);
        let ed_distinguished = match (&target_ed, &other_ed) {
            (Some(te), Some(oe)) if normalize_tokens(te) != normalize_tokens(oe) => {
                let te_t = normalize_tokens(te);
                let oe_t = normalize_tokens(oe);
                tokens_contain(after_tokens, &te_t) && !tokens_contain(after_tokens, &oe_t)
            }
            (Some(te), None) => tokens_contain(after_tokens, &normalize_tokens(te)),
            _ => false,
        };
        if ed_distinguished {
            continue;
        }

        let other_abr = meta_bool(item, other, &other_ancestors, &["abridged"]);
        if target_abr.is_some() && other_abr.is_some() && target_abr != other_abr {
            continue;
        }

        let other_nar = meta_str(
            item,
            other,
            &other_ancestors,
            &["narrator", "narrated_by", "narration"],
        )
        .map(normalize_tokens);
        if target_nar.is_some() && target_nar != other_nar {
            continue;
        }

        if let (Some(ti), Some(oi)) = (target.index_number, other.index_number) {
            if ti != oi && !found_chs.is_empty() && found_chs.iter().all(|&c| c == ti) {
                continue;
            }
        }

        return false;
    }

    true
}

fn assess_comic_manga_strict(
    item: &CatalogItem,
    target: &CatalogNode,
    nodes: &[CatalogNode],
    ancestors: &[&CatalogNode],
    item_tokens: &[String],
    after_item: &str,
    after_tokens: &[String],
) -> bool {
    if re_issue_span().is_match(after_item)
        || re_of_total().is_match(after_item)
        || re_ratio().is_match(after_item)
    {
        return false;
    }

    let target_t = normalize_tokens(&target.title);
    for pack_tok in ["tpb", "omnibus", "compendium", "boxset", "complete"] {
        if after_tokens.iter().any(|t| t == pack_tok)
            && !item_tokens.iter().any(|t| t == pack_tok)
            && !target_t.iter().any(|t| t == pack_tok)
        {
            return false;
        }
    }

    let mut non_issue_ranges = Vec::new();
    let mut found_vols = Vec::new();
    for cap in captures_iter_sharing_delims(re_volume_num(), after_item) {
        if let Some(m) = cap.get(0) {
            non_issue_ranges.push(core_match_range(m));
        }
        if let Some(v) = cap.get(1).and_then(|m| m.as_str().parse::<i32>().ok()) {
            found_vols.push(v);
        }
    }
    for cap in captures_iter_sharing_delims(re_release_year(), after_item) {
        if let Some(m) = cap.get(0) {
            non_issue_ranges.push(core_match_range(m));
        }
    }

    let exp_vol = target.secondary_index.or_else(|| {
        ancestors
            .iter()
            .find(|n| n.node_kind == CatalogNodeKind::Collection)
            .and_then(|n| n.index_number)
    });
    if let Some(ev) = exp_vol {
        if found_vols.iter().any(|&v| v != ev) {
            return false;
        }
    } else if !found_vols.is_empty() {
        return false;
    }

    let mut explicit_ranges = Vec::new();
    let mut explicit_nums = Vec::new();
    for cap in captures_iter_sharing_delims(re_explicit_comic_num(), after_item) {
        let (Some(full), Some(num_m)) = (cap.get(0), cap.get(1)) else {
            continue;
        };
        let core = core_match_range(full);
        if non_issue_ranges.iter().any(|r| ranges_overlap(r, &core)) {
            continue;
        }
        if let Ok(n) = num_m.as_str().parse::<i32>() {
            explicit_ranges.push(core);
            explicit_nums.push(n);
        }
    }

    let mut bare_nums = Vec::new();
    for cap in captures_iter_sharing_delims(re_bare_number(), after_item) {
        let (Some(full), Some(num_m)) = (cap.get(0), cap.get(1)) else {
            continue;
        };
        let core = core_match_range(full);
        if non_issue_ranges.iter().any(|r| ranges_overlap(r, &core))
            || explicit_ranges.iter().any(|r| ranges_overlap(r, &core))
        {
            continue;
        }
        let raw = num_m.as_str();
        if let Ok(n) = raw.parse::<i32>() {
            if raw.len() == 4 && (1900..=2099).contains(&n) {
                continue;
            }
            bare_nums.push(n);
        }
    }

    if let Some(exp_num) = target.index_number {
        if !explicit_nums.is_empty() {
            if explicit_nums.len() != 1
                || explicit_nums[0] != exp_num
                || bare_nums.iter().any(|&n| n != exp_num)
            {
                return false;
            }
        } else if bare_nums.len() != 1 || bare_nums[0] != exp_num {
            return false;
        }
    } else {
        if !explicit_nums.is_empty() || !bare_nums.is_empty() {
            return false;
        }
        if is_generic_node_title(&target.title)
            || target_t.is_empty()
            || !tokens_contain(after_tokens, &target_t)
        {
            return false;
        }
    }

    for other in nodes {
        if other.id == target.id
            || other.catalog_item_id != item.id
            || other.node_kind != target.node_kind
        {
            continue;
        }
        let other_t = normalize_tokens(&other.title);
        if !other_t.is_empty()
            && other_t != target_t
            && !is_generic_node_title(&other.title)
            && tokens_contain(after_tokens, &other_t)
            && !tokens_contain(&target_t, &other_t)
        {
            return false;
        }
    }

    true
}

fn assess_title_and_constraints(
    item: &CatalogItem,
    target: &CatalogNode,
    nodes: &[CatalogNode],
    ancestors: &[&CatalogNode],
    expected_language: Option<Language>,
    release_title: &str,
    user_invoked_search: bool,
) -> bool {
    let release_tokens = normalize_tokens(release_title);
    let item_tokens = normalize_tokens(&item.title);
    if release_tokens.is_empty() || item_tokens.is_empty() {
        return false;
    }
    if !tokens_contain(&release_tokens, &item_tokens) {
        return false;
    }

    let strict_non_music = !user_invoked_search
        && matches!(
            item.kind,
            MediaKind::Book | MediaKind::Audiobook | MediaKind::Comic | MediaKind::Manga
        );

    // Explicit language conflict check
    if strict_non_music {
        if !check_strict_language_evidence(item, target, nodes, expected_language, release_title) {
            return false;
        }
    } else if let Some(exp_lang) = expected_language {
        if !matches!(
            exp_lang,
            Language::Any | Language::Original | Language::Unknown
        ) {
            let explicit_langs = detect_explicit_languages(release_title);
            if !explicit_langs.is_empty()
                && !explicit_langs.contains(&exp_lang)
                && !explicit_langs.contains(&Language::Multi)
            {
                return false;
            }
        }
    }

    // Edition conflict check
    if !check_expected_edition(item, target, ancestors, &release_tokens, release_title) {
        return false;
    }

    if strict_non_music {
        let Some(after_item) = slice_after_item_title(release_title, &item_tokens) else {
            return false;
        };
        let after_tokens = normalize_tokens(after_item);
        return match item.kind {
            MediaKind::Book => {
                assess_book_strict(item, target, nodes, ancestors, after_item, &after_tokens)
            }
            MediaKind::Audiobook => assess_audiobook_strict(
                item,
                target,
                nodes,
                ancestors,
                &StrictReleaseSlice {
                    after_item,
                    after_tokens: &after_tokens,
                    release_tokens: &release_tokens,
                    release_title,
                },
            ),
            MediaKind::Comic | MediaKind::Manga => assess_comic_manga_strict(
                item,
                target,
                nodes,
                ancestors,
                &item_tokens,
                after_item,
                &after_tokens,
            ),
            _ => false,
        };
    }

    match item.kind {
        MediaKind::Music => {
            let album_title = music_album_title(item, target, ancestors);
            let album_tokens = album_title
                .map(normalize_tokens)
                .filter(|tk| !tk.is_empty());
            let album_matched = album_tokens
                .as_ref()
                .is_some_and(|tk| tokens_contain(&release_tokens, tk));

            match target.node_kind {
                CatalogNodeKind::Track => {
                    let track_tokens = normalize_tokens(&target.title);
                    let track_matched =
                        !track_tokens.is_empty() && tokens_contain(&release_tokens, &track_tokens);
                    if user_invoked_search {
                        if !track_matched && !album_matched {
                            return false;
                        }
                    } else if !track_matched {
                        return false;
                    }

                    let exp_track = target
                        .index_number
                        .or_else(|| meta_i32(target, &["track_number", "position"]));
                    let exp_disc = target
                        .secondary_index
                        .or_else(|| meta_i32(target, &["medium", "disc_number"]));

                    for cap in re_disc_track().captures_iter(release_title) {
                        if let (Some(d), Some(t)) = (
                            cap.get(1).and_then(|m| m.as_str().parse::<i32>().ok()),
                            cap.get(2).and_then(|m| m.as_str().parse::<i32>().ok()),
                        ) {
                            if exp_disc.is_some_and(|ed| ed != d)
                                || exp_track.is_some_and(|et| et != t)
                            {
                                return false;
                            }
                        }
                    }
                    for cap in re_explicit_track().captures_iter(release_title) {
                        if let Some(t) = cap.get(1).and_then(|m| m.as_str().parse::<i32>().ok()) {
                            if exp_track.is_some_and(|et| et != t) {
                                return false;
                            }
                        }
                    }
                    if !album_matched {
                        if let Some(et) = exp_track {
                            if let Some(cap) = re_leading_track().captures(release_title) {
                                if let Some(t) =
                                    cap.get(1).and_then(|m| m.as_str().parse::<i32>().ok())
                                {
                                    if t != et {
                                        return false;
                                    }
                                }
                            }
                        }
                    }

                    if !user_invoked_search {
                        let overlap_item = tokens_contain(&item_tokens, &track_tokens);
                        let overlap_album = album_matched
                            && album_tokens
                                .as_ref()
                                .is_some_and(|at| tokens_contain(at, &track_tokens));
                        if overlap_item || overlap_album {
                            let has_idx = release_matches_exact_track_indices(
                                release_title,
                                exp_disc,
                                exp_track,
                                album_tokens.as_deref(),
                            );
                            if !has_idx {
                                let expected_non_track = match (overlap_item, overlap_album) {
                                    (true, true) => {
                                        let at = album_tokens.as_deref().unwrap_or(&[]);
                                        if item_tokens == at {
                                            1
                                        } else {
                                            count_token_occurrences(&item_tokens, &track_tokens)
                                                + count_token_occurrences(at, &track_tokens)
                                        }
                                    }
                                    (true, false) => {
                                        count_token_occurrences(&item_tokens, &track_tokens)
                                    }
                                    (false, true) => count_token_occurrences(
                                        album_tokens.as_deref().unwrap_or(&[]),
                                        &track_tokens,
                                    ),
                                    (false, false) => 0,
                                };
                                if count_token_occurrences(&release_tokens, &track_tokens)
                                    <= expected_non_track
                                {
                                    return false;
                                }
                            }
                        }

                        if !music_track_distinguished_from_siblings(
                            item,
                            target,
                            nodes,
                            ancestors,
                            &track_tokens,
                            &release_tokens,
                            release_title,
                        ) {
                            return false;
                        }
                    }
                    true
                }
                CatalogNodeKind::Edition => {
                    let target_tokens = normalize_tokens(&target.title);
                    let target_matched = !target_tokens.is_empty()
                        && !is_generic_node_title(&target.title)
                        && tokens_contain(&release_tokens, &target_tokens);
                    target_matched || album_matched
                }
                _ => false,
            }
        }
        MediaKind::Book => {
            if is_generic_node_title(&target.title)
                || detect_catalog_edition(&target.title).is_some()
            {
                true
            } else {
                let target_tokens = normalize_tokens(&target.title);
                tokens_contain(&release_tokens, &target_tokens)
            }
        }
        MediaKind::Audiobook => {
            if !check_audiobook_abridged_and_narrator(
                item,
                target,
                ancestors,
                &release_tokens,
                release_title,
            ) {
                return false;
            }

            if target.node_kind == CatalogNodeKind::Chapter {
                if let Some(exp_ch) = target.index_number {
                    let found_chs: Vec<i32> = re_chapter_num()
                        .captures_iter(release_title)
                        .filter_map(|c| c.get(1)?.as_str().parse::<i32>().ok())
                        .collect();
                    if !found_chs.is_empty() && !found_chs.contains(&exp_ch) {
                        return false;
                    }
                    let target_tokens = normalize_tokens(&target.title);
                    let target_ok = !is_generic_node_title(&target.title)
                        && tokens_contain(&release_tokens, &target_tokens);
                    if found_chs.is_empty() && !target_ok {
                        return false;
                    }
                }
            }
            true
        }
        MediaKind::Comic | MediaKind::Manga => {
            if let Some(exp_vol) = target.secondary_index {
                let found_vols: Vec<i32> = re_volume_num()
                    .captures_iter(release_title)
                    .filter_map(|c| c.get(1)?.as_str().parse::<i32>().ok())
                    .collect();
                if !found_vols.is_empty() && !found_vols.contains(&exp_vol) {
                    return false;
                }
            }

            if let Some(exp_num) = target.index_number {
                let mut candidates: Vec<i32> = re_chapter_num()
                    .captures_iter(release_title)
                    .filter_map(|c| c.get(1)?.as_str().parse::<i32>().ok())
                    .collect();
                if candidates.is_empty() {
                    let vols: Vec<i32> = re_volume_num()
                        .captures_iter(release_title)
                        .filter_map(|c| c.get(1)?.as_str().parse::<i32>().ok())
                        .collect();
                    for cap in re_issue_num().captures_iter(release_title) {
                        if let Some(m) = cap.get(1) {
                            let raw = m.as_str();
                            if let Ok(n) = raw.parse::<i32>() {
                                // Skip 4-digit calendar years and explicit volume numbers.
                                if raw.len() == 4 && (1900..=2099).contains(&n) {
                                    continue;
                                }
                                if vols.contains(&n) && target.secondary_index == Some(n) {
                                    continue;
                                }
                                candidates.push(n);
                            }
                        }
                    }
                }
                if !candidates.contains(&exp_num) {
                    let target_tokens = normalize_tokens(&target.title);
                    let target_ok = !is_generic_node_title(&target.title)
                        && tokens_contain(&release_tokens, &target_tokens);
                    if !candidates.is_empty() || !target_ok {
                        return false;
                    }
                }
            } else if !is_generic_node_title(&target.title) {
                let target_tokens = normalize_tokens(&target.title);
                if !tokens_contain(&release_tokens, &target_tokens) {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::NodeStatus;
    use serde_json::json;
    use std::path::PathBuf;

    fn make_item(kind: MediaKind, title: &str, profile: &str) -> CatalogItem {
        CatalogItem {
            id: "item-1".to_string(),
            kind,
            title: title.to_string(),
            year: Some(2020),
            external_id: Some("ext-1".to_string()),
            monitored: true,
            quality_profile: profile.to_string(),
            root_path: PathBuf::from("/library"),
            status: "wanted".to_string(),
            metadata_json: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn make_node(
        id: &str,
        item_id: &str,
        parent_id: Option<&str>,
        kind: CatalogNodeKind,
        index: Option<i32>,
        title: &str,
    ) -> CatalogNode {
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: item_id.to_string(),
            parent_node_id: parent_id.map(ToOwned::to_owned),
            node_kind: kind,
            index_number: index,
            secondary_index: None,
            title: title.to_string(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn music_flac_accepts_track_or_album_and_rejects_wrong_medium_or_track() {
        let item = make_item(MediaKind::Music, "Pink Floyd", "lossless-flac");
        let album = make_node(
            "album-1",
            "item-1",
            None,
            CatalogNodeKind::Album,
            None,
            "The Dark Side of the Moon",
        );
        let track = make_node(
            "track-4",
            "item-1",
            Some("album-1"),
            CatalogNodeKind::Track,
            Some(4),
            "Time",
        );
        let nodes = vec![album, track];
        let ids = vec!["track-4".to_string()];

        let ok_album = assess(
            &item,
            &nodes,
            &ids,
            "Pink.Floyd.-.The.Dark.Side.of.the.Moon.1973.FLAC-GRP",
        )
        .unwrap();
        assert!(ok_album.format_allowed);
        assert!(ok_album.title_matched);
        assert_eq!(ok_album.format, "flac");

        let ok_track = assess(&item, &nodes, &ids, "Pink.Floyd.-.04.-.Time.FLAC-GRP").unwrap();
        assert!(ok_track.format_allowed);
        assert!(ok_track.title_matched);

        // Wrong format (MP3 under lossless-flac)
        let wrong_fmt = assess(
            &item,
            &nodes,
            &ids,
            "Pink.Floyd.-.The.Dark.Side.of.the.Moon.MP3.320-GRP",
        )
        .unwrap();
        assert!(!wrong_fmt.format_allowed);
        assert!(wrong_fmt.title_matched);

        // Ambiguous format (FLAC + MP3)
        let ambig = assess(
            &item,
            &nodes,
            &ids,
            "Pink.Floyd.-.The.Dark.Side.of.the.Moon.FLAC.MP3-GRP",
        )
        .unwrap();
        assert!(!ambig.format_allowed);

        // TV token must not be approved
        let tv_tok = assess(
            &item,
            &nodes,
            &ids,
            "Pink.Floyd.-.The.Dark.Side.of.the.Moon.S01E01.FLAC-GRP",
        )
        .unwrap();
        assert!(!tv_tok.format_allowed);

        // Wrong track position
        let wrong_pos = assess(&item, &nodes, &ids, "Pink.Floyd.-.05.-.Time.FLAC-GRP").unwrap();
        assert!(!wrong_pos.title_matched);

        // Date in track release must not be mistaken for a wrong track number
        let date_track = assess(
            &item,
            &nodes,
            &ids,
            "Pink.Floyd.-.2023-05-12.-.Time.FLAC-GRP",
        )
        .unwrap();
        assert!(date_track.title_matched);

        // Wrong album/track title
        let wrong_title =
            assess(&item, &nodes, &ids, "Pink.Floyd.-.The.Wall.1979.FLAC-GRP").unwrap();
        assert!(!wrong_title.title_matched);
    }

    #[test]
    fn book_audiobook_and_illustrated_formats_and_conflicts() {
        // Book -> EPUB only
        let book = make_item(MediaKind::Book, "The Way of Kings", "ebook-epub");
        let book_ed = make_node(
            "ed-1",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            None,
            "Standard",
        );
        let ok_book = assess(
            &book,
            std::slice::from_ref(&book_ed),
            &["ed-1".to_string()],
            "Brandon.Sanderson.-.The.Way.of.Kings.EPUB-GRP",
        )
        .unwrap();
        assert!(ok_book.format_allowed);
        assert!(ok_book.title_matched);

        let bad_book_fmt = assess(
            &book,
            &[book_ed],
            &["ed-1".to_string()],
            "Brandon.Sanderson.-.The.Way.of.Kings.PDF-GRP",
        )
        .unwrap();
        assert!(!bad_book_fmt.format_allowed);

        // Audiobook -> M4B/MP3 with narration & edition conflict
        let mut ab = make_item(MediaKind::Audiobook, "Dune", "audiobook-m4b");
        ab.metadata_json = json!({ "language": "English" });
        let mut ab_ed = make_node(
            "ab-1",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            None,
            "Unabridged",
        );
        ab_ed.domain_meta = json!({ "abridged": false, "narrator": "Scott Brick" });
        let ok_ab = assess(
            &ab,
            &[ab_ed.clone()],
            &["ab-1".to_string()],
            "Dune.Unabridged.Narrated.by.Scott.Brick.M4B",
        )
        .unwrap();
        assert!(ok_ab.format_allowed);
        assert!(ok_ab.title_matched);
        assert_eq!(ok_ab.language, Some(Language::English));

        let abridged_conflict = assess(
            &ab,
            &[ab_ed.clone()],
            &["ab-1".to_string()],
            "Dune.Abridged.M4B",
        )
        .unwrap();
        assert!(!abridged_conflict.title_matched);

        // Missing edition or narrator evidence, or contradicting narrator, must reject
        let missing_ab_ed =
            assess(&ab, &[ab_ed.clone()], &["ab-1".to_string()], "Dune.M4B").unwrap();
        assert!(!missing_ab_ed.title_matched);

        let missing_narrator = assess(
            &ab,
            &[ab_ed.clone()],
            &["ab-1".to_string()],
            "Dune.Unabridged.M4B",
        )
        .unwrap();
        assert!(!missing_narrator.title_matched);

        let wrong_narrator = assess(
            &ab,
            &[ab_ed.clone()],
            &["ab-1".to_string()],
            "Dune.Unabridged.Narrated.by.George.Guidall.M4B",
        )
        .unwrap();
        assert!(!wrong_narrator.title_matched);

        // Book with specific edition requires matching edition evidence
        let deluxe_ed = make_node(
            "ed-deluxe",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            None,
            "Deluxe Edition",
        );
        let missing_book_ed = assess(
            &book,
            std::slice::from_ref(&deluxe_ed),
            &["ed-deluxe".to_string()],
            "Brandon.Sanderson.-.The.Way.of.Kings.EPUB-GRP",
        )
        .unwrap();
        assert!(!missing_book_ed.title_matched);

        let ok_book_ed = assess(
            &book,
            &[deluxe_ed],
            &["ed-deluxe".to_string()],
            "Brandon.Sanderson.-.The.Way.of.Kings.Deluxe.Edition.EPUB-GRP",
        )
        .unwrap();
        assert!(ok_book_ed.title_matched);

        let lang_conflict = assess(
            &ab,
            &[ab_ed.clone()],
            &["ab-1".to_string()],
            "Dune.FRENCH.M4B",
        )
        .unwrap();
        assert!(!lang_conflict.title_matched);

        let wrong_ab_fmt =
            assess(&ab, &[ab_ed], &["ab-1".to_string()], "Dune.Unabridged.MP3").unwrap();
        assert!(!wrong_ab_fmt.format_allowed);

        // Comic / Manga -> CBZ and exact issue/chapter
        let comic = make_item(MediaKind::Comic, "Saga", "comics-cbz");
        let issue_1 = make_node(
            "iss-1",
            "item-1",
            None,
            CatalogNodeKind::Issue,
            Some(1),
            "Issue 1",
        );
        let ok_comic = assess(
            &comic,
            std::slice::from_ref(&issue_1),
            &["iss-1".to_string()],
            "Saga.001.2012.Digital.CBZ-EMPIRE",
        )
        .unwrap();
        assert!(ok_comic.format_allowed);
        assert!(ok_comic.title_matched);

        let wrong_issue = assess(
            &comic,
            &[issue_1],
            &["iss-1".to_string()],
            "Saga.002.2012.Digital.CBZ-EMPIRE",
        )
        .unwrap();
        assert!(!wrong_issue.title_matched);

        // Token boundary: "Her" must not match "Hero"
        let her = make_item(MediaKind::Book, "Her", "ebook-epub");
        let her_ed = make_node(
            "ed-h",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            None,
            "Her",
        );
        let no_substr = assess(&her, &[her_ed], &["ed-h".to_string()], "Hero.2020.EPUB").unwrap();
        assert!(!no_substr.title_matched);
    }

    #[test]
    fn target_revision_is_stable_across_timestamps_and_tracks_identity_changes() {
        let mut item = make_item(MediaKind::Music, "Pink Floyd", "lossless-flac");
        let parent = make_node(
            "album-1",
            "item-1",
            None,
            CatalogNodeKind::Album,
            None,
            "The Dark Side of the Moon",
        );
        let mut track = make_node(
            "track-4",
            "item-1",
            Some("album-1"),
            CatalogNodeKind::Track,
            Some(4),
            "Time",
        );
        let unrelated = make_node(
            "track-5",
            "item-1",
            Some("album-1"),
            CatalogNodeKind::Track,
            Some(5),
            "The Great Gig in the Sky",
        );
        let ids = vec!["track-4".to_string()];
        let base = assess(
            &item,
            &[parent.clone(), track.clone()],
            &ids,
            "Pink.Floyd.-.Time.FLAC",
        )
        .unwrap();
        assert_eq!(base.target_revision.len(), 64);

        // Changing timestamps, status, root_path, cutoff_met, or unrelated nodes must NOT change revision
        item.updated_at = Utc::now() + chrono::Duration::days(5);
        item.status = "available".to_string();
        item.root_path = PathBuf::from("/other/path");
        track.updated_at = Utc::now() + chrono::Duration::days(5);
        track.status = NodeStatus::Available;
        track.cutoff_met = true;
        let unchanged = assess(
            &item,
            &[parent.clone(), track.clone(), unrelated],
            &ids,
            "Pink.Floyd.-.Time.FLAC",
        )
        .unwrap();
        assert_eq!(base.target_revision, unchanged.target_revision);

        // Changing parent title MUST change revision
        let mut parent_changed = parent.clone();
        parent_changed.title = "Animals".to_string();
        let diff_parent = assess(
            &item,
            &[parent_changed, track.clone()],
            &ids,
            "Pink.Floyd.-.Time.FLAC",
        )
        .unwrap();
        assert_ne!(base.target_revision, diff_parent.target_revision);

        // Changing node domain_meta MUST change revision
        let mut track_meta = track.clone();
        track_meta.domain_meta = json!({ "edition": "2011 Remaster" });
        let diff_meta =
            assess(&item, &[parent, track_meta], &ids, "Pink.Floyd.-.Time.FLAC").unwrap();
        assert_ne!(base.target_revision, diff_meta.target_revision);
    }

    #[test]
    fn rejects_invalid_coverage_ownership_and_unmonitored_targets() {
        let item = make_item(MediaKind::Book, "Dune", "ebook-epub");
        let ed = make_node(
            "ed-1",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            None,
            "Dune",
        );

        // Empty coverage rejected
        assert!(assess(&item, std::slice::from_ref(&ed), &[], "Dune.EPUB").is_err());
        assert!(assess(
            &item,
            std::slice::from_ref(&ed),
            &["ed-1".to_string(), "ed-2".to_string()],
            "Dune.EPUB"
        )
        .is_err());

        // Wrong owner rejected
        let foreign = make_node(
            "ed-1",
            "other-item",
            None,
            CatalogNodeKind::Edition,
            None,
            "Dune",
        );
        assert!(assess(&item, &[foreign], &["ed-1".to_string()], "Dune.EPUB").is_err());

        // Unmonitored target rejected
        let mut unmon = ed.clone();
        unmon.monitored = false;
        assert!(assess(&item, &[unmon], &["ed-1".to_string()], "Dune.EPUB").is_err());

        // Unmonitored item rejected
        let mut unmon_item = item.clone();
        unmon_item.monitored = false;
        assert!(assess(&unmon_item, &[ed], &["ed-1".to_string()], "Dune.EPUB").is_err());
    }

    #[test]
    fn audiobook_m4b_with_aac_codec_is_accepted_without_broadening_other_formats_or_media() {
        let ab_m4b = make_item(
            MediaKind::Audiobook,
            "Golden Hour Daybreak",
            "audiobook-m4b",
        );
        let ab_default = make_item(MediaKind::Audiobook, "Golden Hour Daybreak", "default");
        let ab_mp3 = make_item(
            MediaKind::Audiobook,
            "Golden Hour Daybreak",
            "audiobook-mp3",
        );
        let ab_ed = make_node(
            "ab-ed-1",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            None,
            "Standard",
        );
        let ids = vec!["ab-ed-1".to_string()];

        let ok_m4b_aac = assess(
            &ab_m4b,
            std::slice::from_ref(&ab_ed),
            &ids,
            "Golden Hour Daybreak AAC M4B",
        )
        .unwrap();
        assert_eq!(ok_m4b_aac.format, "m4b");
        assert!(ok_m4b_aac.format_allowed);
        assert!(ok_m4b_aac.title_matched);

        let ok_default = assess(
            &ab_default,
            std::slice::from_ref(&ab_ed),
            &ids,
            "Golden Hour Daybreak AAC M4B",
        )
        .unwrap();
        assert_eq!(ok_default.format, "m4b");
        assert!(ok_default.format_allowed);
        assert!(ok_default.title_matched);

        // Incompatible MP3-only audiobook profile still rejects M4B+AAC.
        let wrong_prof = assess(
            &ab_mp3,
            std::slice::from_ref(&ab_ed),
            &ids,
            "Golden Hour Daybreak AAC M4B",
        )
        .unwrap();
        assert!(!wrong_prof.format_allowed);

        // AAC alone, M4B+MP3, and M4B+unrelated formats remain rejected.
        for title in [
            "Golden Hour Daybreak AAC",
            "Golden Hour Daybreak M4B MP3",
            "Golden Hour Daybreak AAC M4B MP3",
            "Golden Hour Daybreak M4B FLAC",
            "Golden Hour Daybreak M4B M4A",
            "Golden Hour Daybreak M4B EPUB",
        ] {
            let rejected = assess(&ab_m4b, std::slice::from_ref(&ab_ed), &ids, title).unwrap();
            assert!(!rejected.format_allowed, "expected rejection for '{title}'");
        }

        // Other media kinds must not accept AAC+M4B.
        for (kind, profile) in [
            (MediaKind::Music, "lossless-flac"),
            (MediaKind::Book, "ebook-epub"),
            (MediaKind::Comic, "comics-cbz"),
        ] {
            let other = make_item(kind, "Golden Hour Daybreak", profile);
            let other_ed = make_node(
                "other-1",
                "item-1",
                None,
                if kind == MediaKind::Comic {
                    CatalogNodeKind::Issue
                } else {
                    CatalogNodeKind::Edition
                },
                None,
                "Standard",
            );
            let rejected = assess(
                &other,
                &[other_ed],
                &["other-1".to_string()],
                "Golden Hour Daybreak AAC M4B",
            )
            .unwrap();
            assert!(!rejected.format_allowed);
        }
    }

    #[test]
    fn music_two_disc_album_pack_accepts_flac_and_rejects_title_edition_disc_and_cross_group_errors(
    ) {
        let mut item = make_item(MediaKind::Music, "Pink Floyd", "lossless-flac");
        item.year = Some(1979);

        let album = make_node(
            "album-wall",
            "item-1",
            None,
            CatalogNodeKind::Album,
            None,
            "The Wall",
        );
        let mut tracks = Vec::new();
        for disc in 1..=2 {
            for trk in 1..=3 {
                let mut node = make_node(
                    &format!("trk-{disc}-{trk}"),
                    "item-1",
                    Some("album-wall"),
                    CatalogNodeKind::Track,
                    Some(trk),
                    &format!("Track {disc}-{trk}"),
                );
                node.secondary_index = Some(disc);
                tracks.push(node);
            }
        }
        let ids: Vec<String> = tracks.iter().map(|t| t.id.clone()).collect();
        let mut nodes = vec![album.clone()];
        nodes.extend(tracks.clone());

        let ok_2cd = assess(
            &item,
            &nodes,
            &ids,
            "Pink.Floyd.-.The.Wall.1979.2CD.FLAC-GRP",
        )
        .unwrap();
        assert_eq!(ok_2cd.format, "flac");
        assert!(ok_2cd.format_allowed);
        assert!(ok_2cd.title_matched);

        let ok_plain = assess(&item, &nodes, &ids, "Pink.Floyd.-.The.Wall.1979.FLAC-GRP").unwrap();
        assert!(ok_plain.format_allowed);
        assert!(ok_plain.title_matched);

        // Rejected: missing album, wrong album, wrong artist, wrong year, single-disc subset,
        // wrong disc count, unexpected edition, single-track masquerade, TV/video.
        for bad_title in [
            "Pink.Floyd.1979.2CD.FLAC-GRP",
            "Pink.Floyd.-.Animals.1979.2CD.FLAC-GRP",
            "Led.Zeppelin.-.The.Wall.1979.2CD.FLAC-GRP",
            "Pink.Floyd.-.The.Wall.1982.2CD.FLAC-GRP",
            "Pink.Floyd.-.The.Wall.1979.CD1.FLAC-GRP",
            "Pink.Floyd.-.The.Wall.1979.3CD.FLAC-GRP",
            "Pink.Floyd.-.The.Wall.1979.Deluxe.Edition.2CD.FLAC-GRP",
            "Pink.Floyd.-.The.Wall.1979.D1T02.FLAC-GRP",
            "Pink.Floyd.-.The.Wall.1979.S01E01.FLAC-GRP",
        ] {
            let res = assess(&item, &nodes, &ids, bad_title).unwrap();
            assert!(
                !(res.format_allowed && res.title_matched),
                "expected rejection for '{bad_title}'"
            );
        }

        // Rejected: MP3 format on album pack even if profile were lossy
        let mp3_res = assess(
            &item,
            &nodes,
            &ids,
            "Pink.Floyd.-.The.Wall.1979.2CD.MP3.320-GRP",
        )
        .unwrap();
        assert!(!mp3_res.format_allowed);

        // Rejected: cross-album / partial subset
        let other_album = make_node(
            "album-other",
            "item-1",
            None,
            CatalogNodeKind::Album,
            None,
            "Animals",
        );
        let mut cross_track = make_node(
            "trk-other-1",
            "item-1",
            Some("album-other"),
            CatalogNodeKind::Track,
            Some(1),
            "Dogs",
        );
        cross_track.secondary_index = Some(1);
        let mut cross_nodes = nodes.clone();
        cross_nodes.push(other_album);
        cross_nodes.push(cross_track);
        let mut cross_ids = ids[..5].to_vec();
        cross_ids.push("trk-other-1".to_string());
        assert!(assess(
            &item,
            &cross_nodes,
            &cross_ids,
            "Pink.Floyd.-.The.Wall.1979.2CD.FLAC-GRP"
        )
        .is_err());

        // Partial subset rejected
        assert!(assess(
            &item,
            &nodes,
            &ids[..5],
            "Pink.Floyd.-.The.Wall.1979.2CD.FLAC-GRP"
        )
        .is_err());

        // Explicit Edition node under Album requires matching edition
        let mut dsotm_item = make_item(MediaKind::Music, "Pink Floyd", "lossless-flac");
        dsotm_item.year = Some(1973);
        let dsotm_album = make_node(
            "album-dsotm",
            "item-1",
            None,
            CatalogNodeKind::Album,
            None,
            "The Dark Side of the Moon",
        );
        let dsotm_ed = make_node(
            "ed-deluxe",
            "item-1",
            Some("album-dsotm"),
            CatalogNodeKind::Edition,
            None,
            "Deluxe Edition",
        );
        let t1 = make_node(
            "dt-1",
            "item-1",
            Some("ed-deluxe"),
            CatalogNodeKind::Track,
            Some(1),
            "Speak to Me",
        );
        let t2 = make_node(
            "dt-2",
            "item-1",
            Some("ed-deluxe"),
            CatalogNodeKind::Track,
            Some(2),
            "Breathe",
        );
        let ed_nodes = vec![dsotm_album, dsotm_ed, t1, t2];
        let ed_ids = vec!["dt-1".to_string(), "dt-2".to_string()];

        let ok_ed = assess(
            &dsotm_item,
            &ed_nodes,
            &ed_ids,
            "Pink.Floyd.-.The.Dark.Side.of.the.Moon.Deluxe.Edition.1973.FLAC-GRP",
        )
        .unwrap();
        assert!(ok_ed.format_allowed && ok_ed.title_matched);

        let missing_ed = assess(
            &dsotm_item,
            &ed_nodes,
            &ed_ids,
            "Pink.Floyd.-.The.Dark.Side.of.the.Moon.1973.FLAC-GRP",
        )
        .unwrap();
        assert!(!missing_ed.title_matched);
    }

    #[test]
    fn comic_six_issue_collection_pack_accepts_span_or_trade_and_rejects_masquerades_and_cross_groups(
    ) {
        let mut item = make_item(MediaKind::Comic, "Saga", "comics-cbz");
        item.year = Some(2012);
        item.metadata_json = json!({ "language": "English" });

        let col = make_node(
            "col-1",
            "item-1",
            None,
            CatalogNodeKind::Collection,
            Some(1),
            "Vol. 1",
        );
        let issues: Vec<CatalogNode> = (1..=6)
            .map(|n| {
                make_node(
                    &format!("iss-{n}"),
                    "item-1",
                    Some("col-1"),
                    CatalogNodeKind::Issue,
                    Some(n),
                    &format!("Issue {n}"),
                )
            })
            .collect();
        let ids: Vec<String> = issues.iter().map(|i| i.id.clone()).collect();
        let mut nodes = vec![col.clone()];
        nodes.extend(issues);

        for good_title in [
            "Saga.001-006.2012.Digital.CBZ-EMPIRE",
            "Saga.#001-006.(2012).CBZ-EMPIRE",
            "Saga.Vol.1.TPB.2012.CBZ-EMPIRE",
        ] {
            let res = assess(&item, &nodes, &ids, good_title).unwrap();
            assert_eq!(res.format, "cbz");
            assert!(
                res.format_allowed,
                "expected format_allowed for '{good_title}'"
            );
            assert!(
                res.title_matched,
                "expected title_matched for '{good_title}'"
            );
        }

        for bad_title in [
            "Saga.001.2012.Digital.CBZ-EMPIRE",
            "Saga.001.(of.006).2012.CBZ-EMPIRE",
            "Saga.Vol.1.#001.2012.CBZ-EMPIRE",
            "Saga.001-005.2012.Digital.CBZ-EMPIRE",
            "Saga.001-008.2012.Digital.CBZ-EMPIRE",
            "Saga.2012.Digital.CBZ-EMPIRE",
            "Saga.001-006.Variant.Cover.B.2012.CBZ-EMPIRE",
            "Saga.001-006.2019.Digital.CBZ-EMPIRE",
            "Saga.001-006.FRENCH.2012.CBZ-EMPIRE",
            "Saga.001-006.Deluxe.Edition.2012.CBZ-EMPIRE",
            "Saga.001-006.2012.CBR-EMPIRE",
            "Saga.001-006.2012.1080p.WEB-DL.x264",
            "Saga.001-006.2012.EPUB",
        ] {
            let res = assess(&item, &nodes, &ids, bad_title).unwrap();
            assert!(
                !(res.format_allowed && res.title_matched),
                "expected rejection for '{bad_title}'"
            );
        }

        // Cross-collection rejected
        let col2 = make_node(
            "col-2",
            "item-1",
            None,
            CatalogNodeKind::Collection,
            Some(2),
            "Vol. 2",
        );
        let cross_iss = make_node(
            "iss-7",
            "item-1",
            Some("col-2"),
            CatalogNodeKind::Issue,
            Some(7),
            "Issue 7",
        );
        let mut cross_nodes = nodes.clone();
        cross_nodes.push(col2);
        cross_nodes.push(cross_iss);
        let mut cross_ids = ids[..5].to_vec();
        cross_ids.push("iss-7".to_string());
        assert!(assess(&item, &cross_nodes, &cross_ids, "Saga.001-006.2012.CBZ").is_err());

        // Pack target_revision is stable across timestamps/status and changes on identity edits
        let base = assess(&item, &nodes, &ids, "Saga.001-006.2012.CBZ").unwrap();
        let mut item_ts = item.clone();
        item_ts.updated_at = Utc::now() + chrono::Duration::days(3);
        item_ts.status = "available".to_string();
        let mut nodes_ts = nodes.clone();
        nodes_ts[1].updated_at = Utc::now() + chrono::Duration::days(3);
        nodes_ts[1].cutoff_met = true;
        let same = assess(&item_ts, &nodes_ts, &ids, "Saga.001-006.2012.CBZ").unwrap();
        assert_eq!(base.target_revision, same.target_revision);

        let mut nodes_renamed = nodes.clone();
        nodes_renamed[0].title = "Vol. 1 Revised".to_string();
        let diff = assess(&item, &nodes_renamed, &ids, "Saga.001-006.2012.CBZ").unwrap();
        assert_ne!(base.target_revision, diff.target_revision);
    }

    #[test]
    fn music_automated_single_track_requires_unambiguous_track_evidence_and_preserves_manual_and_pack(
    ) {
        // 1. Positive two tracks: scheduled search rejects wrong track / album-only, accepts exact track;
        //    manual review (user_invoked_search=true) and explicit album pack still accept album release.
        let gh_item = make_item(MediaKind::Music, "Golden Hour", "lossless-flac");
        let gh_album = make_node(
            "album-1",
            "item-1",
            None,
            CatalogNodeKind::Album,
            None,
            "Golden Hour",
        );
        let gh_t1 = make_node(
            "track-1",
            "item-1",
            Some("album-1"),
            CatalogNodeKind::Track,
            Some(1),
            "Daybreak",
        );
        let gh_t2 = make_node(
            "track-2",
            "item-1",
            Some("album-1"),
            CatalogNodeKind::Track,
            Some(2),
            "Starlight",
        );
        let gh_nodes = vec![gh_album, gh_t1, gh_t2];

        let t1_wrong = assess_with_invocation(
            &gh_item,
            &gh_nodes,
            &["track-1".to_string()],
            "Golden Hour Starlight FLAC-GOOD",
            false,
        )
        .unwrap();
        assert!(!t1_wrong.title_matched);

        let t2_ok = assess_with_invocation(
            &gh_item,
            &gh_nodes,
            &["track-2".to_string()],
            "Golden Hour Starlight FLAC-GOOD",
            false,
        )
        .unwrap();
        assert!(t2_ok.format_allowed && t2_ok.title_matched);

        let t1_album_auto = assess_with_invocation(
            &gh_item,
            &gh_nodes,
            &["track-1".to_string()],
            "Golden Hour FLAC-GOOD",
            false,
        )
        .unwrap();
        assert!(!t1_album_auto.title_matched);

        let t1_album_manual = assess_with_invocation(
            &gh_item,
            &gh_nodes,
            &["track-1".to_string()],
            "Golden Hour FLAC-GOOD",
            true,
        )
        .unwrap();
        assert!(t1_album_manual.title_matched);

        let mut pack_item = make_item(MediaKind::Music, "Kacey Musgraves", "lossless-flac");
        pack_item.year = Some(2018);
        let pack_album = make_node(
            "pack-album-1",
            "item-1",
            None,
            CatalogNodeKind::Album,
            None,
            "Golden Hour",
        );
        let pack_ed = make_node(
            "pack-ed-1",
            "item-1",
            Some("pack-album-1"),
            CatalogNodeKind::Edition,
            None,
            "Deluxe Edition",
        );
        let pack_t1 = make_node(
            "pack-track-1",
            "item-1",
            Some("pack-ed-1"),
            CatalogNodeKind::Track,
            Some(1),
            "Slow Burn",
        );
        let pack_t2 = make_node(
            "pack-track-2",
            "item-1",
            Some("pack-ed-1"),
            CatalogNodeKind::Track,
            Some(2),
            "Space Cowboy",
        );
        let pack_nodes = vec![pack_album, pack_ed, pack_t1, pack_t2];
        let pack_auto = assess_with_invocation(
            &pack_item,
            &pack_nodes,
            &["pack-track-1".to_string(), "pack-track-2".to_string()],
            "Kacey.Musgraves.-.Golden.Hour.Deluxe.Edition.2018.FLAC-GOOD",
            false,
        )
        .unwrap();
        assert!(pack_auto.format_allowed && pack_auto.title_matched);

        // 2. Ambiguous edition / namesake siblings: reject without distinguishing evidence, accept with it.
        let pf_item = make_item(MediaKind::Music, "Pink Floyd", "lossless-flac");
        let dsotm = make_node(
            "album-dsotm",
            "item-1",
            None,
            CatalogNodeKind::Album,
            None,
            "The Dark Side of the Moon",
        );
        let ed_std = make_node(
            "ed-std",
            "item-1",
            Some("album-dsotm"),
            CatalogNodeKind::Edition,
            None,
            "Standard",
        );
        let ed_dlx = make_node(
            "ed-dlx",
            "item-1",
            Some("album-dsotm"),
            CatalogNodeKind::Edition,
            None,
            "Deluxe Edition",
        );
        let time_std = make_node(
            "trk-time-std",
            "item-1",
            Some("ed-std"),
            CatalogNodeKind::Track,
            Some(4),
            "Time",
        );
        let time_dlx = make_node(
            "trk-time-dlx",
            "item-1",
            Some("ed-dlx"),
            CatalogNodeKind::Track,
            Some(4),
            "Time",
        );
        let ed_nodes = vec![dsotm, ed_std, ed_dlx, time_std, time_dlx];

        let ambig_std = assess_with_invocation(
            &pf_item,
            &ed_nodes,
            &["trk-time-std".to_string()],
            "Pink.Floyd.-.Time.FLAC-GRP",
            false,
        )
        .unwrap();
        assert!(!ambig_std.title_matched);

        let ambig_dlx = assess_with_invocation(
            &pf_item,
            &ed_nodes,
            &["trk-time-dlx".to_string()],
            "Pink.Floyd.-.Time.FLAC-GRP",
            false,
        )
        .unwrap();
        assert!(!ambig_dlx.title_matched);

        let ok_dlx = assess_with_invocation(
            &pf_item,
            &ed_nodes,
            &["trk-time-dlx".to_string()],
            "Pink.Floyd.-.Time.Deluxe.Edition.FLAC-GRP",
            false,
        )
        .unwrap();
        assert!(ok_dlx.format_allowed && ok_dlx.title_matched);

        // Cross-album namesake & disc/track namesake
        let alb_a = make_node(
            "alb-a",
            "item-1",
            None,
            CatalogNodeKind::Album,
            None,
            "Animals",
        );
        let alb_b = make_node(
            "alb-b",
            "item-1",
            None,
            CatalogNodeKind::Album,
            None,
            "Meddle",
        );
        let pigs_a = make_node(
            "pigs-a",
            "item-1",
            Some("alb-a"),
            CatalogNodeKind::Track,
            Some(1),
            "Pigs",
        );
        let pigs_b = make_node(
            "pigs-b",
            "item-1",
            Some("alb-b"),
            CatalogNodeKind::Track,
            Some(1),
            "Pigs",
        );
        let mut f1 = make_node(
            "flesh-1",
            "item-1",
            Some("alb-a"),
            CatalogNodeKind::Track,
            Some(1),
            "In the Flesh",
        );
        f1.secondary_index = Some(1);
        let mut f2 = make_node(
            "flesh-2",
            "item-1",
            Some("alb-a"),
            CatalogNodeKind::Track,
            Some(1),
            "In the Flesh",
        );
        f2.secondary_index = Some(2);
        let sib_nodes = vec![alb_a, alb_b, pigs_a, pigs_b, f1, f2];

        assert!(
            !assess_with_invocation(
                &pf_item,
                &sib_nodes,
                &["pigs-a".to_string()],
                "Pink.Floyd.-.Pigs.FLAC-GRP",
                false,
            )
            .unwrap()
            .title_matched
        );
        assert!(
            assess_with_invocation(
                &pf_item,
                &sib_nodes,
                &["pigs-a".to_string()],
                "Pink.Floyd.-.Animals.-.Pigs.FLAC-GRP",
                false,
            )
            .unwrap()
            .title_matched
        );
        assert!(
            !assess_with_invocation(
                &pf_item,
                &sib_nodes,
                &["flesh-1".to_string()],
                "Pink.Floyd.-.Animals.-.In.the.Flesh.FLAC-GRP",
                false,
            )
            .unwrap()
            .title_matched
        );
        assert!(
            assess_with_invocation(
                &pf_item,
                &sib_nodes,
                &["flesh-1".to_string()],
                "Pink.Floyd.-.Animals.-.D1T01.-.In.the.Flesh.FLAC-GRP",
                false,
            )
            .unwrap()
            .title_matched
        );

        // 3. Track named after artist/album requires repeated track tokens or explicit track index evidence.
        let self_titled_track = make_node(
            "track-self",
            "item-1",
            Some("album-1"),
            CatalogNodeKind::Track,
            Some(1),
            "Golden Hour",
        );
        let self_nodes = vec![
            make_node(
                "album-1",
                "item-1",
                None,
                CatalogNodeKind::Album,
                None,
                "Golden Hour",
            ),
            self_titled_track,
            make_node(
                "track-2",
                "item-1",
                Some("album-1"),
                CatalogNodeKind::Track,
                Some(2),
                "Starlight",
            ),
        ];
        assert!(
            !assess_with_invocation(
                &gh_item,
                &self_nodes,
                &["track-self".to_string()],
                "Golden Hour Starlight FLAC-GOOD",
                false,
            )
            .unwrap()
            .title_matched
        );
        assert!(
            !assess_with_invocation(
                &gh_item,
                &self_nodes,
                &["track-self".to_string()],
                "Golden Hour FLAC-GOOD",
                false,
            )
            .unwrap()
            .title_matched
        );
        assert!(
            assess_with_invocation(
                &gh_item,
                &self_nodes,
                &["track-self".to_string()],
                "Golden Hour - Golden Hour FLAC-GOOD",
                false,
            )
            .unwrap()
            .title_matched
        );
        assert!(
            assess_with_invocation(
                &gh_item,
                &self_nodes,
                &["track-self".to_string()],
                "Golden Hour - 01 - Golden Hour FLAC-GOOD",
                false,
            )
            .unwrap()
            .title_matched
        );

        let wywh_album = make_node(
            "album-wywh",
            "item-1",
            None,
            CatalogNodeKind::Album,
            None,
            "Wish You Were Here",
        );
        let wywh_track = make_node(
            "track-wywh",
            "item-1",
            Some("album-wywh"),
            CatalogNodeKind::Track,
            Some(4),
            "Wish You Were Here",
        );
        let wywh_nodes = vec![wywh_album, wywh_track];
        assert!(
            !assess_with_invocation(
                &pf_item,
                &wywh_nodes,
                &["track-wywh".to_string()],
                "Pink.Floyd.-.Wish.You.Were.Here.FLAC-GRP",
                false,
            )
            .unwrap()
            .title_matched
        );
        assert!(
            assess_with_invocation(
                &pf_item,
                &wywh_nodes,
                &["track-wywh".to_string()],
                "Pink.Floyd.-.04.-.Wish.You.Were.Here.FLAC-GRP",
                false,
            )
            .unwrap()
            .title_matched
        );
        assert!(
            assess_with_invocation(
                &pf_item,
                &wywh_nodes,
                &["track-wywh".to_string()],
                "Pink.Floyd.-.Wish.You.Were.Here.-.Wish.You.Were.Here.FLAC-GRP",
                false,
            )
            .unwrap()
            .title_matched
        );
    }

    #[test]
    fn automated_single_book_audiobook_comic_manga_strict_matching_preserves_manual_and_pack() {
        // 1. Book: sibling editions require target-specific edition text after item title;
        //    conflicting or indistinguishable editions are rejected under !user_invoked_search.
        let book = make_item(MediaKind::Book, "Reader Acq Book", "ebook-epub");
        let book_first = make_node(
            "book-ed-1",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            None,
            "First Edition",
        );
        let book_deluxe = make_node(
            "book-ed-2",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            None,
            "Deluxe Edition",
        );
        let book_nodes = vec![book_first, book_deluxe];

        let ok_book = assess_with_invocation(
            &book,
            &book_nodes,
            &["book-ed-1".to_string()],
            "Reader Acq Book - First Edition [EPUB]",
            false,
        )
        .unwrap();
        assert!(ok_book.format_allowed && ok_book.title_matched);

        for bad_book in [
            "Reader Acq Book [EPUB]",
            "Reader Acq Book - Deluxe Edition [EPUB]",
            "Reader Acq Book - First Edition - Deluxe Edition [EPUB]",
        ] {
            let res = assess_with_invocation(
                &book,
                &book_nodes,
                &["book-ed-1".to_string()],
                bad_book,
                false,
            )
            .unwrap();
            assert!(
                !res.title_matched,
                "expected book rejection for '{bad_book}'"
            );
        }

        // Manual search preserves permissive path
        assert!(
            assess_with_invocation(
                &book,
                &book_nodes,
                &["book-ed-1".to_string()],
                "Reader Acq Book - First Edition [EPUB]",
                true,
            )
            .unwrap()
            .title_matched
        );

        // 2. Audiobook chapter: unambiguous episode title/index, edition & positive language;
        //    reject unmarked when multiple languages, Multi/foreign, and indistinguishable namesakes.
        let ab = make_item(MediaKind::Audiobook, "Dune", "audiobook-m4b");
        let mut ab_en_ed = make_node(
            "ab-en",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            None,
            "Unabridged",
        );
        ab_en_ed.domain_meta = json!({ "language": "English" });
        let mut ab_fr_ed = make_node(
            "ab-fr",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            None,
            "Unabridged",
        );
        ab_fr_ed.domain_meta = json!({ "language": "French" });
        let ab_en_ch = make_node(
            "ab-en-ch",
            "item-1",
            Some("ab-en"),
            CatalogNodeKind::Chapter,
            Some(1),
            "Full Book",
        );
        let ab_fr_ch = make_node(
            "ab-fr-ch",
            "item-1",
            Some("ab-fr"),
            CatalogNodeKind::Chapter,
            Some(1),
            "Full Book",
        );
        let ab_nodes = vec![
            ab_en_ed.clone(),
            ab_fr_ed.clone(),
            ab_en_ch.clone(),
            ab_fr_ch.clone(),
        ];

        let ok_ab = assess_with_invocation(
            &ab,
            &ab_nodes,
            &["ab-en-ch".to_string()],
            "Dune - Unabridged - Full Book English [AAC M4B]",
            false,
        )
        .unwrap();
        assert!(ok_ab.format_allowed && ok_ab.title_matched);

        for bad_ab in [
            "Dune - Unabridged - Full Book [AAC M4B]",
            "Dune - Unabridged - Full Book Multi [AAC M4B]",
            "Dune - Unabridged - Full Book French [AAC M4B]",
            "Dune - Unabridged - Full Book English French [AAC M4B]",
            "Dune - Full Book English [AAC M4B]",
        ] {
            let res =
                assess_with_invocation(&ab, &ab_nodes, &["ab-en-ch".to_string()], bad_ab, false)
                    .unwrap();
            assert!(
                !res.title_matched,
                "expected audiobook rejection for '{bad_ab}'"
            );
        }

        // Namesake chapter in same language/edition without distinguishing metadata is rejected
        let ab_dup_ch = make_node(
            "ab-en-ch-dup",
            "item-1",
            Some("ab-en"),
            CatalogNodeKind::Chapter,
            Some(1),
            "Full Book",
        );
        let dup_nodes = vec![ab_en_ed, ab_en_ch, ab_dup_ch];
        assert!(
            !assess_with_invocation(
                &ab,
                &dup_nodes,
                &["ab-en-ch".to_string()],
                "Dune - Unabridged - Full Book English [AAC M4B]",
                false,
            )
            .unwrap()
            .title_matched
        );

        // 3. Comic & Manga: exact issue/chapter index independent of work title digits/volume/year;
        //    reject packs, ratios, competing volumes, conflicting titles, and Vol.2 as Issue 2.
        let comic = make_item(MediaKind::Comic, "Reader Acq Comic", "comics-cbz");
        let comic_iss_1 = make_node(
            "iss-1",
            "item-1",
            None,
            CatalogNodeKind::Issue,
            Some(1),
            "Issue 1",
        );
        let comic_iss_2 = make_node(
            "iss-2",
            "item-1",
            None,
            CatalogNodeKind::Issue,
            Some(2),
            "Issue 2",
        );
        let comic_nodes = vec![comic_iss_1, comic_iss_2];

        let ok_comic = assess_with_invocation(
            &comic,
            &comic_nodes,
            &["iss-1".to_string()],
            "Reader Acq Comic Issue 1 [CBZ]",
            false,
        )
        .unwrap();
        assert!(ok_comic.format_allowed && ok_comic.title_matched);

        for bad_comic in [
            "Reader Acq Comic 001-006 [CBZ]",
            "Reader Acq Comic 001 of 006 [CBZ]",
            "Reader Acq Comic Issue 1 1:25 Variant [CBZ]",
            "Reader Acq Comic Vol.2 [CBZ]",
        ] {
            let target_id = if bad_comic.contains("Vol.2") {
                "iss-2"
            } else {
                "iss-1"
            };
            let res = assess_with_invocation(
                &comic,
                &comic_nodes,
                &[target_id.to_string()],
                bad_comic,
                false,
            )
            .unwrap();
            assert!(
                !res.title_matched,
                "expected comic rejection for '{bad_comic}'"
            );
        }

        let manga = make_item(MediaKind::Manga, "Reader Acq Manga", "comics-cbz");
        let manga_ch_1 = make_node(
            "ch-1",
            "item-1",
            None,
            CatalogNodeKind::Chapter,
            Some(1),
            "Chapter 1",
        );
        let manga_ch_2 = make_node(
            "ch-2",
            "item-1",
            None,
            CatalogNodeKind::Chapter,
            Some(2),
            "Chapter 2",
        );
        let manga_nodes = vec![manga_ch_1, manga_ch_2];

        let ok_manga = assess_with_invocation(
            &manga,
            &manga_nodes,
            &["ch-1".to_string()],
            "Reader Acq Manga Chapter 1 [CBZ]",
            false,
        )
        .unwrap();
        assert!(ok_manga.format_allowed && ok_manga.title_matched);

        assert!(
            !assess_with_invocation(
                &manga,
                &manga_nodes,
                &["ch-1".to_string()],
                "Reader Acq Manga Ch.001.Ch.002 [CBZ]",
                false,
            )
            .unwrap()
            .title_matched
        );

        // Work title digits must not masquerade as chapter index
        let mob = make_item(MediaKind::Manga, "Mob Psycho 100", "comics-cbz");
        let mob_ch_1 = make_node(
            "mob-ch-1",
            "item-1",
            None,
            CatalogNodeKind::Chapter,
            Some(1),
            "Chapter 1",
        );
        let mob_ch_100 = make_node(
            "mob-ch-100",
            "item-1",
            None,
            CatalogNodeKind::Chapter,
            Some(100),
            "Chapter 100",
        );
        let mob_nodes = vec![mob_ch_1, mob_ch_100];
        assert!(
            assess_with_invocation(
                &mob,
                &mob_nodes,
                &["mob-ch-1".to_string()],
                "Mob Psycho 100 Ch.001 (2019) [CBZ]",
                false,
            )
            .unwrap()
            .title_matched
        );
        assert!(
            !assess_with_invocation(
                &mob,
                &mob_nodes,
                &["mob-ch-100".to_string()],
                "Mob Psycho 100 (2019) [CBZ]",
                false,
            )
            .unwrap()
            .title_matched
        );

        // Competing volume rejected
        let mut vol_iss_1 = make_node(
            "v1-iss-1",
            "item-1",
            None,
            CatalogNodeKind::Issue,
            Some(1),
            "Issue 1",
        );
        vol_iss_1.secondary_index = Some(1);
        assert!(
            !assess_with_invocation(
                &comic,
                &[vol_iss_1],
                &["v1-iss-1".to_string()],
                "Reader Acq Comic Vol.2 Issue 1 [CBZ]",
                false,
            )
            .unwrap()
            .title_matched
        );
    }

    #[test]
    fn audiobook_strict_ignores_implicit_item_title_edition_while_preserving_language_and_ambiguity_guards(
    ) {
        let ab = make_item(MediaKind::Audiobook, "Dune M4B", "audiobook-m4b");
        let mut ed_single = make_node(
            "ed-single",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            Some(1),
            "Dune M4B",
        );
        ed_single.domain_meta = json!({ "language": "en", "edition_id": "ed-single" });
        let mut ch_single = make_node(
            "ab-single-1",
            "item-1",
            Some("ed-single"),
            CatalogNodeKind::Chapter,
            Some(1),
            "Full Book",
        );
        ch_single.domain_meta = json!({ "language": "en", "edition_id": "ed-single" });

        let mut ed_es = make_node(
            "ed-es",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            Some(2),
            "Spanish Translation",
        );
        ed_es.monitored = false;
        ed_es.domain_meta = json!({ "language": "es", "edition_id": "ed-es" });
        let mut ch_es = make_node(
            "ab-es-1",
            "item-1",
            Some("ed-es"),
            CatalogNodeKind::Chapter,
            Some(1),
            "Parte 1",
        );
        ch_es.monitored = false;
        ch_es.domain_meta = json!({ "language": "es", "edition_id": "ed-es" });

        let nodes = vec![
            ed_single.clone(),
            ch_single.clone(),
            ed_es.clone(),
            ch_es.clone(),
        ];

        // Explicit English chapter release accepted under automated strict matching without duplicating item title.
        let ok_auto = assess_with_invocation(
            &ab,
            &nodes,
            &["ab-single-1".to_string()],
            "Dune M4B - Full Book English [AAC M4B]",
            false,
        )
        .unwrap();
        assert_eq!(ok_auto.format, "m4b");
        assert!(ok_auto.format_allowed);
        assert!(ok_auto.title_matched);

        // Targeting the self-titled Edition node directly also does not require item title twice.
        let ok_ed_auto = assess_with_invocation(
            &ab,
            &nodes,
            &["ed-single".to_string()],
            "Dune M4B - English [AAC M4B]",
            false,
        )
        .unwrap();
        assert!(ok_ed_auto.format_allowed && ok_ed_auto.title_matched);

        // Missing language, contradictory language, Multi, and conflicting edition are held under automated search.
        for bad_release in [
            "Dune M4B - Full Book [AAC M4B]",
            "Dune M4B - Full Book Spanish [AAC M4B]",
            "Dune M4B - Full Book English Spanish [AAC M4B]",
            "Dune M4B - Full Book Multi [AAC M4B]",
            "Dune M4B - Deluxe Edition - Full Book English [AAC M4B]",
        ] {
            let res = assess_with_invocation(
                &ab,
                &nodes,
                &["ab-single-1".to_string()],
                bad_release,
                false,
            )
            .unwrap();
            assert!(
                !res.title_matched,
                "expected strict automated rejection for '{bad_release}'"
            );
        }

        // Manual search behavior remains permissive when language is omitted.
        let ok_manual = assess_with_invocation(
            &ab,
            &nodes,
            &["ab-single-1".to_string()],
            "Dune M4B - Full Book [AAC M4B]",
            true,
        )
        .unwrap();
        assert!(ok_manual.format_allowed && ok_manual.title_matched);

        // Identical options (same language and chapter index without distinguishing metadata) are held.
        let mut ed_dup = make_node(
            "ed-en-dup",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            Some(3),
            "Dune M4B",
        );
        ed_dup.domain_meta = json!({ "language": "en" });
        let mut ch_dup = make_node(
            "ab-en-dup-1",
            "item-1",
            Some("ed-en-dup"),
            CatalogNodeKind::Chapter,
            Some(1),
            "Full Book",
        );
        ch_dup.domain_meta = json!({ "language": "en" });
        let dup_nodes = vec![ed_single, ch_single, ed_es, ch_es, ed_dup, ch_dup];
        assert!(
            !assess_with_invocation(
                &ab,
                &dup_nodes,
                &["ab-single-1".to_string()],
                "Dune M4B - Full Book English [AAC M4B]",
                false,
            )
            .unwrap()
            .title_matched
        );

        // Distinct edition titles still require explicit edition proof in the release title.
        let mut ed_distinct = make_node(
            "ed-distinct",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            Some(1),
            "Collector's Edition",
        );
        ed_distinct.domain_meta = json!({ "language": "en" });
        let mut ch_distinct = make_node(
            "ab-distinct-1",
            "item-1",
            Some("ed-distinct"),
            CatalogNodeKind::Chapter,
            Some(1),
            "Full Book",
        );
        ch_distinct.domain_meta = json!({ "language": "en" });
        let distinct_nodes = vec![ed_distinct, ch_distinct];
        assert!(
            !assess_with_invocation(
                &ab,
                &distinct_nodes,
                &["ab-distinct-1".to_string()],
                "Dune M4B - Full Book English [AAC M4B]",
                false,
            )
            .unwrap()
            .title_matched
        );
        assert!(
            assess_with_invocation(
                &ab,
                &distinct_nodes,
                &["ab-distinct-1".to_string()],
                "Dune M4B - Collector's Edition - Full Book English [AAC M4B]",
                false,
            )
            .unwrap()
            .title_matched
        );

        // Explicit edition metadata in domain_meta is preserved even when named after item.title.
        let mut ed_explicit = make_node(
            "ed-explicit",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            Some(1),
            "Dune M4B",
        );
        ed_explicit.domain_meta = json!({ "language": "en", "edition": "Dune M4B" });
        let mut ch_explicit = make_node(
            "ab-explicit-1",
            "item-1",
            Some("ed-explicit"),
            CatalogNodeKind::Chapter,
            Some(1),
            "Full Book",
        );
        ch_explicit.domain_meta = json!({ "language": "en" });
        let explicit_nodes = vec![ed_explicit, ch_explicit];
        assert!(
            !assess_with_invocation(
                &ab,
                &explicit_nodes,
                &["ab-explicit-1".to_string()],
                "Dune M4B - Full Book English [AAC M4B]",
                false,
            )
            .unwrap()
            .title_matched
        );
        assert!(
            assess_with_invocation(
                &ab,
                &explicit_nodes,
                &["ab-explicit-1".to_string()],
                "Dune M4B - Dune M4B - Full Book English [AAC M4B]",
                false,
            )
            .unwrap()
            .title_matched
        );
    }

    #[test]
    fn music_candidate_extra_mbid_veto_and_non_bypass() {
        let item = make_item(MediaKind::Music, "Miles Davis", "lossless-flac");
        let mut ed = make_node(
            "ed-1",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            None,
            "Kind of Blue",
        );
        ed.domain_meta = json!({
            "provider": "musicbrainz",
            "foreign_release_id": "12121212-1212-1212-1212-121212121212",
        });
        let mut track = make_node(
            "track-1",
            "item-1",
            Some("ed-1"),
            CatalogNodeKind::Track,
            Some(1),
            "So What",
        );
        track.domain_meta = json!({
            "provider": "musicbrainz",
            "recording_id": "34343434-3434-3434-3434-343434343434",
            "foreign_track_id": "56565656-5656-5656-5656-565656565656",
        });
        let nodes = vec![ed, track];
        let ids = vec!["track-1".to_string()];
        let good_title = "Miles Davis - Kind of Blue - 01 - So What [FLAC]";

        // Absent extra preserves existing behavior.
        let baseline = assess_with_invocation_and_extra(
            &item,
            &nodes,
            &ids,
            good_title,
            false,
            &BTreeMap::new(),
        )
        .unwrap();
        assert!(baseline.format_allowed && baseline.title_matched);

        // Matching MBIDs via real RSS aliases (case-insensitive) are accepted.
        let matching_extra = BTreeMap::from([
            (
                "musicbrainzrecordingid".to_string(),
                "34343434-3434-3434-3434-343434343434".to_string(),
            ),
            (
                "musicbrainztrackid".to_string(),
                "56565656-5656-5656-5656-565656565656".to_string(),
            ),
            (
                "musicbrainzreleaseid".to_string(),
                "12121212-1212-1212-1212-121212121212".to_string(),
            ),
        ]);
        let ok_res = assess_with_invocation_and_extra(
            &item,
            &nodes,
            &ids,
            good_title,
            false,
            &matching_extra,
        )
        .unwrap();
        assert!(ok_res.format_allowed && ok_res.title_matched);

        // Matching MBIDs never bypass title/position checks.
        let wrong_title = "Miles Davis - Kind of Blue - 02 - Freddie Freeloader [FLAC]";
        let non_bypass = assess_with_invocation_and_extra(
            &item,
            &nodes,
            &ids,
            wrong_title,
            false,
            &matching_extra,
        )
        .unwrap();
        assert!(!non_bypass.title_matched);

        // Generic opaque indexer IDs (track_id, trackid, release_id, releaseid) do not veto
        // true controlled MusicBrainz identity, with or without matching MBIDs.
        let opaque_indexer_only = BTreeMap::from([
            ("track_id".to_string(), "idx-track-1".to_string()),
            ("trackid".to_string(), "987654".to_string()),
            ("release_id".to_string(), "idx-release-1".to_string()),
            ("releaseid".to_string(), "123456".to_string()),
        ]);
        let opaque_only_res = assess_with_invocation_and_extra(
            &item,
            &nodes,
            &ids,
            good_title,
            false,
            &opaque_indexer_only,
        )
        .unwrap();
        assert!(opaque_only_res.format_allowed && opaque_only_res.title_matched);

        let mut matching_with_opaque = matching_extra;
        matching_with_opaque.extend(opaque_indexer_only);
        let ok_with_opaque = assess_with_invocation_and_extra(
            &item,
            &nodes,
            &ids,
            good_title,
            false,
            &matching_with_opaque,
        )
        .unwrap();
        assert!(ok_with_opaque.format_allowed && ok_with_opaque.title_matched);

        // Conflicting recording_id, foreign_track_id, foreign_release_id, or RSS conflict_* vetoes match.
        for (k, v) in [
            ("recording_id", "99999999-9999-9999-9999-999999999999"),
            (
                "musicbrainz_track_id",
                "99999999-9999-9999-9999-999999999999",
            ),
            ("foreign_release_id", "99999999-9999-9999-9999-999999999999"),
            ("recording_id", "not-a-valid-mbid"),
            (
                "conflict_foreign_release_id",
                "12121212-1212-1212-1212-121212121212,99999999-9999-9999-9999-999999999999",
            ),
        ] {
            let bad_extra = BTreeMap::from([(k.to_string(), v.to_string())]);
            let bad_res =
                assess_with_invocation_and_extra(&item, &nodes, &ids, good_title, true, &bad_extra)
                    .unwrap();
            assert!(!bad_res.title_matched, "expected veto for {k}");
        }

        // Ambiguous conflicting aliases in candidate.extra veto match.
        let ambig_extra = BTreeMap::from([
            (
                "recording_id".to_string(),
                "34343434-3434-3434-3434-343434343434".to_string(),
            ),
            (
                "mb_recording_id".to_string(),
                "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".to_string(),
            ),
        ]);
        let ambig_res =
            assess_with_invocation_and_extra(&item, &nodes, &ids, good_title, true, &ambig_extra)
                .unwrap();
        assert!(!ambig_res.title_matched);

        // Expected malformed IDs cannot be equated, and only conflicts veto.
        let mut malformed_nodes = nodes;
        malformed_nodes[1].domain_meta = json!({
            "provider": "musicbrainz",
            "recording_id": "not-a-uuid",
        });
        let valid_supplied = BTreeMap::from([(
            "recording_id".to_string(),
            "34343434-3434-3434-3434-343434343434".to_string(),
        )]);
        assert!(
            assess_with_invocation_and_extra(
                &item,
                &malformed_nodes,
                &ids,
                good_title,
                false,
                &valid_supplied,
            )
            .unwrap()
            .title_matched
        );
        let same_malformed =
            BTreeMap::from([("recording_id".to_string(), "not-a-uuid".to_string())]);
        assert!(
            !assess_with_invocation_and_extra(
                &item,
                &malformed_nodes,
                &ids,
                good_title,
                false,
                &same_malformed,
            )
            .unwrap()
            .title_matched
        );
    }

    #[test]
    fn book_and_audiobook_candidate_extra_identity_veto() {
        let book = make_item(MediaKind::Book, "Dune", "ebook-epub");
        let mut book_ed = make_node(
            "book-ed-1",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            Some(1),
            "Standard",
        );
        book_ed.domain_meta = json!({
            "isbn13": "978-0-441-17271-9",
            "asin": "B00B7NPRY8",
            "edition_id": "ol-ed-1",
            "language": "English",
        });
        let book_nodes = vec![book_ed];
        let book_ids = vec!["book-ed-1".to_string()];
        let good_book_title = "Dune English [EPUB]";

        // Absent extra preserves existing behavior.
        assert!(
            assess_with_invocation_and_extra(
                &book,
                &book_nodes,
                &book_ids,
                good_book_title,
                false,
                &BTreeMap::new(),
            )
            .unwrap()
            .title_matched
        );

        // True RSS aliases (ISBN-10 <-> ISBN-13, en-US <-> English, lowercase ASIN) and unrelated generic keys pass.
        let ok_book_extra = BTreeMap::from([
            ("edition_isbn".to_string(), "0-441-17271-7".to_string()),
            ("edition_asin".to_string(), "b00b7npry8".to_string()),
            ("edition_id".to_string(), "OL-ED-1".to_string()),
            ("media".to_string(), "ebook".to_string()),
            ("language".to_string(), "en-US".to_string()),
            ("id".to_string(), "unrelated-generic-id".to_string()),
            ("release_id".to_string(), "unrelated-release-id".to_string()),
        ]);
        assert!(
            assess_with_invocation_and_extra(
                &book,
                &book_nodes,
                &book_ids,
                good_book_title,
                false,
                &ok_book_extra,
            )
            .unwrap()
            .title_matched
        );

        // Wrong ISBN, malformed ISBN, conflict_isbn, wrong ASIN, wrong edition_id, wrong medium, wrong language veto.
        for (k, v) in [
            ("isbn", "978-0-441-17272-6"),
            ("isbn", "not-an-isbn"),
            ("conflict_isbn", "9780441172719,9780441172726"),
            ("asin", "B000000000"),
            ("foreign_edition_id", "ol-ed-2"),
            ("medium", "audiobook"),
            ("language", "French"),
        ] {
            let bad = BTreeMap::from([(k.to_string(), v.to_string())]);
            let res = assess_with_invocation_and_extra(
                &book,
                &book_nodes,
                &book_ids,
                good_book_title,
                false,
                &bad,
            )
            .unwrap();
            assert!(!res.title_matched, "expected book veto for {k}");
        }

        // Expected malformed ISBN/ASIN/edition_id in domain_meta do not veto valid supplied IDs.
        let mut malformed_book_ed = book_nodes[0].clone();
        malformed_book_ed.domain_meta = json!({
            "isbn13": "not-an-isbn",
            "asin": "BAD",
            "edition_id": "bad id",
            "language": "English",
        });
        assert!(
            assess_with_invocation_and_extra(
                &book,
                &[malformed_book_ed],
                &book_ids,
                good_book_title,
                false,
                &ok_book_extra,
            )
            .unwrap()
            .title_matched
        );

        // Audiobook: wrong edition + wrong language + wrong medium + abridged conflict.
        let ab = make_item(MediaKind::Audiobook, "Dune", "audiobook-m4b");
        let mut ab_ed = make_node(
            "ab-ed-1",
            "item-1",
            None,
            CatalogNodeKind::Edition,
            Some(1),
            "Unabridged",
        );
        ab_ed.domain_meta = json!({
            "language": "English",
            "edition": "Unabridged",
            "abridged": false,
            "audible_asin": "B000R34YKC",
        });
        let ab_ch = make_node(
            "ab-ch-1",
            "item-1",
            Some("ab-ed-1"),
            CatalogNodeKind::Chapter,
            Some(1),
            "Full Book",
        );
        let ab_nodes = vec![ab_ed, ab_ch];
        let ab_ids = vec!["ab-ch-1".to_string()];
        let good_ab_title = "Dune - Unabridged - Full Book English [AAC M4B]";

        let ok_ab_extra = BTreeMap::from([
            ("asin".to_string(), "B000R34YKC".to_string()),
            ("medium".to_string(), "audiobook".to_string()),
            ("language".to_string(), "eng".to_string()),
            ("abridged".to_string(), "false".to_string()),
        ]);
        assert!(
            assess_with_invocation_and_extra(
                &ab,
                &ab_nodes,
                &ab_ids,
                good_ab_title,
                false,
                &ok_ab_extra,
            )
            .unwrap()
            .title_matched
        );

        let wrong_ed_and_lang = BTreeMap::from([
            ("edition".to_string(), "Abridged".to_string()),
            ("language".to_string(), "Spanish".to_string()),
        ]);
        assert!(
            !assess_with_invocation_and_extra(
                &ab,
                &ab_nodes,
                &ab_ids,
                good_ab_title,
                true,
                &wrong_ed_and_lang,
            )
            .unwrap()
            .title_matched
        );

        let wrong_medium = BTreeMap::from([("format".to_string(), "epub".to_string())]);
        assert!(
            !assess_with_invocation_and_extra(
                &ab,
                &ab_nodes,
                &ab_ids,
                good_ab_title,
                true,
                &wrong_medium,
            )
            .unwrap()
            .title_matched
        );
    }
}
