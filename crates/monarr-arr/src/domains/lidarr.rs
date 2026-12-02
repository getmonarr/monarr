use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, ExternalIdRef,
    ExternalIdScheme, MediaKind, ModuleId, ReleaseGateStatus, SearchQuery,
};
use monarr_scoring::{evaluate_release, QualityProfile};
use std::path::{Path, PathBuf};

pub struct LidarrDomain;

impl ArrCatalogDomain for LidarrDomain {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaMusic)
            .expect("lidarr metadata registered")
    }

    fn build_search_queries(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        ids: &[ExternalIdRef],
    ) -> Vec<SearchQuery> {
        let mb_id = ids
            .iter()
            .find(|e| {
                matches!(
                    e.scheme,
                    ExternalIdScheme::MusicBrainzReleaseGroup | ExternalIdScheme::MusicBrainzArtist
                )
            })
            .map(|e| e.value.clone());
        let text = match node {
            Some(album) => format!("{} {}", item.title, album.title),
            None => match item.year {
                Some(y) => format!("{} {y}", item.title),
                None => item.title.clone(),
            },
        };
        let mut q = SearchQuery {
            text: Some(text),
            kind: Some(MediaKind::Music),
            categories: vec![3000, 3010, 3040],
            ..Default::default()
        };
        if let Some(mb) = mb_id {
            q.text = Some(format!("{} {}", q.text.unwrap_or_default(), mb));
        }
        vec![q]
    }

    fn evaluate_candidate(
        &self,
        release_title: &str,
        profile: &str,
        _item: &CatalogItem,
    ) -> DomainScoreResult {
        let eff_profile = if profile == "default" {
            "lossless-flac"
        } else {
            profile
        };
        let eval = evaluate_release(release_title, &QualityProfile::preset(eff_profile));
        let mut reasons = eval.reject_reasons;
        if eval.parsed.is_lossless_audio {
            reasons.push("lossless audio verified".to_string());
        }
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
        let artist = sanitize_path_segment(&item.title);
        let album_folder = match (node, item.year) {
            (Some(n), Some(y)) => format!("{} ({y})", sanitize_path_segment(&n.title)),
            (Some(n), None) => sanitize_path_segment(&n.title),
            (None, Some(y)) => format!("{artist} ({y})"),
            (None, None) => "Singles".to_string(),
        };
        let fname = source_path
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_else(|| "01 - Track.flac".to_string());
        item.root_path.join(&artist).join(album_folder).join(fname)
    }

    fn release_gate(&self, _item: &CatalogItem, _node: Option<&CatalogNode>) -> ReleaseGateStatus {
        ReleaseGateStatus::Available
    }
}
