use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::{
    ArrModuleMeta, CatalogItem, MediaKind, ModuleId, MonarrError, PostImportProcessor, Result,
    SafetyVerdict, SubtitleTrackState,
};
use monarr_db::{Database, PostprocessJobRow};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleScanReport {
    pub scanned_files: usize,
    pub missing_count: usize,
    pub items: Vec<SubtitleFileStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleFileStatus {
    pub media_file_id: String,
    pub catalog_item_id: String,
    pub path: String,
    pub present: Vec<SubtitleTrackState>,
    pub missing_languages: Vec<String>,
}

/// Subtitle Manager (Bazarr) scanning sidecar `.srt`/`.ass`/`.vtt` tracks next to imported
/// video files and planning missing language acquisitions cleanly without touching video inodes.
#[derive(Clone)]
pub struct BazarrEngine {
    db: Database,
    languages: Vec<String>,
}

impl BazarrEngine {
    pub fn new(db: Database, languages: Vec<String>) -> Self {
        let langs = if languages.is_empty() {
            vec!["en".to_string()]
        } else {
            languages
        };
        Self {
            db,
            languages: langs,
        }
    }

    fn parse_sidecars_from_names(
        media_file_id: &str,
        stem: &str,
        file_names: &[String],
    ) -> Vec<SubtitleTrackState> {
        let mut tracks = Vec::new();
        for fname in file_names {
            let ext = Path::new(fname)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if !matches!(ext.as_str(), "srt" | "ass" | "vtt" | "sub") {
                continue;
            }
            if !fname.starts_with(stem) {
                continue;
            }
            let suffix = &fname[stem.len()..];
            let parts: Vec<&str> = suffix.split('.').filter(|s| !s.is_empty()).collect();
            let lower_parts: Vec<String> = parts.iter().map(|s| s.to_ascii_lowercase()).collect();
            let forced = lower_parts.iter().any(|p| p == "forced");
            let sdh = lower_parts.iter().any(|p| p == "sdh" || p == "hi");
            let lang = parts
                .iter()
                .find(|p| p.len() == 2 || p.len() == 3)
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "und".to_string());
            tracks.push(SubtitleTrackState {
                media_file_id: media_file_id.to_string(),
                language: lang,
                forced,
                hearing_impaired: sdh,
                synced: true,
                provider: Some("sidecar".to_string()),
            });
        }
        tracks
    }

    pub fn detect_sidecars(
        &self,
        media_file_id: &str,
        video_path: &Path,
    ) -> Vec<SubtitleTrackState> {
        let Some(parent) = video_path.parent() else {
            return Vec::new();
        };
        let Some(stem) = video_path.file_stem().and_then(|s| s.to_str()) else {
            return Vec::new();
        };
        let Ok(rd) = std::fs::read_dir(parent) else {
            return Vec::new();
        };
        let file_names: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        Self::parse_sidecars_from_names(media_file_id, stem, &file_names)
    }

    pub async fn scan_library(&self, dry_run: bool) -> Result<SubtitleScanReport> {
        let files = self.db.list_media_files(None).await?;
        let catalog = self.db.list_catalog_items(None).await?;
        let video_ids: HashSet<String> = catalog
            .into_iter()
            .filter(|c| matches!(c.kind, MediaKind::Tv | MediaKind::Movie | MediaKind::Adult))
            .map(|c| c.id)
            .collect();
        let video_files: Vec<_> = files
            .into_iter()
            .filter(|f| video_ids.contains(&f.catalog_item_id))
            .collect();

        let langs = self.languages.clone();
        let scanned = tokio::task::spawn_blocking(move || {
            let mut dir_cache: HashMap<PathBuf, Vec<String>> = HashMap::new();
            let mut out = Vec::with_capacity(video_files.len());
            for f in video_files {
                let present = match (f.path.parent(), f.path.file_stem().and_then(|s| s.to_str())) {
                    (Some(parent), Some(stem)) => {
                        let names = dir_cache.entry(parent.to_path_buf()).or_insert_with(|| {
                            std::fs::read_dir(parent)
                                .ok()
                                .into_iter()
                                .flat_map(|rd| {
                                    rd.flatten()
                                        .filter_map(|e| e.file_name().into_string().ok())
                                })
                                .collect()
                        });
                        Self::parse_sidecars_from_names(&f.id, stem, names)
                    }
                    _ => Vec::new(),
                };
                let missing_languages: Vec<String> = langs
                    .iter()
                    .filter(|lang| {
                        !present
                            .iter()
                            .any(|t| t.language.eq_ignore_ascii_case(lang))
                    })
                    .cloned()
                    .collect();
                out.push((f, present, missing_languages));
            }
            out
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("subtitle scan task failed: {e}")))?;

        let now = Utc::now();
        let mut items = Vec::with_capacity(scanned.len());
        let mut db_jobs = Vec::new();
        let mut missing_count = 0usize;

        for (f, present, missing_languages) in scanned {
            if !missing_languages.is_empty() {
                missing_count += 1;
                db_jobs.push(PostprocessJobRow {
                    id: format!("bazarr:{}", f.id),
                    module_id: ModuleId::MediaSubtitles.as_str().to_string(),
                    catalog_item_id: f.catalog_item_id.clone(),
                    media_file_id: Some(f.id.clone()),
                    job_kind: "subtitle_fetch".to_string(),
                    status: if dry_run { "planned" } else { "queued" }.to_string(),
                    inode_lock_checked: true,
                    dry_run,
                    detail_json: serde_json::json!({ "missing_languages": missing_languages }),
                    created_at: now,
                    updated_at: now,
                });
            }
            items.push(SubtitleFileStatus {
                media_file_id: f.id,
                catalog_item_id: f.catalog_item_id,
                path: f.path.to_string_lossy().to_string(),
                present,
                missing_languages,
            });
        }

        let _ = self.db.insert_postprocess_jobs_batch(&db_jobs).await;

        Ok(SubtitleScanReport {
            scanned_files: items.len(),
            missing_count,
            items,
        })
    }
}

#[async_trait]
impl PostImportProcessor for BazarrEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaSubtitles)
            .expect("bazarr metadata registered")
    }

    fn check_inode_safety(&self, _safety: &SafetyVerdict) -> Result<()> {
        // Sidecar subtitles never mutate the underlying video inode.
        Ok(())
    }

    async fn plan_action(
        &self,
        item: &CatalogItem,
        file_path: &Path,
        _safety: &SafetyVerdict,
        dry_run: bool,
    ) -> Result<serde_json::Value> {
        let id = Uuid::new_v4().to_string();
        let present = self.detect_sidecars(&id, file_path);
        let missing: Vec<String> = self
            .languages
            .iter()
            .filter(|lang| {
                !present
                    .iter()
                    .any(|t| t.language.eq_ignore_ascii_case(lang))
            })
            .cloned()
            .collect();
        Ok(serde_json::json!({
            "module": "bazarr",
            "catalog_item_id": item.id,
            "path": file_path,
            "present_tracks": present,
            "missing_languages": missing,
            "dry_run": dry_run,
        }))
    }
}
