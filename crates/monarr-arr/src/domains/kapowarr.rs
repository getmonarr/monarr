use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use async_trait::async_trait;
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, ExternalIdRef,
    MediaKind, Module, ModuleId, ReleaseGateStatus, Result, SearchQuery,
};
use monarr_db::Database;
use monarr_scoring::{evaluate_release, QualityProfile};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;
use tracing::debug;

pub struct KapowarrDomain;

impl KapowarrDomain {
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
