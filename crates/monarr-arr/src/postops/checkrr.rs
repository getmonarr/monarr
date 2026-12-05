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
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::debug;

pub const SHA256_STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerProbeResult {
    pub healthy: bool,
    pub probe_method: String,
    pub detail: String,
    pub sha256: Option<String>,
    pub format_name: Option<String>,
    pub stream_count: Option<usize>,
    pub ffprobe_available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetailedIntegrityEntry {
    pub result: IntegrityCheckResult,
    pub probe: ContainerProbeResult,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetailedIntegrityScanReport {
    pub report: IntegrityScanReport,
    pub entries: Vec<DetailedIntegrityEntry>,
}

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

    /// Verify container magic header AND perform a bounded tail read to ensure
    /// the file is not truncated mid-stream or unreadable at its EOF boundary.
    pub fn verify_file_magic_and_tail(path: &Path) -> (bool, String) {
        let (hdr_ok, hdr_msg) = Self::verify_file_header(path);
        if !hdr_ok {
            return (false, hdr_msg);
        }
        let Ok(mut f) = File::open(path) else {
            return (
                false,
                "file missing or unreadable for tail probe".to_string(),
            );
        };
        let Ok(meta) = f.metadata() else {
            return (false, "metadata unreadable for tail probe".to_string());
        };
        let len = meta.len();
        let tail_len = usize::try_from(len.min(64)).unwrap_or(64);
        if f.seek(SeekFrom::End(-(tail_len as i64))).is_err() {
            return (false, "failed seeking to file tail".to_string());
        }
        let mut tail = [0u8; 64];
        if f.read_exact(&mut tail[..tail_len]).is_err() {
            return (false, "truncated or unreadable file tail".to_string());
        }
        (true, format!("{hdr_msg}; tail-read ok ({tail_len}B)"))
    }

    /// Stream SHA-256 over a file using a bounded 64 KiB stack buffer so multi-GiB
    /// media files never allocate unbounded RAM.
    pub fn stream_sha256_file(path: &Path) -> Result<String> {
        stream_sha256_file(path)
    }

    /// Probe a container via `ffprobe` when installed, gracefully falling back to
    /// magic-byte + tail-read validation when `ffprobe` is missing.
    pub async fn probe_container(
        &self,
        path: &Path,
        ffprobe_bin: Option<&Path>,
        include_sha256: bool,
    ) -> Result<ContainerProbeResult> {
        probe_container_with_fallback(path, ffprobe_bin, include_sha256).await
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

    /// Extended bounded library integrity scan combining `ffprobe` (with graceful
    /// magic-byte + tail-read fallback) and optional bounded 64 KiB streaming SHA-256.
    pub async fn scan_detailed(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
        ffprobe_bin: Option<&Path>,
        include_sha256: bool,
    ) -> Result<DetailedIntegrityScanReport> {
        let started = Instant::now();
        let files = self.db.list_media_files(None).await?;
        let total_library_files = files.len();
        let target_count = match limit {
            Some(lim) => files.len().min(lim),
            None => files.len(),
        };
        let selected = files.into_iter().take(target_count).collect::<Vec<_>>();
        let budget = time_budget_ms.map(Duration::from_millis);

        let now = Utc::now();
        let mut entries = Vec::with_capacity(selected.len());
        let mut results = Vec::with_capacity(selected.len());
        let mut db_jobs = Vec::with_capacity(selected.len());
        let mut healthy_cnt = 0usize;
        let mut corrupt_cnt = 0usize;

        for (idx, f) in selected.into_iter().enumerate() {
            if idx > 0 {
                if let Some(max_dur) = budget {
                    if started.elapsed() >= max_dur {
                        break;
                    }
                }
            }
            let probe = probe_container_with_fallback(&f.path, ffprobe_bin, include_sha256).await?;
            let healthy = probe.healthy;
            if healthy {
                healthy_cnt += 1;
            } else {
                corrupt_cnt += 1;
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
                detail_json: serde_json::json!({
                    "detail": probe.detail,
                    "probe_method": probe.probe_method,
                    "sha256": probe.sha256,
                    "format_name": probe.format_name,
                    "stream_count": probe.stream_count,
                    "ffprobe_available": probe.ffprobe_available,
                }),
                created_at: now,
                updated_at: now,
            });

            let res = IntegrityCheckResult {
                media_file_id: f.id,
                path: f.path,
                healthy,
                detail: probe.detail.clone(),
                reacquire_recommended: !healthy,
            };
            results.push(res.clone());
            entries.push(DetailedIntegrityEntry { result: res, probe });
        }

        let _ = self.db.insert_postprocess_jobs_batch(&db_jobs).await;
        let scanned = results.len();
        let truncated = scanned < total_library_files;
        let duration_ms = started.elapsed().as_millis() as u64;

        Ok(DetailedIntegrityScanReport {
            report: IntegrityScanReport {
                scanned,
                total_library_files,
                healthy: healthy_cnt,
                corrupt: corrupt_cnt,
                truncated,
                duration_ms,
                results,
            },
            entries,
        })
    }
}

/// Compute lowercase hex SHA-256 digest of `path` using a bounded 64 KiB read buffer.
pub fn stream_sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).map_err(|e| {
        MonarrError::Storage(format!(
            "failed opening '{}' for sha256: {e}",
            path.display()
        ))
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; SHA256_STREAM_CHUNK_BYTES];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(MonarrError::Storage(format!(
                    "failed reading '{}' for sha256: {e}",
                    path.display()
                )));
            }
        }
    }
    let digest = hasher.finalize();
    let mut hex_out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex_out, "{byte:02x}");
    }
    Ok(hex_out)
}

