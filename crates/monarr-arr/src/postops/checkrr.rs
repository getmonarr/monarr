use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::IntegrityModuleConfig;
use monarr_core::{
    ArrModuleMeta, CatalogItem, EventBus, IntegrityCheckResult, Module, ModuleId, MonarrError,
    MonarrEvent, PostImportProcessor, Result, SafetyVerdict,
};
use monarr_db::{Database, PostprocessJobRow};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrityScanReport {
    pub scanned: usize,
    pub total_library_files: usize,
    pub healthy: usize,
    pub corrupt: usize,
    pub truncated: bool,
    pub duration_ms: u64,
    pub results: Vec<IntegrityCheckResult>,
}

/// File integrity & container header checker (Checkrr).
/// Verifies existence, non-zero byte length, and magic container headers (MKV/EBML, MP4/M4B ftyp,
/// FLAC, ZIP/EPUB/CBZ, RAR, MP3/ID3, Ogg, PDF) without mutating source files.
#[derive(Clone)]
pub struct IntegrityEngine {
    cfg: IntegrityModuleConfig,
    db: Database,
    events: EventBus,
}

impl IntegrityEngine {
    pub fn new(cfg: IntegrityModuleConfig, db: Database, events: EventBus) -> Self {
        Self { cfg, db, events }
    }

    pub fn verify_file_header(path: &Path) -> (bool, String) {
        let Ok(mut f) = File::open(path) else {
            return (false, "file missing or unreadable".to_string());
        };
        let Ok(meta) = f.metadata() else {
            return (false, "metadata unreadable".to_string());
        };
        if meta.len() < 8 {
            return (false, format!("file truncated ({} bytes)", meta.len()));
        }
        let mut hdr = [0u8; 16];
        let Ok(n) = f.read(&mut hdr) else {
            return (false, "failed reading file header".to_string());
        };
        if n < 4 {
            return (false, "short header read".to_string());
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        let valid = match ext.as_str() {
            "mkv" | "webm" => hdr[0..4] == [0x1A, 0x45, 0xDF, 0xA3],
            "mp4" | "m4v" | "m4a" | "m4b" | "mov" => n >= 8 && &hdr[4..8] == b"ftyp",
            "flac" => &hdr[0..4] == b"fLaC",
            "zip" | "cbz" | "epub" => hdr[0..2] == [0x50, 0x4B],
            "rar" | "cbr" => &hdr[0..4] == b"Rar!",
            "ogg" | "opus" => &hdr[0..4] == b"OggS",
            "pdf" => &hdr[0..4] == b"%PDF",
            "mp3" => &hdr[0..3] == b"ID3" || (hdr[0] == 0xFF && (hdr[1] & 0xE0) == 0xE0),
            _ => true,
        };

        if valid {
            (true, format!("valid {ext} header ({} bytes)", meta.len()))
        } else {
            (false, format!("magic header mismatch for .{ext} container"))
        }
    }

    pub async fn scan_all(&self) -> Result<IntegrityScanReport> {
        self.scan_bounded(None, None).await
    }

    pub async fn scan_bounded(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
    ) -> Result<IntegrityScanReport> {
        let started = Instant::now();
        let files = self.db.list_media_files(None).await?;
        let total_library_files = files.len();
        let target_count = match limit {
            Some(lim) => files.len().min(lim),
            None => files.len(),
        };
        let selected = files.into_iter().take(target_count).collect::<Vec<_>>();
        let budget = time_budget_ms.map(Duration::from_millis);

        let probed = tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(selected.len());
            for (idx, f) in selected.into_iter().enumerate() {
                if idx > 0 {
                    if let Some(max_dur) = budget {
                        if started.elapsed() >= max_dur {
                            break;
                        }
                    }
                }
                let (healthy, detail) = Self::verify_file_header(&f.path);
                out.push((f, healthy, detail));
            }
            out
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("integrity scan task failed: {e}")))?;

        const MAX_FAILURE_EVENTS: usize = 10;

