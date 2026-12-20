use super::{
    assess_format, canonical_meta_value, check_audiobook_abridged_and_narrator,
    check_expected_edition, collect_and_validate_ancestors, detect_catalog_edition,
    detect_explicit_languages, extract_expected_language, has_tv_or_video_tokens,
    is_generic_node_title, meta_i32, meta_str, normalize_tokens, re_chapter_num, re_disc_track,
    re_explicit_track, re_volume_num, tokens_contain, CatalogAssessment,
};
use crate::parser::{has_token, is_hashed_or_obfuscated_title};
use crate::Language;
use chrono::Datelike;
use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, MonarrError, Result};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::sync::OnceLock;

pub(super) fn assess_pack(
    item: &CatalogItem,
    nodes: &[CatalogNode],
    ids: &[String],
    release_title: &str,
) -> Result<CatalogAssessment> {
    if !matches!(
        item.kind,
        MediaKind::Music | MediaKind::Audiobook | MediaKind::Comic | MediaKind::Manga
    ) {
        return Err(MonarrError::Policy(format!(
            "multi-target catalog assessment does not support media kind '{}'",
            item.kind.as_str()
        )));
    }

    let parent_id = monarr_db::CatalogCoverage::acquisition_selector(item, nodes, ids)?;
    let (parent, targets) = resolve_pack_nodes(item, nodes, &parent_id, ids)?;
    if item.kind == MediaKind::Audiobook {
        validate_audiobook_pack_structure(item, nodes, parent, &targets, ids)?;
    }
    let ancestors = collect_and_validate_ancestors(item, parent, nodes)?;
    let target_revision = compute_pack_target_revision(item, parent, &ancestors, &targets);
    let expected_language = extract_expected_language(item, parent, &ancestors).or_else(|| {
        targets
            .first()
            .and_then(|t| extract_expected_language(item, t, &[]))
    });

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

    let (format, base_allowed) = assess_format(item.kind, &item.quality_profile, trimmed);
    let format_allowed = match item.kind {
        MediaKind::Music => base_allowed,
        MediaKind::Audiobook => base_allowed && format == "mp3",
        MediaKind::Comic | MediaKind::Manga => base_allowed && format == "cbz",
        _ => false,
    };

    let title_matched = assess_pack_title_and_constraints(
        item,
        parent,
        &ancestors,
        &targets,
        expected_language,
        trimmed,
    );

    Ok(CatalogAssessment {
        target_revision,
        format,
        format_allowed,
        title_matched,
        language: expected_language,
    })
}

fn resolve_pack_nodes<'a>(
    item: &CatalogItem,
    nodes: &'a [CatalogNode],
    parent_id: &str,
    ids: &[String],
) -> Result<(&'a CatalogNode, Vec<&'a CatalogNode>)> {
    let mut by_id: HashMap<&str, &'a CatalogNode> = HashMap::with_capacity(nodes.len());
    for node in nodes {
        if by_id.insert(node.id.as_str(), node).is_some()
            && (node.id == parent_id || ids.iter().any(|id| id == &node.id))
        {
            return Err(MonarrError::Policy(format!(
                "duplicate catalog node '{}'",
                node.id
            )));
        }
    }

    let parent = by_id
        .get(parent_id)
        .copied()
        .ok_or_else(|| MonarrError::NotFound(format!("parent catalog node '{parent_id}'")))?;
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

    let mut targets = Vec::with_capacity(ids.len());
    for id in ids {
        let target = by_id
            .get(id.as_str())
            .copied()
            .ok_or_else(|| MonarrError::NotFound(format!("target catalog node '{id}'")))?;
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
        if target.parent_node_id.as_deref() != Some(parent.id.as_str()) {
            return Err(MonarrError::Policy(format!(
                "target node '{}' is not a direct child of '{}'",
                target.id, parent.id
            )));
        }
        targets.push(target);
    }

    Ok((parent, targets))
}

fn compute_pack_target_revision(
    item: &CatalogItem,
    parent: &CatalogNode,
    ancestors: &[&CatalogNode],
    targets: &[&CatalogNode],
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
    let target_identities: Vec<_> = targets.iter().copied().map(node_identity).collect();
    let payload = (
        "monarr.catalog.pack.v1",
        &item.id,
        item.kind.as_str(),
        &item.title,
        item.year,
        &item.external_id,
        item.monitored,
        &item.quality_profile,
        canonical_meta_value(&item.metadata_json),
        node_identity(parent),
        ancestor_identities,
        target_identities,
    );
    let bytes = serde_json::to_vec(&payload).expect("catalog pack identity is JSON-serializable");
    format!("{:x}", Sha256::digest(bytes))
}

fn re_release_year() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s._\-\[\(])(19\d{2}|20\d{2})(?:$|[\s._\-\]\)\[])").unwrap()
    })
}

fn re_disc_count() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(\d{1,2})\s*[xX-]?\s*(?:CD|Discs?)(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_disc_single() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:CD|Disc)[\s._-]*(\d{1,2})(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_disc_range() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:CD|Disc)[\s._-]*(\d{1,2})[\s._]*(?:-|–|to)[\s._]*(?:CD|Disc)?[\s._-]*(\d{1,2})(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_issue_span() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(#])(?:issues?|chapters?|chap|ch|nos?\.?|#)?[\s._-]*(\d{1,4})[\s._]*(?:-|–|to)[\s._]*#?(\d{1,4})(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_of_total_masquerade() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(#])(\d{1,4})[\s._]*(?:\(|\[)?of[\s._]*(\d{1,4})(?:\)|\])?(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_explicit_single_issue() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:issues?|chapters?|chap|ch|nos?\.?)[\s._-]*#?(\d{1,4})(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_hash_single_issue() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|[\s._\-\[\(])#(\d{1,4})(?:$|[\s._\-\]\)\[])").unwrap())
}

fn re_ratio_variant() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(])1\s*:\s*(?:10|15|20|25|50|75|100|200|500)(?:$|[\s._\-\]\)\[])",
        )
        .unwrap()
    })
}

