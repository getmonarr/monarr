use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, ExternalIdRef,
    ExternalIdScheme, MediaKind, ModuleId, ReleaseGateStatus, SearchQuery,
};
use monarr_scoring::{evaluate_release, QualityProfile};
use std::path::{Path, PathBuf};

/// Chaptarr domain unifying Ebooks (EPUB/AZW3) and Audiobooks (M4B/chapters),
/// cleanly superseding the retired upstream Readarr project.
pub struct ChaptarrDomain;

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
