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
use std::path::Path;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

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