fn re_bare_number() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|[\s._\-\[\(])(\d{1,4})(?:$|[\s._\-\]\)\[])").unwrap())
}

fn ranges_overlap(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

fn core_match_range(m: regex::Match<'_>) -> Range<usize> {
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

fn meta_year(node: &CatalogNode) -> Option<i32> {
    for key in ["year", "release_year"] {
        if let Some(v) = node.domain_meta.get(key) {
            if let Some(n) = v.as_i64().and_then(|n| i32::try_from(n).ok()) {
                if (1900..=2099).contains(&n) {
                    return Some(n);
                }
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.trim().parse::<i32>() {
                    if (1900..=2099).contains(&n) {
                        return Some(n);
                    }
                }
            }
        }
    }
    node.air_or_release_at.map(|dt| dt.year())
}

fn extract_expected_year(
    item: &CatalogItem,
    parent: &CatalogNode,
    ancestors: &[&CatalogNode],
) -> Option<i32> {
    if let Some(y) = meta_year(parent) {
        return Some(y);
    }
    for anc in ancestors {
        if let Some(y) = meta_year(anc) {
            return Some(y);
        }
    }
    if let Some(y) = item.year {
        return Some(i32::from(y));
    }
    for key in ["year", "release_year"] {
        if let Some(v) = item.metadata_json.get(key) {
            if let Some(n) = v.as_i64().and_then(|n| i32::try_from(n).ok()) {
                if (1900..=2099).contains(&n) {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn check_expected_year(
    expected_year: Option<i32>,
    expected_edition: Option<&str>,
    release_title: &str,
) -> bool {
    let Some(exp_y) = expected_year else {
        return true;
    };
    let ed_years: Vec<i32> = expected_edition
        .map(|ed| {
            captures_iter_sharing_delims(re_release_year(), ed)
                .into_iter()
                .filter_map(|c| c.get(1)?.as_str().parse::<i32>().ok())
                .collect()
        })
        .unwrap_or_default();

    let found_years: Vec<i32> = captures_iter_sharing_delims(re_release_year(), release_title)
        .into_iter()
        .filter_map(|c| c.get(1)?.as_str().parse::<i32>().ok())
        .filter(|y| !ed_years.contains(y))
        .collect();

    found_years.is_empty() || found_years.contains(&exp_y)
}

fn check_expected_language(expected_language: Option<Language>, release_title: &str) -> bool {
    if let Some(exp_lang) = expected_language {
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
    true
}

fn has_other_media_keywords(kind: MediaKind, release_title: &str, allowed_context: &str) -> bool {
    if has_tv_or_video_tokens(release_title) {
        return true;
    }
    let disallowed: &[&str] = match kind {
        MediaKind::Music => &[
            "audiobook",
            "ebook",
            "epub",
            "cbz",
            "cbr",
            "comic",
            "manga",
            "podcast",
        ],
        MediaKind::Audiobook => &[
            "ebook",
            "epub",
            "azw3",
            "mobi",
            "pdf",
            "cbz",
            "cbr",
            "comic",
            "manga",
            "soundtrack",
            "ost",
            "flac",
            "m4b",
            "podcast",
        ],
        MediaKind::Comic | MediaKind::Manga => &[
            "audiobook",
            "soundtrack",
            "ost",
            "flac",
            "mp3",
            "m4b",
            "epub",
            "light novel",
        ],
        _ => return true,
    };
    disallowed
        .iter()
        .any(|tok| has_token(release_title, tok) && !has_token(allowed_context, tok))
}

fn assess_pack_title_and_constraints(
    item: &CatalogItem,
    parent: &CatalogNode,
    ancestors: &[&CatalogNode],
    targets: &[&CatalogNode],
    expected_language: Option<Language>,
    release_title: &str,
) -> bool {
    let release_tokens = normalize_tokens(release_title);
    let item_tokens = normalize_tokens(&item.title);
    if release_tokens.is_empty() || item_tokens.is_empty() {
        return false;
    }
    if !tokens_contain(&release_tokens, &item_tokens) {
        return false;
    }
    if !check_expected_language(expected_language, release_title) {
        return false;
    }
    let allowed_context = format!("{} {}", item.title, parent.title);
    if has_other_media_keywords(item.kind, release_title, &allowed_context) {
        return false;
    }

    match item.kind {
        MediaKind::Music => assess_music_pack(
            item,
            parent,
            ancestors,
            targets,
            &item_tokens,
            &release_tokens,
            release_title,
        ),
        MediaKind::Audiobook => assess_audiobook_pack(
            item,
            parent,
            ancestors,
            targets,
            &item_tokens,
            &release_tokens,
            release_title,
        ),
        MediaKind::Comic | MediaKind::Manga => assess_comic_manga_pack(
            item,
            parent,
            ancestors,
            targets,
            &item_tokens,
            &release_tokens,
            release_title,
        ),
        _ => false,
    }
}

fn assess_music_pack(
    item: &CatalogItem,
    parent: &CatalogNode,
    ancestors: &[&CatalogNode],
    targets: &[&CatalogNode],
    item_tokens: &[String],
    release_tokens: &[String],
    release_title: &str,
) -> bool {
    let album_ancestor = ancestors
        .iter()
        .copied()
        .find(|n| n.node_kind == CatalogNodeKind::Album);

    let album_title = match parent.node_kind {
        CatalogNodeKind::Album => parent.title.as_str(),
        CatalogNodeKind::Edition => {
            if let Some(alb) = album_ancestor {
                alb.title.as_str()
            } else if let Some(meta_alb) = meta_str(
                item,
                parent,
                ancestors,
                &["album", "album_title", "release_group_title"],
            ) {
                meta_alb
            } else {
                parent.title.as_str()
            }
        }
        _ => return false,
    };

    let album_tokens = normalize_tokens(album_title);
    if album_tokens.is_empty() || is_generic_node_title(album_title) || album_tokens == item_tokens
    {
        return false;
    }
    if !tokens_contain(release_tokens, &album_tokens) {
        return false;
    }

    let expected_edition = meta_str(
        item,
        parent,
        ancestors,
        &["edition", "edition_name", "version", "release_edition"],
    )
    .map(ToOwned::to_owned)
    .or_else(|| {
        if parent.node_kind == CatalogNodeKind::Edition {
            if album_ancestor.is_some() && !is_generic_node_title(&parent.title) {
                Some(parent.title.clone())
            } else {
                detect_catalog_edition(&parent.title)
            }
        } else {
            None
        }
    });

    let expected_year = extract_expected_year(item, parent, ancestors);
    if !check_expected_year(expected_year, expected_edition.as_deref(), release_title) {
        return false;
    }

    if !check_music_edition(
        expected_edition.as_deref(),
        item.title.as_str(),
        album_title,
        release_tokens,
        release_title,
    ) {
        return false;
    }

    // Reject single-track masquerades on album packs.
    if re_disc_track().is_match(release_title) || re_explicit_track().is_match(release_title) {
        return false;
    }

    check_music_discs(targets, release_title)
}

fn check_music_edition(
    expected_edition: Option<&str>,
    artist_title: &str,
    album_title: &str,
    release_tokens: &[String],
    release_title: &str,
) -> bool {
    const MUSIC_EDITION_TOKENS: &[&str] = &[
        "remaster",
        "remastered",
        "deluxe",
        "anniversary",
        "expanded",
        "limited",
        "bonus",
        "bootleg",
        "demo",
        "instrumental",
        "live",
        "acoustic",
        "karaoke",
        "remix",
        "reissue",
        "mfsl",
        "sacd",
    ];

    if let Some(exp_ed) = expected_edition.filter(|e| !is_generic_node_title(e)) {
        let exp_t = normalize_tokens(exp_ed);
        if exp_t.is_empty() || !tokens_contain(release_tokens, &exp_t) {
            return false;
        }
        if let Some(rel_ed) = detect_catalog_edition(release_title) {
            let rel_t = normalize_tokens(&rel_ed);
            if !rel_t.is_empty()
                && !tokens_contain(&rel_t, &exp_t)
                && !tokens_contain(&exp_t, &rel_t)
            {
                return false;
            }
        }
        return true;
    }

    let context = format!("{artist_title} {album_title}");
    if let Some(rel_ed) = detect_catalog_edition(release_title) {
        if !is_generic_node_title(&rel_ed) && !has_token(&context, &rel_ed) {
            return false;
        }
    }
    !MUSIC_EDITION_TOKENS
        .iter()
        .any(|tok| has_token(release_title, tok) && !has_token(&context, tok))
}

fn check_music_discs(targets: &[&CatalogNode], release_title: &str) -> bool {
    let exp_discs: BTreeSet<i32> = targets
        .iter()
        .filter_map(|t| {
            t.secondary_index
                .or_else(|| meta_i32(t, &["medium", "disc_number"]))
        })
        .collect();
    let expected_disc_count = exp_discs.len().max(1);

    let mut covered_ranges: Vec<Range<usize>> = Vec::new();
    let mut has_explicit_multi_disc_marker = false;

    for cap in captures_iter_sharing_delims(re_disc_count(), release_title) {
        if let Some(m) = cap.get(0) {
            covered_ranges.push(m.range());
        }
        if let Some(n) = cap.get(1).and_then(|m| m.as_str().parse::<usize>().ok()) {
            if n != expected_disc_count {
                return false;
            }
            if n > 1 {
                has_explicit_multi_disc_marker = true;
            }
        }
    }

    for cap in captures_iter_sharing_delims(re_disc_range(), release_title) {
        if let Some(m) = cap.get(0) {
            covered_ranges.push(m.range());
        }
        if let (Some(start), Some(end)) = (
            cap.get(1).and_then(|m| m.as_str().parse::<i32>().ok()),
            cap.get(2).and_then(|m| m.as_str().parse::<i32>().ok()),
        ) {
            if exp_discs.is_empty() {
                return false;
            }
            let min_d = *exp_discs.iter().next().unwrap();
            let max_d = *exp_discs.iter().next_back().unwrap();
            if start != min_d || end != max_d {
                return false;
            }
            has_explicit_multi_disc_marker = true;
        }
    }

    let mut single_discs = BTreeSet::new();
    for cap in captures_iter_sharing_delims(re_disc_single(), release_title) {
        let Some(full) = cap.get(0) else {
            continue;
        };
        if covered_ranges
            .iter()
            .any(|r| ranges_overlap(r, &full.range()))
        {
            continue;
        }
        if let Some(d) = cap.get(1).and_then(|m| m.as_str().parse::<i32>().ok()) {
            single_discs.insert(d);
        }
    }

    if !single_discs.is_empty() {
        if exp_discs.len() > 1 {
            if !has_explicit_multi_disc_marker && single_discs != exp_discs {
                return false;
            }
        } else if single_discs
            .iter()
            .any(|&d| d != 1 && !exp_discs.contains(&d))
        {
            return false;
        }
    }

    true
}

fn re_audiobook_total_parts() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(])(\d{1,3})[\s._-]*(?:parts|chapters|files|tracks)(?:$|[\s._\-\]\)\[])",
        )
        .unwrap()
    })
}

fn re_audiobook_part_single() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:part|pt)[\s._-]*(\d{1,3})(?:$|[\s._\-\]\)\[])")
            .unwrap()
    })
}

