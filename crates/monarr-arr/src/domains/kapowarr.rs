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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComicReleaseMeta {
    pub series: String,
    pub issue_number: Option<String>,
    pub issue_int: Option<i32>,
    pub volume: Option<u32>,
    pub year: Option<u16>,
    pub is_tpb: bool,
    pub is_omnibus: bool,
    pub is_annual: bool,
    pub covers_range: Option<(i32, i32)>,
    pub format: Option<String>,
    pub release_group: Option<String>,
}

/// Parse comic release titles/filenames into series, issue/volume numbers, TPB/Omnibus/Annual flags,
/// covered issue ranges, archive format, and release group.
pub fn parse_comic_release_meta(raw: &str) -> ComicReleaseMeta {
    static RANGE_RE: OnceLock<Regex> = OnceLock::new();
    static ISSUE_RE: OnceLock<Regex> = OnceLock::new();
    static VOL_RE: OnceLock<Regex> = OnceLock::new();
    static YEAR_RE: OnceLock<Regex> = OnceLock::new();
    static EXT_RE: OnceLock<Regex> = OnceLock::new();
    static PAREN_GROUP_RE: OnceLock<Regex> = OnceLock::new();
    static STRIP_SERIES_RE: OnceLock<Regex> = OnceLock::new();

    let format = EXT_RE
        .get_or_init(|| Regex::new(r"(?i)\.(cbz|cbr|cb7|pdf)$").expect("comic ext regex"))
        .captures(raw.trim())
        .map(|c| c.get(1).expect("ext group").as_str().to_ascii_uppercase())
        .or_else(|| {
            let up = raw.to_ascii_uppercase();
            ["CBZ", "CBR", "CB7", "PDF"]
                .into_iter()
                .find(|ext| {
                    up.split(|c: char| !c.is_ascii_alphanumeric())
                        .any(|t| t == *ext)
                })
                .map(str::to_string)
        });

    let upper = raw.to_ascii_uppercase();
    let is_tpb = upper.contains("TPB") || upper.contains("TRADE PAPERBACK");
    let is_omnibus = upper.contains("OMNIBUS");
    let is_annual = upper.contains("ANNUAL");

    let covers_range = RANGE_RE
        .get_or_init(|| {
            Regex::new(r"(?i)(?:#|issues?\s*)?0*(\d{1,4})\s*[-–]\s*#?0*(\d{1,4})")
                .expect("comic range regex")
        })
        .captures(raw)
        .and_then(|c| {
            let start = c.get(1)?.as_str().parse::<i32>().ok()?;
            let end = c.get(2)?.as_str().parse::<i32>().ok()?;
            // Avoid mistaking (2020-2024) year spans unless explicit # or issue prefix,
            // or start < 1900.
            if end >= start && !(start >= 1900 && end <= 2100 && !c.get(0)?.as_str().contains('#'))
            {
                Some((start, end))
            } else {
                None
            }
        });

    let volume = VOL_RE
        .get_or_init(|| {
            Regex::new(r"(?i)\b(?:vol(?:ume)?\.?|v)\s*0*(\d{1,3})\b").expect("comic vol regex")
        })
        .captures(raw)
        .and_then(|c| c.get(1)?.as_str().parse::<u32>().ok());

    let issue_number = if covers_range.is_some() {
        None
    } else {
        ISSUE_RE
            .get_or_init(|| {
                Regex::new(
                    r"(?i)(?:#\s*0*(\d+(?:\.\d+)?)|\bissue\s*#?\s*0*(\d+(?:\.\d+)?)|\s0*(\d{3,4})\s*(?:\(|\[|\.cb|$))",
                )
                .expect("comic issue regex")
            })
            .captures(raw)
            .and_then(|c| c.get(1).or_else(|| c.get(2)).or_else(|| c.get(3)))
            .map(|m| m.as_str().to_string())
    };
    let issue_int = issue_number
        .as_deref()
        .and_then(|s| s.split('.').next()?.parse::<i32>().ok());

    let year = YEAR_RE
        .get_or_init(|| Regex::new(r"\b(19\d{2}|20\d{2})\b").expect("comic year regex"))
        .captures(raw)
        .and_then(|c| c.get(1)?.as_str().parse::<u16>().ok());

    let release_group = PAREN_GROUP_RE
        .get_or_init(|| {
            Regex::new(r"[\[(]([^\]\)]{2,40})[\])]\s*(?:\.[a-z0-9]{2,4})?$")
                .expect("comic group regex")
        })
        .captures(raw.trim())
        .map(|c| c.get(1).expect("group").as_str().trim().to_string())
        .filter(|g| !g.chars().all(|c| c.is_ascii_digit()));

    let series_raw = STRIP_SERIES_RE
        .get_or_init(|| {
            Regex::new(
                r"(?i)(?:\s+(?:tpb|omnibus|annual|vol(?:ume)?\.?\s*\d+|v\d+|#\d+|\d{3,4}(?:\s|$)).*|\s*[\[(].*|\.[a-z0-9]{2,4})$",
            )
            .expect("comic series strip regex")
        })
        .replace(raw.trim(), "");
    let series = series_raw
        .trim()
        .trim_matches(|c: char| matches!(c, '-' | '_' | '.'))
        .trim()
        .to_string();

    ComicReleaseMeta {
        series,
        issue_number,
        issue_int,
        volume,
        year,
        is_tpb,
        is_omnibus,
        is_annual,
        covers_range,
        format,
        release_group,
    }
}

