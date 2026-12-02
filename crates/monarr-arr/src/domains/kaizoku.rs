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

pub struct KaizokuDomain;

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