async fn probe_container_with_fallback(
    path: &Path,
    ffprobe_bin: Option<&Path>,
    include_sha256: bool,
) -> Result<ContainerProbeResult> {
    let sha256 = if include_sha256 {
        let p = path.to_path_buf();
        tokio::task::spawn_blocking(move || stream_sha256_file(&p))
            .await
            .map_err(|e| MonarrError::Internal(format!("sha256 task failed: {e}")))?
            .ok()
    } else {
        None
    };

    let bin = ffprobe_bin.unwrap_or_else(|| Path::new("ffprobe"));
    let path_str = path.to_string_lossy().into_owned();
    let spawn_res = tokio::time::timeout(
        Duration::from_secs(15),
        Command::new(bin)
            .args([
                "-v",
                "error",
                "-show_format",
                "-show_streams",
                "-of",
                "json",
                &path_str,
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await;

    match spawn_res {
        Ok(Ok(out)) => {
            if out.status.success() {
                let parsed: serde_json::Value =
                    serde_json::from_slice(&out.stdout).unwrap_or_default();
                let format_name = parsed
                    .pointer("/format/format_name")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let stream_count = parsed
                    .get("streams")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len());
                let healthy = stream_count.unwrap_or(0) > 0
                    || format_name.as_deref().is_some_and(|s| !s.is_empty());
                let detail = if healthy {
                    format!(
                        "ffprobe ok (format={}, streams={})",
                        format_name.as_deref().unwrap_or("unknown"),
                        stream_count.unwrap_or(0)
                    )
                } else {
                    "ffprobe returned no streams or container format".to_string()
                };
                Ok(ContainerProbeResult {
                    healthy,
                    probe_method: "ffprobe".to_string(),
                    detail,
                    sha256,
                    format_name,
                    stream_count,
                    ffprobe_available: true,
                })
            } else {
                let err_snip: String = String::from_utf8_lossy(&out.stderr)
                    .chars()
                    .take(512)
                    .collect();
                Ok(ContainerProbeResult {
                    healthy: false,
                    probe_method: "ffprobe".to_string(),
                    detail: format!(
                        "ffprobe failed (exit {:?}): {}",
                        out.status.code(),
                        err_snip.trim()
                    ),
                    sha256,
                    format_name: None,
                    stream_count: None,
                    ffprobe_available: true,
                })
            }
        }
        Ok(Err(e)) if e.kind() == ErrorKind::NotFound => {
            let p = path.to_path_buf();
            let (healthy, detail) = tokio::task::spawn_blocking(move || {
                IntegrityEngine::verify_file_magic_and_tail(&p)
            })
            .await
            .map_err(|err| MonarrError::Internal(format!("fallback probe failed: {err}")))?;
            Ok(ContainerProbeResult {
                healthy,
                probe_method: "magic_tail_fallback".to_string(),
                detail,
                sha256,
                format_name: None,
                stream_count: None,
                ffprobe_available: false,
            })
        }
        Ok(Err(e)) => {
            let p = path.to_path_buf();
            let (healthy, detail) = tokio::task::spawn_blocking(move || {
                IntegrityEngine::verify_file_magic_and_tail(&p)
            })
            .await
            .map_err(|err| MonarrError::Internal(format!("fallback probe failed: {err}")))?;
            Ok(ContainerProbeResult {
                healthy,
                probe_method: "magic_tail_fallback".to_string(),
                detail: format!("{detail} (ffprobe error: {e})"),
                sha256,
                format_name: None,
                stream_count: None,
                ffprobe_available: false,
            })
        }
        Err(_) => Ok(ContainerProbeResult {
            healthy: false,
            probe_method: "ffprobe".to_string(),
            detail: "ffprobe timed out after 15s".to_string(),
            sha256,
            format_name: None,
            stream_count: None,
            ffprobe_available: true,
        }),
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
