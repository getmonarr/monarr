use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use async_trait::async_trait;
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, ExternalIdRef,
    MediaKind, Module, ModuleId, ReleaseGateStatus, Result, SearchQuery,
};
use monarr_db::Database;
use monarr_scoring::{evaluate_release, QualityProfile};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tokio_util::sync::CancellationToken;
use tracing::debug;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MangaReleaseMeta {
    pub series: String,
    pub volume: Option<u32>,
    pub chapter: Option<f32>,
    pub chapter_range: Option<(u32, u32)>,
    pub is_oneshot: bool,
    pub is_tankobon: bool,
    pub format: Option<String>,
    pub scanlator_or_publisher: Option<String>,
    pub year: Option<u16>,
}

/// Parse manga release titles/filenames into series, volume, chapter / chapter range,
/// oneshot/tankobon classification, archive format, and scanlator/publisher tag.
pub fn parse_manga_release_meta(raw: &str) -> MangaReleaseMeta {
    static VOL_RE: OnceLock<Regex> = OnceLock::new();
    static CH_RANGE_RE: OnceLock<Regex> = OnceLock::new();
    static CH_RE: OnceLock<Regex> = OnceLock::new();
    static YEAR_RE: OnceLock<Regex> = OnceLock::new();
    static EXT_RE: OnceLock<Regex> = OnceLock::new();
    static BRACKET_TAG_RE: OnceLock<Regex> = OnceLock::new();
    static SERIES_STRIP_RE: OnceLock<Regex> = OnceLock::new();

    let format = EXT_RE
        .get_or_init(|| Regex::new(r"(?i)\.(cbz|cbr|cb7|epub|pdf)$").expect("manga ext regex"))
        .captures(raw.trim())
        .map(|c| c.get(1).expect("ext").as_str().to_ascii_uppercase())
        .or_else(|| {
            let up = raw.to_ascii_uppercase();
            ["CBZ", "CBR", "CB7", "EPUB", "PDF"]
                .into_iter()
                .find(|ext| {
                    up.split(|c: char| !c.is_ascii_alphanumeric())
                        .any(|t| t == *ext)
                })
                .map(str::to_string)
        });

    let upper = raw.to_ascii_uppercase();
    let is_oneshot =
        upper.contains("ONESHOT") || upper.contains("ONE-SHOT") || upper.contains("ONE SHOT");

    let volume = VOL_RE
        .get_or_init(|| {
            Regex::new(r"(?i)\b(?:vol(?:ume)?\.?\s*|v)0*(\d{1,3})\b").expect("manga vol regex")
        })
        .captures(raw)
        .and_then(|c| c.get(1)?.as_str().parse::<u32>().ok());

    let chapter_range = CH_RANGE_RE
        .get_or_init(|| {
            Regex::new(r"(?i)\b(?:ch(?:apters?)?\.?\s*|c)0*(\d{1,4})\s*[-–]\s*0*(\d{1,4})\b")
                .expect("manga ch range regex")
        })
        .captures(raw)
        .and_then(|c| {
            let start = c.get(1)?.as_str().parse::<u32>().ok()?;
            let end = c.get(2)?.as_str().parse::<u32>().ok()?;
            (end >= start).then_some((start, end))
        });

    let chapter = if chapter_range.is_some() {
        None
    } else {
        CH_RE
            .get_or_init(|| {
                Regex::new(
                    r"(?i)(?:\b(?:ch(?:apter)?\.?\s*|c)0*(\d{1,4}(?:\.\d+)?)|#\s*0*(\d{1,4}(?:\.\d+)?))\b",
                )
                .expect("manga chapter regex")
            })
            .captures(raw)
            .and_then(|c| c.get(1).or_else(|| c.get(2)))
            .and_then(|m| m.as_str().parse::<f32>().ok())
    };

    let year = YEAR_RE
        .get_or_init(|| Regex::new(r"\b(19\d{2}|20\d{2})\b").expect("manga year regex"))
        .captures(raw)
        .and_then(|c| c.get(1)?.as_str().parse::<u16>().ok());

    let scanlator_or_publisher = BRACKET_TAG_RE
        .get_or_init(|| Regex::new(r"\[([^\]]{2,40})\]").expect("manga bracket tag regex"))
        .captures_iter(raw)
        .filter_map(|c| {
            let tag = c.get(1)?.as_str().trim();
            let up = tag.to_ascii_uppercase();
            if matches!(up.as_str(), "CBZ" | "CBR" | "EPUB" | "PDF" | "DIGITAL") {
                None
            } else {
                Some(tag.to_string())
            }
        })
        .last();

    let is_tankobon = upper.contains("TANKOBON")
        || (volume.is_some() && chapter.is_none() && chapter_range.is_none() && !is_oneshot);

    let series_raw = SERIES_STRIP_RE
        .get_or_init(|| {
            Regex::new(
                r"(?i)(?:\s+(?:vol(?:ume)?\.?\s*\d+|v\d+|ch(?:apters?)?\.?\s*\d+|c\d+|one-?shot|tankobon|#\d+).*|\s*[\[(].*|\.[a-z0-9]{2,4})$",
            )
            .expect("manga series strip regex")
        })
        .replace(raw.trim(), "");
    let series = series_raw
        .trim()
        .trim_matches(|c: char| matches!(c, '-' | '_' | '.'))
        .trim()
        .to_string();

    MangaReleaseMeta {
        series,
        volume,
        chapter,
        chapter_range,
        is_oneshot,
        is_tankobon,
        format,
        scanlator_or_publisher,
        year,
    }
}

