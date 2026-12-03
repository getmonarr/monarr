use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use async_trait::async_trait;
use monarr_core::config::AdultDomainConfig;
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
pub struct AdultSceneMeta {
    pub studio: Option<String>,
    pub release_date: Option<String>,
    pub performers: Vec<String>,
    pub scene_title: Option<String>,
    pub resolution: Option<String>,
    pub codec: Option<String>,
    pub container: Option<String>,
    pub is_vr: bool,
}

/// Parse adult scene release titles/filenames into studio, `YYYY-MM-DD` release date,
/// performer list, optional scene title, resolution, codec, container, and VR flag.
pub fn parse_adult_scene_meta(raw: &str) -> AdultSceneMeta {
    static DATE_4Y_RE: OnceLock<Regex> = OnceLock::new();
    static DATE_2Y_RE: OnceLock<Regex> = OnceLock::new();
    static RES_RE: OnceLock<Regex> = OnceLock::new();
    static EXT_RE: OnceLock<Regex> = OnceLock::new();
    static TAIL_TECH_RE: OnceLock<Regex> = OnceLock::new();
    static SPLIT_PERF_RE: OnceLock<Regex> = OnceLock::new();
    static TOKEN_SPLIT_RE: OnceLock<Regex> = OnceLock::new();

    let upper = raw.to_ascii_uppercase();
    let tokens: Vec<&str> = TOKEN_SPLIT_RE
        .get_or_init(|| Regex::new(r"[^A-Z0-9]+").expect("adult token regex"))
        .split(&upper)
        .filter(|t| !t.is_empty())
        .collect();
    let has_tok = |needle: &str| tokens.iter().any(|t| *t == needle);

    let resolution = RES_RE
        .get_or_init(|| Regex::new(r"(?i)\b(2160p|1080p|720p|480p|4k)\b").expect("adult res regex"))
        .captures(raw)
        .map(|c| {
            let v = c.get(1).expect("res").as_str().to_ascii_lowercase();
            if v == "4k" {
                "2160p".to_string()
            } else {
                v
            }
        });

    let codec = if has_tok("HEVC") || has_tok("X265") || has_tok("H265") {
        Some("HEVC".to_string())
    } else if has_tok("X264") || has_tok("H264") {
        Some("H264".to_string())
    } else if has_tok("AV1") {
        Some("AV1".to_string())
    } else {
        None
    };

    let container = EXT_RE
        .get_or_init(|| Regex::new(r"(?i)\.(mp4|mkv|wmv|mov)$").expect("adult ext regex"))
        .captures(raw.trim())
        .map(|c| c.get(1).expect("ext").as_str().to_ascii_uppercase())
        .or_else(|| {
            ["MP4", "MKV", "WMV", "MOV"]
                .into_iter()
                .find(|c| has_tok(c))
                .map(str::to_string)
        });

    let is_vr = has_tok("VR")
        || has_tok("VR180")
        || has_tok("180")
        || has_tok("360")
        || has_tok("SBS")
        || has_tok("OCULUS");

    let date_match = DATE_4Y_RE
        .get_or_init(|| {
            Regex::new(r"\b((?:19|20)\d{2})[.\-_](\d{2})[.\-_](\d{2})\b")
                .expect("adult 4y date regex")
        })
        .captures(raw)
        .and_then(|c| {
            let full = c.get(0)?;
            let y: u16 = c.get(1)?.as_str().parse().ok()?;
            let m: u8 = c.get(2)?.as_str().parse().ok()?;
            let d: u8 = c.get(3)?.as_str().parse().ok()?;
            ((1..=12).contains(&m) && (1..=31).contains(&d))
                .then(|| (full.start(), full.end(), format!("{y:04}-{m:02}-{d:02}")))
        })
        .or_else(|| {
            DATE_2Y_RE
                .get_or_init(|| {
                    Regex::new(r"\b(\d{2})[.\-_](\d{2})[.\-_](\d{2})\b")
                        .expect("adult 2y date regex")
                })
                .captures(raw)
                .and_then(|c| {
                    let full = c.get(0)?;
                    let yy: u16 = c.get(1)?.as_str().parse().ok()?;
                    let m: u8 = c.get(2)?.as_str().parse().ok()?;
                    let d: u8 = c.get(3)?.as_str().parse().ok()?;
                    ((1..=12).contains(&m) && (1..=31).contains(&d)).then(|| {
                        (
                            full.start(),
                            full.end(),
                            format!("{:04}-{m:02}-{d:02}", 2000 + yy),
                        )
                    })
                })
        });

    let (studio, release_date, after_date) = match date_match {
        Some((start, end, iso)) => {
            let left = raw[..start]
                .replace(['.', '_'], " ")
                .trim()
                .trim_matches('-')
                .trim()
                .to_string();
            let studio_opt = (!left.is_empty()).then_some(left);
            (studio_opt, Some(iso), raw[end..].trim())
        }
        None => (None, None, raw.trim()),
    };

    let without_ext = EXT_RE
        .get_or_init(|| Regex::new(r"(?i)\.(mp4|mkv|wmv|mov)$").expect("adult ext regex"))
        .replace(after_date, "");
    let body = TAIL_TECH_RE
        .get_or_init(|| {
            Regex::new(
                r"(?i)(?:[\s._-]+(?:2160p|1080p|720p|480p|4k|vr180|vr|180|360|sbs|hevc|x265|h265|x264|h264|av1|mp4|mkv|wmv|web|webrip|xxx).*|\s*[\[(][^\]\)]*(?:2160p|1080p|720p|480p|4k|hevc|x264|x265|vr)[^\]\)]*[\])]|-[A-Za-z0-9]{2,12}$)",
            )
            .expect("adult tail tech regex")
        })
        .replace_all(without_ext.trim(), "");
    let cleaned_body = body
        .trim()
        .trim_matches(|c: char| matches!(c, '-' | '_' | '.' | ' '))
        .trim();

    let split_perf = |segment: &str| -> Vec<String> {
        SPLIT_PERF_RE
            .get_or_init(|| Regex::new(r"(?i)(?:\s+and\s+|\s*&\s*|\s*,\s*)").expect("perf split regex"))
            .split(&segment.replace(['.', '_'], " "))
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect()
    };

    let (performers, scene_title) = if let Some((perf_part, title_part)) = cleaned_body.split_once(" - ") {
        let perfs = split_perf(perf_part);
        let t = title_part
            .replace(['.', '_'], " ")
            .trim()
            .to_string();
        (perfs, (!t.is_empty()).then_some(t))
    } else if !cleaned_body.is_empty() {
        (split_perf(cleaned_body), None)
    } else {
        (Vec::new(), None)
    };

    AdultSceneMeta {
        studio,
        release_date,
        performers,
        scene_title,
        resolution,
        codec,
        container,
        is_vr,
    }
}

