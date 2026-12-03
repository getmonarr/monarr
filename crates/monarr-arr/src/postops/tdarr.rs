use crate::{compute_safety_verdict, ArrEcosystemRegistry};
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::TranscodeModuleConfig;
use monarr_core::{
    ArrModuleMeta, CatalogItem, EventBus, MediaKind, Module, ModuleId, MonarrError, MonarrEvent,
    PostImportProcessor, Result, SafetyVerdict, TranscodeJob,
};
use monarr_db::{Database, PostprocessJobRow};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscodeActionMode {
    Block,
    CopyOnWrite,
    SafeInPlace,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscodeExecOutcome {
    pub job_id: String,
    pub media_file_id: String,
    pub source_path: PathBuf,
    pub output_path: PathBuf,
    pub mode: TranscodeActionMode,
    pub safety: SafetyVerdict,
    pub dry_run: bool,
    pub executed: bool,
    pub status: String,
    pub ffmpeg_bin: String,
    pub command_args: Vec<String>,
    pub output_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscodePlanReport {
    pub dry_run: bool,
    pub target_codec: String,
    pub total_files: usize,
    pub jobs: Vec<TranscodeJob>,
}

/// Inode-safe transcode orchestrator (Tdarr / Unmanic / FileFlows).
/// Enforces the hardlink/HnR safety invariant: refuses in-place mutation whenever `nlink > 1`
/// or `hnr_locked == true`, requiring copy-on-write to a brand-new inode instead.
#[derive(Clone)]
pub struct TranscodeEngine {
    cfg: TranscodeModuleConfig,
    db: Database,
    events: EventBus,
}

impl TranscodeEngine {
    pub fn new(cfg: TranscodeModuleConfig, db: Database, events: EventBus) -> Self {
        Self { cfg, db, events }
    }

    pub async fn plan_library_transcodes(
        &self,
        dry_run: Option<bool>,
    ) -> Result<TranscodePlanReport> {
        let effective_dry_run = dry_run.unwrap_or(self.cfg.dry_run);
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

        let mut bindings_cache: HashMap<String, Vec<monarr_core::TransferBinding>> = HashMap::new();
        for f in &video_files {
            if f.source_info_hash.is_some() && !bindings_cache.contains_key(&f.catalog_item_id) {
                let bindings = self
                    .db
                    .list_transfer_bindings_for_item(&f.catalog_item_id)
                    .await?;
                bindings_cache.insert(f.catalog_item_id.clone(), bindings);
            }
        }

        let inspected = tokio::task::spawn_blocking(move || {
            video_files
                .into_iter()
                .map(|f| {
                    let nlink = StorageEngine::inspect_file(&f.path)
                        .map(|id| id.nlink)
                        .unwrap_or(1);
                    (f, nlink)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("transcode inspection task failed: {e}")))?;

        let now = Utc::now();
        let mut jobs = Vec::with_capacity(inspected.len());
        let mut db_jobs = Vec::with_capacity(inspected.len());
        let mut cow_cnt = 0usize;
        let mut in_place_cnt = 0usize;
        let mut blocked_cnt = 0usize;
        let mut single_catalog_item_id: Option<String> = None;

        for (f, nlink) in inspected {
            let hnr_locked = f.source_info_hash.as_ref().is_some_and(|h| {
                bindings_cache
                    .get(&f.catalog_item_id)
                    .is_some_and(|bindings| {
                        bindings
                            .iter()
                            .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
                    })
            });
            let safety = compute_safety_verdict(nlink, hnr_locked);
            let cow_required = !safety.safe_to_transcode_in_place;
            let status = if cow_required {
                if self.cfg.copy_on_write_on_hardlink {
                    cow_cnt += 1;
                    "planned_copy_on_write".to_string()
                } else {
                    blocked_cnt += 1;
                    "blocked_hardlink_or_hnr".to_string()
                }
            } else {
                in_place_cnt += 1;
                if effective_dry_run {
                    "planned_in_place_dry_run".to_string()
                } else {
                    "queued_in_place".to_string()
                }
            };

            let job_id = format!("tdarr:{}", f.id);
            let job = TranscodeJob {
                id: job_id.clone(),
                media_file_id: f.id.clone(),
                source_path: f.path.clone(),
                target_codec: self.cfg.target_codec.clone(),
                copy_on_write_required: cow_required,
                dry_run: effective_dry_run,
                status: status.clone(),
            };

            db_jobs.push(PostprocessJobRow {
                id: job_id,
                module_id: ModuleId::Transcode.as_str().to_string(),
                catalog_item_id: f.catalog_item_id.clone(),
                media_file_id: Some(f.id.clone()),
                job_kind: "transcode".to_string(),
                status: status.clone(),
                inode_lock_checked: true,
                dry_run: effective_dry_run,
                detail_json: serde_json::json!({
                    "target_codec": self.cfg.target_codec,
                    "copy_on_write_required": cow_required,
                    "safety": safety,
                }),
                created_at: now,
                updated_at: now,
            });

            if jobs.is_empty() {
                single_catalog_item_id = Some(f.catalog_item_id);
            }
            jobs.push(job);
        }

        self.db.insert_postprocess_jobs_batch(&db_jobs).await?;

        if jobs.len() == 1 {
            if let (Some(catalog_item_id), Some(job)) = (single_catalog_item_id, jobs.first()) {
                self.events.publish(MonarrEvent::PostProcessCompleted {
                    module: ModuleId::Transcode,
                    catalog_item_id,
                    media_file_id: job.media_file_id.clone(),
                    dry_run: effective_dry_run,
                    summary: job.status.clone(),
                    at: Utc::now(),
                });
            }
        } else if jobs.len() > 1 {
            self.events.publish(MonarrEvent::PostProcessCompleted {
                module: ModuleId::Transcode,
                catalog_item_id: "library".to_string(),
                media_file_id: format!("{} files", jobs.len()),
                dry_run: effective_dry_run,
                summary: format!(
                    "planned {} video files ({} copy-on-write, {} in-place, {} blocked) -> {}",
                    jobs.len(),
                    cow_cnt,
                    in_place_cnt,
                    blocked_cnt,
                    self.cfg.target_codec
                ),
                at: Utc::now(),
            });
        }

        Ok(TranscodePlanReport {
            dry_run: effective_dry_run,
            target_codec: self.cfg.target_codec.clone(),
            total_files: jobs.len(),
            jobs,
        })
    }

    /// Computes a brand-new sibling Copy-on-Write output path next to `source`
    /// (e.g. `<stem>.transcoded.<ext>`) so shared hardlinks remain untouched.
    pub fn cow_output_path(source: &Path) -> PathBuf {
        cow_output_path(source)
    }

    /// Execute (or dry-run plan) a single transcode job while strictly enforcing
    /// POSIX `nlink` hardlink and HnR safety verdicts.
    pub async fn execute_transcode_job(
        &self,
        job: &TranscodeJob,
        ffmpeg_bin: Option<&Path>,
        dry_run: Option<bool>,
    ) -> Result<TranscodeExecOutcome> {
        let effective_dry_run = dry_run.unwrap_or(self.cfg.dry_run);
        let source_path = job.source_path.clone();

        let inspected = tokio::task::spawn_blocking({
            let p = source_path.clone();
            move || StorageEngine::inspect_file(&p)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("transcode stat task failed: {e}")))?;

        let nlink = match inspected {
            Ok(id) => id.nlink,
            Err(e) => {
                if !effective_dry_run {
                    return Err(e);
                }
                if job.copy_on_write_required {
                    2
                } else {
                    1
                }
            }
        };

        let media_file = self.db.get_media_file(&job.media_file_id).await?;
        let hnr_locked = if let Some(ref mf) = media_file {
            if let Some(ref hash) = mf.source_info_hash {
                let bindings = self
                    .db
                    .list_transfer_bindings_for_item(&mf.catalog_item_id)
                    .await?;
                bindings
                    .iter()
                    .any(|b| b.info_hash.eq_ignore_ascii_case(hash) && b.hnr_protected)
            } else {
                false
            }
        } else {
            false
        };

        let safety = compute_safety_verdict(nlink, hnr_locked);
        let hnr_blocks_in_place = self.cfg.respect_hnr_lock && safety.hnr_locked;
        let in_place_unsafe =
            !safety.safe_to_transcode_in_place || hnr_blocks_in_place || job.copy_on_write_required;

        let mode = if job.status == "blocked_hardlink_or_hnr" {
            TranscodeActionMode::Block
        } else if in_place_unsafe {
            if self.cfg.copy_on_write_on_hardlink {
                TranscodeActionMode::CopyOnWrite
            } else {
                TranscodeActionMode::Block
            }
        } else {
            TranscodeActionMode::SafeInPlace
        };

        let ffmpeg_path = ffmpeg_bin.unwrap_or_else(|| Path::new("ffmpeg"));
        let ffmpeg_bin_str = ffmpeg_path.to_string_lossy().into_owned();
        let output_path = match mode {
            TranscodeActionMode::CopyOnWrite => cow_output_path(&source_path),
            TranscodeActionMode::SafeInPlace | TranscodeActionMode::Block => source_path.clone(),
        };
        let staging_path = staging_temp_path(&output_path);

        if mode == TranscodeActionMode::Block {
            let reason = if safety.reasons.is_empty() {
                job.status.clone()
            } else {
                safety.reasons.join("; ")
            };
            self.update_postprocess_job_status(
                job,
                media_file.as_ref().map(|m| m.catalog_item_id.as_str()),
                "blocked_hardlink_or_hnr",
                effective_dry_run,
                serde_json::json!({
                    "mode": "block",
                    "safety": safety,
                    "reason": reason,
                }),
            )
            .await?;
            return Err(MonarrError::Policy(format!(
                "transcode blocked for '{}': {}",
                source_path.display(),
                reason
            )));
        }

        let codec_lib = map_codec_to_ffmpeg(&job.target_codec);
        let cmd_target = if effective_dry_run {
            &output_path
        } else {
            &staging_path
        };
        let command_args = vec![
            "-y".to_string(),
            "-i".to_string(),
            source_path.to_string_lossy().into_owned(),
            "-c:v".to_string(),
            codec_lib.to_string(),
            "-c:a".to_string(),
            "copy".to_string(),
            cmd_target.to_string_lossy().into_owned(),
        ];

        if effective_dry_run {
            let status = match mode {
                TranscodeActionMode::CopyOnWrite => "dry_run_copy_on_write",
                TranscodeActionMode::SafeInPlace => "dry_run_in_place",
                TranscodeActionMode::Block => "blocked_hardlink_or_hnr",
            }
            .to_string();

            self.update_postprocess_job_status(
                job,
                media_file.as_ref().map(|m| m.catalog_item_id.as_str()),
                &status,
                true,
                serde_json::json!({
                    "mode": mode,
                    "output_path": output_path,
                    "ffmpeg_bin": ffmpeg_bin_str,
                    "command_args": command_args,
                    "safety": safety,
                }),
            )
            .await?;

            return Ok(TranscodeExecOutcome {
                job_id: job.id.clone(),
                media_file_id: job.media_file_id.clone(),
                source_path,
                output_path,
                mode,
                safety,
                dry_run: true,
                executed: false,
                status,
                ffmpeg_bin: ffmpeg_bin_str,
                command_args,
                output_bytes: None,
            });
        }

        let out = Command::new(ffmpeg_path)
            .args(&command_args)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| {
                MonarrError::Internal(format!(
                    "failed to spawn transcode binary '{ffmpeg_bin_str}': {e}"
                ))
            })?;

        if !out.status.success() {
            let _ = tokio::fs::remove_file(&staging_path).await;
            let stderr_snip: String = String::from_utf8_lossy(&out.stderr)
                .chars()
                .take(512)
                .collect();
            self.update_postprocess_job_status(
                job,
                media_file.as_ref().map(|m| m.catalog_item_id.as_str()),
                "failed",
                false,
                serde_json::json!({
                    "mode": mode,
                    "exit_code": out.status.code(),
                    "stderr": stderr_snip,
                }),
            )
            .await?;
            return Err(MonarrError::Internal(format!(
                "transcode failed (exit {:?}): {}",
                out.status.code(),
                stderr_snip
            )));
        }

        let meta = match tokio::fs::metadata(&staging_path).await {
            Ok(m) if m.len() > 0 => m,
            Ok(_) => {
                let _ = tokio::fs::remove_file(&staging_path).await;
                self.update_postprocess_job_status(
                    job,
                    media_file.as_ref().map(|m| m.catalog_item_id.as_str()),
                    "failed",
                    false,
                    serde_json::json!({ "reason": "transcoded output file is empty" }),
                )
                .await?;
                return Err(MonarrError::Storage(format!(
                    "transcoded output '{}' is empty",
                    staging_path.display()
                )));
            }
            Err(e) => {
                self.update_postprocess_job_status(
                    job,
                    media_file.as_ref().map(|m| m.catalog_item_id.as_str()),
                    "failed",
                    false,
                    serde_json::json!({ "reason": format!("missing output: {e}") }),
                )
                .await?;
                return Err(MonarrError::Storage(format!(
                    "transcoded output '{}' missing: {e}",
                    staging_path.display()
                )));
            }
        };

        let output_bytes = meta.len();
        tokio::fs::rename(&staging_path, &output_path)
            .await
            .map_err(|e| {
                MonarrError::Storage(format!(
                    "atomic rename '{}' -> '{}' failed: {e}",
                    staging_path.display(),
                    output_path.display()
                ))
            })?;

        let status = match mode {
            TranscodeActionMode::CopyOnWrite => "completed_copy_on_write",
            TranscodeActionMode::SafeInPlace => "completed_in_place",
            TranscodeActionMode::Block => "blocked_hardlink_or_hnr",
        }
        .to_string();

        self.update_postprocess_job_status(
            job,
            media_file.as_ref().map(|m| m.catalog_item_id.as_str()),
            &status,
            false,
            serde_json::json!({
                "mode": mode,
                "output_path": output_path,
                "output_bytes": output_bytes,
                "safety": safety,
            }),
        )
        .await?;

        let catalog_item_id = media_file
            .as_ref()
            .map(|m| m.catalog_item_id.clone())
            .unwrap_or_else(|| job.media_file_id.clone());
        self.events.publish(MonarrEvent::PostProcessCompleted {
            module: ModuleId::Transcode,
            catalog_item_id,
            media_file_id: job.media_file_id.clone(),
            dry_run: false,
            summary: format!("{status} -> {}", output_path.display()),
            at: Utc::now(),
        });

        Ok(TranscodeExecOutcome {
            job_id: job.id.clone(),
            media_file_id: job.media_file_id.clone(),
            source_path,
            output_path,
            mode,
            safety,
            dry_run: false,
            executed: true,
            status,
            ffmpeg_bin: ffmpeg_bin_str,
            command_args,
            output_bytes: Some(output_bytes),
        })
    }

    async fn update_postprocess_job_status(
        &self,
        job: &TranscodeJob,
        catalog_item_id: Option<&str>,
        status: &str,
        dry_run: bool,
        detail_json: serde_json::Value,
    ) -> Result<()> {
        let existing_jobs = self
            .db
            .list_postprocess_jobs(catalog_item_id.map(ToOwned::to_owned))
            .await?;
        let now = Utc::now();
        if let Some(mut row) = existing_jobs.into_iter().find(|r| r.id == job.id) {
            row.status = status.to_string();
            row.dry_run = dry_run;
            row.detail_json = detail_json;
            row.updated_at = now;
            self.db.insert_postprocess_job(&row).await?;
        } else if let Some(cat_id) = catalog_item_id {
            let row = PostprocessJobRow {
                id: job.id.clone(),
                module_id: ModuleId::Transcode.as_str().to_string(),
                catalog_item_id: cat_id.to_string(),
                media_file_id: Some(job.media_file_id.clone()),
                job_kind: "transcode".to_string(),
                status: status.to_string(),
                inode_lock_checked: true,
                dry_run,
                detail_json,
                created_at: now,
                updated_at: now,
            };
            self.db.insert_postprocess_job(&row).await?;
        }
        Ok(())
    }
}

pub fn cow_output_path(source: &Path) -> PathBuf {
    let parent = source.parent().unwrap_or_else(|| Path::new("."));
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("output");
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
        .unwrap_or("mkv");
    parent.join(format!("{stem}.transcoded.{ext}"))
}

fn staging_temp_path(target: &Path) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("output");
    match target
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
    {
        Some(ext) => parent.join(format!("{stem}.tmp.{ext}")),
        None => parent.join(format!("{stem}.tmp")),
    }
}

fn map_codec_to_ffmpeg(codec: &str) -> &str {
    match codec.trim().to_ascii_lowercase().as_str() {
        "hevc" | "h265" | "x265" => "libx265",
        "h264" | "avc" | "x264" => "libx264",
        "av1" => "libsvtav1",
        "vp9" => "libvpx-vp9",
        _ => codec,
    }
}

#[async_trait]
impl PostImportProcessor for TranscodeEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Transcode)
            .expect("tdarr metadata registered")
    }

    fn check_inode_safety(&self, safety: &SafetyVerdict) -> Result<()> {
        if !safety.safe_to_transcode_in_place {
            return Err(MonarrError::Policy(format!(
                "in-place transcode refused: {}",
                safety.reasons.join("; ")
            )));
        }
        Ok(())
    }

    async fn plan_action(
        &self,
        item: &CatalogItem,
        file_path: &Path,
        safety: &SafetyVerdict,
        dry_run: bool,
    ) -> Result<serde_json::Value> {
        let in_place_err = self.check_inode_safety(safety).err().map(|e| e.to_string());
        if in_place_err.is_some() && !self.cfg.copy_on_write_on_hardlink {
            return Err(MonarrError::Policy(in_place_err.unwrap_or_default()));
        }
        let job = TranscodeJob {
            id: Uuid::new_v4().to_string(),
            media_file_id: item.id.clone(),
            source_path: file_path.to_path_buf(),
            target_codec: self.cfg.target_codec.clone(),
            copy_on_write_required: in_place_err.is_some(),
            dry_run,
            status: if in_place_err.is_some() {
                "copy_on_write_required".to_string()
            } else {
                "safe_in_place".to_string()
            },
        };
        Ok(serde_json::to_value(job).unwrap_or_default())
    }
}

#[async_trait]
impl Module for TranscodeEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Transcode
    }

    fn display_name(&self) -> &'static str {
        "Inode-Safe Transcoder (Tdarr)"
    }

    fn description(&self) -> &'static str {
        "Hardlink & HnR-aware transcode planner enforcing copy-on-write on shared seeds"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(target_codec = %self.cfg.target_codec, dry_run = self.cfg.dry_run, "transcode module active");
        cancel.cancelled().await;
        Ok(())
    }
}