fn re_audiobook_part_span() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(])(?:parts?|pts?|chapters?|chaps?|ch)[\s._-]*(\d{1,3})[\s._]*(?:-|–|to)[\s._]*(\d{1,3})(?:$|[\s._\-\]\)\[])",
        )
        .unwrap()
    })
}

fn parse_optional_nonempty_str<'a>(meta: &'a Value, key: &str) -> Result<Option<&'a str>> {
    let Some(val) = meta.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(MonarrError::Policy(format!(
            "ambiguous audiobook metadata for '{key}'"
        )));
    };
    Ok(Some(s))
}

fn parse_optional_bool(meta: &Value, key: &str) -> Result<Option<bool>> {
    let Some(val) = meta.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    val.as_bool()
        .map(Some)
        .ok_or_else(|| MonarrError::Policy(format!("ambiguous audiobook metadata for '{key}'")))
}

fn parse_optional_language(meta: &Value) -> Result<Option<Language>> {
    let mut resolved: Option<Language> = None;
    for key in ["language", "original_language", "lang"] {
        if let Some(raw) = parse_optional_nonempty_str(meta, key)? {
            let parsed = Language::from_name(raw);
            if parsed == Language::Unknown {
                return Err(MonarrError::Policy(format!(
                    "ambiguous audiobook language '{raw}'"
                )));
            }
            if let Some(prev) = resolved {
                if prev != parsed {
                    return Err(MonarrError::Policy(
                        "ambiguous conflicting audiobook language metadata".into(),
                    ));
                }
            } else {
                resolved = Some(parsed);
            }
        }
    }
    Ok(resolved)
}

