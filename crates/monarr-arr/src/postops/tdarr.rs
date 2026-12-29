use super::native::Conversion;
use crate::{compute_safety_verdict, ArrEcosystemRegistry};
use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use monarr_core::config::TranscodeModuleConfig;
use monarr_core::{
    ArrModuleMeta, CatalogItem, EventBus, MediaKind, Module, ModuleId, MonarrError, MonarrEvent,
    PostImportProcessor, Result, SafetyDisposition, SafetyVerdict, TranscodeJob,
};
use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
use monarr_db::{Database, MediaFileEntry, PostprocessJobV2Row};
use monarr_storage::{FileIdentity, StorageEngine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

#[cfg(test)]
mod crash_tests;
mod publication;

pub use publication::{
    ReverseTranscodePublicationRequest, RevertBackupGcEntry, RevertBackupGcPolicy,
    RevertBackupGcReport, TranscodePublicationReceipt, TranscodeReverseOutcome,
};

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversion_engine: Option<String>,
    pub command_args: Vec<String>,
    pub output_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscodePlanReport {
    pub dry_run: bool,
    pub target_codec: String,
    pub total_files: usize,
    pub jobs: Vec<TranscodeJob>,
}

pub const CONVERSION_RECIPE_VERSION: u32 = 1;
const MAX_LOCAL_ENCODE_THREADS: u8 = 16;
const DEFAULT_LOCAL_ENCODE_THREADS: u8 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversionSourceKind {
    Tdarr,
    Unmanic,
    FileFlows,
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub enum HardwareEncodeDescriptor {
    Cpu {
        threads: u8,
    },
    Vaapi {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        threads: u8,
    },
    Nvenc {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preset: Option<String>,
        threads: u8,
    },
    Qsv {
        threads: u8,
    },
    VideoToolbox {
        threads: u8,
    },
}

impl HardwareEncodeDescriptor {
    fn bounded_threads(threads: u8) -> u8 {
        threads.clamp(1, MAX_LOCAL_ENCODE_THREADS)
    }

    pub fn threads(&self) -> u8 {
        match self {
            Self::Cpu { threads }
            | Self::Vaapi { threads, .. }
            | Self::Nvenc { threads, .. }
            | Self::Qsv { threads }
            | Self::VideoToolbox { threads } => Self::bounded_threads(*threads),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConversionCondition {
    CodecMatch {
        codecs: Vec<String>,
        #[serde(default)]
        negate: bool,
    },
    ResolutionBounds {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_height: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_height: Option<u32>,
    },
    ContainerMatch {
        containers: Vec<String>,
        #[serde(default)]
        negate: bool,
    },
    BitrateBounds {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_bps: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bps: Option<u64>,
    },
    SizeBounds {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ConversionStep {
    FilterCondition {
        id: String,
        condition: ConversionCondition,
    },
    ContainerRemux {
        id: String,
        target_container: String,
    },
    StreamSelect {
        id: String,
        #[serde(default)]
        keep_audio_languages: Vec<String>,
        #[serde(default)]
        strip_audio_languages: Vec<String>,
        #[serde(default)]
        keep_subtitle_languages: Vec<String>,
        #[serde(default)]
        strip_subtitle_languages: Vec<String>,
        #[serde(default = "default_true")]
        preserve_required_video: bool,
        #[serde(default = "default_true")]
        preserve_default_audio: bool,
    },
    EncodeVideo {
        id: String,
        codec: String,
        hardware: HardwareEncodeDescriptor,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crf: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preset: Option<String>,
    },
    HealthCheck {
        id: String,
        #[serde(default = "default_true")]
        require_ffprobe: bool,
        #[serde(default = "default_true")]
        require_full_decode: bool,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversionRecipe {
    pub version: u32,
    pub name: String,
    pub source_kind: ConversionSourceKind,
    pub steps: Vec<ConversionStep>,
    #[serde(default)]
    pub distributed_execution: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TranslationOutcome {
    Ready(ConversionRecipe),
    Held {
        source_kind: ConversionSourceKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unrecognized_plugin: Option<String>,
        reason: String,
    },
}

impl TranslationOutcome {
    pub fn is_held(&self) -> bool {
        matches!(self, Self::Held { .. })
    }

    pub fn recipe(&self) -> Option<&ConversionRecipe> {
        match self {
            Self::Ready(recipe) => Some(recipe),
            Self::Held { .. } => None,
        }
    }

    pub fn unrecognized_plugin(&self) -> Option<&str> {
        match self {
            Self::Ready(_) => None,
            Self::Held {
                unrecognized_plugin,
                ..
            } => unrecognized_plugin.as_deref(),
        }
    }

    pub fn held_reason(&self) -> Option<&str> {
        match self {
            Self::Ready(_) => None,
            Self::Held { reason, .. } => Some(reason.as_str()),
        }
    }
}

/// Inode-safe transcode orchestrator (Tdarr / Unmanic / FileFlows).
/// Enforces the hardlink/HnR safety invariant: refuses in-place mutation whenever `nlink > 1`
/// or `hnr_locked == true`, requiring copy-on-write to a brand-new inode instead.
#[derive(Clone)]
pub struct TranscodeEngine {
    cfg: Arc<RwLock<TranscodeModuleConfig>>,
    db: Database,
    events: EventBus,
}

impl TranscodeEngine {
    pub fn new(cfg: TranscodeModuleConfig, db: Database, events: EventBus) -> Self {
        Self {
            cfg: Arc::new(RwLock::new(cfg)),
            db,
            events,
        }
    }

    /// Update runtime transcode configuration live without restarting the engine.
    pub fn update_cfg(&self, cfg: TranscodeModuleConfig) {
        let mut g = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        *g = cfg;
    }

    fn current_cfg(&self) -> TranscodeModuleConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub async fn plan_library_transcodes(
        &self,
        dry_run: Option<bool>,
    ) -> Result<TranscodePlanReport> {
        let cfg = self.current_cfg();
        let effective_dry_run = dry_run.unwrap_or(cfg.dry_run);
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
        if video_files.iter().any(|f| f.source_info_hash.is_some()) {
            for b in self.db.list_all_transfer_bindings().await? {
                bindings_cache
                    .entry(b.catalog_item_id.clone())
                    .or_default()
                    .push(b);
            }
        }

        // Reuse verified revisions already recorded in SQLite when (dev, ino, size_bytes) match
        // so planning does not re-hash the entire media library from disk on every request.
        let cached_revisions: HashMap<String, (u64, u64, u64, String)> = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT f.id, f.dev, f.ino, f.size_bytes, lower(hex(r.sha256))
                         FROM media_files f
                         JOIN media_file_revisions r ON r.media_file_id = f.id
                         WHERE f.superseded = 0",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)? as u64,
                            r.get::<_, i64>(2)? as u64,
                            r.get::<_, i64>(3)? as u64,
                            r.get::<_, String>(4)?,
                        ))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = HashMap::new();
                for row in rows {
                    let (id, dev, ino, size_bytes, sha) =
                        row.map_err(|e| MonarrError::Database(e.to_string()))?;
                    out.insert(id, (dev, ino, size_bytes, sha));
                }
                Ok(out)
            })
            .await?;

        // Compute filesystem inspect & fallback streaming content revisions completely outside SQLite locks.
        // In dry-run mode (`P1-17`), uncached files use a metadata placeholder so previewing a
        // multi-terabyte library performs 0 full-file SHA-256 reads.
        let inspected = tokio::task::spawn_blocking(move || {
            video_files
                .into_iter()
                .map(|f| {
                    let inspect_res = StorageEngine::inspect_file(&f.path);
                    let src_rev = match &inspect_res {
                        Ok(id) => {
                            if let Some((c_dev, c_ino, c_size, c_sha)) = cached_revisions.get(&f.id)
                            {
                                if (*c_dev, *c_ino, *c_size) == (id.dev, id.ino, id.size_bytes) {
                                    Some(c_sha.clone())
                                } else if effective_dry_run {
                                    Some(format!(
                                        "unverified:{}:{}:{}",
                                        id.dev, id.ino, id.size_bytes
                                    ))
                                } else {
                                    stream_sha256_file_hex(&f.path).ok()
                                }
                            } else if effective_dry_run {
                                Some(format!(
                                    "unverified:{}:{}:{}",
                                    id.dev, id.ino, id.size_bytes
                                ))
                            } else {
                                stream_sha256_file_hex(&f.path).ok()
                            }
                        }
                        Err(_) => None,
                    };
                    (f, inspect_res, src_rev)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("transcode inspection task failed: {e}")))?;

        let active_receipts = self.load_active_receipts_by_media_file().await?;
        let now = Utc::now();
        let policy_rev = transcode_policy_revision(&cfg);
        let verified_sha_by_id: HashMap<String, String> = inspected
            .iter()
            .filter_map(|(f, _, sha)| sha.as_ref().map(|s| (f.id.clone(), s.clone())))
            .collect();
        let mut jobs = Vec::with_capacity(inspected.len());
        let mut db_jobs = Vec::with_capacity(inspected.len());

        for (f, inspect_res, src_rev_opt) in inspected {
            if let Some(ref src_rev) = src_rev_opt {
                if let Some(receipt) = active_receipts.get(&f.id) {
                    let same_policy =
                        receipt.policy_revision.as_deref() == Some(policy_rev.as_str());
                    let already_published = match receipt.mode {
                        TranscodeActionMode::SafeInPlace => {
                            receipt.produced.id == f.id && receipt.produced_sha256 == *src_rev
                        }
                        TranscodeActionMode::CopyOnWrite => {
                            let matches_role = (f.id == receipt.original.id
                                && *src_rev == receipt.original_sha256)
                                || (f.id == receipt.produced.id
                                    && *src_rev == receipt.produced_sha256);
                            let produced_present = verified_sha_by_id
                                .get(&receipt.produced.id)
                                .is_some_and(|s| *s == receipt.produced_sha256);
                            matches_role && produced_present
                        }
                        TranscodeActionMode::Block => false,
                    };
                    if same_policy && already_published {
                        continue;
                    }
                }
            }
            let hnr_locked = f.source_info_hash.as_ref().is_some_and(|h| {
                bindings_cache
                    .get(&f.catalog_item_id)
                    .is_some_and(|bindings| {
                        bindings
                            .iter()
                            .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
                    })
            });
            let (safety, disposition) = evaluate_transcode_safety(inspect_res, hnr_locked);
            let cow_required = !safety.safe_to_transcode_in_place;
            let mode = match disposition {
                // Unknown stat metadata fails closed: never infer safe in-place OR CoW.
                SafetyDisposition::Unknown => TranscodeActionMode::Block,
                SafetyDisposition::Protected => {
                    if cfg.copy_on_write_on_hardlink {
                        TranscodeActionMode::CopyOnWrite
                    } else {
                        TranscodeActionMode::Block
                    }
                }
                SafetyDisposition::KnownSafe => TranscodeActionMode::SafeInPlace,
            };
            let operation = transcode_operation_name(mode);
            let is_blocked = mode == TranscodeActionMode::Block;
            let status = if is_blocked {
                "blocked".to_string()
            } else if effective_dry_run {
                "planned".to_string()
            } else {
                "queued".to_string()
            };
            let src_rev = src_rev_opt
                .unwrap_or_else(|| format!("unverified:{}:{}:{}", f.dev, f.ino, f.size_bytes));
            let dedup_key = Database::postprocess_dedup_key(&src_rev, operation, &policy_rev);
            let job_id = if is_blocked {
                if effective_dry_run {
                    format!("tdarr:blocked:preview:{}:{}", f.id, &dedup_key[..16])
                } else {
                    format!("tdarr:blocked:{}:{}", f.id, &dedup_key[..16])
                }
            } else if effective_dry_run {
                format!("tdarr:{}:preview:{}", f.id, &dedup_key[..16])
            } else {
                format!("tdarr:{}:{}", f.id, &dedup_key[..16])
            };

            let job = TranscodeJob {
                id: job_id.clone(),
                media_file_id: f.id.clone(),
                source_path: f.path.clone(),
                target_codec: cfg.target_codec.clone(),
                copy_on_write_required: cow_required,
                dry_run: effective_dry_run,
                status: status.clone(),
            };

            let mut detail_json = serde_json::json!({
                "target_codec": cfg.target_codec,
                "copy_on_write_required": cow_required,
                "execution_mode": mode,
                "preview": effective_dry_run,
                "blocked": is_blocked,
                "safety_disposition": disposition,
                "safety": safety,
                "source_revision": src_rev,
                "operation": operation,
                "policy_or_recipe_revision": policy_rev,
                "dedup_key": dedup_key,
            });
            if is_blocked {
                if let Some(obj) = detail_json.as_object_mut() {
                    obj.insert(
                        "block_reason".into(),
                        Value::String(safety.reasons.join("; ")),
                    );
                }
            }

            db_jobs.push(PostprocessJobV2Row {
                id: job_id,
                module_id: ModuleId::Transcode.as_str().to_string(),
                catalog_item_id: Some(f.catalog_item_id.clone()),
                media_file_id: Some(f.id.clone()),
                job_kind: "transcode".to_string(),
                status,
                priority: 50,
                attempts: 0,
                max_attempts: 5,
                next_run_at: now,
                started_at: None,
                finished_at: None,
                lease_owner: None,
                lease_expires_at: None,
                last_error: None,
                inode_lock_checked: true,
                dry_run: effective_dry_run,
                detail_json,
                result_json: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            });

            jobs.push(job);
        }

        // Enqueue deduplicated rows atomically inside ONE Immediate transaction.
        // Legacy `planned` / `planned_*` rows are never mass-activated, and planning
        // emits ZERO `PostProcessCompleted` events.
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Database::enqueue_postprocess_jobs_tx(&tx, &db_jobs)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;

        Ok(TranscodePlanReport {
            dry_run: effective_dry_run,
            target_codec: cfg.target_codec.clone(),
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
        let cfg = self.current_cfg();
        let ffmpeg = ffmpeg_bin.unwrap_or_else(|| Path::new("ffmpeg"));
        self.execute_transcode_job_with_tools(
            job,
            ffmpeg,
            &ffmpeg.with_file_name("ffprobe"),
            dry_run.unwrap_or(cfg.dry_run || job.dry_run) || cfg.dry_run,
            None,
        )
        .await
    }

    /// The control plane resolves dry-run before applying the mutation lock.
    pub async fn execute_transcode_job_with_tools(
        &self,
        job: &TranscodeJob,
        ffmpeg_path: &Path,
        ffprobe_path: &Path,
        effective_dry_run: bool,
        media_roots: Option<&[PathBuf]>,
    ) -> Result<TranscodeExecOutcome> {
        let cfg = self.current_cfg();
        let effective_dry_run = effective_dry_run || cfg.dry_run;
        let source_path = job.source_path.clone();
        let file = self
            .db
            .get_media_file(&job.media_file_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!(
                    "transcode source '{}' not found",
                    job.media_file_id
                ))
            })?;
        let legacy_id = format!("tdarr:{}", file.id);
        let dedup_prefix = format!("tdarr:{}:", file.id);
        if file.path != source_path || (job.id != legacy_id && !job.id.starts_with(&dedup_prefix)) {
            return Err(MonarrError::Policy(
                "transcode job does not match its catalog file".into(),
            ));
        }
        let source = tokio::fs::canonicalize(&source_path).await?;
        if let Some(roots) = media_roots {
            let mut allowed = false;
            for root in roots {
                if tokio::fs::canonicalize(root)
                    .await
                    .is_ok_and(|root| source.starts_with(root))
                {
                    allowed = true;
                    break;
                }
            }
            if !allowed {
                return Err(MonarrError::Policy(
                    "transcode source outside allowed media roots".into(),
                ));
            }
        }
        let ffmpeg_bin_str = ffmpeg_path.to_string_lossy().into_owned();
        if !effective_dry_run && !is_blocked_transcode_status(&job.status) {
            if let Some(recovered) = self.recover_publication(&file, &source).await? {
                let pub_id = self
                    .active_publication_receipt_for_file(&file.id)
                    .await?
                    .map(|r| r.publication_id);
                let mode = if recovered.id != file.id || recovered.path != file.path {
                    TranscodeActionMode::CopyOnWrite
                } else {
                    TranscodeActionMode::SafeInPlace
                };
                let output_path = recovered.path.clone();
                let hnr_locked = if let Some(ref hash) = file.source_info_hash {
                    self.db
                        .find_transfer_bindings_by_hash(hash)
                        .await?
                        .iter()
                        .any(|b| b.hnr_protected)
                } else {
                    false
                };
                let (safety, disposition) =
                    evaluate_transcode_safety(StorageEngine::inspect_file(&source), hnr_locked);
                let status = if mode == TranscodeActionMode::Block {
                    "blocked".to_string()
                } else {
                    "succeeded".to_string()
                };

                self.update_postprocess_job_status(
                    job,
                    Some(&file.catalog_item_id),
                    &status,
                    false,
                    serde_json::json!({
                        "mode": mode,
                        "execution_mode": mode,
                        "safety_disposition": disposition,
                        "output_path": output_path,
                        "output_bytes": recovered.size_bytes,
                        "publication_id": pub_id,
                        "reversible": pub_id.is_some(),
                        "safety": safety,
                        "recovered": true,
                    }),
                )
                .await?;

                let catalog_item_id = file.catalog_item_id;
                self.events.publish(MonarrEvent::PostProcessCompleted {
                    module: ModuleId::Transcode,
                    catalog_item_id,
                    media_file_id: job.media_file_id.clone(),
                    dry_run: false,
                    summary: format!(
                        "{} -> {}",
                        transcode_operation_name(mode),
                        output_path.display()
                    ),
                    at: Utc::now(),
                });

                return Ok(TranscodeExecOutcome {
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
                    conversion_engine: None,
                    command_args: Vec::new(),
                    output_bytes: Some(recovered.size_bytes),
                    publication_id: pub_id,
                });
            }
        }
        let inspected = inspect_source(&file, &source)?;
        if !effective_dry_run
            && !self
                .db
                .verified_media_file(&file.id)
                .await?
                .is_some_and(|active| {
                    active.path == file.path && active.catalog_item_id == file.catalog_item_id
                })
        {
            return Err(MonarrError::Policy("unverified transcode source".into()));
        }
        let nlink = inspected.nlink;
        let hnr_locked = if let Some(ref hash) = file.source_info_hash {
            self.db
                .find_transfer_bindings_by_hash(hash)
                .await?
                .iter()
                .any(|b| b.hnr_protected)
        } else {
            false
        };

        let safety = compute_safety_verdict(nlink, hnr_locked);
        let hnr_blocks_in_place = cfg.respect_hnr_lock && safety.hnr_locked;
        let in_place_unsafe =
            !safety.safe_to_transcode_in_place || hnr_blocks_in_place || job.copy_on_write_required;

        let mode = if is_blocked_transcode_status(&job.status) {
            TranscodeActionMode::Block
        } else if in_place_unsafe {
            if cfg.copy_on_write_on_hardlink {
                TranscodeActionMode::CopyOnWrite
            } else {
                TranscodeActionMode::Block
            }
        } else {
            TranscodeActionMode::SafeInPlace
        };

        let output_path = match mode {
            TranscodeActionMode::CopyOnWrite => cow_output_path(&source_path),
            TranscodeActionMode::SafeInPlace | TranscodeActionMode::Block => source_path.clone(),
        };
        let staging_path = staging_temp_path(&source, &output_path);

        if mode == TranscodeActionMode::Block {
            let reason = if safety.reasons.is_empty() {
                job.status.clone()
            } else {
                safety.reasons.join("; ")
            };
            self.update_postprocess_job_status(
                job,
                Some(&file.catalog_item_id),
                "blocked",
                effective_dry_run,
                serde_json::json!({
                    "mode": "block",
                    "execution_mode": "block",
                    "blocked": true,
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

        let codec_lib = map_codec_to_ffmpeg(&job.target_codec)?;
        let cmd_target = if effective_dry_run {
            &output_path
        } else {
            &staging_path
        };
        let command_args = vec![
            "-n".to_string(),
            "-nostdin".to_string(),
            "-v".to_string(),
            "error".to_string(),
            "-xerror".to_string(),
            "-protocol_whitelist".to_string(),
            "file".to_string(),
            "-i".to_string(),
            source.to_string_lossy().into_owned(),
            "-map".to_string(),
            "0".to_string(),
            "-c".to_string(),
            "copy".to_string(),
            "-c:v:0".to_string(),
            codec_lib.to_string(),
            cmd_target.to_string_lossy().into_owned(),
        ];

        if effective_dry_run {
            let status = "dry_run".to_string();

            self.update_postprocess_job_status(
                job,
                Some(&file.catalog_item_id),
                &status,
                true,
                serde_json::json!({
                    "mode": mode,
                    "execution_mode": mode,
                    "preview": true,
                    "native_eligible": Conversion::new(&output_path, codec_lib).is_some(),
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
                conversion_engine: None,
                command_args,
                output_bytes: None,
                publication_id: None,
            });
        }

        self.persist_pre_exec_checkpoint(&file.id, &job.id, None, &output_path, mode)
            .await?;

        let result: Result<(u64, String, &str)> = async {
            if self.current_cfg().dry_run {
                return Err(MonarrError::Policy(
                    "transcode aborted (cancelled): dry_run enabled".into(),
                ));
            }
            if mode == TranscodeActionMode::CopyOnWrite && output_path.try_exists()? {
                return Err(MonarrError::Policy(
                    "transcoded sibling already exists".into(),
                ));
            }
            let input = probe_media(ffprobe_path, &source).await?;
            let staged = StagedOutput::new(staging_path)?;
            let encode_cancel = CancellationToken::new();
            if self.current_cfg().dry_run {
                return Err(MonarrError::Policy(
                    "transcode aborted (cancelled): dry_run enabled".into(),
                ));
            }
            let engine = self
                .run_conversion(
                    None,
                    Conversion::new(&staged.path, codec_lib).as_ref(),
                    &source,
                    &staged.path,
                    (ffmpeg_path, &command_args),
                    &encode_cancel,
                )
                .await?;
            let meta = tokio::fs::symlink_metadata(&staged.path).await?;
            if !meta.is_file() || meta.len() == 0 {
                return Err(MonarrError::Storage(
                    "transcode produced no regular output".into(),
                ));
            }
            let output = probe_media(ffprobe_path, &staged.path).await?;
            input.validate_conversion(&output, codec_lib)?;
            validate_decoded_media_cancellable(
                ffmpeg_path,
                &staged.path,
                &output,
                Some(&encode_cancel),
            )
            .await?;
            tokio::fs::File::open(&staged.path)
                .await?
                .sync_all()
                .await?;
            if self.current_cfg().dry_run {
                return Err(MonarrError::Policy(
                    "transcode aborted (cancelled): dry_run enabled".into(),
                ));
            }
            let pub_id = self
                .publish_transcode(staged, file.clone(), source, inspected, mode)
                .await?;
            Ok((meta.len(), pub_id, engine))
        }
        .await;
        let (output_bytes, publication_id, engine) = match result {
            Ok(ok) => ok,
            Err(err) => {
                let err_msg = err.to_string();
                let is_retryable = err_msg.starts_with("inconclusive:")
                    || err_msg.contains("cancelled")
                    || err_msg.contains("dry_run enabled");
                if !err_msg.contains("lost its claim") && !self.current_cfg().dry_run {
                    let failure_status = if is_retryable {
                        "retry_wait"
                    } else {
                        "dead_letter"
                    };
                    self.update_postprocess_job_status(
                        job,
                        Some(&file.catalog_item_id),
                        failure_status,
                        false,
                        serde_json::json!({
                            "mode": mode,
                            "execution_mode": mode,
                            "reason": err_msg,
                        }),
                    )
                    .await?;
                }
                return Err(err);
            }
        };

        let status = "succeeded".to_string();

        self.update_postprocess_job_status(
            job,
            Some(&file.catalog_item_id),
            &status,
            false,
            serde_json::json!({
                "mode": mode,
                "execution_mode": mode,
                "output_path": output_path,
                "output_bytes": output_bytes,
                "conversion_engine": engine,
                "publication_id": publication_id,
                "reversible": true,
                "safety": safety,
            }),
        )
        .await?;

        let catalog_item_id = file.catalog_item_id;
        self.events.publish(MonarrEvent::PostProcessCompleted {
            module: ModuleId::Transcode,
            catalog_item_id,
            media_file_id: job.media_file_id.clone(),
            dry_run: false,
            summary: format!(
                "{} -> {}",
                transcode_operation_name(mode),
                output_path.display()
            ),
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
            ffmpeg_bin: if engine == "ffmpeg" {
                ffmpeg_bin_str
            } else {
                String::new()
            },
            conversion_engine: Some(engine.into()),
            command_args: if engine == "ffmpeg" {
                command_args
            } else {
                Vec::new()
            },
            output_bytes: Some(output_bytes),
            publication_id: Some(publication_id),
        })
    }

    /// Run a CPU plan in the isolated native worker first. Explicit hardware
    /// choices never get replaced with software. Revalidate the lease and
    /// policy before starting a second process after a native refusal.
    async fn run_conversion(
        &self,
        job: Option<&PostprocessJobV2Row>,
        native: Option<&Conversion>,
        source: &Path,
        target: &Path,
        compatibility: (&Path, &[String]),
        cancel: &CancellationToken,
    ) -> Result<&'static str> {
        if let Some(plan) = native {
            if plan.run(source, target, cancel).await? {
                return Ok(plan.engine());
            }
            if let Some(job) = job {
                self.ensure_job_lease_active(job).await?;
            }
        }
        if self.current_cfg().dry_run || cancel.is_cancelled() {
            return Err(MonarrError::Policy(
                "transcode cancelled before conversion".into(),
            ));
        }
        run_ffmpeg_cancellable(compatibility.0, compatibility.1, cancel).await?;
        Ok("ffmpeg")
    }

    /// Execute a worker-claimed `postprocess_jobs` v2 row without mutating
    /// `postprocess_jobs.status` directly (`PostProcessWorker` owns lifecycle transitions).
    pub async fn execute_claimed_postprocess_job(
        &self,
        job: &PostprocessJobV2Row,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        if let Some(obj) = job.detail_json.as_object() {
            for (k, v) in obj {
                if matches!(
                    k.to_ascii_lowercase().as_str(),
                    "ffmpeg_bin" | "ffprobe_bin" | "media_roots"
                ) && !v.is_null()
                {
                    return Err(MonarrError::Policy(format!(
                        "transcode job detail_json cannot override server setting '{k}'"
                    )));
                }
            }
        }
        let ffmpeg_bin = PathBuf::from("ffmpeg");
        let ffprobe_bin = PathBuf::from("ffprobe");
        self.execute_claimed_postprocess_job_with_tools(
            job,
            &ffmpeg_bin,
            &ffprobe_bin,
            None,
            cancel,
        )
        .await
    }

    /// Claim-aware claimed-job execution with explicit `ffmpeg`, `ffprobe`,
    /// `media_roots`, and cancellation token.
    pub async fn execute_claimed_postprocess_job_with_tools(
        &self,
        job: &PostprocessJobV2Row,
        ffmpeg_path: &Path,
        ffprobe_path: &Path,
        media_roots: Option<&[PathBuf]>,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        if cancel.is_cancelled() {
            return Err(MonarrError::Policy("transcode job cancelled".into()));
        }
        let cfg = self.current_cfg();

        // 1. Translate and validate any attached Tdarr / Unmanic / FileFlows preset or
        //    local ConversionRecipe BEFORE touching disk or launching FFmpeg.
        let recipe = match extract_job_recipe(&job.detail_json) {
            Some(TranslationOutcome::Held {
                source_kind,
                unrecognized_plugin,
                reason,
            }) => {
                return Ok(json!({
                    "job_id": job.id,
                    "media_file_id": job.media_file_id,
                    "outcome": "held",
                    "status": "held",
                    "held": true,
                    "unsupported": true,
                    "source_kind": source_kind,
                    "unrecognized_plugin": unrecognized_plugin,
                    "reason": reason,
                    "executed": false,
                    "dry_run": cfg.dry_run || job.dry_run,
                }));
            }
            Some(TranslationOutcome::Ready(r)) => Some(r),
            None => None,
        };

        let media_file_id = job
            .media_file_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Parse(format!("transcode job '{}' missing media_file_id", job.id))
            })?;

        let file = self
            .db
            .get_media_file(media_file_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("transcode source '{media_file_id}' not found"))
            })?;
        if let Some(ref expected_cat) = job.catalog_item_id {
            if !expected_cat.is_empty() && expected_cat != &file.catalog_item_id {
                return Err(MonarrError::Policy(
                    "transcode job catalog_item_id does not match media file".into(),
                ));
            }
        }
        if let Some(expected_path) = job
            .detail_json
            .get("source_path")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            if Path::new(expected_path) != file.path {
                return Err(MonarrError::Policy(
                    "transcode job source_path does not match catalog file".into(),
                ));
            }
        }

        let source_path = file.path.clone();
        let source = tokio::fs::canonicalize(&source_path).await?;
        if let Some(roots) = media_roots {
            let mut allowed = false;
            for root in roots {
                if tokio::fs::canonicalize(root)
                    .await
                    .is_ok_and(|root| source.starts_with(root))
                {
                    allowed = true;
                    break;
                }
            }
            if !allowed {
                return Err(MonarrError::Policy(
                    "transcode source outside allowed media roots".into(),
                ));
            }
        }

        let target_codec = job
            .detail_json
            .get("target_codec")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&cfg.target_codec);
        let policy_rev = job_policy_revision(&cfg, target_codec, recipe.as_ref());

        let effective_dry_run = cfg.dry_run || job.dry_run;
        if !effective_dry_run {
            self.ensure_job_lease_active(job).await?;
            if let Some(recovered) = self.recover_publication(&file, &source).await? {
                let pub_id = self
                    .active_publication_receipt_for_file(&file.id)
                    .await?
                    .map(|r| r.publication_id);
                let mode = if recovered.id != file.id || recovered.path != file.path {
                    TranscodeActionMode::CopyOnWrite
                } else {
                    TranscodeActionMode::SafeInPlace
                };
                return Ok(json!({
                    "job_id": job.id,
                    "media_file_id": file.id,
                    "publication_id": pub_id,
                    "published_media_file_id": recovered.id,
                    "source_path": source_path,
                    "output_path": recovered.path,
                    "output_bytes": recovered.size_bytes,
                    "mode": mode,
                    "execution_mode": mode,
                    "status": "succeeded",
                    "outcome": "completed",
                    "recovered": true,
                    "replayed": false,
                    "installed_in_claim": true,
                    "reversible": pub_id.is_some(),
                    "executed": true,
                    "dry_run": false,
                }));
            }
            if let Some(replayed) = self
                .check_claimed_job_replay_or_reversed(job, &file, &policy_rev)
                .await?
            {
                let reversible = replayed.mode == TranscodeActionMode::CopyOnWrite
                    || replayed.backup_path.is_some();
                return Ok(json!({
                    "job_id": job.id,
                    "media_file_id": file.id,
                    "publication_id": replayed.publication_id,
                    "published_media_file_id": replayed.produced.id,
                    "source_path": source_path,
                    "output_path": replayed.destination,
                    "output_bytes": replayed.produced.size_bytes,
                    "mode": replayed.mode,
                    "execution_mode": replayed.mode,
                    "status": "succeeded",
                    "outcome": "completed",
                    "recovered": false,
                    "replayed": true,
                    "installed_in_claim": replayed.mode == TranscodeActionMode::SafeInPlace,
                    "reversible": reversible,
                    "executed": false,
                    "dry_run": false,
                }));
            }
        }

        let inspected = inspect_source(&file, &source)?;
        if !effective_dry_run
            && !self
                .db
                .verified_media_file(&file.id)
                .await?
                .is_some_and(|active| {
                    active.path == file.path && active.catalog_item_id == file.catalog_item_id
                })
        {
            return Err(MonarrError::Policy("unverified transcode source".into()));
        }

        let nlink = inspected.nlink;
        let hnr_locked = if let Some(ref hash) = file.source_info_hash {
            self.db
                .find_transfer_bindings_by_hash(hash)
                .await?
                .iter()
                .any(|b| b.hnr_protected)
        } else {
            false
        };
        let safety = compute_safety_verdict(nlink, hnr_locked);
        let hnr_blocks_in_place = cfg.respect_hnr_lock && safety.hnr_locked;
        let cow_requested = job
            .detail_json
            .get("copy_on_write_required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let in_place_unsafe =
            !safety.safe_to_transcode_in_place || hnr_blocks_in_place || cow_requested;

        let target_ext_override = recipe.as_ref().and_then(recipe_target_extension);
        let source_ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        let ext_changes = target_ext_override
            .as_deref()
            .is_some_and(|ext| source_ext.as_deref() != Some(ext));

        let mode = if in_place_unsafe || ext_changes {
            if cfg.copy_on_write_on_hardlink || (!in_place_unsafe && ext_changes) {
                TranscodeActionMode::CopyOnWrite
            } else {
                TranscodeActionMode::Block
            }
        } else {
            TranscodeActionMode::SafeInPlace
        };

        if mode == TranscodeActionMode::Block {
            let reason = if safety.reasons.is_empty() {
                "hardlink or HnR lock blocks in-place transcode".to_string()
            } else {
                safety.reasons.join("; ")
            };
            return Ok(json!({
                "job_id": job.id,
                "media_file_id": file.id,
                "source_path": source_path,
                "mode": mode,
                "execution_mode": "block",
                "status": "blocked",
                "outcome": "blocked",
                "held": true,
                "reason": reason,
                "safety": safety,
                "executed": false,
                "dry_run": effective_dry_run,
            }));
        }

        let output_path = match mode {
            TranscodeActionMode::CopyOnWrite => {
                cow_output_path_with_ext(&source_path, target_ext_override.as_deref())
            }
            TranscodeActionMode::SafeInPlace => source_path.clone(),
            TranscodeActionMode::Block => unreachable!(),
        };
        let staging_path = staging_temp_path(&source, &output_path);

        if let Some(ref rec) = recipe {
            let input_probe = probe_media_detailed(ffprobe_path, &source).await?;
            let plan = build_recipe_ffmpeg_plan(
                rec,
                &input_probe,
                inspected.size_bytes,
                &source,
                if effective_dry_run {
                    &output_path
                } else {
                    &staging_path
                },
            )?;
            match plan {
                RecipePlanOutcome::ConditionUnmet { step_id, reason } => {
                    return Ok(json!({
                        "job_id": job.id,
                        "media_file_id": file.id,
                        "source_path": source_path,
                        "status": "skipped_condition_unmet",
                        "outcome": "skipped_condition_unmet",
                        "step_id": step_id,
                        "reason": reason,
                        "recipe_version": rec.version,
                        "executed": false,
                        "dry_run": effective_dry_run,
                    }));
                }
                RecipePlanOutcome::Ready(plan) => {
                    let native_engine = plan.native.as_ref().map(Conversion::engine);
                    if effective_dry_run {
                        return Ok(json!({
                            "job_id": job.id,
                            "media_file_id": file.id,
                            "source_path": source_path,
                            "output_path": output_path,
                            "mode": mode,
                            "execution_mode": mode,
                            "status": "dry_run",
                            "outcome": "dry_run",
                            "safety": safety,
                            "ffmpeg_bin": ffmpeg_path.to_string_lossy(),
                            "native_copy_eligible": native_engine == Some("rust_packet_copy"),
                            "native_engine": native_engine,
                            "command_args": plan.command_args,
                            "conversion_recipe": rec,
                            "dry_run": true,
                            "executed": false,
                        }));
                    }

                    if self.current_cfg().dry_run {
                        return Err(MonarrError::Policy(
                            "transcode aborted (cancelled): dry_run enabled".into(),
                        ));
                    }
                    if mode == TranscodeActionMode::CopyOnWrite && output_path.try_exists()? {
                        return Err(MonarrError::Policy(
                            "transcoded sibling already exists".into(),
                        ));
                    }
                    self.ensure_job_lease_active(job).await?;
                    self.persist_pre_exec_checkpoint(
                        &file.id,
                        &job.id,
                        job.lease_owner.as_deref(),
                        &output_path,
                        mode,
                    )
                    .await?;
                    let staged = StagedOutput::new(staging_path)?;
                    if self.current_cfg().dry_run {
                        return Err(MonarrError::Policy(
                            "transcode aborted (cancelled): dry_run enabled".into(),
                        ));
                    }
                    let engine = self
                        .run_conversion(
                            Some(job),
                            plan.native.as_ref(),
                            &source,
                            &staged.path,
                            (ffmpeg_path, &plan.command_args),
                            cancel,
                        )
                        .await?;
                    let meta = tokio::fs::symlink_metadata(&staged.path).await?;
                    if !meta.is_file() || meta.len() == 0 {
                        return Err(MonarrError::Storage(
                            "transcode produced no regular output".into(),
                        ));
                    }
                    let output_probe = probe_media_detailed(ffprobe_path, &staged.path).await?;
                    plan.validate_output(&input_probe, &output_probe)?;
                    validate_decoded_media_cancellable(
                        ffmpeg_path,
                        &staged.path,
                        &output_probe.as_media_probe(),
                        Some(cancel),
                    )
                    .await?;
                    tokio::fs::File::open(&staged.path)
                        .await?
                        .sync_all()
                        .await?;
                    if self.current_cfg().dry_run {
                        return Err(MonarrError::Policy(
                            "transcode aborted (cancelled): dry_run enabled".into(),
                        ));
                    }
                    self.ensure_job_lease_active(job).await?;
                    let publication_id = self
                        .publish_transcode_with_options(
                            staged,
                            file.clone(),
                            source,
                            inspected,
                            mode,
                            Some(&job.id),
                            job.lease_owner.as_deref(),
                            target_ext_override.as_deref(),
                            Some(&policy_rev),
                        )
                        .await?;

                    return Ok(json!({
                        "job_id": job.id,
                        "media_file_id": file.id,
                        "publication_id": publication_id,
                        "source_path": source_path,
                        "output_path": output_path,
                        "output_bytes": meta.len(),
                        "mode": mode,
                        "execution_mode": mode,
                        "status": "succeeded",
                        "outcome": "completed",
                        "reversible": true,
                        "replayed": false,
                        "installed_in_claim": true,
                        "safety": safety,
                        "recipe_version": rec.version,
                        "ffmpeg_bin": (engine == "ffmpeg").then(|| ffmpeg_path.to_string_lossy()),
                        "conversion_engine": engine,
                        "command_args": if engine == "ffmpeg" { plan.command_args } else { Vec::new() },
                        "dry_run": false,
                        "executed": true,
                    }));
                }
            }
        }

        // Legacy codec-only conversion path (without a ConversionRecipe), executed claim-aware.
        let codec_lib = map_codec_to_ffmpeg(target_codec)?;
        let cmd_target = if effective_dry_run {
            &output_path
        } else {
            &staging_path
        };
        let command_args = vec![
            "-n".to_string(),
            "-nostdin".to_string(),
            "-v".to_string(),
            "error".to_string(),
            "-xerror".to_string(),
            "-protocol_whitelist".to_string(),
            "file".to_string(),
            "-i".to_string(),
            source.to_string_lossy().into_owned(),
            "-map".to_string(),
            "0".to_string(),
            "-c".to_string(),
            "copy".to_string(),
            "-c:v:0".to_string(),
            codec_lib.to_string(),
            "-threads".to_string(),
            DEFAULT_LOCAL_ENCODE_THREADS.to_string(),
            cmd_target.to_string_lossy().into_owned(),
        ];

        if effective_dry_run {
            return Ok(json!({
                "job_id": job.id,
                "media_file_id": file.id,
                "source_path": source_path,
                "output_path": output_path,
                "mode": mode,
                "execution_mode": mode,
                "status": "dry_run",
                "outcome": "dry_run",
                "safety": safety,
                "ffmpeg_bin": ffmpeg_path.to_string_lossy(),
                "command_args": command_args,
                "dry_run": true,
                "executed": false,
            }));
        }

        if self.current_cfg().dry_run {
            return Err(MonarrError::Policy(
                "transcode aborted (cancelled): dry_run enabled".into(),
            ));
        }
        if mode == TranscodeActionMode::CopyOnWrite && output_path.try_exists()? {
            return Err(MonarrError::Policy(
                "transcoded sibling already exists".into(),
            ));
        }
        self.ensure_job_lease_active(job).await?;
        self.persist_pre_exec_checkpoint(
            &file.id,
            &job.id,
            job.lease_owner.as_deref(),
            &output_path,
            mode,
        )
        .await?;
        let input = probe_media(ffprobe_path, &source).await?;
        let staged = StagedOutput::new(staging_path)?;
        if self.current_cfg().dry_run {
            return Err(MonarrError::Policy(
                "transcode aborted (cancelled): dry_run enabled".into(),
            ));
        }
        let engine = self
            .run_conversion(
                Some(job),
                Conversion::new(&staged.path, codec_lib).as_ref(),
                &source,
                &staged.path,
                (ffmpeg_path, &command_args),
                cancel,
            )
            .await?;
        let meta = tokio::fs::symlink_metadata(&staged.path).await?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(MonarrError::Storage(
                "transcode produced no regular output".into(),
            ));
        }
        let output = probe_media(ffprobe_path, &staged.path).await?;
        input.validate_conversion(&output, codec_lib)?;
        validate_decoded_media_cancellable(ffmpeg_path, &staged.path, &output, Some(cancel))
            .await?;
        tokio::fs::File::open(&staged.path)
            .await?
            .sync_all()
            .await?;
        if self.current_cfg().dry_run {
            return Err(MonarrError::Policy(
                "transcode aborted (cancelled): dry_run enabled".into(),
            ));
        }
        self.ensure_job_lease_active(job).await?;
        let publication_id = self
            .publish_transcode_with_options(
                staged,
                file.clone(),
                source,
                inspected,
                mode,
                Some(&job.id),
                job.lease_owner.as_deref(),
                None,
                Some(&policy_rev),
            )
            .await?;

        Ok(json!({
            "job_id": job.id,
            "media_file_id": file.id,
            "publication_id": publication_id,
            "source_path": source_path,
            "output_path": output_path,
            "output_bytes": meta.len(),
            "mode": mode,
            "execution_mode": mode,
            "status": "succeeded",
            "outcome": "completed",
            "reversible": true,
            "replayed": false,
            "installed_in_claim": true,
            "safety": safety,
            "ffmpeg_bin": (engine == "ffmpeg").then(|| ffmpeg_path.to_string_lossy()),
            "conversion_engine": engine,
            "command_args": if engine == "ffmpeg" { command_args } else { Vec::new() },
            "dry_run": false,
            "executed": true,
        }))
    }

    async fn persist_pre_exec_checkpoint(
        &self,
        media_file_id: &str,
        job_id: &str,
        lease_owner: Option<&str>,
        output_path: &Path,
        mode: TranscodeActionMode,
    ) -> Result<()> {
        let key = format!("publication.transcode.pending.v1.{media_file_id}");
        let val = serde_json::json!({
            "committed": false,
            "media_file_id": media_file_id,
            "job_id": job_id,
            "lease_owner": lease_owner,
            "output_path": output_path.to_string_lossy(),
            "execution_mode": mode,
            "created_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        });
        self.db.set_kv(&key, &val).await
    }

    async fn ensure_job_lease_active(&self, job: &PostprocessJobV2Row) -> Result<()> {
        let Some(ref lease_owner) = job.lease_owner else {
            return Ok(());
        };
        let job_id = job.id.clone();
        let owner = lease_owner.clone();
        let now_s = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        let active: Option<bool> = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT status = 'running'
                            AND lease_owner = ?2
                            AND dry_run = 0
                            AND lease_expires_at IS NOT NULL
                            AND julianday(lease_expires_at) > julianday(?3)
                     FROM postprocess_jobs WHERE id = ?1",
                    params![job_id, owner, now_s],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        match active {
            Some(true) => Ok(()),
            _ => Err(MonarrError::Policy(
                "postprocess job lost its claim (expired or superseded)".into(),
            )),
        }
    }

    async fn update_postprocess_job_status(
        &self,
        job: &TranscodeJob,
        catalog_item_id: Option<&str>,
        status: &str,
        dry_run: bool,
        detail_json: serde_json::Value,
    ) -> Result<()> {
        let id = job.id.clone();
        let media_file_id = job.media_file_id.clone();
        let cat_id_opt = catalog_item_id.map(ToOwned::to_owned);
        let status_owned = status.to_string();
        let now_dt = Utc::now();
        let now_s = now_dt.to_rfc3339_opts(SecondsFormat::Secs, true);
        let detail_s =
            serde_json::to_string(&detail_json).map_err(|e| MonarrError::Parse(e.to_string()))?;
        let is_terminal = matches!(status, "succeeded" | "blocked" | "dead_letter");

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let existing_status: Option<String> = tx
                    .query_row(
                        "SELECT status FROM postprocess_jobs WHERE id = ?1",
                        params![id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if let Some(cur) = existing_status {
                    if cur == "running" {
                        return Err(MonarrError::Policy(format!(
                            "refusing direct status overwrite on claimed running job '{id}'"
                        )));
                    }
                    let fin_s = is_terminal.then_some(now_s.as_str());
                    tx.execute(
                        "UPDATE postprocess_jobs
                         SET status = ?2,
                             dry_run = ?3,
                             detail_json = ?4,
                             finished_at = COALESCE(?5, finished_at),
                             updated_at = ?6
                         WHERE id = ?1 AND status != 'running'",
                        params![id, status_owned, dry_run, detail_s, fin_s, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                } else if let Some(cat_id) = cat_id_opt {
                    let row = PostprocessJobV2Row {
                        id,
                        module_id: ModuleId::Transcode.as_str().to_string(),
                        catalog_item_id: Some(cat_id),
                        media_file_id: Some(media_file_id),
                        job_kind: "transcode".to_string(),
                        status: status_owned,
                        priority: 50,
                        attempts: 0,
                        max_attempts: 5,
                        next_run_at: now_dt,
                        started_at: None,
                        finished_at: is_terminal.then_some(now_dt),
                        lease_owner: None,
                        lease_expires_at: None,
                        last_error: None,
                        inode_lock_checked: true,
                        dry_run,
                        detail_json,
                        result_json: serde_json::json!({}),
                        created_at: now_dt,
                        updated_at: now_dt,
                    };
                    // Direct execution can finish without a previously queued job.
                    Database::insert_postprocess_job_v2_tx(&tx, &row)?;
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }
}

fn evaluate_transcode_safety(
    inspect_res: Result<FileIdentity>,
    hnr_locked: bool,
) -> (SafetyVerdict, SafetyDisposition) {
    match inspect_res {
        Ok(id) => {
            let verdict = compute_safety_verdict(id.nlink, hnr_locked);
            let disp = if !verdict.safe_to_transcode_in_place || id.nlink > 1 || hnr_locked {
                SafetyDisposition::Protected
            } else {
                SafetyDisposition::KnownSafe
            };
            (verdict, disp)
        }
        Err(err) => {
            let verdict = SafetyVerdict {
                safe_to_delete_file: false,
                safe_to_transcode_in_place: false,
                hardlink_count: 0,
                hnr_locked,
                reasons: vec![format!("file stat failed (safety unknown): {err}")],
            };
            (verdict, SafetyDisposition::Unknown)
        }
    }
}

fn transcode_operation_name(mode: TranscodeActionMode) -> &'static str {
    match mode {
        TranscodeActionMode::CopyOnWrite => "transcode:copy_on_write",
        TranscodeActionMode::SafeInPlace => "transcode:safe_in_place",
        TranscodeActionMode::Block => "transcode:blocked",
    }
}

fn is_blocked_transcode_status(status: &str) -> bool {
    matches!(status.trim(), "blocked" | "blocked_hardlink_or_hnr")
}

pub(super) fn transcode_policy_revision(cfg: &TranscodeModuleConfig) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"monarr:tdarr:policy:v1:");
    hasher.update(cfg.target_codec.trim().as_bytes());
    hasher.update([
        u8::from(cfg.copy_on_write_on_hardlink),
        u8::from(cfg.respect_hnr_lock),
    ]);
    hex::encode(hasher.finalize())
}

fn job_policy_revision(
    cfg: &TranscodeModuleConfig,
    target_codec: &str,
    recipe: Option<&ConversionRecipe>,
) -> String {
    if recipe.is_none() && target_codec.trim() == cfg.target_codec.trim() {
        return transcode_policy_revision(cfg);
    }
    let mut hasher = Sha256::new();
    hasher.update(b"monarr:tdarr:job_policy:v1:");
    hasher.update(target_codec.trim().as_bytes());
    hasher.update([
        u8::from(cfg.copy_on_write_on_hardlink),
        u8::from(cfg.respect_hnr_lock),
    ]);
    if let Some(rec) = recipe {
        if let Ok(rec_json) = serde_json::to_vec(rec) {
            hasher.update(b":recipe:");
            hasher.update(&rec_json);
        }
    }
    hex::encode(hasher.finalize())
}

fn stream_sha256_file_hex(path: &Path) -> Result<String> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(MonarrError::Storage(format!(
            "cannot hash non-regular file '{}'",
            path.display()
        )));
    }
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn cow_output_path(source: &Path) -> PathBuf {
    cow_output_path_with_ext(source, None)
}

pub fn cow_output_path_with_ext(source: &Path, target_ext: Option<&str>) -> PathBuf {
    let parent = source.parent().unwrap_or_else(|| Path::new("."));
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("output");
    let ext = target_ext
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .or_else(|| {
            source
                .extension()
                .and_then(|e| e.to_str())
                .filter(|e| !e.is_empty())
        })
        .unwrap_or("mkv");
    parent.join(format!("{stem}.transcoded.{ext}"))
}

fn inspect_source(file: &MediaFileEntry, source: &Path) -> Result<FileIdentity> {
    if !std::fs::symlink_metadata(&file.path)?.is_file()
        || std::fs::canonicalize(&file.path)? != source
    {
        return Err(MonarrError::Policy(
            "transcode source path changed or is not a regular file".into(),
        ));
    }
    let current = StorageEngine::inspect_file(source)?;
    if (file.dev, file.ino, file.size_bytes) != (current.dev, current.ino, current.size_bytes) {
        return Err(MonarrError::Policy(
            "transcode source identity changed, rescan first".into(),
        ));
    }
    Ok(current)
}

fn staging_temp_path(source: &Path, target: &Path) -> PathBuf {
    let ext = target
        .extension()
        .and_then(|e| e.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mkv");
    source
        .with_file_name(format!(".monarr-transcode-{}", Uuid::new_v4()))
        .join(format!("output.{ext}"))
}

struct StagedOutput {
    path: PathBuf,
    armed: bool,
}

impl StagedOutput {
    fn new(path: PathBuf) -> Result<Self> {
        let mut dir = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.create(path.parent().expect("staged output parent"))?;
        Ok(Self { path, armed: true })
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagedOutput {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let _ = std::fs::remove_file(&self.path);
        // Never recursively delete. A retained backup remains available for manual recovery.
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

#[derive(Deserialize, PartialEq)]
struct Stream {
    codec_type: String,
    codec_name: String,
    width: Option<u32>,
    height: Option<u32>,
}

#[derive(Deserialize)]
struct ProbeFormat {
    duration: String,
}

#[derive(Deserialize)]
struct MediaProbe {
    streams: Vec<Stream>,
    format: ProbeFormat,
}

impl MediaProbe {
    fn validate_conversion(&self, output: &Self, encoder: &str) -> Result<()> {
        let expected = match encoder {
            "libx265" => "hevc",
            "libx264" => "h264",
            "libsvtav1" => "av1",
            "libvpx-vp9" => "vp9",
            other => other,
        };
        let duration = |p: &Self| {
            p.format
                .duration
                .parse::<f64>()
                .ok()
                .filter(|d| d.is_finite() && *d > 0.)
        };
        let valid_duration = duration(self)
            .zip(duration(output))
            .is_some_and(|(a, b)| (a - b).abs() <= 0.5);
        let mut video = false;
        let streams_match = self.streams.len() == output.streams.len()
            && self.streams.iter().zip(&output.streams).all(|(a, b)| {
                if a.codec_type == "video" && !video {
                    video = true;
                    b.codec_type == "video"
                        && b.codec_name == expected
                        && a.width == b.width
                        && a.height == b.height
                } else {
                    a == b
                }
            });
        if !video || !streams_match || !valid_duration {
            return Err(MonarrError::Storage(
                "transcode validation failed: unexpected streams, codec, dimensions or duration"
                    .into(),
            ));
        }
        Ok(())
    }
}

async fn probe_media(bin: &Path, path: &Path) -> Result<MediaProbe> {
    // Never trust an incomplete native projection when deciding to replace a file.
    let result = monarr_probe::ffprobe(bin, path, monarr_probe::Profile::Transcode)
        .await
        .map_err(|e| MonarrError::Storage(format!("transcode {e}")))?;
    if !result.status.success() || !result.stderr.is_empty() {
        return Err(MonarrError::Storage(
            "ffprobe could not validate transcode media".into(),
        ));
    }
    serde_json::from_slice(&result.stdout)
        .map_err(|e| MonarrError::Storage(format!("invalid transcode ffprobe result: {e}")))
}

#[derive(Default)]
struct DecodeProgress {
    out_time_secs: Option<f64>,
    ended: bool,
}

fn parse_ffmpeg_time(value: &str) -> Option<f64> {
    let mut parts = value.trim().split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let mins: f64 = parts.next()?.parse().ok()?;
    let secs: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let total = hours * 3600.0 + mins * 60.0 + secs;
    (total.is_finite() && total >= 0.0).then_some(total)
}

fn apply_progress_line(progress: &mut DecodeProgress, line: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(line)
        .map_err(|_| MonarrError::Storage("ffmpeg decode progress was not valid UTF-8".into()))?
        .trim();
    if let Some((key, val)) = text.split_once('=') {
        let val = val.trim();
        match key.trim() {
            "out_time_us" => {
                if let Ok(us) = val.parse::<i64>() {
                    if us >= 0 {
                        progress.out_time_secs = Some(us as f64 / 1_000_000.0);
                    }
                }
            }
            "out_time" => {
                if let Some(secs) = parse_ffmpeg_time(val) {
                    progress.out_time_secs = Some(secs);
                }
            }
            "progress" if val == "end" => {
                progress.ended = true;
            }
            _ => {}
        }
    }
    Ok(())
}

/// A full film decodes at little more than playback speed on a small machine.
/// Running out of time throws away the finished encode, so allow half that speed.
fn decode_time_limit(duration_secs: Option<f64>) -> Duration {
    Duration::from_secs_f64((300.0 + 2.0 * duration_secs.unwrap_or(0.0)).min(12.0 * 3600.0))
}

async fn read_decode_progress(mut stdout: tokio::process::ChildStdout) -> Result<DecodeProgress> {
    // FFmpeg reports twice a second for as long as `decode_time_limit` allows.
    const MAX_PROGRESS_BYTES: u64 = 64 * 1024 * 1024;
    const MAX_LINE_BYTES: usize = 4096;

    let mut progress = DecodeProgress::default();
    let mut pending = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut total_bytes = 0u64;

    loop {
        let n = stdout.read(&mut chunk).await?;
        if n == 0 {
            if !pending.is_empty() {
                apply_progress_line(&mut progress, &pending)?;
            }
            break;
        }
        total_bytes = total_bytes.saturating_add(n as u64);
        if total_bytes > MAX_PROGRESS_BYTES {
            return Err(MonarrError::Storage(
                "ffmpeg decode progress exceeded byte limit".into(),
            ));
        }
        let mut start = 0;
        for (i, &b) in chunk[..n].iter().enumerate() {
            if b == b'\n' {
                let slice = &chunk[start..i];
                if pending.len() + slice.len() > MAX_LINE_BYTES {
                    return Err(MonarrError::Storage(
                        "ffmpeg decode progress line exceeded limit".into(),
                    ));
                }
                pending.extend_from_slice(slice);
                apply_progress_line(&mut progress, &pending)?;
                pending.clear();
                start = i + 1;
            }
        }
        if start < n {
            let tail = &chunk[start..n];
            if pending.len() + tail.len() > MAX_LINE_BYTES {
                return Err(MonarrError::Storage(
                    "ffmpeg decode progress line exceeded limit".into(),
                ));
            }
            pending.extend_from_slice(tail);
        }
    }

    Ok(progress)
}

async fn read_bounded_stderr(stderr: tokio::process::ChildStderr) -> Result<Vec<u8>> {
    const MAX_STDERR_BYTES: u64 = 64 * 1024;
    let mut buf = Vec::new();
    stderr
        .take(MAX_STDERR_BYTES + 1)
        .read_to_end(&mut buf)
        .await?;
    if buf.len() as u64 > MAX_STDERR_BYTES {
        return Err(MonarrError::Storage(
            "ffmpeg decode stderr exceeded byte limit".into(),
        ));
    }
    Ok(buf)
}

async fn validate_decoded_media_cancellable(
    ffmpeg_path: &Path,
    path: &Path,
    probe: &MediaProbe,
    cancel: Option<&CancellationToken>,
) -> Result<()> {
    let expected_duration = probe
        .format
        .duration
        .parse::<f64>()
        .ok()
        .filter(|d| d.is_finite() && *d > 0.0);
    let limit = decode_time_limit(expected_duration);
    if expected_duration.is_some()
        && super::native::verify(path, expected_duration, limit, cancel).await?
    {
        return Ok(());
    }
    let timed_out = |_| {
        MonarrError::Storage(format!(
            "inconclusive: ffmpeg decode validation timed out after {}s",
            limit.as_secs()
        ))
    };

    let abs_path = std::path::absolute(path)?;
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-protocol_whitelist",
        "file",
        "-i",
    ])
    .arg(&abs_path)
    .args(["-map", "0:v"]);
    if probe.streams.iter().any(|s| s.codec_type == "audio") {
        cmd.args(["-map", "0:a"]);
    }
    configure_clean_tdarr_ffmpeg_command(&mut cmd);
    let mut child = cmd
        .args(["-progress", "pipe:1", "-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            MonarrError::Storage(format!("failed to launch ffmpeg decode validation: {e}"))
        })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| MonarrError::Storage("missing ffmpeg decode stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| MonarrError::Storage("missing ffmpeg decode stderr".into()))?;

    let decode_outcome: Result<(DecodeProgress, Vec<u8>, std::process::ExitStatus)> = {
        let decode_fut = tokio::time::timeout(limit, async {
            let (progress, stderr_bytes) =
                tokio::try_join!(read_decode_progress(stdout), read_bounded_stderr(stderr))?;
            let status = child.wait().await?;
            Ok::<_, MonarrError>((progress, stderr_bytes, status))
        });

        match cancel {
            Some(tok) => tokio::select! {
                biased;
                _ = tok.cancelled() => {
                    Err(MonarrError::Policy("transcode decode validation cancelled".into()))
                }
                res = decode_fut => match res {
                    Ok(inner) => inner,
                    Err(e) => Err(timed_out(e)),
                },
            },
            None => match decode_fut.await {
                Ok(inner) => inner,
                Err(e) => Err(timed_out(e)),
            },
        }
    };

    let (progress, stderr_bytes, status) = match decode_outcome {
        Ok(v) => v,
        Err(err) => {
            kill_and_reap_tdarr_ffmpeg(&mut child).await;
            return Err(err);
        }
    };

    if !status.success() || !stderr_bytes.is_empty() {
        let err_snip = String::from_utf8_lossy(&stderr_bytes);
        let trimmed = err_snip.trim();
        let msg = if trimmed.is_empty() {
            format!("transcode decode validation failed ({status})")
        } else {
            format!("transcode decode validation failed ({status}): {trimmed}")
        };
        return Err(MonarrError::Storage(msg));
    }
    if !progress.ended {
        return Err(MonarrError::Storage(
            "transcode decode validation did not complete".into(),
        ));
    }

    let decoded_duration = progress.out_time_secs.filter(|d| d.is_finite() && *d > 0.0);
    let valid_timeline =
        expected_duration
            .zip(decoded_duration)
            .is_some_and(|(expected, decoded)| {
                let min_expected = (expected - 0.5).max(expected * 0.5);
                decoded >= min_expected && decoded <= expected + 0.5
            });
    if !valid_timeline {
        return Err(MonarrError::Storage(
            "transcode decode validation failed: decoded timeline truncated or incomplete".into(),
        ));
    }

    Ok(())
}

fn map_codec_to_ffmpeg(codec: &str) -> Result<&'static str> {
    match codec.trim().to_ascii_lowercase().as_str() {
        "hevc" | "h265" | "x265" | "libx265" => Ok("libx265"),
        "h264" | "avc" | "x264" | "libx264" => Ok("libx264"),
        "av1" | "libsvtav1" => Ok("libsvtav1"),
        "vp9" | "libvpx-vp9" => Ok("libvpx-vp9"),
        other => Err(MonarrError::Policy(format!(
            "unsupported transcode target codec '{other}'"
        ))),
    }
}

async fn read_stderr_capped(
    mut stderr: tokio::process::ChildStderr,
    max_bytes: usize,
) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 4096];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let remaining = max_bytes.saturating_sub(kept.len());
                if remaining > 0 {
                    let take = n.min(remaining);
                    kept.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    (kept, truncated)
}

fn configure_clean_tdarr_ffmpeg_command(cmd: &mut Command) {
    cmd.env_clear().env("LC_ALL", "C");
    for key in [
        "PATH",
        "HOME",
        "LANG",
        "TMPDIR",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
        "LIBVA_DRIVER_NAME",
        "LIBVA_DRIVERS_PATH",
        "NVIDIA_VISIBLE_DEVICES",
        "NVIDIA_DRIVER_CAPABILITIES",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    #[cfg(unix)]
    cmd.process_group(0);
}

async fn kill_and_reap_tdarr_ffmpeg(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id().filter(|&p| p > 1) {
        monarr_core::process::kill_child_group(pid);
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
}

async fn run_ffmpeg_cancellable(
    ffmpeg_path: &Path,
    command_args: &[String],
    cancel: &CancellationToken,
) -> Result<()> {
    const ENCODE_TIMEOUT_SECS: u64 = 6 * 3600;
    const MAX_ENCODE_STDERR_BYTES: usize = 64 * 1024;

    if cancel.is_cancelled() {
        return Err(MonarrError::Policy("transcode cancelled".into()));
    }
    let mut cmd = Command::new(ffmpeg_path);
    configure_clean_tdarr_ffmpeg_command(&mut cmd);
    cmd.args(command_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let stderr = child.stderr.take();
    let run_outcome: Result<(std::process::ExitStatus, Vec<u8>, bool)> = {
        let run_fut = tokio::time::timeout(Duration::from_secs(ENCODE_TIMEOUT_SECS), async {
            let stderr_fut = async {
                match stderr {
                    Some(se) => read_stderr_capped(se, MAX_ENCODE_STDERR_BYTES).await,
                    None => (Vec::new(), false),
                }
            };
            let (stderr_res, status_res) = tokio::join!(stderr_fut, child.wait());
            let status = status_res?;
            Ok::<_, MonarrError>((status, stderr_res.0, stderr_res.1))
        });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                Err(MonarrError::Policy("transcode cancelled".into()))
            }
            res = run_fut => match res {
                Ok(inner) => inner,
                Err(_) => Err(MonarrError::Storage(format!(
                    "inconclusive: transcode timed out after {ENCODE_TIMEOUT_SECS}s"
                ))),
            },
        }
    };
    let (status, stderr_bytes, truncated) = match run_outcome {
        Ok(v) => v,
        Err(err) => {
            kill_and_reap_tdarr_ffmpeg(&mut child).await;
            return Err(err);
        }
    };
    if !status.success() {
        let err_snip = String::from_utf8_lossy(&stderr_bytes);
        let suffix = if truncated { " [stderr truncated]" } else { "" };
        return Err(MonarrError::Internal(format!(
            "transcode failed ({status}): {}{suffix}",
            err_snip.trim()
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Default, Deserialize)]
struct DetailedProbeStream {
    #[serde(default)]
    index: usize,
    codec_type: String,
    codec_name: String,
    width: Option<u32>,
    height: Option<u32>,
    #[serde(default)]
    bit_rate: Option<String>,
    #[serde(default)]
    tags: HashMap<String, String>,
    #[serde(default)]
    disposition: HashMap<String, i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct DetailedProbeFormat {
    #[serde(default)]
    format_name: Option<String>,
    #[serde(default)]
    duration: String,
    #[serde(default)]
    bit_rate: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct DetailedMediaProbe {
    #[serde(default)]
    streams: Vec<DetailedProbeStream>,
    format: DetailedProbeFormat,
}

impl DetailedMediaProbe {
    fn as_media_probe(&self) -> MediaProbe {
        MediaProbe {
            streams: self
                .streams
                .iter()
                .map(|s| Stream {
                    codec_type: s.codec_type.clone(),
                    codec_name: s.codec_name.clone(),
                    width: s.width,
                    height: s.height,
                })
                .collect(),
            format: ProbeFormat {
                duration: self.format.duration.clone(),
            },
        }
    }

    fn primary_video(&self) -> Option<&DetailedProbeStream> {
        self.streams.iter().find(|s| s.codec_type == "video")
    }

    fn duration_secs(&self) -> Option<f64> {
        self.format
            .duration
            .parse::<f64>()
            .ok()
            .filter(|d| d.is_finite() && *d > 0.0)
    }

    fn bitrate_bps(&self) -> Option<u64> {
        self.format
            .bit_rate
            .as_deref()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .or_else(|| {
                self.primary_video()
                    .and_then(|v| v.bit_rate.as_deref())
                    .and_then(|s| s.trim().parse::<u64>().ok())
            })
    }
}

async fn probe_media_detailed(bin: &Path, path: &Path) -> Result<DetailedMediaProbe> {
    let result = monarr_probe::ffprobe(bin, path, monarr_probe::Profile::Integrity)
        .await
        .map_err(|e| MonarrError::Storage(format!("transcode {e}")))?;
    if !result.status.success() || !result.stderr.is_empty() {
        return Err(MonarrError::Storage(
            "ffprobe could not validate transcode media".into(),
        ));
    }
    serde_json::from_slice(&result.stdout)
        .map_err(|e| MonarrError::Storage(format!("invalid transcode ffprobe result: {e}")))
}

fn normalize_lang_tag(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "en" | "eng" | "english" => "eng".to_string(),
        "es" | "spa" | "spanish" => "spa".to_string(),
        "fr" | "fra" | "fre" | "french" => "fra".to_string(),
        "de" | "deu" | "ger" | "german" => "deu".to_string(),
        "it" | "ita" | "italian" => "ita".to_string(),
        "pt" | "por" | "portuguese" => "por".to_string(),
        "ja" | "jpn" | "japanese" => "jpn".to_string(),
        "ko" | "kor" | "korean" => "kor".to_string(),
        "zh" | "zho" | "chi" | "chinese" => "zho".to_string(),
        "ru" | "rus" | "russian" => "rus".to_string(),
        "nl" | "nld" | "dut" | "dutch" => "nld".to_string(),
        "pl" | "pol" | "polish" => "pol".to_string(),
        "sv" | "swe" | "swedish" => "swe".to_string(),
        "no" | "nor" | "nob" | "nno" | "norwegian" => "nor".to_string(),
        "da" | "dan" | "danish" => "dan".to_string(),
        "fi" | "fin" | "finnish" => "fin".to_string(),
        "ar" | "ara" | "arabic" => "ara".to_string(),
        "hi" | "hin" | "hindi" => "hin".to_string(),
        other => other.to_string(),
    }
}

fn stream_lang(stream: &DetailedProbeStream) -> Option<String> {
    stream
        .tags
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("language"))
        .map(|(_, v)| normalize_lang_tag(v))
        .filter(|s| !s.is_empty())
}

fn normalize_codec_name(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hevc" | "h265" | "x265" | "libx265" | "hevc_nvenc" | "hevc_vaapi" | "hevc_qsv"
        | "hevc_videotoolbox" => "hevc".to_string(),
        "h264" | "avc" | "x264" | "libx264" | "h264_nvenc" | "h264_vaapi" | "h264_qsv"
        | "h264_videotoolbox" => "h264".to_string(),
        "av1" | "libsvtav1" | "av1_nvenc" | "av1_qsv" | "av1_vaapi" => "av1".to_string(),
        "vp9" | "libvpx-vp9" => "vp9".to_string(),
        other => other.to_string(),
    }
}

fn normalize_container_name(raw: &str) -> Option<String> {
    match raw
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "mkv" | "matroska" | "matroska,webm" => Some("mkv".to_string()),
        "mp4" | "m4v" | "mov,mp4,m4a,3gp,3g2,mj2" => Some("mp4".to_string()),
        "webm" => Some("webm".to_string()),
        "avi" => Some("avi".to_string()),
        "ts" | "mpegts" => Some("mpegts".to_string()),
        _ => None,
    }
}

fn container_matches_probe(probe: &DetailedMediaProbe, source: &Path, targets: &[String]) -> bool {
    let ext_norm = source
        .extension()
        .and_then(|e| e.to_str())
        .and_then(normalize_container_name);
    let fmt_norms: Vec<String> = probe
        .format
        .format_name
        .as_deref()
        .map(|raw| {
            let mut out = Vec::new();
            if let Some(full) = normalize_container_name(raw) {
                out.push(full);
            }
            for part in raw.split(',') {
                if let Some(p) = normalize_container_name(part) {
                    out.push(p);
                }
            }
            out
        })
        .unwrap_or_default();

    targets.iter().any(|t| {
        let Some(norm_target) = normalize_container_name(t) else {
            return false;
        };
        ext_norm.as_deref() == Some(norm_target.as_str())
            || fmt_norms.iter().any(|f| f == &norm_target)
    })
}

fn evaluate_condition(
    cond: &ConversionCondition,
    probe: &DetailedMediaProbe,
    file_size_bytes: u64,
    source: &Path,
) -> std::result::Result<(), String> {
    match cond {
        ConversionCondition::CodecMatch { codecs, negate } => {
            let actual = probe
                .primary_video()
                .map(|v| normalize_codec_name(&v.codec_name))
                .unwrap_or_default();
            let matched = codecs
                .iter()
                .any(|c| normalize_codec_name(c) == actual && !actual.is_empty());
            let pass = if *negate { !matched } else { matched };
            if pass {
                Ok(())
            } else {
                Err(format!("video codec '{actual}' did not match filter"))
            }
        }
        ConversionCondition::ResolutionBounds {
            min_width,
            max_width,
            min_height,
            max_height,
        } => {
            let Some(v) = probe.primary_video() else {
                return Err("missing primary video stream for resolution filter".into());
            };
            let w = v.width.unwrap_or(0);
            let h = v.height.unwrap_or(0);
            if min_width.is_some_and(|m| w < m)
                || max_width.is_some_and(|m| w > m)
                || min_height.is_some_and(|m| h < m)
                || max_height.is_some_and(|m| h > m)
            {
                return Err(format!("resolution {w}x{h} outside filter bounds"));
            }
            Ok(())
        }
        ConversionCondition::ContainerMatch { containers, negate } => {
            let matched = container_matches_probe(probe, source, containers);
            let pass = if *negate { !matched } else { matched };
            if pass {
                Ok(())
            } else {
                Err("container format did not match filter".into())
            }
        }
        ConversionCondition::BitrateBounds { min_bps, max_bps } => {
            let bps = probe
                .bitrate_bps()
                .ok_or_else(|| "bitrate unavailable for bitrate filter".to_string())?;
            if min_bps.is_some_and(|m| bps < m) || max_bps.is_some_and(|m| bps > m) {
                return Err(format!("bitrate {bps} bps outside filter bounds"));
            }
            Ok(())
        }
        ConversionCondition::SizeBounds {
            min_bytes,
            max_bytes,
        } => {
            if min_bytes.is_some_and(|m| file_size_bytes < m)
                || max_bytes.is_some_and(|m| file_size_bytes > m)
            {
                return Err(format!(
                    "file size {file_size_bytes} bytes outside filter bounds"
                ));
            }
            Ok(())
        }
    }
}

enum RecipePlanOutcome {
    ConditionUnmet { step_id: String, reason: String },
    Ready(RecipeExecutionPlan),
}

struct RecipeExecutionPlan {
    native: Option<Conversion>,
    command_args: Vec<String>,
    expected_video_codec: Option<String>,
    expected_stream_indices: Vec<usize>,
}

fn resolved_stream_index(pos: usize, stream: &DetailedProbeStream) -> usize {
    if stream.index == 0 && pos > 0 {
        pos
    } else {
        stream.index
    }
}

fn is_valid_vaapi_device(dev: &str) -> bool {
    let Some(name) = dev.strip_prefix("/dev/dri/") else {
        return false;
    };
    if name.contains('/') || name.contains("..") || name.contains('\0') {
        return false;
    }
    let digits = name
        .strip_prefix("renderD")
        .or_else(|| name.strip_prefix("card"));
    digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

fn validate_encode_preset(
    preset: &str,
    hw: &HardwareEncodeDescriptor,
    encoder: &str,
) -> Result<String> {
    let trimmed = preset.trim().to_ascii_lowercase();
    let allowed = match hw {
        HardwareEncodeDescriptor::Cpu { .. } => match encoder {
            "libsvtav1" => trimmed
                .parse::<u8>()
                .is_ok_and(|n| n <= 13 && trimmed == n.to_string()),
            "libx264" | "libx265" => matches!(
                trimmed.as_str(),
                "ultrafast"
                    | "superfast"
                    | "veryfast"
                    | "faster"
                    | "fast"
                    | "medium"
                    | "slow"
                    | "slower"
                    | "veryslow"
                    | "placebo"
            ),
            _ => false,
        },
        HardwareEncodeDescriptor::Nvenc { .. } => matches!(
            trimmed.as_str(),
            "p1" | "p2"
                | "p3"
                | "p4"
                | "p5"
                | "p6"
                | "p7"
                | "default"
                | "slow"
                | "medium"
                | "fast"
                | "hp"
                | "hq"
                | "bd"
                | "ll"
                | "llhq"
                | "llhp"
                | "lossless"
                | "losslesshp"
        ),
        HardwareEncodeDescriptor::Qsv { .. } => matches!(
            trimmed.as_str(),
            "veryfast" | "faster" | "fast" | "medium" | "slow" | "slower" | "veryslow"
        ),
        HardwareEncodeDescriptor::Vaapi { .. } | HardwareEncodeDescriptor::VideoToolbox { .. } => {
            false
        }
    };
    if !allowed {
        return Err(MonarrError::Policy(format!(
            "unsupported encode preset '{preset}' for encoder '{encoder}'"
        )));
    }
    Ok(trimmed)
}

impl RecipeExecutionPlan {
    fn validate_output(
        &self,
        input: &DetailedMediaProbe,
        output: &DetailedMediaProbe,
    ) -> Result<()> {
        let valid_duration = input
            .duration_secs()
            .zip(output.duration_secs())
            .is_some_and(|(a, b)| (a - b).abs() <= 0.5);
        if !valid_duration {
            return Err(MonarrError::Storage(
                "transcode validation failed: output duration mismatch".into(),
            ));
        }

        let expected_inputs: Vec<&DetailedProbeStream> = self
            .expected_stream_indices
            .iter()
            .filter_map(|idx| {
                input
                    .streams
                    .iter()
                    .enumerate()
                    .find(|(pos, s)| resolved_stream_index(*pos, s) == *idx)
                    .map(|(_, s)| s)
            })
            .collect();

        if expected_inputs.is_empty() || expected_inputs.len() != output.streams.len() {
            return Err(MonarrError::Storage(
                "transcode validation failed: unexpected output stream count".into(),
            ));
        }

        let mut saw_video = false;
        for (inp, out) in expected_inputs.iter().zip(&output.streams) {
            if inp.codec_type != out.codec_type {
                return Err(MonarrError::Storage(
                    "transcode validation failed: stream type mismatch".into(),
                ));
            }
            if inp.codec_type == "video" && !saw_video {
                saw_video = true;
                if inp.width != out.width || inp.height != out.height {
                    return Err(MonarrError::Storage(
                        "transcode validation failed: video dimensions mismatch".into(),
                    ));
                }
                let expected_codec = self
                    .expected_video_codec
                    .as_deref()
                    .map(normalize_codec_name)
                    .unwrap_or_else(|| normalize_codec_name(&inp.codec_name));
                if normalize_codec_name(&out.codec_name) != expected_codec {
                    return Err(MonarrError::Storage(
                        "transcode validation failed: unexpected output video codec".into(),
                    ));
                }
            } else if inp.codec_name != out.codec_name {
                return Err(MonarrError::Storage(
                    "transcode validation failed: unexpected non-video stream codec".into(),
                ));
            }
        }
        if !saw_video {
            return Err(MonarrError::Storage(
                "transcode validation failed: missing primary video stream".into(),
            ));
        }
        Ok(())
    }
}

fn recipe_target_extension(recipe: &ConversionRecipe) -> Option<String> {
    let mut out = None;
    for step in &recipe.steps {
        if let ConversionStep::ContainerRemux {
            target_container, ..
        } = step
        {
            if let Some(norm) = normalize_container_name(target_container) {
                if norm == "mkv" || norm == "mp4" {
                    out = Some(norm);
                }
            }
        }
    }
    out
}

fn resolve_encoder_and_hw_args(
    codec: &str,
    hw: &HardwareEncodeDescriptor,
) -> Result<(Vec<String>, &'static str, String)> {
    let norm = normalize_codec_name(codec);
    let mut pre_input = Vec::new();
    let encoder: &'static str = match hw {
        HardwareEncodeDescriptor::Cpu { .. } => match norm.as_str() {
            "hevc" => "libx265",
            "h264" => "libx264",
            "av1" => "libsvtav1",
            "vp9" => "libvpx-vp9",
            _ => {
                return Err(MonarrError::Policy(format!(
                    "unsupported conversion video codec '{codec}'"
                )))
            }
        },
        HardwareEncodeDescriptor::Vaapi { device, .. } => {
            if let Some(dev) = device.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if !is_valid_vaapi_device(dev) {
                    return Err(MonarrError::Policy(
                        "vaapi device must strictly match /dev/dri/(renderD|card)[0-9]+".into(),
                    ));
                }
                pre_input.push("-vaapi_device".to_string());
                pre_input.push(dev.to_string());
            }
            match norm.as_str() {
                "hevc" => "hevc_vaapi",
                "h264" => "h264_vaapi",
                "av1" => "av1_vaapi",
                _ => {
                    return Err(MonarrError::Policy(format!(
                        "unsupported vaapi codec '{codec}'"
                    )))
                }
            }
        }
        HardwareEncodeDescriptor::Nvenc { .. } => match norm.as_str() {
            "hevc" => "hevc_nvenc",
            "h264" => "h264_nvenc",
            "av1" => "av1_nvenc",
            _ => {
                return Err(MonarrError::Policy(format!(
                    "unsupported nvenc codec '{codec}'"
                )))
            }
        },
        HardwareEncodeDescriptor::Qsv { .. } => match norm.as_str() {
            "hevc" => "hevc_qsv",
            "h264" => "h264_qsv",
            "av1" => "av1_qsv",
            _ => {
                return Err(MonarrError::Policy(format!(
                    "unsupported qsv codec '{codec}'"
                )))
            }
        },
        HardwareEncodeDescriptor::VideoToolbox { .. } => match norm.as_str() {
            "hevc" => "hevc_videotoolbox",
            "h264" => "h264_videotoolbox",
            _ => {
                return Err(MonarrError::Policy(format!(
                    "unsupported videotoolbox codec '{codec}'"
                )))
            }
        },
    };
    Ok((pre_input, encoder, norm))
}

fn build_recipe_ffmpeg_plan(
    recipe: &ConversionRecipe,
    probe: &DetailedMediaProbe,
    file_size_bytes: u64,
    source: &Path,
    target: &Path,
) -> Result<RecipePlanOutcome> {
    if recipe.version != CONVERSION_RECIPE_VERSION {
        return Err(MonarrError::Policy(format!(
            "unsupported conversion recipe version {}",
            recipe.version
        )));
    }
    if recipe.distributed_execution {
        return Err(MonarrError::Policy(
            "distributed/remote conversion workers are disabled".into(),
        ));
    }

    for step in &recipe.steps {
        if let ConversionStep::FilterCondition { id, condition } = step {
            if let Err(reason) = evaluate_condition(condition, probe, file_size_bytes, source) {
                return Ok(RecipePlanOutcome::ConditionUnmet {
                    step_id: id.clone(),
                    reason,
                });
            }
        }
    }

    let mut remux_container: Option<String> = None;
    let mut encode_step: Option<(&str, &HardwareEncodeDescriptor, Option<u8>, Option<&str>)> = None;
    let mut stream_selects: Vec<&ConversionStep> = Vec::new();

    for step in &recipe.steps {
        match step {
            ConversionStep::FilterCondition { .. } | ConversionStep::HealthCheck { .. } => {}
            ConversionStep::ContainerRemux {
                target_container, ..
            } => {
                let norm = normalize_container_name(target_container).ok_or_else(|| {
                    MonarrError::Policy(format!("unsupported remux container '{target_container}'"))
                })?;
                if norm != "mkv" && norm != "mp4" {
                    return Err(MonarrError::Policy(format!(
                        "unsupported remux container '{target_container}'"
                    )));
                }
                remux_container = Some(norm);
            }
            ConversionStep::StreamSelect { .. } => {
                stream_selects.push(step);
            }
            ConversionStep::EncodeVideo {
                codec,
                hardware,
                crf,
                preset,
                ..
            } => {
                encode_step = Some((codec.as_str(), hardware, *crf, preset.as_deref()));
            }
        }
    }

    // Build selected stream list (in input stream order) while preserving required
    // video streams and at least one default/primary audio track if audio exists.
    let mut selected_indices: Vec<usize> = Vec::new();
    let input_audio: Vec<&DetailedProbeStream> = probe
        .streams
        .iter()
        .filter(|s| s.codec_type == "audio")
        .collect();
    let mut kept_audio_indices: Vec<usize> = Vec::new();

    for (pos, stream) in probe.streams.iter().enumerate() {
        let idx = resolved_stream_index(pos, stream);
        match stream.codec_type.as_str() {
            "video" => {
                selected_indices.push(idx);
            }
            "audio" => {
                let mut keep = true;
                for sel in &stream_selects {
                    if let ConversionStep::StreamSelect {
                        keep_audio_languages,
                        strip_audio_languages,
                        ..
                    } = sel
                    {
                        let lang = stream_lang(stream);
                        if !keep_audio_languages.is_empty() {
                            // A track without a language is kept: nobody can tell what it is.
                            let allowed = lang.as_ref().is_none_or(|l| {
                                keep_audio_languages
                                    .iter()
                                    .any(|k| normalize_lang_tag(k) == *l)
                            });
                            if !allowed {
                                keep = false;
                            }
                        }
                        if keep && !strip_audio_languages.is_empty() {
                            let stripped = lang.as_ref().is_some_and(|l| {
                                strip_audio_languages
                                    .iter()
                                    .any(|s| normalize_lang_tag(s) == *l)
                            });
                            if stripped {
                                keep = false;
                            }
                        }
                    }
                }
                if keep {
                    kept_audio_indices.push(idx);
                    selected_indices.push(idx);
                }
            }
            "subtitle" => {
                let mut keep = true;
                for sel in &stream_selects {
                    if let ConversionStep::StreamSelect {
                        keep_subtitle_languages,
                        strip_subtitle_languages,
                        ..
                    } = sel
                    {
                        let lang = stream_lang(stream);
                        if !keep_subtitle_languages.is_empty() {
                            let allowed = lang.as_ref().is_none_or(|l| {
                                keep_subtitle_languages
                                    .iter()
                                    .any(|k| normalize_lang_tag(k) == *l)
                            });
                            if !allowed {
                                keep = false;
                            }
                        }
                        if keep && !strip_subtitle_languages.is_empty() {
                            let stripped = lang.as_ref().is_some_and(|l| {
                                strip_subtitle_languages
                                    .iter()
                                    .any(|s| normalize_lang_tag(s) == *l)
                            });
                            if stripped {
                                keep = false;
                            }
                        }
                    }
                }
                if keep {
                    selected_indices.push(idx);
                }
            }
            _ => {
                if stream_selects.is_empty() {
                    selected_indices.push(idx);
                }
            }
        }
    }

    // Preserve required/default audio stream if audio exists and selection would strip all of it.
    if !input_audio.is_empty() && kept_audio_indices.is_empty() {
        let default_audio = input_audio
            .iter()
            .find(|s| s.disposition.get("default").copied() == Some(1))
            .copied()
            .unwrap_or(input_audio[0]);
        let fallback_idx = probe
            .streams
            .iter()
            .position(|s| std::ptr::eq(s, default_audio))
            .map(|pos| resolved_stream_index(pos, default_audio))
            .unwrap_or(default_audio.index);
        selected_indices.push(fallback_idx);
        selected_indices.sort_unstable();
    }

    let mut command_args = vec![
        "-n".to_string(),
        "-nostdin".to_string(),
        "-v".to_string(),
        "error".to_string(),
        "-xerror".to_string(),
        "-protocol_whitelist".to_string(),
        "file".to_string(),
    ];

    let mut expected_video_codec = None;
    if let Some((codec, hw, crf, preset)) = encode_step {
        let (pre_input, encoder, norm_codec) = resolve_encoder_and_hw_args(codec, hw)?;
        command_args.extend(pre_input);
        command_args.push("-i".to_string());
        command_args.push(source.to_string_lossy().into_owned());
        for idx in &selected_indices {
            command_args.push("-map".to_string());
            command_args.push(format!("0:{idx}"));
        }
        command_args.extend([
            "-c".to_string(),
            "copy".to_string(),
            "-c:v:0".to_string(),
            encoder.to_string(),
            "-threads".to_string(),
            hw.threads().to_string(),
        ]);
        if matches!(hw, HardwareEncodeDescriptor::Vaapi { .. }) {
            // ffmpeg keeps 10-bit video when p010 is offered. H.264 encoders take 8-bit only.
            let format = if norm_codec == "h264" {
                "nv12"
            } else {
                "nv12|p010"
            };
            // Only the first video stream is encoded. A filter on copied cover art is an error.
            command_args.push("-filter:v:0".to_string());
            command_args.push(format!("format={format},hwupload"));
        }
        if let Some(crf_val) = crf {
            let clamped = crf_val.clamp(0, 51);
            match hw {
                HardwareEncodeDescriptor::Cpu { .. } => {
                    command_args.push("-crf".to_string());
                    command_args.push(clamped.to_string());
                }
                HardwareEncodeDescriptor::Vaapi { .. } => {
                    command_args.push("-qp".to_string());
                    command_args.push(clamped.to_string());
                }
                HardwareEncodeDescriptor::Nvenc { .. } => {
                    command_args.push("-cq".to_string());
                    command_args.push(clamped.to_string());
                }
                HardwareEncodeDescriptor::Qsv { .. } => {
                    command_args.push("-global_quality".to_string());
                    command_args.push(clamped.to_string());
                }
                HardwareEncodeDescriptor::VideoToolbox { .. } => {
                    // VideoToolbox uses `-q:v` in 1..=100 where higher means better quality.
                    let qv = (100u16.saturating_sub(u16::from(clamped) * 100 / 51)).clamp(1, 100);
                    command_args.push("-q:v".to_string());
                    command_args.push(qv.to_string());
                }
            }
        }
        let requested_preset =
            preset
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| match hw {
                    HardwareEncodeDescriptor::Nvenc {
                        preset: Some(ref p),
                        ..
                    } => {
                        let t = p.trim();
                        (!t.is_empty()).then_some(t)
                    }
                    _ => None,
                });
        if let Some(p) = requested_preset {
            let valid_preset = validate_encode_preset(p, hw, encoder)?;
            command_args.push("-preset".to_string());
            command_args.push(valid_preset);
        }
        expected_video_codec = Some(norm_codec);
    } else {
        command_args.push("-i".to_string());
        command_args.push(source.to_string_lossy().into_owned());
        for idx in &selected_indices {
            command_args.push("-map".to_string());
            command_args.push(format!("0:{idx}"));
        }
        command_args.extend(["-c".to_string(), "copy".to_string()]);
    }

    if let Some(ref container) = remux_container {
        let fmt = match container.as_str() {
            "mkv" => "matroska",
            "mp4" => "mp4",
            other => other,
        };
        command_args.push("-f".to_string());
        command_args.push(fmt.to_string());
    }
    command_args.push(target.to_string_lossy().into_owned());

    let mut native = Conversion::new(target, expected_video_codec.as_deref().unwrap_or("copy"));
    if let Some((_, hw, crf, preset)) = encode_step {
        if !matches!(hw, HardwareEncodeDescriptor::Cpu { .. }) {
            native = None;
        } else if let Some(plan) = &mut native {
            plan.quality = crf.map(|value| value.min(51));
            plan.preset = preset
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
    }
    if let Some(plan) = &mut native {
        plan.streams = selected_indices.clone();
    }
    Ok(RecipePlanOutcome::Ready(RecipeExecutionPlan {
        native,
        command_args,
        expected_video_codec,
        expected_stream_indices: selected_indices,
    }))
}

fn is_worker_recipe_spec(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj.get("source_kind").is_some() || obj.get("name").is_some() {
        return false;
    }
    let Some(steps) = obj.get("steps").and_then(Value::as_array) else {
        return false;
    };
    obj.get("version").is_some()
        && steps.iter().all(|s| {
            s.as_object()
                .is_some_and(|so| so.get("op").is_none() && so.get("after").is_some())
        })
}

fn extract_job_recipe(detail_json: &Value) -> Option<TranslationOutcome> {
    if let Some(recipe_val) = detail_json.get("conversion_recipe") {
        return Some(translate_flow_preset(recipe_val));
    }
    // Backwards compatibility for legacy ConversionRecipe/preset callers while avoiding
    // collision with `monarr_postprocess::worker::RecipeSpec` stored at `detail_json["recipe"]`.
    if let Some(recipe_val) = detail_json.get("recipe") {
        if !is_worker_recipe_spec(recipe_val) {
            return Some(translate_flow_preset(recipe_val));
        }
    }
    if let Some(preset_val) = detail_json
        .get("preset")
        .or_else(|| detail_json.get("tdarr_preset"))
        .or_else(|| detail_json.get("flow"))
    {
        return Some(translate_flow_preset(preset_val));
    }
    if detail_json.get("flowPlugins").is_some()
        || detail_json.get("plugins").is_some()
        || detail_json.get("nodes").is_some()
        || detail_json.get("Nodes").is_some()
    {
        return Some(translate_flow_preset(detail_json));
    }
    None
}

fn detect_source_kind(preset: &Value) -> ConversionSourceKind {
    if let Some(src) = preset
        .get("source")
        .or_else(|| preset.get("source_kind"))
        .or_else(|| preset.get("format"))
        .and_then(Value::as_str)
    {
        match src.trim().to_ascii_lowercase().as_str() {
            "tdarr" => return ConversionSourceKind::Tdarr,
            "unmanic" => return ConversionSourceKind::Unmanic,
            "fileflows" | "file_flows" => return ConversionSourceKind::FileFlows,
            "local" => return ConversionSourceKind::Local,
            _ => {}
        }
    }
    if preset.get("flowPlugins").is_some() {
        return ConversionSourceKind::Tdarr;
    }
    if preset.get("Nodes").is_some()
        || preset
            .get("nodes")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|n| n.get("FlowElementUid").is_some() || n.get("uid").is_some())
            })
    {
        return ConversionSourceKind::FileFlows;
    }
    if preset.get("library_config").is_some()
        || preset
            .get("plugins")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|p| p.get("plugin_id").is_some()))
    {
        return ConversionSourceKind::Unmanic;
    }
    ConversionSourceKind::Tdarr
}

fn has_distributed_or_remote_flag(val: &Value) -> bool {
    const FORBIDDEN_KEYS: &[&str] = &[
        "distributed",
        "distributed_execution",
        "remote_worker",
        "remote_workers",
        "remote_node",
        "remoteWorker",
        "remoteNode",
        "requireRemote",
        "worker_pool",
        "node_pool",
        "nodePool",
        "worker_url",
        "workerUrl",
        "lease_endpoint",
    ];
    match val {
        Value::Object(map) => map.iter().any(|(k, v)| {
            if FORBIDDEN_KEYS.contains(&k.as_str()) {
                match v {
                    Value::Bool(b) => *b,
                    Value::String(s) => !s.trim().is_empty(),
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(o) => !o.is_empty(),
                    Value::Null => false,
                    Value::Number(n) => n.as_u64().is_some_and(|u| u > 0),
                }
            } else {
                has_distributed_or_remote_flag(v)
            }
        }),
        Value::Array(arr) => arr.iter().any(has_distributed_or_remote_flag),
        _ => false,
    }
}

fn json_string_list(val: Option<&Value>) -> Vec<String> {
    let Some(v) = val else {
        return Vec::new();
    };
    match v {
        Value::Array(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        Value::String(s) => s
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_hw_descriptor(inputs: &Value) -> std::result::Result<HardwareEncodeDescriptor, String> {
    let threads = inputs
        .get("threads")
        .or_else(|| inputs.get("max_threads"))
        .and_then(Value::as_u64)
        .and_then(|n| u8::try_from(n).ok())
        .unwrap_or(DEFAULT_LOCAL_ENCODE_THREADS)
        .clamp(1, MAX_LOCAL_ENCODE_THREADS);
    let backend = inputs
        .get("hardware")
        .or_else(|| inputs.get("hw_accel"))
        .or_else(|| inputs.get("hardwareEncoding"))
        .or_else(|| inputs.get("hardwareType"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "cpu".to_string());
    match backend.as_str() {
        "" | "cpu" | "none" | "software" | "false" => Ok(HardwareEncodeDescriptor::Cpu { threads }),
        "vaapi" => Ok(HardwareEncodeDescriptor::Vaapi {
            device: inputs
                .get("vaapi_device")
                .or_else(|| inputs.get("device"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            threads,
        }),
        "nvenc" | "cuda" => Ok(HardwareEncodeDescriptor::Nvenc {
            preset: inputs
                .get("preset")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            threads,
        }),
        "qsv" => Ok(HardwareEncodeDescriptor::Qsv { threads }),
        "videotoolbox" => Ok(HardwareEncodeDescriptor::VideoToolbox { threads }),
        other => Err(format!("unsupported hardware encode backend '{other}'")),
    }
}

/// The plugin that cannot be translated, if one can be named, and why.
type HeldReason = (Option<String>, String);

fn parse_encode_step(
    id: String,
    default_codec: Option<&str>,
    inputs: &Value,
) -> std::result::Result<ConversionStep, String> {
    let raw_codec = inputs
        .get("codec")
        .or_else(|| inputs.get("videoCodec"))
        .or_else(|| inputs.get("target_codec"))
        .or_else(|| inputs.get("encoder"))
        .and_then(Value::as_str)
        .or(default_codec)
        .unwrap_or("hevc");
    let norm = normalize_codec_name(raw_codec);
    if !matches!(norm.as_str(), "hevc" | "h264" | "av1" | "vp9") {
        return Err(format!("unsupported video codec '{raw_codec}'"));
    }
    let hardware = parse_hw_descriptor(inputs)?;
    let (_, encoder, _) = resolve_encoder_and_hw_args(&norm, &hardware)
        .map_err(|_| format!("unsupported codec/hardware combination '{raw_codec}'"))?;
    let crf = inputs
        .get("crf")
        .and_then(Value::as_u64)
        .and_then(|v| u8::try_from(v).ok())
        .map(|v| v.clamp(0, 51));
    let preset = match inputs
        .get("preset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw_preset) => Some(
            validate_encode_preset(raw_preset, &hardware, encoder).map_err(|e| e.to_string())?,
        ),
        None => None,
    };
    Ok(ConversionStep::EncodeVideo {
        id,
        codec: norm,
        hardware,
        crf,
        preset,
    })
}

fn parse_u32_opt(inputs: &Value, key: &str) -> Option<u32> {
    inputs
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
}

fn parse_u64_opt(inputs: &Value, key: &str) -> Option<u64> {
    inputs.get(key).and_then(Value::as_u64)
}

fn translate_tdarr_plugin(
    idx: usize,
    raw: &Value,
) -> std::result::Result<Vec<ConversionStep>, HeldReason> {
    let plugin_name = raw
        .get("pluginName")
        .or_else(|| raw.get("plugin_name"))
        .or_else(|| raw.get("id"))
        .or_else(|| raw.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (None, "tdarr plugin entry missing pluginName/id".to_string()))?;

    let inputs = raw
        .get("inputsDB")
        .or_else(|| raw.get("InputsDB"))
        .or_else(|| raw.get("inputs"))
        .unwrap_or(raw);
    let step_id = raw
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("step_{idx}"));
    // Its `language` lists subtitles. In the audio plugin it lists audio tracks.
    let cleans_subtitles = plugin_name == "Tdarr_Plugin_MC93_Migz4CleanSubs";

    let step = match plugin_name {
        "inputFile" | "ffmpegCommandStart" | "ffmpegCommandExecute" => Ok(None),
        "checkVideoCodec" | "filterByCodec" | "Tdarr_Plugin_00td_filter_by_codec" => {
            let codecs = json_string_list(
                inputs
                    .get("codecs")
                    .or_else(|| inputs.get("codecsToInclude"))
                    .or_else(|| inputs.get("codec")),
            );
            let negate = inputs
                .get("negate")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| inputs.get("codecsToExclude").is_some());
            let codecs = if codecs.is_empty() {
                json_string_list(inputs.get("codecsToExclude"))
            } else {
                codecs
            };
            if codecs.is_empty() {
                return Err((
                    Some(plugin_name.to_string()),
                    format!("Tdarr plugin '{plugin_name}' missing codec list"),
                ));
            }
            Ok(Some(ConversionStep::FilterCondition {
                id: step_id,
                condition: ConversionCondition::CodecMatch { codecs, negate },
            }))
        }
        "checkVideoResolution"
        | "filterByResolution"
        | "Tdarr_Plugin_00td_filter_by_resolution" => Ok(Some(ConversionStep::FilterCondition {
            id: step_id,
            condition: ConversionCondition::ResolutionBounds {
                min_width: parse_u32_opt(inputs, "min_width")
                    .or_else(|| parse_u32_opt(inputs, "minWidth")),
                max_width: parse_u32_opt(inputs, "max_width")
                    .or_else(|| parse_u32_opt(inputs, "maxWidth")),
                min_height: parse_u32_opt(inputs, "min_height")
                    .or_else(|| parse_u32_opt(inputs, "minHeight")),
                max_height: parse_u32_opt(inputs, "max_height")
                    .or_else(|| parse_u32_opt(inputs, "maxHeight")),
            },
        })),
        "checkFileExtension"
        | "checkContainer"
        | "filterByContainer"
        | "Tdarr_Plugin_00td_filter_by_container" => {
            let containers = json_string_list(
                inputs
                    .get("containers")
                    .or_else(|| inputs.get("extensions"))
                    .or_else(|| inputs.get("container")),
            );
            let negate = inputs
                .get("negate")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if containers.is_empty() {
                return Err((
                    Some(plugin_name.to_string()),
                    format!("Tdarr plugin '{plugin_name}' missing container list"),
                ));
            }
            Ok(Some(ConversionStep::FilterCondition {
                id: step_id,
                condition: ConversionCondition::ContainerMatch { containers, negate },
            }))
        }
        "checkVideoBitrate" | "filterByBitrate" | "Tdarr_Plugin_00td_filter_by_bitrate" => {
            Ok(Some(ConversionStep::FilterCondition {
                id: step_id,
                condition: ConversionCondition::BitrateBounds {
                    min_bps: parse_u64_opt(inputs, "min_bps")
                        .or_else(|| parse_u64_opt(inputs, "minBitrate")),
                    max_bps: parse_u64_opt(inputs, "max_bps")
                        .or_else(|| parse_u64_opt(inputs, "maxBitrate")),
                },
            }))
        }
        "checkFileSize" | "filterBySize" | "Tdarr_Plugin_00td_filter_by_size" => {
            Ok(Some(ConversionStep::FilterCondition {
                id: step_id,
                condition: ConversionCondition::SizeBounds {
                    min_bytes: parse_u64_opt(inputs, "min_bytes")
                        .or_else(|| parse_u64_opt(inputs, "minSizeBytes")),
                    max_bytes: parse_u64_opt(inputs, "max_bytes")
                        .or_else(|| parse_u64_opt(inputs, "maxSizeBytes")),
                },
            }))
        }
        "ffmpegCommandRemuxContainer" | "remuxContainer" | "Tdarr_Plugin_MC93_MigzRemux" => {
            let raw_container = inputs
                .get("container")
                .or_else(|| inputs.get("target_container"))
                .and_then(Value::as_str)
                .unwrap_or("mkv");
            let norm = normalize_container_name(raw_container).filter(|c| c == "mkv" || c == "mp4");
            let Some(target_container) = norm else {
                return Err((
                    Some(plugin_name.to_string()),
                    format!(
                        "Tdarr plugin '{plugin_name}' specifies unsupported container '{raw_container}'"
                    ),
                ));
            };
            Ok(Some(ConversionStep::ContainerRemux {
                id: step_id,
                target_container,
            }))
        }
        "ffmpegCommandRemoveSubtitles"
            if inputs.get("strip_subtitle_languages").is_none()
                && inputs.get("removeSubtitleLanguages").is_none() =>
        {
            Err((
                Some(plugin_name.to_string()),
                format!("Tdarr plugin '{plugin_name}' removes every subtitle, name the languages"),
            ))
        }
        "ffmpegCommandRemoveAudio"
        | "ffmpegCommandKeepAudioLanguages"
        | "ffmpegCommandRemoveSubtitles"
        | "ffmpegCommandCleanStreams"
        | "Tdarr_Plugin_MC93_Migz3CleanAudio"
        | "Tdarr_Plugin_MC93_Migz4CleanSubs"
        | "Tdarr_Plugin_lmg1_Reorder_Streams"
        | "streamSelect" => Ok(Some(ConversionStep::StreamSelect {
            id: step_id,
            keep_audio_languages: json_string_list(
                inputs
                    .get("keep_audio_languages")
                    .or_else(|| inputs.get("audioLanguages"))
                    .or_else(|| inputs.get("language").filter(|_| !cleans_subtitles)),
            ),
            strip_audio_languages: json_string_list(
                inputs
                    .get("strip_audio_languages")
                    .or_else(|| inputs.get("removeAudioLanguages")),
            ),
            keep_subtitle_languages: json_string_list(
                inputs
                    .get("keep_subtitle_languages")
                    .or_else(|| inputs.get("subtitleLanguages"))
                    .or_else(|| inputs.get("language").filter(|_| cleans_subtitles)),
            ),
            strip_subtitle_languages: json_string_list(
                inputs
                    .get("strip_subtitle_languages")
                    .or_else(|| inputs.get("removeSubtitleLanguages")),
            ),
            preserve_required_video: true,
            preserve_default_audio: true,
        })),
        "Tdarr_Plugin_MC93_Migz1FFMPEG" | "Tdarr_Plugin_MC93_Migz1FFMPEG_CPU" => {
            return migz_transcode_checks(&step_id, inputs)
                .and_then(|mut steps| {
                    steps.push(parse_encode_step(step_id, None, inputs)?);
                    Ok(steps)
                })
                .map_err(|reason| (Some(plugin_name.to_string()), reason));
        }
        "ffmpegCommandSetVideoEncoder" | "encodeVideo" => parse_encode_step(step_id, None, inputs)
            .map(Some)
            .map_err(|reason| (Some(plugin_name.to_string()), reason)),
        "checkFileMedium"
        | "healthCheck"
        | "ffmpegCommandVerify"
        | "Tdarr_Plugin_00td_action_verify_file" => Ok(Some(ConversionStep::HealthCheck {
            id: step_id,
            require_ffprobe: true,
            require_full_decode: true,
        })),
        other => Err((
            Some(other.to_string()),
            format!("unsupported Tdarr plugin '{other}'"),
        )),
    };
    step.map(|step| step.into_iter().collect())
}

fn translate_unmanic_plugin(
    idx: usize,
    raw: &Value,
) -> std::result::Result<Option<ConversionStep>, HeldReason> {
    let plugin_id = raw
        .get("plugin_id")
        .or_else(|| raw.get("id"))
        .or_else(|| raw.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (None, "unmanic plugin entry missing plugin_id".to_string()))?;
    let inputs = raw
        .get("config")
        .or_else(|| raw.get("inputs"))
        .unwrap_or(raw);
    let step_id = format!("unmanic_{idx}");

    match plugin_id {
        "filter_codec" => {
            let codecs = json_string_list(inputs.get("codecs").or_else(|| inputs.get("codec")));
            let negate = inputs
                .get("negate")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if codecs.is_empty() {
                return Err((
                    Some(plugin_id.to_string()),
                    format!("Unmanic plugin '{plugin_id}' missing codecs"),
                ));
            }
            Ok(Some(ConversionStep::FilterCondition {
                id: step_id,
                condition: ConversionCondition::CodecMatch { codecs, negate },
            }))
        }
        "filter_resolution" => Ok(Some(ConversionStep::FilterCondition {
            id: step_id,
            condition: ConversionCondition::ResolutionBounds {
                min_width: parse_u32_opt(inputs, "min_width"),
                max_width: parse_u32_opt(inputs, "max_width"),
                min_height: parse_u32_opt(inputs, "min_height"),
                max_height: parse_u32_opt(inputs, "max_height"),
            },
        })),
        "filter_container" => {
            let containers =
                json_string_list(inputs.get("containers").or_else(|| inputs.get("container")));
            let negate = inputs
                .get("negate")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if containers.is_empty() {
                return Err((
                    Some(plugin_id.to_string()),
                    format!("Unmanic plugin '{plugin_id}' missing containers"),
                ));
            }
            Ok(Some(ConversionStep::FilterCondition {
                id: step_id,
                condition: ConversionCondition::ContainerMatch { containers, negate },
            }))
        }
        "filter_bitrate" => Ok(Some(ConversionStep::FilterCondition {
            id: step_id,
            condition: ConversionCondition::BitrateBounds {
                min_bps: parse_u64_opt(inputs, "min_bps"),
                max_bps: parse_u64_opt(inputs, "max_bps"),
            },
        })),
        "filter_size" => Ok(Some(ConversionStep::FilterCondition {
            id: step_id,
            condition: ConversionCondition::SizeBounds {
                min_bytes: parse_u64_opt(inputs, "min_bytes"),
                max_bytes: parse_u64_opt(inputs, "max_bytes"),
            },
        })),
        "remux_container" | "container_remux" => {
            let raw_container = inputs
                .get("container")
                .or_else(|| inputs.get("target_container"))
                .and_then(Value::as_str)
                .unwrap_or("mkv");
            let norm = normalize_container_name(raw_container).filter(|c| c == "mkv" || c == "mp4");
            let Some(target_container) = norm else {
                return Err((
                    Some(plugin_id.to_string()),
                    format!("Unmanic plugin '{plugin_id}' unsupported container '{raw_container}'"),
                ));
            };
            Ok(Some(ConversionStep::ContainerRemux {
                id: step_id,
                target_container,
            }))
        }
        "strip_audio_streams"
        | "keep_audio_languages"
        | "strip_subtitle_streams"
        | "stream_mapper" => Ok(Some(ConversionStep::StreamSelect {
            id: step_id,
            keep_audio_languages: json_string_list(
                inputs
                    .get("keep_audio_languages")
                    .or_else(|| inputs.get("audio_languages")),
            ),
            strip_audio_languages: json_string_list(inputs.get("strip_audio_languages")),
            keep_subtitle_languages: json_string_list(
                inputs
                    .get("keep_subtitle_languages")
                    .or_else(|| inputs.get("subtitle_languages")),
            ),
            strip_subtitle_languages: json_string_list(inputs.get("strip_subtitle_languages")),
            preserve_required_video: true,
            preserve_default_audio: true,
        })),
        "encoder_video_hevc_libx265" => parse_encode_step(step_id, Some("hevc"), inputs)
            .map(Some)
            .map_err(|reason| (Some(plugin_id.to_string()), reason)),
        "encoder_video_h264_libx264" => parse_encode_step(step_id, Some("h264"), inputs)
            .map(Some)
            .map_err(|reason| (Some(plugin_id.to_string()), reason)),
        "encoder_video_av1" => parse_encode_step(step_id, Some("av1"), inputs)
            .map(Some)
            .map_err(|reason| (Some(plugin_id.to_string()), reason)),
        "video_transcoder" | "transcode_video" => parse_encode_step(step_id, None, inputs)
            .map(Some)
            .map_err(|reason| (Some(plugin_id.to_string()), reason)),
        "health_check" | "verify_ffmpeg" => Ok(Some(ConversionStep::HealthCheck {
            id: step_id,
            require_ffprobe: true,
            require_full_decode: true,
        })),
        other => Err((
            Some(other.to_string()),
            format!("unsupported Unmanic plugin '{other}'"),
        )),
    }
}

fn translate_fileflows_node(
    idx: usize,
    raw: &Value,
) -> std::result::Result<Option<ConversionStep>, HeldReason> {
    let uid = raw
        .get("FlowElementUid")
        .or_else(|| raw.get("uid"))
        .or_else(|| raw.get("plugin"))
        .or_else(|| raw.get("type"))
        .or_else(|| raw.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            (
                None,
                "FileFlows node missing FlowElementUid/uid".to_string(),
            )
        })?;
    let inputs = raw
        .get("Model")
        .or_else(|| raw.get("model"))
        .or_else(|| raw.get("inputs"))
        .unwrap_or(raw);
    let step_id = raw
        .get("Uid")
        .or_else(|| raw.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("fileflows_{idx}"));

    match uid {
        "FileFlows.VideoNodes.VideoFile"
        | "VideoFile"
        | "FileFlows.VideoNodes.FFmpegBuilderStart"
        | "FFmpegBuilderStart"
        | "FileFlows.VideoNodes.FFmpegBuilderExecutor"
        | "FFmpegBuilderExecutor" => Ok(None),
        "FileFlows.VideoNodes.VideoCodec" | "VideoCodec" | "VideoCodecCheck" => {
            let codecs = json_string_list(inputs.get("codecs").or_else(|| inputs.get("Codec")));
            let negate = inputs
                .get("negate")
                .or_else(|| inputs.get("NotMatching"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if codecs.is_empty() {
                return Err((
                    Some(uid.to_string()),
                    format!("FileFlows plugin '{uid}' missing codec list"),
                ));
            }
            Ok(Some(ConversionStep::FilterCondition {
                id: step_id,
                condition: ConversionCondition::CodecMatch { codecs, negate },
            }))
        }
        "FileFlows.VideoNodes.VideoResolution" | "VideoResolution" | "ResolutionCheck" => {
            Ok(Some(ConversionStep::FilterCondition {
                id: step_id,
                condition: ConversionCondition::ResolutionBounds {
                    min_width: parse_u32_opt(inputs, "min_width")
                        .or_else(|| parse_u32_opt(inputs, "MinWidth")),
                    max_width: parse_u32_opt(inputs, "max_width")
                        .or_else(|| parse_u32_opt(inputs, "MaxWidth")),
                    min_height: parse_u32_opt(inputs, "min_height")
                        .or_else(|| parse_u32_opt(inputs, "MinHeight")),
                    max_height: parse_u32_opt(inputs, "max_height")
                        .or_else(|| parse_u32_opt(inputs, "MaxHeight")),
                },
            }))
        }
        "FileFlows.VideoNodes.ContainerCheck"
        | "FileFlows.VideoNodes.FileExtensionCheck"
        | "ContainerCheck" => {
            let containers = json_string_list(
                inputs
                    .get("containers")
                    .or_else(|| inputs.get("Extensions"))
                    .or_else(|| inputs.get("Extension")),
            );
            let negate = inputs
                .get("negate")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if containers.is_empty() {
                return Err((
                    Some(uid.to_string()),
                    format!("FileFlows plugin '{uid}' missing container list"),
                ));
            }
            Ok(Some(ConversionStep::FilterCondition {
                id: step_id,
                condition: ConversionCondition::ContainerMatch { containers, negate },
            }))
        }
        "FileFlows.VideoNodes.BitrateCheck" | "BitrateCheck" => {
            Ok(Some(ConversionStep::FilterCondition {
                id: step_id,
                condition: ConversionCondition::BitrateBounds {
                    min_bps: parse_u64_opt(inputs, "min_bps"),
                    max_bps: parse_u64_opt(inputs, "max_bps"),
                },
            }))
        }
        "FileFlows.VideoNodes.SizeCheck" | "SizeCheck" => {
            Ok(Some(ConversionStep::FilterCondition {
                id: step_id,
                condition: ConversionCondition::SizeBounds {
                    min_bytes: parse_u64_opt(inputs, "min_bytes"),
                    max_bytes: parse_u64_opt(inputs, "max_bytes"),
                },
            }))
        }
        "FileFlows.VideoNodes.FFmpegBuilderRemuxToMKV" => {
            Ok(Some(ConversionStep::ContainerRemux {
                id: step_id,
                target_container: "mkv".to_string(),
            }))
        }
        "FileFlows.VideoNodes.FFmpegBuilderRemuxToMP4" => {
            Ok(Some(ConversionStep::ContainerRemux {
                id: step_id,
                target_container: "mp4".to_string(),
            }))
        }
        "FileFlows.VideoNodes.FFmpegBuilderRemux" | "FFmpegBuilderRemux" => {
            let raw_container = inputs
                .get("container")
                .or_else(|| inputs.get("Extension"))
                .and_then(Value::as_str)
                .unwrap_or("mkv");
            let norm = normalize_container_name(raw_container).filter(|c| c == "mkv" || c == "mp4");
            let Some(target_container) = norm else {
                return Err((
                    Some(uid.to_string()),
                    format!("FileFlows plugin '{uid}' unsupported container '{raw_container}'"),
                ));
            };
            Ok(Some(ConversionStep::ContainerRemux {
                id: step_id,
                target_container,
            }))
        }
        "FileFlows.VideoNodes.FFmpegBuilderAudioTrackRemover"
        | "FileFlows.VideoNodes.FFmpegBuilderSubtitleTrackRemover"
        | "FileFlows.VideoNodes.FFmpegBuilderLanguageSelector" => {
            Ok(Some(ConversionStep::StreamSelect {
                id: step_id,
                keep_audio_languages: json_string_list(
                    inputs
                        .get("keep_audio_languages")
                        .or_else(|| inputs.get("KeepAudioLanguages")),
                ),
                strip_audio_languages: json_string_list(
                    inputs
                        .get("strip_audio_languages")
                        .or_else(|| inputs.get("RemoveAudioLanguages")),
                ),
                keep_subtitle_languages: json_string_list(
                    inputs
                        .get("keep_subtitle_languages")
                        .or_else(|| inputs.get("KeepSubtitleLanguages")),
                ),
                strip_subtitle_languages: json_string_list(
                    inputs
                        .get("strip_subtitle_languages")
                        .or_else(|| inputs.get("RemoveSubtitleLanguages")),
                ),
                preserve_required_video: true,
                preserve_default_audio: true,
            }))
        }
        "FileFlows.VideoNodes.FFmpegBuilderVideoEncode"
        | "FFmpegBuilderVideoEncode"
        | "VideoEncode" => parse_encode_step(step_id, None, inputs)
            .map(Some)
            .map_err(|reason| (Some(uid.to_string()), reason)),
        "FileFlows.VideoNodes.VideoVerify" | "VideoVerify" | "HealthCheck" => {
            Ok(Some(ConversionStep::HealthCheck {
                id: step_id,
                require_ffprobe: true,
                require_full_decode: true,
            }))
        }
        other => Err((
            Some(other.to_string()),
            format!("unsupported FileFlows plugin '{other}'"),
        )),
    }
}

/// The steps in the order a flow runs them, each with the exit it is left by. The list order says
/// nothing in a flow with connections, and one that branches does not fit a recipe.
fn flow_order(
    preset: &Value,
    items: &[Value],
) -> std::result::Result<Vec<(usize, u64)>, HeldReason> {
    let connections = ["Connections", "connections", "flowEdges"]
        .iter()
        .find_map(|key| preset.get(*key).and_then(Value::as_array))
        .filter(|edges| !edges.is_empty());
    let Some(connections) = connections else {
        return Ok((0..items.len()).map(|idx| (idx, 1)).collect());
    };
    let named = |value: &Value, keys: &[&str]| {
        keys.iter()
            .find_map(|key| value.get(*key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };

    let mut node_index: HashMap<String, usize> = HashMap::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let id = named(item, &["Uid", "id"]).unwrap_or_else(|| format!("step_{idx}"));
        if node_index.insert(id.clone(), idx).is_some() {
            return Err((
                Some(id.clone()),
                format!("duplicate node id '{id}' in the flow"),
            ));
        }
    }

    let mut next: Vec<Option<(usize, u64)>> = vec![None; items.len()];
    let mut incoming = vec![0usize; items.len()];
    for edge in connections {
        let end = |keys: &[&str], side: &str| {
            let id = named(edge, keys)
                .ok_or_else(|| (None, format!("flow connection missing {side} node id")))?;
            match node_index.get(&id) {
                Some(&idx) => Ok((idx, id)),
                None => {
                    let reason = format!("flow connection references unknown node '{id}'");
                    Err((Some(id), reason))
                }
            }
        };
        let (from, from_id) = end(&["InputNode", "input_node", "from", "source"], "source")?;
        let (to, _) = end(&["OutputNode", "output_node", "to", "target"], "target")?;
        // An exit is a number, or a name such as `err1`.
        let exit = ["Output", "output", "sourceHandle"]
            .iter()
            .find_map(|key| edge.get(*key).filter(|v| !v.is_null()))
            .map_or(Some(1), |v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            });
        let Some(exit) = exit else {
            return Err((
                Some(from_id.clone()),
                format!("the flow uses an exit of '{from_id}' that cannot be translated"),
            ));
        };
        if next[from].replace((to, exit)).is_some() {
            return Err((
                Some(from_id.clone()),
                format!("the flow branches at '{from_id}', only a single chain can be translated"),
            ));
        }
        incoming[to] += 1;
    }

    // With one way out of each node, everything outside a cycle can be taken off from the front.
    let mut open = incoming.clone();
    let mut ready: Vec<usize> = (0..items.len()).filter(|&i| open[i] == 0).collect();
    let starts = ready.clone();
    let mut done = 0;
    while let Some(idx) = ready.pop() {
        done += 1;
        if let Some((to, _)) = next[idx] {
            open[to] -= 1;
            if open[to] == 0 {
                ready.push(to);
            }
        }
    }
    if done < items.len() {
        return Err((None, "the flow contains a cycle".to_string()));
    }
    let [start] = starts[..] else {
        return Err((
            None,
            "the flow has more than one start, only a single chain can be translated".to_string(),
        ));
    };
    let mut order = Vec::with_capacity(items.len());
    let mut at = Some(start);
    while let Some(idx) = at {
        order.push((idx, next[idx].map_or(1, |(_, exit)| exit)));
        at = next[idx].map(|(to, _)| to);
    }
    Ok(order)
}

/// A check that goes on through its second exit goes on when it does not match.
fn leave_by_exit(
    step: Option<ConversionStep>,
    exit: u64,
) -> std::result::Result<Option<ConversionStep>, HeldReason> {
    match step {
        step if exit == 1 => Ok(step),
        Some(ConversionStep::FilterCondition { id, condition }) if exit == 2 => {
            let condition = match condition {
                ConversionCondition::CodecMatch { codecs, negate } => {
                    ConversionCondition::CodecMatch {
                        codecs,
                        negate: !negate,
                    }
                }
                ConversionCondition::ContainerMatch { containers, negate } => {
                    ConversionCondition::ContainerMatch {
                        containers,
                        negate: !negate,
                    }
                }
                _ => {
                    let reason = format!("the flow goes on where the check '{id}' fails");
                    return Err((Some(id), reason));
                }
            };
            Ok(Some(ConversionStep::FilterCondition { id, condition }))
        }
        _ => Err((
            None,
            format!("the flow leaves a step by exit {exit}, which cannot be translated"),
        )),
    }
}

/// What Migz's transcode plugins do besides encoding.
fn migz_transcode_checks(
    step_id: &str,
    inputs: &Value,
) -> std::result::Result<Vec<ConversionStep>, String> {
    // Tdarr stores inputs either typed or as text.
    let text = |key: &str| match inputs.get(key) {
        Some(Value::String(s)) => s.trim().to_ascii_lowercase(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    if text("enable_10bit") == "true" {
        return Err("converting to 10 bit is not supported".to_string());
    }
    let mut steps = vec![ConversionStep::FilterCondition {
        id: format!("{step_id}_codec"),
        condition: ConversionCondition::CodecMatch {
            codecs: vec!["hevc".to_string(), "vp9".to_string()],
            negate: true,
        },
    }];
    match text("bitrate_cutoff").as_str() {
        "" | "0" => {}
        kbps => {
            let kbps: u64 = kbps
                .parse()
                .map_err(|_| format!("invalid bitrate_cutoff '{kbps}'"))?;
            steps.push(ConversionStep::FilterCondition {
                id: format!("{step_id}_bitrate"),
                condition: ConversionCondition::BitrateBounds {
                    min_bps: Some(kbps.saturating_mul(1000)),
                    max_bps: None,
                },
            });
        }
    }
    match text("container").as_str() {
        "original" => {}
        container => {
            let wanted = if container.is_empty() {
                "mkv"
            } else {
                container
            };
            let target_container = normalize_container_name(wanted)
                .filter(|c| c == "mkv" || c == "mp4")
                .ok_or_else(|| format!("unsupported container '{wanted}'"))?;
            steps.push(ConversionStep::ContainerRemux {
                id: format!("{step_id}_container"),
                target_container,
            });
        }
    }
    Ok(steps)
}

/// Translate a Tdarr, Unmanic, FileFlows, or native versioned preset into a bounded local
/// `ConversionRecipe`. Unknown/unsupported plugins or distributed worker requests fail-closed
/// into `TranslationOutcome::Held` naming the unrecognized plugin.
pub fn translate_flow_preset(preset: &Value) -> TranslationOutcome {
    let source_kind = detect_source_kind(preset);

    if has_distributed_or_remote_flag(preset) {
        return TranslationOutcome::Held {
            source_kind,
            unrecognized_plugin: None,
            reason: "distributed/remote conversion workers are disabled".to_string(),
        };
    }

    // Native versioned ConversionRecipe passthrough with strict validation.
    if preset.get("version").is_some() && preset.get("steps").is_some() {
        let mut recipe: ConversionRecipe = match serde_json::from_value(preset.clone()) {
            Ok(r) => r,
            Err(err) => {
                return TranslationOutcome::Held {
                    source_kind,
                    unrecognized_plugin: None,
                    reason: format!("invalid conversion recipe: {err}"),
                };
            }
        };
        if recipe.version != CONVERSION_RECIPE_VERSION {
            return TranslationOutcome::Held {
                source_kind: recipe.source_kind,
                unrecognized_plugin: None,
                reason: format!("unsupported conversion recipe version {}", recipe.version),
            };
        }
        if recipe.distributed_execution {
            return TranslationOutcome::Held {
                source_kind: recipe.source_kind,
                unrecognized_plugin: None,
                reason: "distributed/remote conversion workers are disabled".to_string(),
            };
        }
        if recipe.steps.is_empty() {
            return TranslationOutcome::Held {
                source_kind: recipe.source_kind,
                unrecognized_plugin: None,
                reason: "conversion recipe must contain at least one step".to_string(),
            };
        }
        for step in &mut recipe.steps {
            match step {
                ConversionStep::EncodeVideo {
                    codec,
                    hardware,
                    preset,
                    ..
                } => {
                    let encoder = match resolve_encoder_and_hw_args(codec, hardware) {
                        Ok((_, enc, _)) => enc,
                        Err(err) => {
                            return TranslationOutcome::Held {
                                source_kind: recipe.source_kind,
                                unrecognized_plugin: Some(codec.clone()),
                                reason: err.to_string(),
                            };
                        }
                    };
                    if let Some(raw_preset) =
                        preset.as_deref().map(str::trim).filter(|s| !s.is_empty())
                    {
                        match validate_encode_preset(raw_preset, hardware, encoder) {
                            Ok(valid) => *preset = Some(valid),
                            Err(err) => {
                                return TranslationOutcome::Held {
                                    source_kind: recipe.source_kind,
                                    unrecognized_plugin: Some(raw_preset.to_string()),
                                    reason: err.to_string(),
                                };
                            }
                        }
                    }
                    if let HardwareEncodeDescriptor::Nvenc {
                        preset: Some(ref p),
                        ..
                    } = hardware
                    {
                        let trimmed = p.trim();
                        if !trimmed.is_empty() {
                            if let Err(err) = validate_encode_preset(trimmed, hardware, encoder) {
                                return TranslationOutcome::Held {
                                    source_kind: recipe.source_kind,
                                    unrecognized_plugin: Some(trimmed.to_string()),
                                    reason: err.to_string(),
                                };
                            }
                        }
                    }
                    *hardware = match hardware.clone() {
                        HardwareEncodeDescriptor::Cpu { threads } => {
                            HardwareEncodeDescriptor::Cpu {
                                threads: HardwareEncodeDescriptor::bounded_threads(threads),
                            }
                        }
                        HardwareEncodeDescriptor::Vaapi { device, threads } => {
                            HardwareEncodeDescriptor::Vaapi {
                                device,
                                threads: HardwareEncodeDescriptor::bounded_threads(threads),
                            }
                        }
                        HardwareEncodeDescriptor::Nvenc { preset, threads } => {
                            HardwareEncodeDescriptor::Nvenc {
                                preset,
                                threads: HardwareEncodeDescriptor::bounded_threads(threads),
                            }
                        }
                        HardwareEncodeDescriptor::Qsv { threads } => {
                            HardwareEncodeDescriptor::Qsv {
                                threads: HardwareEncodeDescriptor::bounded_threads(threads),
                            }
                        }
                        HardwareEncodeDescriptor::VideoToolbox { threads } => {
                            HardwareEncodeDescriptor::VideoToolbox {
                                threads: HardwareEncodeDescriptor::bounded_threads(threads),
                            }
                        }
                    };
                }
                ConversionStep::StreamSelect {
                    preserve_required_video,
                    preserve_default_audio,
                    ..
                } => {
                    *preserve_required_video = true;
                    *preserve_default_audio = true;
                }
                ConversionStep::ContainerRemux {
                    target_container, ..
                } => {
                    let norm = normalize_container_name(target_container)
                        .filter(|c| c == "mkv" || c == "mp4");
                    let Some(c) = norm else {
                        return TranslationOutcome::Held {
                            source_kind: recipe.source_kind,
                            unrecognized_plugin: Some(target_container.clone()),
                            reason: format!("unsupported remux container '{target_container}'"),
                        };
                    };
                    *target_container = c;
                }
                ConversionStep::FilterCondition { .. } | ConversionStep::HealthCheck { .. } => {}
            }
        }
        if !recipe
            .steps
            .iter()
            .any(|s| matches!(s, ConversionStep::HealthCheck { .. }))
        {
            recipe.steps.push(ConversionStep::HealthCheck {
                id: "post_encode_health_check".to_string(),
                require_ffprobe: true,
                require_full_decode: true,
            });
        }
        return TranslationOutcome::Ready(recipe);
    }

    let name = preset
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unnamed-preset")
        .to_string();

    let raw_items = match source_kind {
        ConversionSourceKind::Tdarr => preset
            .get("flowPlugins")
            .or_else(|| preset.get("plugins"))
            .or_else(|| preset.get("nodes"))
            .and_then(Value::as_array),
        ConversionSourceKind::Unmanic => preset
            .get("plugins")
            .or_else(|| preset.get("library_config").and_then(|c| c.get("plugins")))
            .and_then(Value::as_array),
        ConversionSourceKind::FileFlows => preset
            .get("Nodes")
            .or_else(|| preset.get("nodes"))
            .or_else(|| preset.get("plugins"))
            .and_then(Value::as_array),
        ConversionSourceKind::Local => preset.get("steps").and_then(Value::as_array),
    };

    let Some(items) = raw_items.filter(|arr| !arr.is_empty()) else {
        return TranslationOutcome::Held {
            source_kind,
            unrecognized_plugin: None,
            reason: "conversion preset contains no translatable steps".to_string(),
        };
    };

    let order = match flow_order(preset, items) {
        Ok(order) => order,
        Err((unrecognized_plugin, reason)) => {
            return TranslationOutcome::Held {
                source_kind,
                unrecognized_plugin,
                reason,
            };
        }
    };

    let mut steps = Vec::new();
    for (idx, exit) in order {
        let item = &items[idx];
        let translated = match source_kind {
            ConversionSourceKind::Tdarr | ConversionSourceKind::Local => {
                translate_tdarr_plugin(idx, item)
            }
            ConversionSourceKind::Unmanic => {
                translate_unmanic_plugin(idx, item).map(|step| step.into_iter().collect())
            }
            ConversionSourceKind::FileFlows => {
                translate_fileflows_node(idx, item).map(|step| step.into_iter().collect())
            }
        };
        // Only a step that stands alone can have been left by another exit.
        let translated = translated.and_then(|mut found: Vec<ConversionStep>| {
            if exit != 1 && found.len() < 2 {
                found = leave_by_exit(found.pop(), exit)?.into_iter().collect();
            }
            Ok(found)
        });
        match translated {
            Ok(found) => steps.extend(found),
            Err((unrecognized_plugin, reason)) => {
                return TranslationOutcome::Held {
                    source_kind,
                    unrecognized_plugin,
                    reason,
                };
            }
        }
    }

    if steps.is_empty() {
        return TranslationOutcome::Held {
            source_kind,
            unrecognized_plugin: None,
            reason: "conversion preset produced no executable local steps".to_string(),
        };
    }

    if !steps
        .iter()
        .any(|s| matches!(s, ConversionStep::HealthCheck { .. }))
    {
        steps.push(ConversionStep::HealthCheck {
            id: "post_encode_health_check".to_string(),
            require_ffprobe: true,
            require_full_decode: true,
        });
    }

    TranslationOutcome::Ready(ConversionRecipe {
        version: CONVERSION_RECIPE_VERSION,
        name,
        source_kind,
        steps,
        distributed_execution: false,
    })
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
        let cfg = self.current_cfg();
        let effective_dry_run = dry_run || cfg.dry_run;
        let in_place_err = self.check_inode_safety(safety).err().map(|e| e.to_string());
        if in_place_err.is_some() && !cfg.copy_on_write_on_hardlink {
            return Err(MonarrError::Policy(in_place_err.unwrap_or_default()));
        }
        let file = self
            .db
            .list_media_files(Some(item.id.clone()))
            .await?
            .into_iter()
            .find(|f| f.path == file_path)
            .ok_or_else(|| {
                MonarrError::NotFound(format!(
                    "media file for item '{}' at '{}' not found",
                    item.id,
                    file_path.display()
                ))
            })?;
        let mode = if in_place_err.is_some() {
            TranscodeActionMode::CopyOnWrite
        } else {
            TranscodeActionMode::SafeInPlace
        };
        let operation = transcode_operation_name(mode);
        let policy_rev = transcode_policy_revision(&cfg);
        let file_id = file.id.clone();
        let src_rev = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT lower(hex(sha256)) FROM media_file_revisions WHERE media_file_id = ?1",
                    params![file_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?
            .unwrap_or_else(|| format!("unverified:{}:{}:{}", file.dev, file.ino, file.size_bytes));
        let dedup_key = Database::postprocess_dedup_key(&src_rev, operation, &policy_rev);
        let job_id = if effective_dry_run {
            format!("tdarr:{}:preview:{}", file.id, &dedup_key[..16])
        } else {
            format!("tdarr:{}:{}", file.id, &dedup_key[..16])
        };
        let job = TranscodeJob {
            id: job_id,
            media_file_id: file.id,
            source_path: file.path,
            target_codec: cfg.target_codec,
            copy_on_write_required: in_place_err.is_some(),
            dry_run: effective_dry_run,
            status: if effective_dry_run {
                "planned".to_string()
            } else {
                "queued".to_string()
            },
        };
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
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
        let cfg = self.current_cfg();
        debug!(target_codec = %cfg.target_codec, dry_run = cfg.dry_run, "transcode module active");
        cancel.cancelled().await;
        Ok(())
    }
}

#[cfg(test)]
mod as16_tests {
    use super::*;

    #[tokio::test]
    async fn as16_tdarr_rejects_caller_controlled_tool_paths_and_media_roots() {
        let db = Database::open_in_memory().unwrap();
        let engine = TranscodeEngine::new(TranscodeModuleConfig::default(), db, EventBus::new(8));
        for (key, val) in [
            ("ffmpeg_bin", json!("/tmp/evil-ffmpeg")),
            ("ffprobe_bin", json!("/tmp/evil-ffprobe")),
            ("media_roots", json!(["/"])),
        ] {
            let job = PostprocessJobV2Row {
                id: format!("job-td-{key}"),
                module_id: "transcode".into(),
                job_kind: "transcode".into(),
                catalog_item_id: None,
                media_file_id: None,
                status: "running".into(),
                priority: 1,
                attempts: 1,
                max_attempts: 1,
                next_run_at: Utc::now(),
                started_at: None,
                finished_at: None,
                lease_owner: None,
                lease_expires_at: None,
                last_error: None,
                inode_lock_checked: false,
                dry_run: true,
                detail_json: json!({ key: val }),
                result_json: json!({}),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };
            let err = engine
                .execute_claimed_postprocess_job(&job, &CancellationToken::new())
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for {key}, got {err}"
            );
        }
    }
}

#[cfg(test)]
mod audit_regression_tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_catalog_item(id: &str, root_path: PathBuf) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind: MediaKind::Movie,
            title: "Audit Movie".into(),
            year: Some(2025),
            external_id: Some("tt9999999".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path,
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn native_conversion_publishes_and_reverses_without_external_tools() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = Database::open(&root.join("library.db")).unwrap();
        let source = root.join("Movie.mp4");
        let original = include_bytes!("../../../monarr-probe/tests/fixtures/gray-silence.mp4");
        std::fs::write(&source, original).unwrap();
        let ident = StorageEngine::inspect_file(&source).unwrap();
        let item = sample_catalog_item("native-movie", root.clone());
        let file = MediaFileEntry {
            id: "native-file".into(),
            catalog_item_id: item.id.clone(),
            path: source.clone(),
            size_bytes: ident.size_bytes,
            dev: ident.dev,
            ino: ident.ino,
            quality_label: "SD".into(),
            score: 100,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        db.register_verified_media(std::slice::from_ref(&item), vec![file.clone()])
            .await
            .unwrap();
        let now = Utc::now();
        let job = PostprocessJobV2Row {
            id: "native-conversion".into(),
            module_id: "transcode".into(),
            catalog_item_id: Some(item.id.clone()),
            media_file_id: Some(file.id.clone()),
            job_kind: "transcode".into(),
            status: "running".into(),
            priority: 50,
            attempts: 1,
            max_attempts: 3,
            next_run_at: now,
            started_at: Some(now),
            finished_at: None,
            lease_owner: Some("worker".into()),
            lease_expires_at: Some(now + chrono::Duration::minutes(5)),
            last_error: None,
            inode_lock_checked: true,
            dry_run: false,
            detail_json: json!({"conversion_recipe": {
                "version": 1, "name": "Native MP4", "source_kind": "local",
                "steps": [
                    {"op":"encode_video", "id":"encode", "codec":"h264", "crf":23,
                     "preset":"veryfast", "hardware":{"backend":"cpu","threads":1}}
                ]
            }}),
            result_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.insert_postprocess_job_v2(&job).await.unwrap();
        let engine = TranscodeEngine::new(
            TranscodeModuleConfig {
                dry_run: false,
                target_codec: "h264".into(),
                copy_on_write_on_hardlink: true,
                respect_hnr_lock: true,
            },
            db.clone(),
            EventBus::new(8),
        );
        let roots = Some(std::slice::from_ref(&root));
        let out = engine
            .execute_claimed_postprocess_job_with_tools(
                &job,
                &root.join("no-ffmpeg"),
                &root.join("no-ffprobe"),
                roots,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out["conversion_engine"], "rust_video");
        assert_eq!(out["command_args"], json!([]));
        assert_eq!(out["installed_in_claim"], true);
        assert_ne!(std::fs::read(&source).unwrap(), original);
        let report =
            monarr_probe::verify::verify(std::fs::File::open(&source).unwrap(), || false).unwrap();
        assert_eq!(report["video_frames"], 20);
        assert_eq!(report["audio_tracks"], 1);
        engine
            .reverse_publication(ReverseTranscodePublicationRequest {
                publication_id: out["publication_id"].as_str().unwrap(),
                expected_catalog_item_id: &item.id,
                expected_media_file_id: &file.id,
                expected_job_id: Some(&job.id),
                expected_lease_owner: job.lease_owner.as_deref(),
                active_reverse_lease: None,
                allowed_media_roots: roots,
                dry_run: false,
            })
            .await
            .unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), original);
    }

    #[tokio::test]
    async fn as19_live_update_cfg_dry_run_blocks_destructive_transcode() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = Database::open(&root.join("as19.db")).unwrap();
        let source = root.join("Movie.mkv");
        std::fs::write(&source, b"ORIGINAL-AS19-BYTES").unwrap();
        let ident = StorageEngine::inspect_file(&source).unwrap();
        let item = sample_catalog_item("mv-as19", root.clone());
        let file = MediaFileEntry {
            id: "mf-as19".into(),
            catalog_item_id: item.id.clone(),
            path: source.clone(),
            size_bytes: ident.size_bytes,
            dev: ident.dev,
            ino: ident.ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        db.register_verified_media(std::slice::from_ref(&item), vec![file.clone()])
            .await
            .unwrap();

        let canary_marker = root.join("ffmpeg_ran.canary");
        let canary_ffmpeg = root.join("canary_ffmpeg");
        std::fs::write(
            &canary_ffmpeg,
            format!(
                "#!/bin/sh\nprintf 'ran' > \"{}\"\nexit 99\n",
                canary_marker.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&canary_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Boot with dry_run = false, then live-patch dry_run = true.
        let engine = TranscodeEngine::new(
            TranscodeModuleConfig {
                dry_run: false,
                target_codec: "hevc".into(),
                copy_on_write_on_hardlink: true,
                respect_hnr_lock: true,
            },
            db.clone(),
            EventBus::new(8),
        );
        engine.update_cfg(TranscodeModuleConfig {
            dry_run: true,
            target_codec: "hevc".into(),
            copy_on_write_on_hardlink: true,
            respect_hnr_lock: true,
        });

        let now = Utc::now();
        let claimed = PostprocessJobV2Row {
            id: "pp-as19".into(),
            module_id: "transcode".into(),
            catalog_item_id: Some(item.id.clone()),
            media_file_id: Some(file.id.clone()),
            job_kind: "transcode".into(),
            status: "running".into(),
            priority: 50,
            attempts: 1,
            max_attempts: 3,
            next_run_at: now,
            started_at: Some(now),
            finished_at: None,
            lease_owner: Some("boot#1".into()),
            lease_expires_at: Some(now + chrono::Duration::seconds(60)),
            last_error: None,
            inode_lock_checked: true,
            dry_run: false,
            detail_json: json!({}),
            result_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.insert_postprocess_job_v2(&claimed).await.unwrap();
        let out = engine
            .execute_claimed_postprocess_job_with_tools(
                &claimed,
                &canary_ffmpeg,
                &canary_ffmpeg,
                Some(std::slice::from_ref(&root)),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out["dry_run"], true);
        assert_eq!(out["executed"], false);
        assert!(!canary_marker.exists());
        assert_eq!(std::fs::read(&source).unwrap(), b"ORIGINAL-AS19-BYTES");

        let direct_job = TranscodeJob {
            id: format!("tdarr:{}", file.id),
            media_file_id: file.id.clone(),
            source_path: source.clone(),
            target_codec: "hevc".into(),
            copy_on_write_required: false,
            dry_run: false,
            status: "queued".into(),
        };
        let direct_out = engine
            .execute_transcode_job_with_tools(
                &direct_job,
                &canary_ffmpeg,
                &canary_ffmpeg,
                false,
                Some(std::slice::from_ref(&root)),
            )
            .await
            .unwrap();
        assert!(direct_out.dry_run);
        assert!(!direct_out.executed);
        assert!(!canary_marker.exists());
        assert_eq!(std::fs::read(&source).unwrap(), b"ORIGINAL-AS19-BYTES");
    }

    #[tokio::test]
    async fn as86_conversion_recipe_key_avoids_worker_collision_and_lease_error_says_lost_claim() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;

        // 1. worker::RecipeSpec at detail_json["recipe"] must NOT be parsed as a tdarr recipe.
        let worker_recipe = json!({
            "recipe": {
                "version": 1,
                "steps": [
                    { "type": "min_bytes", "id": "s1", "bytes": 1, "after": [] },
                    { "type": "dispatch", "id": "s2", "after": ["s1"] }
                ]
            }
        });
        assert!(extract_job_recipe(&worker_recipe).is_none());

        // 2. conversion_recipe takes precedence even when detail_json["recipe"] holds a worker spec.
        let both = json!({
            "recipe": {
                "version": 1,
                "steps": [
                    { "type": "min_bytes", "id": "s1", "bytes": 1, "after": [] },
                    { "type": "dispatch", "id": "s2", "after": ["s1"] }
                ]
            },
            "conversion_recipe": {
                "version": 1,
                "name": "Local HEVC",
                "source_kind": "local",
                "steps": [
                    {
                        "op": "encode_video",
                        "id": "enc",
                        "codec": "hevc",
                        "hardware": { "backend": "cpu", "threads": 2 },
                        "crf": 22
                    }
                ]
            }
        });
        let parsed = extract_job_recipe(&both)
            .expect("expected conversion_recipe")
            .recipe()
            .expect("conversion_recipe should translate")
            .clone();
        assert_eq!(parsed.name, "Local HEVC");

        // 3. Expired lease error contains "lost its claim" (and "expired").
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = Database::open(&root.join("as86.db")).unwrap();
        let source = root.join("Standalone.mkv");
        std::fs::write(&source, b"AS86-ORIGINAL-BYTES").unwrap();
        let ident = StorageEngine::inspect_file(&source).unwrap();
        let item = sample_catalog_item("mv-as86", root.clone());
        let file = MediaFileEntry {
            id: "mf-as86".into(),
            catalog_item_id: item.id.clone(),
            path: source.clone(),
            size_bytes: ident.size_bytes,
            dev: ident.dev,
            ino: ident.ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        db.register_verified_media(std::slice::from_ref(&item), vec![file.clone()])
            .await
            .unwrap();

        let past = Utc::now() - chrono::Duration::seconds(30);
        let mut job = PostprocessJobV2Row {
            id: "pp-as86-exp".into(),
            module_id: "transcode".into(),
            catalog_item_id: Some(item.id.clone()),
            media_file_id: Some(file.id.clone()),
            job_kind: "transcode".into(),
            status: "running".into(),
            priority: 50,
            attempts: 1,
            max_attempts: 3,
            next_run_at: past,
            started_at: Some(past),
            finished_at: None,
            lease_owner: Some("boot#1".into()),
            lease_expires_at: Some(past),
            last_error: None,
            inode_lock_checked: true,
            dry_run: false,
            detail_json: json!({}),
            result_json: json!({}),
            created_at: past,
            updated_at: past,
        };
        db.insert_postprocess_job_v2(&job).await.unwrap();
        let engine = TranscodeEngine::new(
            TranscodeModuleConfig {
                dry_run: false,
                target_codec: "hevc".into(),
                copy_on_write_on_hardlink: true,
                respect_hnr_lock: true,
            },
            db.clone(),
            EventBus::new(8),
        );
        let err = engine.ensure_job_lease_active(&job).await.unwrap_err();
        assert!(
            err.to_string().contains("lost its claim") && err.to_string().contains("expired"),
            "unexpected lease error: {err}"
        );

        // 4. SafeInPlace success sets installed_in_claim = true.
        #[cfg(unix)]
        {
            let ffprobe_bin = root.join("ffprobe");
            std::fs::write(
                &ffprobe_bin,
                r#"#!/bin/sh
case "$*" in
  *.monarr-transcode-*)
    printf '%s\n' '{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc","width":1920,"height":1080}],"format":{"format_name":"matroska,webm","duration":"10.0"}}'
    ;;
  *)
    printf '%s\n' '{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080}],"format":{"format_name":"matroska,webm","duration":"10.0"}}'
    ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&ffprobe_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let ffmpeg_bin = root.join("ffmpeg");
            std::fs::write(
                &ffmpeg_bin,
                "#!/bin/sh\ncase \"$*\" in *\"-f null -\"*) printf 'out_time_us=N/A\\nout_time=00:00:10.000000\\nprogress=end\\n'; exit 0;; esac\neval out=\\${$#}\nprintf 'AS86-HEVC-OUTPUT-BYTES' > \"$out\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&ffmpeg_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

            job.id = "pp-as86-live".into();
            job.lease_expires_at = Some(Utc::now() + chrono::Duration::seconds(60));
            db.insert_postprocess_job_v2(&job).await.unwrap();
            let out = engine
                .execute_claimed_postprocess_job_with_tools(
                    &job,
                    &ffmpeg_bin,
                    &ffprobe_bin,
                    Some(std::slice::from_ref(&root)),
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            assert_eq!(out["execution_mode"], "safe_in_place");
            assert_eq!(out["installed_in_claim"], true);
        }
    }

    #[test]
    fn cleaning_subtitles_keeps_the_audio_and_tracks_without_a_language() {
        let stream = |index, kind: &str, language: Option<&str>| DetailedProbeStream {
            index,
            codec_type: kind.into(),
            tags: language
                .map(|l| ("language".to_string(), l.to_string()))
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let probe = DetailedMediaProbe {
            streams: vec![
                stream(0, "video", None),
                stream(1, "audio", Some("jpn")),
                stream(2, "audio", None),
                stream(3, "subtitle", Some("eng")),
                stream(4, "subtitle", Some("ger")),
                stream(5, "subtitle", None),
            ],
            format: DetailedProbeFormat::default(),
        };
        let kept = |plugin: &str| {
            let preset = json!({ "flowPlugins": [
                { "pluginName": plugin, "inputsDB": { "language": "eng" } },
            ]});
            let outcome = translate_flow_preset(&preset);
            let plan = build_recipe_ffmpeg_plan(
                outcome.recipe().unwrap(),
                &probe,
                1024,
                Path::new("/tmp/in.mkv"),
                Path::new("/tmp/out.mkv"),
            );
            match plan.unwrap() {
                RecipePlanOutcome::Ready(plan) => plan.expected_stream_indices,
                RecipePlanOutcome::ConditionUnmet { reason, .. } => panic!("{reason}"),
            }
        };
        assert_eq!(kept("Tdarr_Plugin_MC93_Migz4CleanSubs"), [0, 1, 2, 3, 5]);
        assert_eq!(kept("Tdarr_Plugin_MC93_Migz3CleanAudio"), [0, 2, 3, 4, 5]);
        let all = json!({ "flowPlugins": [{ "pluginName": "ffmpegCommandRemoveSubtitles" }] });
        assert!(translate_flow_preset(&all).is_held());
    }

    #[test]
    fn a_flow_is_translated_along_its_connections() {
        let flow = |edges: Value| {
            translate_flow_preset(&json!({
                "source": "tdarr",
                "flowPlugins": [
                    { "id": "encode", "pluginName": "ffmpegCommandSetVideoEncoder",
                      "inputsDB": { "codec": "hevc" } },
                    { "id": "in", "pluginName": "inputFile" },
                    { "id": "check", "pluginName": "checkVideoCodec",
                      "inputsDB": { "codec": "hevc" } },
                ],
                "flowEdges": edges,
            }))
        };
        let edge = |from: &str, exit: &str, to: &str| json!({ "source": from, "sourceHandle": exit, "target": to });

        let outcome = flow(json!([
            edge("check", "2", "encode"),
            edge("in", "1", "check")
        ]));
        let steps = &outcome.recipe().unwrap().steps;
        assert!(matches!(
            &steps[0],
            ConversionStep::FilterCondition {
                condition: ConversionCondition::CodecMatch { negate: true, .. },
                ..
            }
        ));
        assert!(matches!(steps[1], ConversionStep::EncodeVideo { .. }));

        for edges in [
            json!([
                edge("in", "1", "check"),
                edge("check", "1", "encode"),
                edge("check", "2", "encode")
            ]),
            json!([edge("in", "1", "check")]),
            json!([edge("in", "1", "check"), edge("check", "err1", "encode")]),
        ] {
            assert!(flow(edges.clone()).is_held(), "{edges}");
        }
    }

    #[test]
    fn migz_transcode_keeps_its_own_checks() {
        let migz = |inputs: Value| {
            translate_flow_preset(&json!({ "flowPlugins": [
                { "id": "m", "pluginName": "Tdarr_Plugin_MC93_Migz1FFMPEG_CPU", "inputsDB": inputs },
            ]}))
        };
        let outcome = migz(json!({ "container": "mp4", "bitrate_cutoff": "6000" }));
        let steps = &outcome.recipe().unwrap().steps;
        let condition = |c: ConversionCondition, name: &str| ConversionStep::FilterCondition {
            id: format!("m_{name}"),
            condition: c,
        };
        assert_eq!(
            steps[0],
            condition(
                ConversionCondition::CodecMatch {
                    codecs: vec!["hevc".into(), "vp9".into()],
                    negate: true,
                },
                "codec",
            )
        );
        assert_eq!(
            steps[1],
            condition(
                ConversionCondition::BitrateBounds {
                    min_bps: Some(6_000_000),
                    max_bps: None,
                },
                "bitrate",
            )
        );
        assert!(matches!(
            &steps[2],
            ConversionStep::ContainerRemux { target_container, .. } if target_container == "mp4"
        ));
        assert!(matches!(steps[3], ConversionStep::EncodeVideo { .. }));
        assert!(migz(json!({ "enable_10bit": true })).is_held());
    }

    #[test]
    fn a_long_film_gets_time_to_be_checked() {
        let secs = |d| decode_time_limit(d).as_secs();
        assert_eq!((secs(None), secs(Some(60.0))), (300, 420));
        assert_eq!(secs(Some(3.0 * 3600.0)), 6 * 3600 + 300);
        assert_eq!(secs(Some(1e12)), 12 * 3600);
    }

    #[test]
    fn as89_progress_overwrites_out_time() {
        let mut progress = DecodeProgress::default();
        apply_progress_line(&mut progress, b"out_time_us=N/A").unwrap();
        apply_progress_line(&mut progress, b"out_time=00:00:00.040000").unwrap();
        assert_eq!(progress.out_time_secs, Some(0.04));
        apply_progress_line(&mut progress, b"out_time_us=N/A").unwrap();
        apply_progress_line(&mut progress, b"out_time=00:00:10.000000").unwrap();
        apply_progress_line(&mut progress, b"progress=end").unwrap();
        assert_eq!(progress.out_time_secs, Some(10.0));
        assert!(progress.ended);
    }

    #[test]
    fn as95_vaapi_validation_hwupload_quality_flags_allowlists_and_stream_index() {
        for bad in [
            "/dev/dri/../../tmp/x",
            "/dev/dri/renderD128/../evil",
            "/dev/dri/foo",
            "/dev/dri/renderD",
            "/dev/dri/card",
            "/dev/null",
        ] {
            let err = resolve_encoder_and_hw_args(
                "hevc",
                &HardwareEncodeDescriptor::Vaapi {
                    device: Some(bad.into()),
                    threads: 2,
                },
            )
            .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for {bad}, got {err}"
            );
        }

        let probe = DetailedMediaProbe {
            streams: vec![
                DetailedProbeStream {
                    index: 0,
                    codec_type: "video".into(),
                    codec_name: "h264".into(),
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                },
                DetailedProbeStream {
                    index: 0,
                    codec_type: "audio".into(),
                    codec_name: "aac".into(),
                    ..Default::default()
                },
            ],
            format: DetailedProbeFormat {
                format_name: Some("matroska,webm".into()),
                duration: "10.0".into(),
                bit_rate: None,
            },
        };
        let out_probe = DetailedMediaProbe {
            streams: vec![
                DetailedProbeStream {
                    index: 0,
                    codec_type: "video".into(),
                    codec_name: "hevc".into(),
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                },
                DetailedProbeStream {
                    index: 1,
                    codec_type: "audio".into(),
                    codec_name: "aac".into(),
                    ..Default::default()
                },
            ],
            format: DetailedProbeFormat {
                format_name: Some("matroska,webm".into()),
                duration: "10.0".into(),
                bit_rate: None,
            },
        };

        let make_plan = |hw: HardwareEncodeDescriptor, preset: Option<&str>| {
            let recipe = ConversionRecipe {
                version: CONVERSION_RECIPE_VERSION,
                name: "HW test".into(),
                source_kind: ConversionSourceKind::Local,
                steps: vec![ConversionStep::EncodeVideo {
                    id: "enc".into(),
                    codec: "hevc".into(),
                    hardware: hw,
                    crf: Some(22),
                    preset: preset.map(ToOwned::to_owned),
                }],
                distributed_execution: false,
            };
            build_recipe_ffmpeg_plan(
                &recipe,
                &probe,
                1024,
                Path::new("/tmp/in.mkv"),
                Path::new("/tmp/out.mkv"),
            )
        };

        // VAAPI uploads the encoded stream, in 10-bit too, and emits -qp (never -crf).
        let RecipePlanOutcome::Ready(vaapi_plan) = make_plan(
            HardwareEncodeDescriptor::Vaapi {
                device: Some("/dev/dri/renderD128".into()),
                threads: 2,
            },
            None,
        )
        .unwrap() else {
            panic!("expected ready vaapi plan");
        };
        assert!(vaapi_plan
            .command_args
            .windows(2)
            .any(|w| w == ["-filter:v:0", "format=nv12|p010,hwupload"]));
        assert!(vaapi_plan
            .command_args
            .windows(2)
            .any(|w| w == ["-qp", "22"]));
        assert!(!vaapi_plan.command_args.iter().any(|a| a == "-crf"));
        // Unified stream index resolver matches streams whose input index defaulted to 0.
        vaapi_plan.validate_output(&probe, &out_probe).unwrap();

        // NVENC uses -cq, QSV uses -global_quality, VideoToolbox uses -q:v, CPU uses -crf.
        let RecipePlanOutcome::Ready(nvenc_plan) = make_plan(
            HardwareEncodeDescriptor::Nvenc {
                preset: Some("p5".into()),
                threads: 2,
            },
            None,
        )
        .unwrap() else {
            panic!("expected ready nvenc plan");
        };
        assert!(nvenc_plan
            .command_args
            .windows(2)
            .any(|w| w == ["-cq", "22"]));
        assert!(!nvenc_plan.command_args.iter().any(|a| a == "-crf"));

        let RecipePlanOutcome::Ready(qsv_plan) =
            make_plan(HardwareEncodeDescriptor::Qsv { threads: 2 }, Some("medium")).unwrap()
        else {
            panic!("expected ready qsv plan");
        };
        assert!(qsv_plan
            .command_args
            .windows(2)
            .any(|w| w == ["-global_quality", "22"]));
        assert!(!qsv_plan.command_args.iter().any(|a| a == "-crf"));

        let RecipePlanOutcome::Ready(vt_plan) =
            make_plan(HardwareEncodeDescriptor::VideoToolbox { threads: 2 }, None).unwrap()
        else {
            panic!("expected ready videotoolbox plan");
        };
        assert!(vt_plan.command_args.iter().any(|a| a == "-q:v"));
        assert!(!vt_plan.command_args.iter().any(|a| a == "-crf"));

        let RecipePlanOutcome::Ready(cpu_plan) =
            make_plan(HardwareEncodeDescriptor::Cpu { threads: 2 }, Some("slow")).unwrap()
        else {
            panic!("expected ready cpu plan");
        };
        assert!(cpu_plan
            .command_args
            .windows(2)
            .any(|w| w == ["-crf", "22"]));

        // Allowlists reject bad codecs and presets.
        assert!(matches!(
            map_codec_to_ffmpeg("-filter_complex"),
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            make_plan(
                HardwareEncodeDescriptor::Cpu { threads: 2 },
                Some("-filter_complex")
            ),
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            make_plan(
                HardwareEncodeDescriptor::Vaapi {
                    device: Some("/dev/dri/card0".into()),
                    threads: 2
                },
                Some("slow")
            ),
            Err(MonarrError::Policy(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn as118_run_ffmpeg_captures_bounded_stderr_and_cancels() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let fail_script = root.join("fail_ffmpeg");
        std::fs::write(
            &fail_script,
            "#!/bin/sh\necho 'synthetic-encode-boom' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fail_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = run_ffmpeg_cancellable(&fail_script, &[], &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("synthetic-encode-boom"),
            "expected stderr snippet in error, got: {err}"
        );

        let sleep_script = root.join("sleep_ffmpeg");
        std::fs::write(&sleep_script, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&sleep_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_trigger.cancel();
        });
        let cerr = run_ffmpeg_cancellable(&sleep_script, &[], &cancel)
            .await
            .unwrap_err();
        assert!(cerr.to_string().contains("cancelled"), "got: {cerr}");
    }

    #[tokio::test]
    async fn as119_plan_action_produces_executable_job_format() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = Database::open(&root.join("as119.db")).unwrap();
        let source = root.join("PlanAction.mkv");
        std::fs::write(&source, b"AS119-BYTES").unwrap();
        let ident = StorageEngine::inspect_file(&source).unwrap();
        let item = sample_catalog_item("mv-as119", root.clone());
        let file = MediaFileEntry {
            id: "mf-as119".into(),
            catalog_item_id: item.id.clone(),
            path: source.clone(),
            size_bytes: ident.size_bytes,
            dev: ident.dev,
            ino: ident.ino,
            quality_label: "1080p".into(),
            score: 1000,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        db.register_verified_media(std::slice::from_ref(&item), vec![file.clone()])
            .await
            .unwrap();

        let engine = TranscodeEngine::new(
            TranscodeModuleConfig {
                dry_run: true,
                target_codec: "hevc".into(),
                copy_on_write_on_hardlink: true,
                respect_hnr_lock: true,
            },
            db,
            EventBus::new(8),
        );
        let safety = compute_safety_verdict(1, false);
        let planned_val = engine
            .plan_action(&item, &source, &safety, true)
            .await
            .unwrap();
        let job: TranscodeJob = serde_json::from_value(planned_val).unwrap();
        assert_eq!(job.media_file_id, file.id);
        assert!(
            job.id.starts_with(&format!("tdarr:{}:preview:", file.id)),
            "unexpected job id: {}",
            job.id
        );
        let out = engine
            .execute_transcode_job_with_tools(
                &job,
                Path::new("ffmpeg"),
                Path::new("ffprobe"),
                true,
                Some(std::slice::from_ref(&root)),
            )
            .await
            .unwrap();
        assert!(out.dry_run);
        assert!(!out.executed);
        assert_eq!(out.media_file_id, file.id);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn medium_sys_4_cancelled_tdarr_ffmpeg_kills_and_reaps_process_group_and_scrubs_env() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let env_out = root.join("env.txt");
        let gpid_out = root.join("grandchild.pid");
        let script = root.join("fake_ffmpeg.sh");
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s' \"${{CARGO_PKG_NAME:-}}\" > '{}'\nsleep 300 &\necho $! > '{}'\nwait\n",
                env_out.display(),
                gpid_out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        let gpid_poll = gpid_out.clone();
        tokio::spawn(async move {
            for _ in 0..50 {
                if gpid_poll.exists()
                    && !std::fs::read_to_string(&gpid_poll)
                        .unwrap_or_default()
                        .trim()
                        .is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancel_trigger.cancel();
        });

        let err = run_ffmpeg_cancellable(&script, &[], &cancel)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"), "got: {err}");
        assert_eq!(
            std::fs::read_to_string(&env_out).unwrap(),
            "",
            "tdarr ffmpeg must scrub parent environment via env_clear()"
        );

        let gpid = std::fs::read_to_string(&gpid_out)
            .unwrap()
            .trim()
            .to_string();
        assert!(!gpid.is_empty());
        let mut alive = true;
        for _ in 0..30 {
            alive = Command::new("/bin/kill")
                .args(["-0", &gpid])
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            !alive,
            "cancelled tdarr ffmpeg must kill and reap process group ({gpid}) before returning"
        );
    }

    #[tokio::test]
    async fn p1_17_plan_library_transcodes_dry_run_skips_full_file_sha256() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = Database::open(&root.join("p1_17_dry.db")).unwrap();
        let item = sample_catalog_item("mv-p1-17", root.clone());
        let uncached = root.join("UncachedDryRun.2025.1080p.x264.mkv");
        std::fs::write(&uncached, b"unverified-video-bytes").unwrap();
        let meta = std::fs::metadata(&uncached).unwrap();
        let uncached_ident = StorageEngine::inspect_file(&uncached).unwrap();
        let uncached_entry =
            monarr_db::MediaFileEntry::discovered(&item.id, uncached.clone(), &meta);
        db.upsert_catalog_item(&item).await.unwrap();
        db.insert_media_file(&uncached_entry).await.unwrap();
        db.with_conn(|conn| {
            conn.execute("DELETE FROM media_file_revisions", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let engine = TranscodeEngine::new(
            TranscodeModuleConfig {
                dry_run: true,
                target_codec: "hevc".into(),
                copy_on_write_on_hardlink: true,
                respect_hnr_lock: true,
            },
            db,
            EventBus::new(8),
        );

        let report = engine.plan_library_transcodes(Some(true)).await.unwrap();
        let dry_job = report
            .jobs
            .iter()
            .find(|j| j.media_file_id == uncached_entry.id)
            .expect("dry-run plan must succeed without reading file body");
        let expected_placeholder = format!(
            "unverified:{}:{}:{}",
            uncached_ident.dev, uncached_ident.ino, uncached_ident.size_bytes
        );
        let expected_dedup = Database::postprocess_dedup_key(
            &expected_placeholder,
            transcode_operation_name(TranscodeActionMode::SafeInPlace),
            &transcode_policy_revision(&engine.current_cfg()),
        );
        assert_eq!(
            dry_job.id,
            format!(
                "tdarr:{}:preview:{}",
                uncached_entry.id,
                &expected_dedup[..16]
            ),
            "dry-run job ID must derive from unverified metadata placeholder (0 full-file SHA-256 reads)"
        );
    }
}