pub struct KapowarrDomain;

impl KapowarrDomain {
    pub fn parse_comic_release_meta(raw: &str) -> ComicReleaseMeta {
        parse_comic_release_meta(raw)
    }

    /// Deduplicate single-issue grabs when a collected TPB/Omnibus covers issues `start..=end`.
    pub fn covered_issue_numbers(nodes: &[CatalogNode]) -> Vec<i32> {
        let mut covered = Vec::new();
        for n in nodes {
            if let (Some(start), Some(end)) = (
                n.domain_meta.get("covers_start").and_then(|v| v.as_i64()),
                n.domain_meta.get("covers_end").and_then(|v| v.as_i64()),
            ) {
                for issue in start..=end {
                    let i = issue as i32;
                    if !covered.contains(&i) {
                        covered.push(i);
                    }
                }
            }
        }
        covered.sort();
        covered
    }

    /// Generate a ComicInfo.xml sidecar/archive descriptor for CBZ readers (Kavita/Komga).
    pub fn render_comic_info_xml(
        item: &CatalogItem,
        issue_number: i32,
        story_arc: Option<&str>,
    ) -> String {
        let title = escape_xml(&item.title);
        let year = item
            .year
            .map(|y| format!("  <Year>{y}</Year>\n"))
            .unwrap_or_default();
        let arc = story_arc
            .map(|a| format!("  <StoryArc>{}</StoryArc>\n", escape_xml(a)))
            .unwrap_or_default();
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<ComicInfo>\n  <Series>{title}</Series>\n  <Number>{issue_number}</Number>\n{year}{arc}</ComicInfo>\n"
        )
    }
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