fn validate_audiobook_pack_structure(
    item: &CatalogItem,
    nodes: &[CatalogNode],
    parent: &CatalogNode,
    targets: &[&CatalogNode],
    ids: &[String],
) -> Result<()> {
    if parent.node_kind != CatalogNodeKind::Edition {
        return Err(MonarrError::Policy(format!(
            "audiobook pack parent '{}' must be an edition",
            parent.id
        )));
    }
    if !(2..=256).contains(&targets.len()) {
        return Err(MonarrError::Policy(format!(
            "audiobook pack must contain 2..=256 chapters (got {})",
            targets.len()
        )));
    }
    let unique_ids: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
    if unique_ids.len() != ids.len() {
        return Err(MonarrError::Policy(
            "audiobook pack contains duplicate target node ids".into(),
        ));
    }

    let parent_ed_id = parse_optional_nonempty_str(&parent.domain_meta, "edition_id")?;
    let parent_lang = parse_optional_language(&parent.domain_meta)?;
    let _ = parse_optional_nonempty_str(&parent.domain_meta, "narrator")?;
    let parent_narrator = meta_str(item, parent, &[], &["narrator", "narrated_by", "narration"])
        .map(normalize_tokens);
    let parent_abridged = parse_optional_bool(&parent.domain_meta, "abridged")?;

    let expected_count = i32::try_from(targets.len())
        .map_err(|_| MonarrError::Policy("audiobook pack chapter count out of range".into()))?;
    let mut seen_indices = BTreeSet::new();

    for target in targets {
        if target.node_kind != CatalogNodeKind::Chapter {
            return Err(MonarrError::Policy(format!(
                "audiobook pack target '{}' must be a chapter",
                target.id
            )));
        }
        let Some(idx) = target.index_number else {
            return Err(MonarrError::Policy(format!(
                "audiobook pack chapter '{}' is missing index_number",
                target.id
            )));
        };
        if idx < 1 || idx > expected_count || !seen_indices.insert(idx) {
            return Err(MonarrError::Policy(format!(
                "audiobook pack chapters must be numbered 1..={expected_count} without duplicates or gaps"
            )));
        }
        if let Some(child_ed_id) = parse_optional_nonempty_str(&target.domain_meta, "edition_id")? {
            if parent_ed_id != Some(child_ed_id) {
                return Err(MonarrError::Policy(format!(
                    "audiobook pack chapter '{}' has mismatched edition_id",
                    target.id
                )));
            }
        }
        if let Some(child_lang) = parse_optional_language(&target.domain_meta)? {
            if parent_lang.is_some_and(|p| p != child_lang) {
                return Err(MonarrError::Policy(format!(
                    "audiobook pack chapter '{}' has mismatched language",
                    target.id
                )));
            }
        }
        if let Some(child_narrator) = parse_optional_nonempty_str(&target.domain_meta, "narrator")?
        {
            let child_t = normalize_tokens(child_narrator);
            if parent_narrator.as_ref() != Some(&child_t) {
                return Err(MonarrError::Policy(format!(
                    "audiobook pack chapter '{}' has mismatched narrator",
                    target.id
                )));
            }
        }
        if let Some(child_abridged) = parse_optional_bool(&target.domain_meta, "abridged")? {
            if parent_abridged != Some(child_abridged) {
                return Err(MonarrError::Policy(format!(
                    "audiobook pack chapter '{}' has mismatched abridged flag",
                    target.id
                )));
            }
        }
    }

    let monitored_children_count = nodes
        .iter()
        .filter(|n| {
            n.catalog_item_id == item.id
                && n.parent_node_id.as_deref() == Some(parent.id.as_str())
                && n.node_kind == CatalogNodeKind::Chapter
                && n.monitored
        })
        .count();
    if monitored_children_count != targets.len() {
        return Err(MonarrError::Policy(format!(
            "audiobook pack is partial: targets {} of {monitored_children_count} monitored chapters",
            targets.len()
        )));
    }

    Ok(())
}