pub struct KaizokuDomain;

impl KaizokuDomain {
    pub fn parse_manga_release_meta(raw: &str) -> MangaReleaseMeta {
        parse_manga_release_meta(raw)
    }
}

impl ArrCatalogDomain for KaizokuDomain {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaManga)
            .expect("kaizoku metadata registered")
    }

    fn build_search_queries(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        _ids: &[ExternalIdRef],
    ) -> Vec<SearchQuery> {
        let text = match node.and_then(|n| n.index_number) {
            Some(vol_or_ch) => format!("{} v{vol_or_ch:02}", item.title),
            None => item.title.clone(),
        };
        vec![SearchQuery {
            text: Some(text),
            kind: Some(MediaKind::Manga),
            categories: vec![7030],
            ..Default::default()
        }]
    }

    fn evaluate_candidate(
        &self,
        release_title: &str,
        profile: &str,
        _item: &CatalogItem,
    ) -> DomainScoreResult {
        let eff = if profile == "default" {
            "manga-cbz"
        } else {
            profile
        };
        let eval = evaluate_release(release_title, &QualityProfile::preset(eff));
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
        let title = sanitize_path_segment(&item.title);
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("cbz");
        let num = node.and_then(|n| n.index_number).unwrap_or(1);
        item.root_path
            .join(&title)
            .join(format!("{title} - v{num:02}.{ext}"))
    }

    fn release_gate(&self, _item: &CatalogItem, _node: Option<&CatalogNode>) -> ReleaseGateStatus {
        ReleaseGateStatus::Available
    }
}

pub struct MangaMediaModule {
    db: Database,
}

impl MangaMediaModule {
    pub fn new(db: Database) -> Self {
        Self { db }
    }
}

#[async_trait]
impl Module for MangaMediaModule {
    fn id(&self) -> ModuleId {
        ModuleId::MediaManga
    }

    fn display_name(&self) -> &'static str {
        "Manga Manager (Kaizoku)"
    }

    fn description(&self) -> &'static str {
        "Series/Volume/Chapter manga acquisition with AniList/MAL/MangaDex IDs and CBZ packaging"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let count = self
            .db
            .list_catalog_items(Some(MediaKind::Manga))
            .await
            .map(|v| v.len())
            .unwrap_or(0);
        debug!(items = count, "manga module (kaizoku) active");
        cancel.cancelled().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn parses_manga_volumes_chapters_ranges_oneshots_and_tankobon() {
        let vol = parse_manga_release_meta("Chainsaw Man v01 (2020) (Digital) [LuCaZ].cbz");
        assert_eq!(vol.series, "Chainsaw Man");
        assert_eq!(vol.volume, Some(1));
        assert_eq!(vol.chapter, None);
        assert!(vol.is_tankobon);
        assert!(!vol.is_oneshot);
        assert_eq!(vol.format.as_deref(), Some("CBZ"));
        assert_eq!(vol.scanlator_or_publisher.as_deref(), Some("LuCaZ"));
        assert_eq!(vol.year, Some(2020));

        let ch = KaizokuDomain::parse_manga_release_meta("Jujutsu Kaisen Ch. 256.5 [TCB].cbz");
        assert_eq!(ch.series, "Jujutsu Kaisen");
        assert_eq!(ch.chapter, Some(256.5));
        assert!(!ch.is_tankobon);
        assert_eq!(ch.scanlator_or_publisher.as_deref(), Some("TCB"));

        let range = parse_manga_release_meta("Berserk Vol. 01 Ch. 001-008 [Digital].cbr");
        assert_eq!(range.series, "Berserk");
        assert_eq!(range.volume, Some(1));
        assert_eq!(range.chapter_range, Some((1, 8)));
        assert_eq!(range.chapter, None);
        assert_eq!(range.format.as_deref(), Some("CBR"));

        let oneshot =
            parse_manga_release_meta("Look Back (One-Shot) (2021) (Digital) [danke-Empire].cbz");
        assert_eq!(oneshot.series, "Look Back");
        assert!(oneshot.is_oneshot);
        assert!(!oneshot.is_tankobon);
        assert_eq!(
            oneshot.scanlator_or_publisher.as_deref(),
            Some("danke-Empire")
        );
    }

    #[test]
    fn kaizoku_domain_plans_volume_paths_and_queries() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "mg-1".into(),
            kind: MediaKind::Manga,
            title: "Vagabond".into(),
            year: Some(1998),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/manga"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let node = CatalogNode {
            id: "mg-v12".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Edition,
            index_number: Some(12),
            secondary_index: None,
            title: "Vol 12".into(),
            monitored: true,
            air_or_release_at: None,
            status: monarr_core::NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let queries = KaizokuDomain.build_search_queries(&item, Some(&node), &[]);
        assert_eq!(queries[0].text.as_deref(), Some("Vagabond v12"));
        let path = KaizokuDomain.plan_import_path(&item, Some(&node), Path::new("v12.cbz"), "CBZ");
        assert_eq!(path, PathBuf::from("/manga/Vagabond/Vagabond - v12.cbz"));
    }
}