impl ArrCatalogDomain for KapowarrDomain {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaComics)
            .expect("kapowarr metadata registered")
    }

    fn build_search_queries(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        _ids: &[ExternalIdRef],
    ) -> Vec<SearchQuery> {
        let text = match node.and_then(|n| n.index_number) {
            Some(issue) => format!("{} #{issue:03}", item.title),
            None => item.title.clone(),
        };
        vec![SearchQuery {
            text: Some(text),
            kind: Some(MediaKind::Comic),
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
            "comics-cbz"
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
        let series = sanitize_path_segment(&item.title);
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("cbz");
        let issue = node.and_then(|n| n.index_number).unwrap_or(1);
        item.root_path
            .join(&series)
            .join(format!("{series} #{issue:03}.{ext}"))
    }

    fn release_gate(&self, _item: &CatalogItem, _node: Option<&CatalogNode>) -> ReleaseGateStatus {
        ReleaseGateStatus::Available
    }
}

pub struct ComicsMediaModule {
    db: Database,
}

impl ComicsMediaModule {
    pub fn new(db: Database) -> Self {
        Self { db }
    }
}

#[async_trait]
impl Module for ComicsMediaModule {
    fn id(&self) -> ModuleId {
        ModuleId::MediaComics
    }

    fn display_name(&self) -> &'static str {
        "Comics Manager (Kapowarr)"
    }

    fn description(&self) -> &'static str {
        "Volume/Issue & StoryArc comic management with TPB coverage dedup and CBZ ComicInfo.xml"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let count = self
            .db
            .list_catalog_items(Some(MediaKind::Comic))
            .await
            .map(|v| v.len())
            .unwrap_or(0);
        debug!(items = count, "comics module (kapowarr) active");
        cancel.cancelled().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::{CatalogNodeKind, NodeStatus};

    #[test]
    fn renders_comic_info_xml_with_proper_escaping() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "com-esc".into(),
            kind: MediaKind::Comic,
            title: "Tom & Jerry's <Great> \"Adventure\"".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/comics"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let xml = KapowarrDomain::render_comic_info_xml(&item, 7, Some("Arc <1> & 'More'"));
        assert!(xml.contains(
            "<Series>Tom &amp; Jerry&apos;s &lt;Great&gt; &quot;Adventure&quot;</Series>"
        ));
        assert!(xml.contains("<Number>7</Number>"));
        assert!(xml.contains("<Year>2024</Year>"));
        assert!(xml.contains("<StoryArc>Arc &lt;1&gt; &amp; &apos;More&apos;</StoryArc>"));
    }

    #[test]
    fn parses_comic_issues_volumes_tpb_ranges_and_annuals() {
        let issue = parse_comic_release_meta("Batman #042 (2024) (Digital) [Zone-Empire].cbz");
        assert_eq!(issue.series, "Batman");
        assert_eq!(issue.issue_number.as_deref(), Some("42"));
        assert_eq!(issue.issue_int, Some(42));
        assert_eq!(issue.year, Some(2024));
        assert_eq!(issue.format.as_deref(), Some("CBZ"));
        assert_eq!(issue.release_group.as_deref(), Some("Zone-Empire"));
        assert!(!issue.is_tpb && !issue.is_omnibus && !issue.is_annual);

        let vol = KapowarrDomain::parse_comic_release_meta("Saga Vol. 03 (2014).cbz");
        assert_eq!(vol.series, "Saga");
        assert_eq!(vol.volume, Some(3));
        assert_eq!(vol.year, Some(2014));
        assert_eq!(vol.format.as_deref(), Some("CBZ"));

        let tpb = parse_comic_release_meta("Invincible TPB #001-006 (2023).cbr");
        assert_eq!(tpb.series, "Invincible");
        assert!(tpb.is_tpb);
        assert_eq!(tpb.covers_range, Some((1, 6)));
        assert_eq!(tpb.format.as_deref(), Some("CBR"));

        let annual = parse_comic_release_meta("Spider-Man Annual #1 (2022) Omnibus");
        assert!(annual.is_annual);
        assert!(annual.is_omnibus);
        assert_eq!(annual.issue_int, Some(1));
    }

    #[test]
    fn covered_issue_numbers_dedups_and_sorts() {
        let now = Utc::now();
        let make_tpb = |id: &str, start: i64, end: i64| CatalogNode {
            id: id.into(),
            catalog_item_id: "com-1".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "TPB".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: serde_json::json!({ "covers_start": start, "covers_end": end }),
            created_at: now,
            updated_at: now,
        };
        let covered =
            KapowarrDomain::covered_issue_numbers(&[make_tpb("a", 4, 6), make_tpb("b", 1, 5)]);
        assert_eq!(covered, vec![1, 2, 3, 4, 5, 6]);
    }
}