fn assess_audiobook_pack(
    item: &CatalogItem,
    parent: &CatalogNode,
    ancestors: &[&CatalogNode],
    targets: &[&CatalogNode],
    item_tokens: &[String],
    release_tokens: &[String],
    release_title: &str,
) -> bool {
    if !check_expected_edition(item, parent, ancestors, release_tokens, release_title) {
        return false;
    }
    if !check_audiobook_abridged_and_narrator(
        item,
        parent,
        ancestors,
        release_tokens,
        release_title,
    ) {
        return false;
    }

    let expected_edition = meta_str(item, parent, ancestors, &["edition", "edition_name"])
        .map(ToOwned::to_owned)
        .or_else(|| detect_catalog_edition(&parent.title));
    let expected_year = extract_expected_year(item, parent, ancestors);
    if !check_expected_year(expected_year, expected_edition.as_deref(), release_title) {
        return false;
    }

    if !has_token(release_title, "complete") {
        return false;
    }
    let allowed_context = format!("{} {}", item.title, parent.title);
    for bad_tok in ["incomplete", "partial", "sample", "preview", "excerpt"] {
        if has_token(release_title, bad_tok) && !has_token(&allowed_context, bad_tok) {
            return false;
        }
    }

    if re_of_total_masquerade().is_match(release_title)
        || re_audiobook_part_single().is_match(release_title)
        || re_chapter_num().is_match(release_title)
        || re_explicit_track().is_match(release_title)
        || re_disc_track().is_match(release_title)
    {
        return false;
    }

    let expected_parts = targets.len();
    let mut covered_ranges: Vec<Range<usize>> = Vec::new();
    let mut found_total_parts = false;
    for cap in captures_iter_sharing_delims(re_audiobook_total_parts(), release_title) {
        let Some(full) = cap.get(0) else {
            continue;
        };
        covered_ranges.push(core_match_range(full));
        let Some(count) = cap.get(1).and_then(|m| m.as_str().parse::<usize>().ok()) else {
            return false;
        };
        if count != expected_parts {
            return false;
        }
        found_total_parts = true;
    }
    if !found_total_parts {
        return false;
    }

    for cap in captures_iter_sharing_delims(re_audiobook_part_span(), release_title) {
        let Some(full) = cap.get(0) else {
            continue;
        };
        let (Some(start), Some(end)) = (
            cap.get(1).and_then(|m| m.as_str().parse::<usize>().ok()),
            cap.get(2).and_then(|m| m.as_str().parse::<usize>().ok()),
        ) else {
            return false;
        };
        if start != 1 || end != expected_parts {
            return false;
        }
        covered_ranges.push(core_match_range(full));
    }

    for cap in captures_iter_sharing_delims(re_release_year(), release_title) {
        if let Some(m) = cap.get(0) {
            covered_ranges.push(core_match_range(m));
        }
    }
    let parent_tokens = normalize_tokens(&parent.title);
    for cap in captures_iter_sharing_delims(re_bare_number(), release_title) {
        let (Some(full), Some(num_m)) = (cap.get(0), cap.get(1)) else {
            continue;
        };
        let core = core_match_range(full);
        if covered_ranges.iter().any(|r| ranges_overlap(r, &core)) {
            continue;
        }
        let raw = num_m.as_str();
        if let Ok(n) = raw.parse::<i32>() {
            if raw.len() == 4 && (1900..=2099).contains(&n) {
                continue;
            }
        }
        let raw_lower = raw.to_ascii_lowercase();
        if item_tokens.contains(&raw_lower) || parent_tokens.contains(&raw_lower) {
            continue;
        }
        return false;
    }

    true
}

