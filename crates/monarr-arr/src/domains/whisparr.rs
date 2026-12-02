use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use async_trait::async_trait;
use monarr_core::config::AdultDomainConfig;
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, ExternalIdRef,
    MediaKind, Module, ModuleId, ReleaseGateStatus, Result, SearchQuery,
};
use monarr_db::Database;
use monarr_scoring::{evaluate_release, QualityProfile};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;
use tracing::debug;

pub struct WhisparrDomain;

impl WhisparrDomain {
    /// Privacy isolation guard: prevents adult scenes from sharing non-adult root directories.
    pub fn validate_isolated_root(
        cfg: &AdultDomainConfig,
        item_root: &Path,
        non_adult_roots: &[PathBuf],
    ) -> bool {
        !non_adult_roots.iter().any(|r| item_root == r) && cfg.hide_from_global_search
    }
}

impl ArrCatalogDomain for WhisparrDomain {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaAdult)
            .expect("whisparr metadata registered")
    }

    fn build_search_queries(
        &self,
        item: &CatalogItem,
        _node: Option<&CatalogNode>,
        _ids: &[ExternalIdRef],
    ) -> Vec<SearchQuery> {
        vec![SearchQuery {
            text: Some(item.title.clone()),
            kind: Some(MediaKind::Adult),
            categories: vec![6000, 6040],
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
            "adult-hd"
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
        _node: Option<&CatalogNode>,
        source_path: &Path,
        quality_label: &str,
    ) -> PathBuf {
        let studio = item
            .metadata_json
            .get("studio")
            .and_then(|v| v.as_str())
            .map(sanitize_path_segment)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Scenes".to_string());
        let title = sanitize_path_segment(&item.title);
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp4");
        item.root_path
            .join(studio)
            .join(format!("{title} [{quality_label}].{ext}"))
    }

    fn release_gate(&self, item: &CatalogItem, _node: Option<&CatalogNode>) -> ReleaseGateStatus {
        if item
            .metadata_json
            .get("privacy_blocked")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return ReleaseGateStatus::Blocked {
                reason: "blocked by Whisparr privacy isolation policy".to_string(),
            };
        }
        ReleaseGateStatus::Available
    }
}

pub struct AdultMediaModule {
    db: Database,
    cfg: AdultDomainConfig,
}

impl AdultMediaModule {
    pub fn new(db: Database, cfg: AdultDomainConfig) -> Self {
        Self { db, cfg }
    }
}

#[async_trait]
impl Module for AdultMediaModule {
    fn id(&self) -> ModuleId {
        ModuleId::MediaAdult
    }

    fn display_name(&self) -> &'static str {
        "Adult Scene Manager (Whisparr)"
    }

    fn description(&self) -> &'static str {
        "Studio/Performer scene indexing with StashDB/TPDB federation and strict privacy isolation"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let count = self
            .db
            .list_catalog_items(Some(MediaKind::Adult))
            .await
            .map(|v| v.len())
            .unwrap_or(0);
        debug!(
            items = count,
            hide_global = self.cfg.hide_from_global_search,
            "whisparr module active"
        );
        cancel.cancelled().await;
        Ok(())
    }
}