pub struct WhisparrDomain;

impl WhisparrDomain {
    pub fn parse_adult_scene_meta(raw: &str) -> AdultSceneMeta {
        parse_adult_scene_meta(raw)
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn parses_dot_and_dash_adult_scenes_and_vr_tags() {
        let dot = parse_adult_scene_meta(
            "BrazzersExxtra.2024.08.19.Jane.Doe.And.John.Smith.1080p.MP4-KTR",
        );
        assert_eq!(dot.studio.as_deref(), Some("BrazzersExxtra"));
        assert_eq!(dot.release_date.as_deref(), Some("2024-08-19"));
        assert_eq!(dot.performers, vec!["Jane Doe", "John Smith"]);
        assert_eq!(dot.resolution.as_deref(), Some("1080p"));
        assert_eq!(dot.container.as_deref(), Some("MP4"));
        assert!(!dot.is_vr);

        let dash = WhisparrDomain::parse_adult_scene_meta(
            "Vixen - 2025-01-10 - Alice Vega & Mia Fox - Golden Hour [2160p] [HEVC].mkv",
        );
        assert_eq!(dash.studio.as_deref(), Some("Vixen"));
        assert_eq!(dash.release_date.as_deref(), Some("2025-01-10"));
        assert_eq!(dash.performers, vec!["Alice Vega", "Mia Fox"]);
        assert_eq!(dash.scene_title.as_deref(), Some("Golden Hour"));
        assert_eq!(dash.resolution.as_deref(), Some("2160p"));
        assert_eq!(dash.codec.as_deref(), Some("HEVC"));
        assert_eq!(dash.container.as_deref(), Some("MKV"));

        let vr = parse_adult_scene_meta("SLR.24.11.02.Eva.Lovia.VR.180.4K.mp4");
        assert_eq!(vr.studio.as_deref(), Some("SLR"));
        assert_eq!(vr.release_date.as_deref(), Some("2024-11-02"));
        assert_eq!(vr.performers, vec!["Eva Lovia"]);
        assert_eq!(vr.resolution.as_deref(), Some("2160p"));
        assert!(vr.is_vr);
    }

    #[test]
    fn whisparr_enforces_root_isolation_and_privacy_gate() {
        let cfg = AdultDomainConfig::default();
        let non_adult = vec![
            PathBuf::from("/media/tv"),
            PathBuf::from("/media/movies"),
        ];
        assert!(WhisparrDomain::validate_isolated_root(
            &cfg,
            Path::new("/media/private-adult"),
            &non_adult
        ));
        assert!(!WhisparrDomain::validate_isolated_root(
            &cfg,
            Path::new("/media/movies"),
            &non_adult
        ));

        let mut exposed_cfg = cfg.clone();
        exposed_cfg.hide_from_global_search = false;
        assert!(!WhisparrDomain::validate_isolated_root(
            &exposed_cfg,
            Path::new("/media/private-adult"),
            &non_adult
        ));

        let now = Utc::now();
        let blocked_item = CatalogItem {
            id: "ad-1".into(),
            kind: MediaKind::Adult,
            title: "Scene".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/media/private-adult"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({ "privacy_blocked": true }),
            created_at: now,
            updated_at: now,
        };
        assert!(matches!(
            WhisparrDomain.release_gate(&blocked_item, None),
            ReleaseGateStatus::Blocked { .. }
        ));
    }
}