fn assess_comic_manga_pack(
    item: &CatalogItem,
    parent: &CatalogNode,
    ancestors: &[&CatalogNode],
    targets: &[&CatalogNode],
    item_tokens: &[String],
    release_tokens: &[String],
    release_title: &str,
) -> bool {
    if parent.node_kind != CatalogNodeKind::Collection {
        return false;
    }

    let expected_edition = meta_str(
        item,
        parent,
        ancestors,
        &["edition", "edition_name", "version", "release_edition"],
    )
    .map(ToOwned::to_owned)
    .or_else(|| detect_catalog_edition(&parent.title));

    let expected_year = extract_expected_year(item, parent, ancestors);
    if !check_expected_year(expected_year, expected_edition.as_deref(), release_title) {
        return false;
    }

    if has_unexpected_comic_variant_or_edition(
        item,
        parent,
        expected_edition.as_deref(),
        release_tokens,
        release_title,
    ) {
        return false;
    }

    // Reject per-issue "X of Y" masquerades immediately.
    if re_of_total_masquerade().is_match(release_title) {
        return false;
    }

    let target_indices: Vec<i32> = targets.iter().filter_map(|t| t.index_number).collect();
    let complete_contiguous_span =
        if target_indices.len() == targets.len() && !target_indices.is_empty() {
            let unique: BTreeSet<i32> = target_indices.iter().copied().collect();
            let min_i = *unique.iter().next().unwrap();
            let max_i = *unique.iter().next_back().unwrap();
            if unique.len() == targets.len()
                && i64::from(max_i) - i64::from(min_i) + 1 == unique.len() as i64
            {
                Some((min_i, max_i))
            } else {
                None
            }
        } else {
            None
        };

    // Track volume, year, and span byte ranges so single-issue detection does not misfire on them.
    let mut non_issue_ranges: Vec<Range<usize>> = Vec::new();
    let mut found_vols: Vec<i32> = Vec::new();
    for cap in captures_iter_sharing_delims(re_volume_num(), release_title) {
        if let Some(m) = cap.get(0) {
            non_issue_ranges.push(core_match_range(m));
        }
        if let Some(v) = cap.get(1).and_then(|m| m.as_str().parse::<i32>().ok()) {
            found_vols.push(v);
        }
    }
    for cap in captures_iter_sharing_delims(re_release_year(), release_title) {
        if let Some(m) = cap.get(0) {
            non_issue_ranges.push(core_match_range(m));
        }
    }

    let exp_vol = parent
        .index_number
        .or(parent.secondary_index)
        .or_else(|| meta_i32(parent, &["volume", "vol"]))
        .or_else(|| {
            let child_vols: BTreeSet<i32> =
                targets.iter().filter_map(|t| t.secondary_index).collect();
            if child_vols.len() == 1 {
                child_vols.into_iter().next()
            } else {
                None
            }
        });

    if let Some(ev) = exp_vol {
        if !found_vols.is_empty() && !found_vols.contains(&ev) {
            return false;
        }
    }

    let mut matched_span = false;
    for cap in captures_iter_sharing_delims(re_issue_span(), release_title) {
        let Some(full) = cap.get(0) else {
            continue;
        };
        let (Some(m1), Some(m2)) = (cap.get(1), cap.get(2)) else {
            continue;
        };
        let (Ok(start), Ok(end)) = (m1.as_str().parse::<i32>(), m2.as_str().parse::<i32>()) else {
            continue;
        };
        if m1.as_str().len() == 4
            && m2.as_str().len() == 4
            && (1900..=2099).contains(&start)
            && (1900..=2099).contains(&end)
        {
            non_issue_ranges.push(core_match_range(full));
            continue;
        }
        let prefix = &release_title[..full.start()];
        let trimmed_prefix = prefix.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        if trimmed_prefix.to_ascii_lowercase().ends_with("vol")
            || trimmed_prefix.to_ascii_lowercase().ends_with("volume")
        {
            non_issue_ranges.push(core_match_range(full));
            continue;
        }

        non_issue_ranges.push(core_match_range(full));
        let Some((exp_min, exp_max)) = complete_contiguous_span else {
            return false;
        };
        if start != exp_min || end != exp_max {
            return false;
        }
        matched_span = true;
    }

    // Reject any explicit or bare single-issue number outside spans, volumes, years, and title tokens.
    let parent_tokens = normalize_tokens(&parent.title);
    for re in [re_explicit_single_issue(), re_hash_single_issue()] {
        for cap in captures_iter_sharing_delims(re, release_title) {
            let Some(full) = cap.get(0) else {
                continue;
            };
            let core = core_match_range(full);
            if non_issue_ranges.iter().any(|r| ranges_overlap(r, &core)) {
                continue;
            }
            return false;
        }
    }
    for cap in captures_iter_sharing_delims(re_bare_number(), release_title) {
        let (Some(full), Some(num_m)) = (cap.get(0), cap.get(1)) else {
            continue;
        };
        let core = core_match_range(full);
        if non_issue_ranges.iter().any(|r| ranges_overlap(r, &core)) {
            continue;
        }
        let raw = num_m.as_str();
        if let Ok(n) = raw.parse::<i32>() {
            if raw.len() == 4 && (1900..=2099).contains(&n) {
                continue;
            }
        }
        let raw_lower = raw.to_ascii_lowercase();
        if item_tokens.contains(&raw_lower) || parent_tokens.contains(&raw_lower) {
            continue;
        }
        return false;
    }

    if matched_span {
        return true;
    }

    has_unambiguous_trade_identity(parent, exp_vol, &found_vols, release_tokens, release_title)
}

fn has_unexpected_comic_variant_or_edition(
    item: &CatalogItem,
    parent: &CatalogNode,
    expected_edition: Option<&str>,
    release_tokens: &[String],
    release_title: &str,
) -> bool {
    const VARIANT_TOKENS: &[&str] = &[
        "variant",
        "cover a",
        "cover b",
        "cover c",
        "cvr a",
        "cvr b",
        "cvr c",
        "sketch",
        "virgin",
        "incentive",
        "newsstand",
        "foil",
        "chromium",
        "ashcan",
        "fcbd",
        "preview",
        "sampler",
    ];

    let context = format!("{} {}", item.title, parent.title);
    if re_ratio_variant().is_match(release_title)
        && !re_ratio_variant().is_match(&context)
        && expected_edition.is_none_or(|e| !re_ratio_variant().is_match(e))
    {
        return true;
    }

    for tok in VARIANT_TOKENS {
        if has_token(release_title, tok)
            && !has_token(&context, tok)
            && expected_edition.is_none_or(|e| !has_token(e, tok))
        {
            return true;
        }
    }

    if let Some(exp_ed) = expected_edition.filter(|e| !is_generic_node_title(e)) {
        let exp_t = normalize_tokens(exp_ed);
        if exp_t.is_empty() || !tokens_contain(release_tokens, &exp_t) {
            return true;
        }
        if let Some(rel_ed) = detect_catalog_edition(release_title) {
            let rel_t = normalize_tokens(&rel_ed);
            if !rel_t.is_empty()
                && !tokens_contain(&rel_t, &exp_t)
                && !tokens_contain(&exp_t, &rel_t)
            {
                return true;
            }
        }
        return false;
    }

    if let Some(rel_ed) = detect_catalog_edition(release_title) {
        if !is_generic_node_title(&rel_ed) && !has_token(&context, &rel_ed) {
            return true;
        }
    }

    false
}

