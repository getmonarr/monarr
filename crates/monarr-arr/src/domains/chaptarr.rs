use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, ExternalIdRef,
    ExternalIdScheme, MediaKind, ModuleId, ReleaseGateStatus, SearchQuery,
};
use monarr_scoring::{evaluate_release, QualityProfile};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookFormat {
    Epub,
    Azw3,
    Mobi,
    Pdf,
    M4b,
    Mp3,
    Flac,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookReleaseMeta {
    pub format: BookFormat,
    pub is_audiobook: bool,
    pub author: Option<String>,
    pub title: Option<String>,
    pub series: Option<String>,
    pub series_index: Option<String>,
    pub unabridged: Option<bool>,
    pub narrator: Option<String>,
    pub bitrate_kbps: Option<u16>,
    pub year: Option<u16>,
}

/// Parse ebook and audiobook release metadata (format, author, title, series/index,
/// unabridged flag, narrator, bitrate, and year).
pub fn parse_book_release_meta(raw: &str) -> BookReleaseMeta {
    static CURLY_NARRATOR_RE: OnceLock<Regex> = OnceLock::new();
    static TAGGED_NARRATOR_RE: OnceLock<Regex> = OnceLock::new();
    static READ_BY_NARRATOR_RE: OnceLock<Regex> = OnceLock::new();
    static SERIES_PARENS_RE: OnceLock<Regex> = OnceLock::new();
    static SERIES_BOOK_RE: OnceLock<Regex> = OnceLock::new();
    static BITRATE_RE: OnceLock<Regex> = OnceLock::new();
    static YEAR_RE: OnceLock<Regex> = OnceLock::new();
    static TOKEN_SPLIT_RE: OnceLock<Regex> = OnceLock::new();

    let upper = raw.to_ascii_uppercase();
    let tokens: Vec<&str> = TOKEN_SPLIT_RE
        .get_or_init(|| Regex::new(r"[^A-Z0-9]+").expect("book token regex"))
        .split(&upper)
        .filter(|t| !t.is_empty())
        .collect();
    let has_tok = |needle: &str| tokens.iter().any(|t| *t == needle);

    let format = if has_tok("M4B") {
        BookFormat::M4b
    } else if has_tok("EPUB") {
        BookFormat::Epub
    } else if has_tok("AZW3") {
        BookFormat::Azw3
    } else if has_tok("MOBI") {
        BookFormat::Mobi
    } else if has_tok("PDF") {
        BookFormat::Pdf
    } else if has_tok("MP3") {
        BookFormat::Mp3
    } else if has_tok("FLAC") {
        BookFormat::Flac
    } else {
        BookFormat::Unknown
    };

    let is_audiobook = matches!(format, BookFormat::M4b | BookFormat::Mp3 | BookFormat::Flac)
        || has_tok("AUDIOBOOK")
        || has_tok("UNABRIDGED")
        || has_tok("ABRIDGED");

    let unabridged = if has_tok("UNABRIDGED") {
        Some(true)
    } else if has_tok("ABRIDGED") {
        Some(false)
    } else {
        None
    };

    let narrator = CURLY_NARRATOR_RE
        .get_or_init(|| Regex::new(r"\{([^}]{2,80})\}").expect("curly narrator regex"))
        .captures(raw)
        .and_then(|c| clean_meta_opt(c.get(1)?.as_str()))
        .or_else(|| {
            TAGGED_NARRATOR_RE
                .get_or_init(|| {
                    Regex::new(r"(?i)[\[(]\s*narrator\s*:\s*([^\]\)]{2,80})[\])]")
                        .expect("tagged narrator regex")
                })
                .captures(raw)
                .and_then(|c| clean_meta_opt(c.get(1)?.as_str()))
        })
        .or_else(|| {
            READ_BY_NARRATOR_RE
                .get_or_init(|| {
                    Regex::new(
                        r"(?i)\b(?:narrated|read)\s+by\s+([A-Za-z][A-Za-z .'-]{1,60}?)(?:\s*(?:[\[(\{]|,|\b(?:unabridged|abridged|m4b|mp3|kbps)\b|\.m4b|\.mp3|$))",
                    )
                    .expect("read by narrator regex")
                })
                .captures(raw)
                .and_then(|c| clean_meta_opt(c.get(1)?.as_str()))
        });

    let (series, series_index) = SERIES_PARENS_RE
        .get_or_init(|| {
            Regex::new(r"[\[(]\s*([A-Za-z0-9][A-Za-z0-9 '&:-]{1,60}?)\s*#\s*(\d+(?:\.\d+)?)\s*[\])]")
                .expect("series parens regex")
        })
        .captures(raw)
        .map(|c| {
            (
                c.get(1).and_then(|m| clean_meta_opt(m.as_str())),
                c.get(2).map(|m| m.as_str().to_string()),
            )
        })
        .or_else(|| {
            SERIES_BOOK_RE
                .get_or_init(|| {
                    Regex::new(
                        r"(?i)[\[(]\s*([A-Za-z0-9][A-Za-z0-9 '&:-]{1,60}?)[,\s]+(?:book|vol(?:ume)?)\s*#?\s*(\d+(?:\.\d+)?)\s*[\])]",
                    )
                    .expect("series book regex")
                })
                .captures(raw)
                .map(|c| {
                    (
                        c.get(1).and_then(|m| clean_meta_opt(m.as_str())),
                        c.get(2).map(|m| m.as_str().to_string()),
                    )
                })
        })
        .unwrap_or((None, None));

    let bitrate_kbps = BITRATE_RE
        .get_or_init(|| Regex::new(r"(?i)\b(\d{2,3})\s*kbps\b").expect("book bitrate regex"))
        .captures(raw)
        .and_then(|c| c.get(1)?.as_str().parse::<u16>().ok());

    let year = YEAR_RE
        .get_or_init(|| Regex::new(r"\b(19\d{2}|20\d{2})\b").expect("book year regex"))
        .captures(raw)
        .and_then(|c| c.get(1)?.as_str().parse::<u16>().ok());

    let stripped = strip_trailing_release_tags(raw);
    let (author, title) = if let Some((left, right)) = stripped.split_once(" - ") {
        (clean_meta_opt(left), clean_meta_opt(right))
    } else if let Some(idx) = stripped.to_ascii_lowercase().find(" by ") {
        let t = clean_meta_opt(&stripped[..idx]);
        let a = clean_meta_opt(&stripped[idx + 4..]);
        (a, t)
    } else {
        (None, clean_meta_opt(&stripped))
    };

    BookReleaseMeta {
        format,
        is_audiobook,
        author,
        title,
        series,
        series_index,
        unabridged,
        narrator,
        bitrate_kbps,
        year,
    }
}

fn clean_meta_opt(s: &str) -> Option<String> {
    let trimmed = s
        .trim()
        .trim_matches(|c: char| matches!(c, '-' | '_' | '.' | ',' | ':'))
        .trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn strip_trailing_release_tags(raw: &str) -> String {
    static STRIP_TAGS_RE: OnceLock<Regex> = OnceLock::new();
    let no_ext = raw
        .trim()
        .trim_end_matches(|c: char| c == ' ')
        .rsplit_once('.')
        .and_then(|(stem, ext)| {
            if matches!(
                ext.to_ascii_lowercase().as_str(),
                "epub" | "azw3" | "mobi" | "pdf" | "m4b" | "mp3" | "flac"
            ) {
                Some(stem)
            } else {
                None
            }
        })
        .unwrap_or(raw);
    STRIP_TAGS_RE
        .get_or_init(|| {
            Regex::new(
                r"(?i)(?:\s*(?:\[[^\]]*\]|\([^)]*\)|\{[^}]*\}|\b(?:narrated|read)\s+by\b.*))+$",
            )
            .expect("strip book tags regex")
        })
        .replace_all(no_ext, "")
        .trim()
        .to_string()
}

/// Chaptarr domain unifying Ebooks (EPUB/AZW3) and Audiobooks (M4B/chapters),
/// cleanly superseding the retired upstream Readarr project.
pub struct ChaptarrDomain;

impl ChaptarrDomain {
    pub fn parse_book_release_meta(raw: &str) -> BookReleaseMeta {
        parse_book_release_meta(raw)
    }
}

impl ArrCatalogDomain for ChaptarrDomain {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaBooks)
            .expect("chaptarr metadata registered")
    }

    fn build_search_queries(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        ids: &[ExternalIdRef],
    ) -> Vec<SearchQuery> {
        let is_audiobook = item.kind == MediaKind::Audiobook;
        let isbn_or_asin = ids
            .iter()
            .find(|e| matches!(e.scheme, ExternalIdScheme::Isbn13 | ExternalIdScheme::Asin))
            .map(|e| e.value.clone());
        let edition_title = node
            .map(|n| format!("{} {}", item.title, n.title))
            .unwrap_or_else(|| item.title.clone());
        let mut queries = vec![SearchQuery {
            text: Some(edition_title),
            kind: Some(item.kind),
            categories: if is_audiobook {
                vec![3030]
            } else {
                vec![7000, 7020]
            },
            ..Default::default()
        }];
        if let Some(id_val) = isbn_or_asin {
            queries.push(SearchQuery {
                text: Some(id_val),
                kind: Some(item.kind),
                categories: if is_audiobook {
                    vec![3030]
                } else {
                    vec![7000, 7020]
                },
                ..Default::default()
            });
        }
        queries
    }

    fn evaluate_candidate(
        &self,
        release_title: &str,
        profile: &str,
        item: &CatalogItem,
    ) -> DomainScoreResult {
        let eff_profile = if profile == "default" {
            if item.kind == MediaKind::Audiobook {
                "audiobook-m4b"
            } else {
                "ebook-epub"
            }
        } else {
            profile
        };
        let eval = evaluate_release(release_title, &QualityProfile::preset(eff_profile));
        let mut reasons = eval.reject_reasons;
        for hit in eval.hits {
            reasons.push(format!("{}: {:+}", hit.name, hit.score));
        }
        DomainScoreResult {
            accepted: eval.accepted,
            total_score: eval.total_score,
            cutoff_met: eval.meets_cutoff,
            quality_label: eval.parsed.quality_label,
            reasons,
        }
    }

    fn plan_import_path(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        source_path: &Path,
        _quality_label: &str,
    ) -> PathBuf {
        let author = item
            .metadata_json
            .get("author")
            .and_then(|v| v.as_str())
            .map(sanitize_path_segment)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sanitize_path_segment(&item.title));
        let work = sanitize_path_segment(&item.title);
        let narrator_suffix = node
            .and_then(|n| n.domain_meta.get("narrator"))
            .and_then(|v| v.as_str())
            .map(|nar| format!(" {{{}}}", sanitize_path_segment(nar)))
            .unwrap_or_default();
        let default_ext = if item.kind == MediaKind::Audiobook {
            "m4b"
        } else {
            "epub"
        };
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or(default_ext);
        item.root_path
            .join(author)
            .join(&work)
            .join(format!("{work}{narrator_suffix}.{ext}"))
    }

    fn release_gate(&self, _item: &CatalogItem, _node: Option<&CatalogNode>) -> ReleaseGateStatus {
        ReleaseGateStatus::Available
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::CatalogNodeKind;

    #[test]
    fn parses_ebook_formats_author_and_series_metadata() {
        let epub = parse_book_release_meta(
            "Brandon Sanderson - The Way of Kings (The Stormlight Archive #1) (2010) [EPUB].epub",
        );
        assert_eq!(epub.format, BookFormat::Epub);
        assert!(!epub.is_audiobook);
        assert_eq!(epub.author.as_deref(), Some("Brandon Sanderson"));
        assert_eq!(epub.series.as_deref(), Some("The Stormlight Archive"));
        assert_eq!(epub.series_index.as_deref(), Some("1"));
        assert_eq!(epub.year, Some(2010));

        let azw3 =
            parse_book_release_meta("Frank Herbert - Dune (Dune Chronicles, Book 1) [AZW3].azw3");
        assert_eq!(azw3.format, BookFormat::Azw3);
        assert_eq!(azw3.series.as_deref(), Some("Dune Chronicles"));
        assert_eq!(azw3.series_index.as_deref(), Some("1"));

        let pdf = ChaptarrDomain::parse_book_release_meta(
            "Designing Data-Intensive Applications by Martin Kleppmann (2017) [PDF].pdf",
        );
        assert_eq!(pdf.format, BookFormat::Pdf);
        assert_eq!(pdf.author.as_deref(), Some("Martin Kleppmann"));
        assert_eq!(
            pdf.title.as_deref(),
            Some("Designing Data-Intensive Applications")
        );
        assert_eq!(pdf.year, Some(2017));
    }

    #[test]
    fn parses_audiobook_unabridged_narrator_and_bitrate() {
        let m4b = parse_book_release_meta(
            "Andy Weir - Project Hail Mary (2021) Narrated by Ray Porter [Unabridged] [128kbps].m4b",
        );
        assert_eq!(m4b.format, BookFormat::M4b);
        assert!(m4b.is_audiobook);
        assert_eq!(m4b.author.as_deref(), Some("Andy Weir"));
        assert_eq!(m4b.narrator.as_deref(), Some("Ray Porter"));
        assert_eq!(m4b.unabridged, Some(true));
        assert_eq!(m4b.bitrate_kbps, Some(128));
        assert_eq!(m4b.year, Some(2021));

        let mp3 = parse_book_release_meta(
            "Joe Abercrombie - Before They Are Hanged (The First Law #2.5) {Steven Pacey} [Abridged] [MP3 64kbps]",
        );
        assert_eq!(mp3.format, BookFormat::Mp3);
        assert!(mp3.is_audiobook);
        assert_eq!(mp3.narrator.as_deref(), Some("Steven Pacey"));
        assert_eq!(mp3.unabridged, Some(false));
        assert_eq!(mp3.series.as_deref(), Some("The First Law"));
        assert_eq!(mp3.series_index.as_deref(), Some("2.5"));
        assert_eq!(mp3.bitrate_kbps, Some(64));
    }

    #[test]
    fn chaptarr_domain_plans_narrator_layout_and_isbn_queries() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "ab-1".into(),
            kind: MediaKind::Audiobook,
            title: "Project Hail Mary".into(),
            year: Some(2021),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/books"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({ "author": "Andy Weir" }),
            created_at: now,
            updated_at: now,
        };
        let node = CatalogNode {
            id: "ed-1".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "Audible".into(),
            monitored: true,
            air_or_release_at: None,
            status: monarr_core::NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "narrator": "Ray Porter" }),
            created_at: now,
            updated_at: now,
        };
        let queries = ChaptarrDomain.build_search_queries(
            &item,
            Some(&node),
            &[ExternalIdRef {
                catalog_item_id: item.id.clone(),
                scheme: ExternalIdScheme::Asin,
                value: "B08G9PRS1K".into(),
            }],
        );
        assert_eq!(queries.len(), 2);
        assert_eq!(queries[1].text.as_deref(), Some("B08G9PRS1K"));
        let path =
            ChaptarrDomain.plan_import_path(&item, Some(&node), Path::new("book.m4b"), "M4B");
        assert_eq!(
            path,
            PathBuf::from("/books/Andy Weir/Project Hail Mary/Project Hail Mary {Ray Porter}.m4b")
        );
    }
}
