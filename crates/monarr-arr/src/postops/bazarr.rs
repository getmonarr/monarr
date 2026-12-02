use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::{
    ArrModuleMeta, CatalogItem, MediaKind, ModuleId, PostImportProcessor, Result, SafetyVerdict,
    SubtitleTrackState,
};
use monarr_db::{Database, PostprocessJobRow};
use serde::{Deserialize, Serialize};
use std::path::Path;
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
        let mut tracks = Vec::new();
        let Ok(rd) = std::fs::read_dir(parent) else {
            return tracks;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let ext = p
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

    pub async fn scan_library(&self, dry_run: bool) -> Result<SubtitleScanReport> {
        let files = self.db.list_media_files(None).await?;
        let catalog = self.db.list_catalog_items(None).await?;
        let mut items = Vec::new();
        let mut missing_count = 0usize;

        for f in &files {
            let is_video = catalog
                .iter()
                .find(|c| c.id == f.catalog_item_id)
                .is_some_and(|c| {
                    matches!(c.kind, MediaKind::Tv | MediaKind::Movie | MediaKind::Adult)
                });
            if !is_video {
                continue;
            }
            let present = self.detect_sidecars(&f.id, &f.path);
            let missing_languages: Vec<String> = self
                .languages
                .iter()
                .filter(|lang| {
                    !present
                        .iter()
                        .any(|t| t.language.eq_ignore_ascii_case(lang))
                })
                .cloned()
                .collect();
            if !missing_languages.is_empty() {
                missing_count += 1;
                let now = Utc::now();
                let _ = self
                    .db
                    .insert_postprocess_job(&PostprocessJobRow {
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
                    })
                    .await;
            }
            items.push(SubtitleFileStatus {
                media_file_id: f.id.clone(),
                catalog_item_id: f.catalog_item_id.clone(),
                path: f.path.to_string_lossy().to_string(),
                present,
                missing_languages,
            });
        }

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