        let now = Utc::now();
        let mut results = Vec::with_capacity(probed.len());
        let mut db_jobs = Vec::with_capacity(probed.len());
        let mut healthy_cnt = 0usize;
        let mut corrupt_cnt = 0usize;
        let mut emitted_failures = 0usize;

        for (f, healthy, detail) in probed {
            if healthy {
                healthy_cnt += 1;
            } else {
                corrupt_cnt += 1;
                if emitted_failures < MAX_FAILURE_EVENTS {
                    emitted_failures += 1;
                    self.events.publish(MonarrEvent::PostProcessCompleted {
                        module: ModuleId::Integrity,
                        catalog_item_id: f.catalog_item_id.clone(),
                        media_file_id: f.id.clone(),
                        dry_run: true,
                        summary: detail.clone(),
                        at: now,
                    });
                }
            }

            db_jobs.push(PostprocessJobRow {
                id: format!("checkrr:{}", f.id),
                module_id: ModuleId::Integrity.as_str().to_string(),
                catalog_item_id: f.catalog_item_id,
                media_file_id: Some(f.id.clone()),
                job_kind: "integrity_check".to_string(),
                status: if healthy { "healthy" } else { "corrupt" }.to_string(),
                inode_lock_checked: true,
                dry_run: true,
                detail_json: serde_json::json!({ "detail": detail }),
                created_at: now,
                updated_at: now,
            });

            results.push(IntegrityCheckResult {
                media_file_id: f.id,
                path: f.path,
                healthy,
                detail,
                reacquire_recommended: !healthy,
            });
        }

        let _ = self.db.insert_postprocess_jobs_batch(&db_jobs).await;
        results.sort_by_key(|r| r.healthy);
        let scanned = results.len();
        let truncated = scanned < total_library_files;
        let duration_ms = started.elapsed().as_millis() as u64;

        if scanned > 0 {
            self.events.publish(MonarrEvent::PostProcessCompleted {
                module: ModuleId::Integrity,
                catalog_item_id: "library".to_string(),
                media_file_id: format!("{scanned} scanned"),
                dry_run: true,
                summary: format!(
                    "scanned {scanned} files: {healthy_cnt} healthy, {corrupt_cnt} failed"
                ),
                at: Utc::now(),
            });
        }

        Ok(IntegrityScanReport {
            scanned,
            total_library_files,
            healthy: healthy_cnt,
            corrupt: corrupt_cnt,
            truncated,
            duration_ms,
            results,
        })
    }
}

#[async_trait]
impl PostImportProcessor for IntegrityEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Integrity)
            .expect("checkrr metadata registered")
    }

    fn check_inode_safety(&self, _safety: &SafetyVerdict) -> Result<()> {
        Ok(())
    }

    async fn plan_action(
        &self,
        item: &CatalogItem,
        file_path: &Path,
        _safety: &SafetyVerdict,
        _dry_run: bool,
    ) -> Result<serde_json::Value> {
        let p = file_path.to_path_buf();
        let (healthy, detail) = tokio::task::spawn_blocking(move || Self::verify_file_header(&p))
            .await
            .unwrap_or((false, "probe failed".to_string()));
        Ok(serde_json::json!({
            "module": "checkrr",
            "catalog_item_id": item.id,
            "healthy": healthy,
            "detail": detail,
            "reacquire_recommended": !healthy,
        }))
    }
}

#[async_trait]
impl Module for IntegrityEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Integrity
    }

    fn display_name(&self) -> &'static str {
        "Integrity Checker (Checkrr)"
    }

    fn description(&self) -> &'static str {
        "Container magic-byte & size verification flagging corrupt media files for re-acquisition"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let secs = self.cfg.scan_interval_secs.max(300);
        let mut interval = tokio::time::interval(Duration::from_secs(secs));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    if let Ok(rep) = self.scan_all().await {
                        debug!(scanned = rep.scanned, corrupt = rep.corrupt, "integrity scan completed");
                    }
                }
            }
        }
        Ok(())
    }
}