fn has_unambiguous_trade_identity(
    parent: &CatalogNode,
    exp_vol: Option<i32>,
    found_vols: &[i32],
    release_tokens: &[String],
    release_title: &str,
) -> bool {
    const TRADE_KEYWORDS: &[&str] = &[
        "tpb",
        "trade",
        "trade paperback",
        "omnibus",
        "compendium",
        "volume",
        "vol",
        "book",
        "hardcover",
        "hc",
        "gn",
        "graphic novel",
        "tankobon",
        "complete collection",
        "boxset",
        "box set",
    ];

    let parent_meta_trade = parent
        .domain_meta
        .get("trade_title")
        .or_else(|| parent.domain_meta.get("collection_type"))
        .or_else(|| parent.domain_meta.get("edition_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let parent_is_trade = exp_vol.is_some()
        || parent_meta_trade.is_some()
        || TRADE_KEYWORDS.iter().any(|kw| has_token(&parent.title, kw));
    if !parent_is_trade {
        return false;
    }

    let release_has_trade_marker =
        !found_vols.is_empty() || TRADE_KEYWORDS.iter().any(|kw| has_token(release_title, kw));
    if !release_has_trade_marker {
        return false;
    }

    if let Some(ev) = exp_vol {
        if found_vols.contains(&ev) {
            return true;
        }
    }

    if let Some(trade_name) = parent_meta_trade {
        let t = normalize_tokens(trade_name);
        if !t.is_empty() && tokens_contain(release_tokens, &t) {
            return true;
        }
    }

    if !is_generic_node_title(&parent.title) {
        let p_tokens = normalize_tokens(&parent.title);
        if !p_tokens.is_empty() && tokens_contain(release_tokens, &p_tokens) {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::assess_pack;
    use crate::Language;
    use chrono::Utc;
    use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, NodeStatus};
    use serde_json::json;
    use std::path::PathBuf;

    fn make_item(kind: MediaKind, title: &str, profile: &str) -> CatalogItem {
        CatalogItem {
            id: "item-1".to_string(),
            kind,
            title: title.to_string(),
            year: Some(2012),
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
        parent_id: Option<&str>,
        kind: CatalogNodeKind,
        index: Option<i32>,
        title: &str,
    ) -> CatalogNode {
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: "item-1".to_string(),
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
    fn comic_pack_rejects_single_issue_masquerade_with_adjacent_volume_token() {
        let item = make_item(MediaKind::Comic, "Saga", "comics-cbz");
        let col = make_node(
            "col-1",
            None,
            CatalogNodeKind::Collection,
            Some(1),
            "Vol. 1",
        );
        let issues: Vec<CatalogNode> = (1..=6)
            .map(|n| {
                make_node(
                    &format!("iss-{n}"),
                    Some("col-1"),
                    CatalogNodeKind::Issue,
                    Some(n),
                    &format!("Issue {n}"),
                )
            })
            .collect();
        let ids: Vec<String> = issues.iter().map(|i| i.id.clone()).collect();
        let mut nodes = vec![col];
        nodes.extend(issues);

        for bad_title in [
            "Saga.Vol.1.#001.2012.CBZ-EMPIRE",
            "Saga.Vol.1.Issue.001.2012.CBZ-EMPIRE",
            "Saga.Vol.1.001.2012.CBZ-EMPIRE",
        ] {
            let res = assess_pack(&item, &nodes, &ids, bad_title).unwrap();
            assert!(!res.title_matched, "expected rejection for '{bad_title}'");
        }

        let ok = assess_pack(&item, &nodes, &ids, "Saga.Vol.1.TPB.2012.CBZ-EMPIRE").unwrap();
        assert!(ok.format_allowed && ok.title_matched);
    }

    #[test]
    fn comic_pack_adjacent_delimiter_sharing_preserves_spans_and_rejects_bare_issues() {
        let item = make_item(MediaKind::Comic, "Saga", "comics-cbz");
        let col = make_node(
            "col-1",
            None,
            CatalogNodeKind::Collection,
            Some(1),
            "Vol. 1",
        );
        let issues: Vec<CatalogNode> = (1..=6)
            .map(|n| {
                make_node(
                    &format!("iss-{n}"),
                    Some("col-1"),
                    CatalogNodeKind::Issue,
                    Some(n),
                    &format!("Issue {n}"),
                )
            })
            .collect();
        let ids: Vec<String> = issues.iter().map(|i| i.id.clone()).collect();
        let mut nodes = vec![col];
        nodes.extend(issues);

        for bad_title in [
            "Saga.Vol.1.2012.001.CBZ-EMPIRE",
            "Saga.Vol.1-2.001.2012.CBZ-EMPIRE",
        ] {
            let res = assess_pack(&item, &nodes, &ids, bad_title).unwrap();
            assert!(!res.title_matched, "expected rejection for '{bad_title}'");
        }

        for good_title in [
            "Saga.Vol.1.1-6.2012.CBZ-EMPIRE",
            "Saga.Vol.1.001-006.2012.CBZ-EMPIRE",
        ] {
            let res = assess_pack(&item, &nodes, &ids, good_title).unwrap();
            assert!(
                res.format_allowed && res.title_matched,
                "expected acceptance for '{good_title}'"
            );
        }
    }

    #[test]
    fn music_pack_allows_edition_token_present_in_album_title_only() {
        let mut item = make_item(MediaKind::Music, "Artist", "lossless-flac");
        item.year = None;
        let album = make_node(
            "album-1",
            None,
            CatalogNodeKind::Album,
            None,
            "Deluxe Album",
        );
        let tracks: Vec<CatalogNode> = (1..=3)
            .map(|n| {
                make_node(
                    &format!("trk-{n}"),
                    Some("album-1"),
                    CatalogNodeKind::Track,
                    Some(n),
                    &format!("Track {n}"),
                )
            })
            .collect();
        let ids: Vec<String> = tracks.iter().map(|t| t.id.clone()).collect();
        let mut nodes = vec![album];
        nodes.extend(tracks);

        let ok = assess_pack(&item, &nodes, &ids, "Artist Deluxe Album FLAC").unwrap();
        assert!(ok.format_allowed);
        assert!(ok.title_matched);

        let unexpected =
            assess_pack(&item, &nodes, &ids, "Artist Deluxe Album Remastered FLAC").unwrap();
        assert!(!unexpected.title_matched);
    }

    fn make_audiobook_pack_fixture(chapters: i32) -> (CatalogItem, Vec<CatalogNode>, Vec<String>) {
        let mut item = make_item(MediaKind::Audiobook, "Quiet Harbor", "audiobook-mp3");
        item.year = None;

        let mut edition = make_node("ed-en", None, CatalogNodeKind::Edition, None, "Unabridged");
        edition.domain_meta = json!({
            "language": "en",
            "edition_id": "ed-en",
            "narrator": "River Reed",
            "abridged": false
        });

        let mut nodes = vec![edition];
        let mut ids = Vec::with_capacity(chapters as usize);
        for n in 1..=chapters {
            let mut ch = make_node(
                &format!("ch-{n}"),
                Some("ed-en"),
                CatalogNodeKind::Chapter,
                Some(n),
                &format!("Chapter {n}"),
            );
            ch.domain_meta = json!({
                "language": "en",
                "edition_id": "ed-en"
            });
            ids.push(ch.id.clone());
            nodes.push(ch);
        }
        (item, nodes, ids)
    }

    #[test]
    fn audiobook_pack_accepts_strict_complete_mp3_and_rejects_invalid_releases() {
        let (item, nodes, ids) = make_audiobook_pack_fixture(10);

        let exact = assess_pack(
            &item,
            &nodes,
            &ids,
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.10.Parts.MP3",
        )
        .unwrap();
        assert_eq!(exact.format, "mp3");
        assert!(exact.format_allowed);
        assert!(exact.title_matched);
        assert_eq!(exact.language, Some(Language::English));

        for rejected in [
            // Missing complete / part count / single-part masquerades
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.MP3",
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.MP3",
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.10.Parts.MP3",
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.Part.01.MP3",
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.1.of.10.MP3",
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.10.Parts.01.MP3",
            // Wrong part count
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.8.Parts.MP3",
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.12.Parts.MP3",
            // Mismatched or missing narrator
            "Quiet.Harbor.Unabridged.Narrated.by.Morgan.Vale.English.Complete.10.Parts.MP3",
            "Quiet.Harbor.Unabridged.English.Complete.10.Parts.MP3",
            // Abridged or missing edition
            "Quiet.Harbor.Abridged.Narrated.by.River.Reed.English.Complete.10.Parts.MP3",
            "Quiet.Harbor.Narrated.by.River.Reed.English.Complete.10.Parts.MP3",
            // Wrong language
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.French.Complete.10.Parts.MP3",
            // Disallowed formats under MP3-only pack policy
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.10.Parts.M4B",
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.10.Parts.FLAC",
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.10.Parts.EPUB",
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.10.Parts.1080p.WEB-DL.x264",
        ] {
            let res = assess_pack(&item, &nodes, &ids, rejected).unwrap();
            assert!(
                !(res.format_allowed && res.title_matched),
                "expected rejection for '{rejected}'"
            );
        }
    }

    #[test]
    fn audiobook_pack_rejects_duplicates_gaps_partial_sets_and_ambiguous_metadata() {
        let release =
            "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.10.Parts.MP3";
        let (item, nodes, ids) = make_audiobook_pack_fixture(10);

        let base = assess_pack(&item, &nodes, &ids, release).unwrap();
        assert_eq!(base.target_revision.len(), 64);

        // Revision is stable across timestamps/status and changes when parent/target metadata changes
        let mut nodes_ts = nodes.clone();
        nodes_ts[0].updated_at = Utc::now() + chrono::Duration::days(2);
        nodes_ts[1].cutoff_met = true;
        let same = assess_pack(&item, &nodes_ts, &ids, release).unwrap();
        assert_eq!(base.target_revision, same.target_revision);

        let mut nodes_narrator_changed = nodes.clone();
        nodes_narrator_changed[0].domain_meta = json!({
            "language": "en",
            "edition_id": "ed-en",
            "narrator": "Morgan Vale",
            "abridged": false
        });
        let diff = assess_pack(&item, &nodes_narrator_changed, &ids, release).unwrap();
        assert_ne!(base.target_revision, diff.target_revision);

        // Partial set rejected
        assert!(assess_pack(&item, &nodes, &ids[..9], release).is_err());

        // Duplicate target IDs rejected
        let mut dup_ids = ids[..9].to_vec();
        dup_ids.push("ch-1".to_string());
        assert!(assess_pack(&item, &nodes, &dup_ids, release).is_err());

        // Gap in chapter numbering rejected
        let mut gap_nodes = nodes.clone();
        gap_nodes[10].index_number = Some(11);
        assert!(assess_pack(&item, &gap_nodes, &ids, release).is_err());

        // Mismatched edition_id, language, narrator on chapter rejected
        let mut bad_ed = nodes.clone();
        bad_ed[1].domain_meta = json!({ "language": "en", "edition_id": "ed-fr" });
        assert!(assess_pack(&item, &bad_ed, &ids, release).is_err());

        let mut bad_lang = nodes.clone();
        bad_lang[1].domain_meta = json!({ "language": "fr", "edition_id": "ed-en" });
        assert!(assess_pack(&item, &bad_lang, &ids, release).is_err());

        let mut bad_narrator = nodes.clone();
        bad_narrator[1].domain_meta = json!({ "narrator": "Other Narrator" });
        assert!(assess_pack(&item, &bad_narrator, &ids, release).is_err());

        // Ambiguous language metadata on parent rejected
        let mut ambig_lang = nodes.clone();
        ambig_lang[0].domain_meta = json!({
            "language": "zz",
            "edition_id": "ed-en",
            "narrator": "River Reed",
            "abridged": false
        });
        assert!(assess_pack(&item, &ambig_lang, &ids, release).is_err());
    }
}
