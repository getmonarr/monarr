pub mod nntp;
pub mod yenc;

use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::{NntpServerConfig, UsenetConfig};
use monarr_core::{
    AddTransferRequest, DeletePolicy, Module, ModuleId, MonarrError, Result, TransferAction,
    TransferBackend, TransferBackendKind, TransferFile, TransferInfo, TransferSource,
    TransferState,
};
use monarr_db::Database;
use nntp::{NntpClient, NntpError};
use quick_xml::events::Event as XmlEvent;
use quick_xml::{Reader, XmlVersion};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::Instant;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
pub use yenc::decode_yenc;
use yenc::{decode_yenc_segment, YencSegment};

const MAX_IN_FLIGHT_SEGMENTS: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NzbSegment {
    pub number: u32,
    pub bytes: u64,
    pub message_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NzbFile {
    pub subject: String,
    pub poster: String,
    pub groups: Vec<String>,
    pub segments: Vec<NzbSegment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NzbDocument {
    pub files: Vec<NzbFile>,
    pub total_bytes: u64,
}

pub const MAX_NZB_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_NZB_FILES: usize = 10_000;
pub const MAX_NZB_SEGMENTS: usize = 250_000;
pub const MAX_NZB_FIELD_BYTES: usize = 4 * 1024;
pub const MAX_NZB_GROUPS_PER_FILE: usize = 64;

pub fn parse_nzb_bytes(raw: &[u8]) -> Result<NzbDocument> {
    if raw.len() > MAX_NZB_BYTES {
        return Err(MonarrError::Parse(format!(
            "NZB exceeds maximum raw size cap ({} > {MAX_NZB_BYTES} bytes)",
            raw.len()
        )));
    }
    let xml = yenc::decode_utf8_or_latin1(raw);
    parse_nzb(&xml)
}

pub fn parse_nzb(xml: &str) -> Result<NzbDocument> {
    if xml.len() > MAX_NZB_BYTES {
        return Err(MonarrError::Parse(format!(
            "NZB exceeds maximum raw size cap ({} > {MAX_NZB_BYTES} bytes)",
            xml.len()
        )));
    }
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut files = Vec::new();
    let mut total_segments = 0usize;
    let mut cur_file: Option<NzbFile> = None;
    let mut cur_seg: Option<NzbSegment> = None;
    let mut cur_tag = String::new();
    let mut group_buf = String::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                cur_tag = tag.clone();
                if tag == "file" {
                    if files.len() >= MAX_NZB_FILES {
                        return Err(MonarrError::Parse(format!(
                            "NZB exceeds maximum file cap ({MAX_NZB_FILES})"
                        )));
                    }
                    let mut subject = String::new();
                    let mut poster = String::new();
                    for attr in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                        let v = attr
                            .normalized_value(XmlVersion::Implicit1_0)
                            .map(|s| s.into_owned())
                            .unwrap_or_else(|_| {
                                String::from_utf8_lossy(attr.value.as_ref()).to_string()
                            });
                        if k == "subject" {
                            if v.len() > MAX_NZB_FIELD_BYTES {
                                return Err(MonarrError::Parse(format!(
                                    "NZB file subject exceeds {MAX_NZB_FIELD_BYTES} byte cap"
                                )));
                            }
                            subject = v;
                        } else if k == "poster" {
                            if v.len() > MAX_NZB_FIELD_BYTES {
                                return Err(MonarrError::Parse(format!(
                                    "NZB file poster exceeds {MAX_NZB_FIELD_BYTES} byte cap"
                                )));
                            }
                            poster = v;
                        }
                    }
                    cur_file = Some(NzbFile {
                        subject,
                        poster,
                        groups: Vec::new(),
                        segments: Vec::new(),
                    });
                } else if tag == "group" {
                    group_buf.clear();
                } else if tag == "segment" {
                    if total_segments >= MAX_NZB_SEGMENTS {
                        return Err(MonarrError::Parse(format!(
                            "NZB exceeds maximum segment cap ({MAX_NZB_SEGMENTS})"
                        )));
                    }
                    total_segments += 1;
                    let mut number = 0u32;
                    let mut bytes = 0u64;
                    for attr in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                        let v = String::from_utf8_lossy(attr.value.as_ref());
                        if k == "number" {
                            number = v.parse().unwrap_or(0);
                        } else if k == "bytes" {
                            bytes = v.parse().unwrap_or(0);
                        }
                    }
                    cur_seg = Some(NzbSegment {
                        number,
                        bytes,
                        message_id: String::new(),
                    });
                }
            }
            Ok(XmlEvent::Text(ref e)) => {
                let text = String::from_utf8_lossy(e.as_ref()).trim().to_string();
                if !text.is_empty() {
                    if cur_tag == "group" {
                        if group_buf.len().saturating_add(text.len()) > MAX_NZB_FIELD_BYTES {
                            return Err(MonarrError::Parse(format!(
                                "NZB group name exceeds {MAX_NZB_FIELD_BYTES} byte cap"
                            )));
                        }
                        group_buf.push_str(&text);
                    } else if cur_tag == "segment" {
                        if let Some(ref mut s) = cur_seg {
                            if s.message_id.len().saturating_add(text.len()) > MAX_NZB_FIELD_BYTES {
                                return Err(MonarrError::Parse(format!(
                                    "NZB segment message-id exceeds {MAX_NZB_FIELD_BYTES} byte cap"
                                )));
                            }
                            s.message_id.push_str(&text);
                        }
                    }
                }
            }
            Ok(XmlEvent::GeneralRef(ref e)) => {
                let resolved = if let Ok(Some(ch)) = e.resolve_char_ref() {
                    ch.to_string()
                } else {
                    let raw = e.decode().unwrap_or_default();
                    quick_xml::escape::resolve_xml_entity(&raw)
                        .unwrap_or_default()
                        .to_string()
                };
                if !resolved.is_empty() {
                    if cur_tag == "group" {
                        if group_buf.len().saturating_add(resolved.len()) > MAX_NZB_FIELD_BYTES {
                            return Err(MonarrError::Parse(format!(
                                "NZB group name exceeds {MAX_NZB_FIELD_BYTES} byte cap"
                            )));
                        }
                        group_buf.push_str(&resolved);
                    } else if cur_tag == "segment" {
                        if let Some(ref mut s) = cur_seg {
                            if s.message_id.len().saturating_add(resolved.len())
                                > MAX_NZB_FIELD_BYTES
                            {
                                return Err(MonarrError::Parse(format!(
                                    "NZB segment message-id exceeds {MAX_NZB_FIELD_BYTES} byte cap"
                                )));
                            }
                            s.message_id.push_str(&resolved);
                        }
                    }
                }
            }
            Ok(XmlEvent::End(ref e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "group" {
                    if let Some(ref mut f) = cur_file {
                        let g = group_buf.trim().to_string();
                        if !g.is_empty() {
                            if f.groups.len() >= MAX_NZB_GROUPS_PER_FILE {
                                return Err(MonarrError::Parse(format!(
                                    "NZB file exceeds maximum group cap ({MAX_NZB_GROUPS_PER_FILE})"
                                )));
                            }
                            f.groups.push(g);
                        }
                    }
                    group_buf.clear();
                } else if tag == "segment" {
                    if let (Some(ref mut f), Some(seg)) = (&mut cur_file, cur_seg.take()) {
                        f.segments.push(seg);
                    }
                } else if tag == "file" {
                    if let Some(mut f) = cur_file.take() {
                        if files.len() >= MAX_NZB_FILES {
                            return Err(MonarrError::Parse(format!(
                                "NZB exceeds maximum file cap ({MAX_NZB_FILES})"
                            )));
                        }
                        f.segments.sort_by_key(|s| s.number);
                        files.push(f);
                    }
                }
                cur_tag.clear();
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => return Err(MonarrError::Parse(format!("NZB parse error: {e}"))),
            _ => {}
        }
        buf.clear();
    }

    let total_bytes = files
        .iter()
        .flat_map(|f| f.segments.iter())
        .fold(0u64, |acc, s| acc.saturating_add(s.bytes));
    Ok(NzbDocument { files, total_bytes })
}

struct ServerPool {
    cfg: NntpServerConfig,
    semaphore: Arc<Semaphore>,
    idle: Mutex<Vec<NntpClient>>,
}

impl ServerPool {
    fn new(cfg: NntpServerConfig) -> Self {
        let permits = cfg.connections.max(1);
        Self {
            cfg,
            semaphore: Arc::new(Semaphore::new(permits)),
            idle: Mutex::new(Vec::new()),
        }
    }

    async fn fetch_body_with_cancel(
        &self,
        message_id: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<Option<Vec<u8>>, NntpError> {
        let _permit = tokio::select! {
            _ = cancel.cancelled() => return Ok(None),
            res = self.semaphore.acquire() => {
                res.map_err(|_| NntpError::Protocol("server semaphore closed".into()))?
            }
        };

        let mut client = {
            let mut guard = self.idle.lock().await;
            guard.pop()
        };
        let used_pooled = client.is_some();

        let mut conn = match client.take() {
            Some(c) => c,
            None => {
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(None),
                    res = NntpClient::connect(&self.cfg) => res?,
                }
            }
        };

        let res = tokio::select! {
            _ = cancel.cancelled() => return Ok(None),
            r = conn.fetch_body(message_id) => r,
        };

        match res {
            Ok(body) => {
                self.return_idle(conn).await;
                Ok(Some(body))
            }
            Err(NntpError::ArticleNotFound(id)) => {
                self.return_idle(conn).await;
                Err(NntpError::ArticleNotFound(id))
            }
            Err(NntpError::Io(_)) if used_pooled => {
                // Reconnect once if a previously idle connection went stale.
                let mut fresh = tokio::select! {
                    _ = cancel.cancelled() => return Ok(None),
                    res = NntpClient::connect(&self.cfg) => res?,
                };
                let retry_res = tokio::select! {
                    _ = cancel.cancelled() => return Ok(None),
                    r = fresh.fetch_body(message_id) => r,
                };
                match retry_res {
                    Ok(body) => {
                        self.return_idle(fresh).await;
                        Ok(Some(body))
                    }
                    Err(NntpError::ArticleNotFound(id)) => {
                        self.return_idle(fresh).await;
                        Err(NntpError::ArticleNotFound(id))
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn return_idle(&self, client: NntpClient) {
        let max_idle = self.cfg.connections.max(1);
        let mut guard = self.idle.lock().await;
        if guard.len() < max_idle {
            guard.push(client);
        } else {
            drop(guard);
            client.quit().await;
        }
    }
}

pub const USENET_JOBS_KV_KEY: &str = "usenet.jobs";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsenetEngineStatus {
    pub maturity: String,
    pub experimental: bool,
    pub par2_repair: bool,
    pub archive_extract: bool,
    pub bandwidth_limit: bool,
    pub persistence_enabled: bool,
    pub configured_servers: usize,
    pub total_jobs: usize,
    pub queued_jobs: usize,
    pub active_jobs: usize,
    pub completed_jobs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileState {
    sanitized_name: Option<String>,
    expected_size: u64,
    downloaded_bytes: u64,
    total_segments: usize,
    completed_segments: usize,
    part_truncated: bool,
    finalized: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedUsenetJob {
    info: TransferInfo,
    doc: NzbDocument,
    completed_segments: BTreeSet<(usize, usize)>,
    file_states: Vec<FileState>,
}

struct JobRecord {
    info: TransferInfo,
    doc: NzbDocument,
    completed_segments: BTreeSet<(usize, usize)>,
    file_states: Vec<FileState>,
    job_cancel: CancellationToken,
    done_notify: Arc<Notify>,
    active: bool,
}

fn normalize_with_existing_prefix(path: &Path) -> PathBuf {
    let mut cur = path;
    let mut tail = Vec::new();
    loop {
        if cur.exists() {
            if let Ok(mut base) = std::fs::canonicalize(cur) {
                for comp in tail.into_iter().rev() {
                    base.push(comp);
                }
                return base;
            }
        }
        let Some(name) = cur.file_name() else {
            return path.to_path_buf();
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return path.to_path_buf();
        };
        cur = parent;
    }
}

fn confine_save_path(download_dir: &Path, requested: &Path) -> Result<PathBuf> {
    use std::path::Component;

    for comp in requested.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(MonarrError::Policy(format!(
                "usenet save_path '{}' must not contain '..' traversal",
                requested.display()
            )));
        }
    }

    let joined = if requested.is_relative() {
        download_dir.join(requested)
    } else {
        requested.to_path_buf()
    };

    let norm_root = normalize_with_existing_prefix(download_dir);
    let norm_target = normalize_with_existing_prefix(&joined);
    if !norm_target.starts_with(&norm_root) {
        return Err(MonarrError::Policy(format!(
            "usenet save_path '{}' escapes configured download_dir '{}'",
            requested.display(),
            download_dir.display()
        )));
    }
    Ok(norm_target)
}

fn part_file_path(save_path: &Path, job_id: &str, file_idx: usize, expected_name: &str) -> PathBuf {
    let safe_job: String = job_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(20)
        .collect();
    let job_tag = if safe_job.is_empty() {
        "job"
    } else {
        &safe_job
    };
    let prefix = format!(".monarr.{job_tag}.f{file_idx}.");
    let suffix = ".part";
    let max_name_bytes = 240usize.saturating_sub(prefix.len() + suffix.len());
    let mut name_slice = expected_name;
    if name_slice.len() > max_name_bytes {
        let mut end = max_name_bytes;
        while end > 0 && !name_slice.is_char_boundary(end) {
            end -= 1;
        }
        name_slice = &name_slice[..end];
    }
    save_path.join(format!("{prefix}{name_slice}{suffix}"))
}

impl JobRecord {
    fn total_segment_count(&self) -> usize {
        self.file_states.iter().map(|f| f.total_segments).sum()
    }

    fn rebuild_transfer_files(&mut self) {
        let save_path = &self.info.save_path;
        let mut files = Vec::new();
        for fs in &self.file_states {
            if let Some(ref name) = fs.sanitized_name {
                let progress = if fs.finalized || fs.total_segments == 0 {
                    1.0
                } else {
                    (fs.completed_segments as f64 / fs.total_segments as f64).min(1.0)
                };
                files.push(TransferFile {
                    index: files.len(),
                    path: save_path.join(name),
                    size_bytes: fs.expected_size,
                    verified_bytes: ((fs.expected_size as f64) * progress.clamp(0.0, 1.0)).round()
                        as u64,
                    progress,
                    priority: monarr_core::TransferFilePriority::Normal,
                });
            }
        }
        self.info.files = files;
    }

    fn tracked_paths(&self) -> Vec<(PathBuf, PathBuf)> {
        let save_path = &self.info.save_path;
        self.file_states
            .iter()
            .enumerate()
            .filter_map(|(file_idx, fs)| {
                fs.sanitized_name.as_ref().map(|name| {
                    let final_path = save_path.join(name);
                    let part_path = part_file_path(save_path, &self.info.id, file_idx, name);
                    (part_path, final_path)
                })
            })
            .collect()
    }
}

struct EngineInner {
    jobs: RwLock<BTreeMap<String, JobRecord>>,
    servers: Vec<Arc<ServerPool>>,
    wake: Notify,
    db: RwLock<Option<Database>>,
    jobs_loaded: AtomicBool,
    persist_lock: Mutex<()>,
}

#[derive(Clone)]
pub struct UsenetEngine {
    cfg: UsenetConfig,
    inner: Arc<EngineInner>,
}

impl UsenetEngine {
    pub fn new(cfg: UsenetConfig) -> Self {
        let mut indexed: Vec<(usize, &NntpServerConfig)> = cfg.servers.iter().enumerate().collect();
        indexed.sort_by_key(|(idx, s)| (s.priority, *idx));
        let servers = indexed
            .into_iter()
            .map(|(_, s)| Arc::new(ServerPool::new(s.clone())))
            .collect();
        Self {
            cfg,
            inner: Arc::new(EngineInner {
                jobs: RwLock::new(BTreeMap::new()),
                servers,
                wake: Notify::new(),
                db: RwLock::new(None),
                jobs_loaded: AtomicBool::new(false),
                persist_lock: Mutex::new(()),
            }),
        }
    }

    pub fn with_db(self, db: Database) -> Self {
        if let Ok(mut guard) = self.inner.db.try_write() {
            *guard = Some(db);
        }
        self.inner.jobs_loaded.store(false, AtomicOrdering::Release);
        self
    }

    pub fn new_with_db(cfg: UsenetConfig, db: Database) -> Self {
        Self::new(cfg).with_db(db)
    }

    pub async fn attach_db(&self, db: Database) -> Result<()> {
        *self.inner.db.write().await = Some(db);
        self.inner.jobs_loaded.store(false, AtomicOrdering::Release);
        self.ensure_jobs_loaded().await
    }

    pub async fn reload_persisted_jobs(&self) -> Result<()> {
        self.inner.jobs_loaded.store(false, AtomicOrdering::Release);
        self.ensure_jobs_loaded().await
    }

    async fn ensure_jobs_loaded(&self) -> Result<()> {
        if self.inner.jobs_loaded.load(AtomicOrdering::Acquire) {
            return Ok(());
        }
        let _persist_guard = self.inner.persist_lock.lock().await;
        if self.inner.jobs_loaded.load(AtomicOrdering::Acquire) {
            return Ok(());
        }
        let db_opt = self.inner.db.read().await.clone();
        if let Some(db) = db_opt {
            if let Some(val) = db.get_kv(USENET_JOBS_KV_KEY).await? {
                match serde_json::from_value::<Vec<PersistedUsenetJob>>(val) {
                    Ok(rows) => {
                        let mut wake_needed = false;
                        let mut jobs = self.inner.jobs.write().await;
                        for mut persisted in rows {
                            if persisted.info.state == TransferState::Downloading {
                                persisted.info.state = TransferState::Queued;
                                persisted.info.download_rate_bps = 0;
                            }
                            if persisted.info.state == TransferState::Queued {
                                wake_needed = true;
                            }
                            let id = persisted.info.id.clone();
                            jobs.entry(id).or_insert_with(|| JobRecord {
                                info: persisted.info,
                                doc: persisted.doc,
                                completed_segments: persisted.completed_segments,
                                file_states: persisted.file_states,
                                job_cancel: CancellationToken::new(),
                                done_notify: Arc::new(Notify::new()),
                                active: false,
                            });
                        }
                        drop(jobs);
                        if wake_needed {
                            self.inner.wake.notify_one();
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "failed to deserialize persisted usenet.jobs; skipping reload");
                    }
                }
            }
        }
        self.inner.jobs_loaded.store(true, AtomicOrdering::Release);
        Ok(())
    }

    pub async fn status(&self) -> UsenetEngineStatus {
        let _ = self.ensure_jobs_loaded().await;
        let persistence_enabled = self.inner.db.read().await.is_some();
        let jobs = self.inner.jobs.read().await;
        let mut queued_jobs = 0usize;
        let mut active_jobs = 0usize;
        let mut completed_jobs = 0usize;
        for rec in jobs.values() {
            if rec.active || rec.info.state == TransferState::Downloading {
                active_jobs += 1;
            }
            match rec.info.state {
                TransferState::Queued => queued_jobs += 1,
                TransferState::Completed => completed_jobs += 1,
                _ => {}
            }
        }
        UsenetEngineStatus {
            maturity: "experimental".to_string(),
            experimental: true,
            par2_repair: false,
            archive_extract: false,
            bandwidth_limit: false,
            persistence_enabled,
            configured_servers: self.inner.servers.len(),
            total_jobs: jobs.len(),
            queued_jobs,
            active_jobs,
            completed_jobs,
        }
    }
}

async fn persist_jobs(inner: &EngineInner) {
    let Some(db) = inner.db.read().await.clone() else {
        return;
    };
    let _persist_guard = inner.persist_lock.lock().await;
    let snapshot: Vec<PersistedUsenetJob> = {
        let jobs = inner.jobs.read().await;
        jobs.values()
            .map(|rec| PersistedUsenetJob {
                info: rec.info.clone(),
                doc: rec.doc.clone(),
                completed_segments: rec.completed_segments.clone(),
                file_states: rec.file_states.clone(),
            })
            .collect()
    };
    match serde_json::to_value(&snapshot) {
        Ok(val) => {
            if let Err(e) = db.set_kv(USENET_JOBS_KV_KEY, &val).await {
                warn!(error = %e, "failed to persist usenet.jobs to kv_settings");
            }
        }
        Err(e) => {
            warn!(error = %e, "failed to serialize usenet.jobs");
        }
    }
}

#[async_trait]
impl TransferBackend for UsenetEngine {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Usenet
    }

    fn name(&self) -> &str {
        "usenet"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        self.ensure_jobs_loaded().await?;
        Ok(self
            .inner
            .jobs
            .read()
            .await
            .values()
            .map(|j| j.info.clone())
            .collect())
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        self.ensure_jobs_loaded().await?;
        Ok(self
            .inner
            .jobs
            .read()
            .await
            .get(info_hash)
            .map(|j| j.info.clone()))
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        self.ensure_jobs_loaded().await?;
        let TransferSource::NzbBytes(raw) = req.source else {
            return Err(MonarrError::Transfer {
                backend: "usenet".into(),
                message: "usenet backend only accepts NZB sources".into(),
            });
        };
        let doc = parse_nzb_bytes(&raw)?;
        let id = hex::encode(&Sha256::digest(&raw)[..20]);

        {
            let jobs = self.inner.jobs.read().await;
            if let Some(existing) = jobs.get(&id) {
                return Ok(existing.info.clone());
            }
        }

        let name = doc
            .files
            .first()
            .map(|f| f.subject.clone())
            .unwrap_or_else(|| id.clone());
        let file_states = doc
            .files
            .iter()
            .map(|f| FileState {
                sanitized_name: None,
                expected_size: f.segments.iter().map(|s| s.bytes).sum(),
                downloaded_bytes: 0,
                total_segments: f.segments.len(),
                completed_segments: 0,
                part_truncated: false,
                finalized: f.segments.is_empty(),
            })
            .collect();

        let save_path = match req.save_path {
            Some(ref p) => confine_save_path(&self.cfg.download_dir, p)?,
            None => self.cfg.download_dir.clone(),
        };

        let info = TransferInfo {
            id: id.clone(),
            info_hash: id.clone(),
            name,
            backend: TransferBackendKind::Usenet,
            state: if req.paused {
                TransferState::Paused
            } else {
                TransferState::Queued
            },
            is_private: false,
            tracker_domain: None,
            tracker_status: Some(format!(
                "{} files, {} servers configured",
                doc.files.len(),
                self.inner.servers.len()
            )),
            category: req.category,
            tags: req.tags,
            save_path,
            total_bytes: doc.total_bytes,
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 0.0,
            ratio: 0.0,
            seed_time_secs: 0,
            added_at: Utc::now(),
            completed_at: None,
            files: Vec::new(),
            last_activity_at: None,
            ratio_limit: req.ratio_limit,
            seeding_time_limit_mins: req.seeding_time_limit_mins,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
            ..TransferInfo::default()
        };

        let record = JobRecord {
            info: info.clone(),
            doc,
            completed_segments: BTreeSet::new(),
            file_states,
            job_cancel: CancellationToken::new(),
            done_notify: Arc::new(Notify::new()),
            active: false,
        };

        self.inner.jobs.write().await.insert(id, record);
        persist_jobs(&self.inner).await;
        if !req.paused {
            self.inner.wake.notify_one();
        }
        Ok(info)
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        if action == TransferAction::Recheck {
            return Err(MonarrError::Policy(
                "usenet Recheck unsupported without PAR2".into(),
            ));
        }
        self.ensure_jobs_loaded().await?;
        match action {
            TransferAction::Pause => {
                let mut changed = false;
                {
                    let mut guard = self.inner.jobs.write().await;
                    if let Some(j) = guard.get_mut(info_hash) {
                        j.job_cancel.cancel();
                        if !matches!(
                            j.info.state,
                            TransferState::Completed | TransferState::Error
                        ) {
                            j.info.state = TransferState::Paused;
                            j.info.download_rate_bps = 0;
                            changed = true;
                        }
                    }
                }
                if changed {
                    persist_jobs(&self.inner).await;
                }
            }
            TransferAction::Resume => {
                let mut changed = false;
                {
                    let mut guard = self.inner.jobs.write().await;
                    if let Some(j) = guard.get_mut(info_hash) {
                        if matches!(j.info.state, TransferState::Paused | TransferState::Error) {
                            j.job_cancel = CancellationToken::new();
                            j.info.state = TransferState::Queued;
                            j.info.tracker_status = Some("queued".into());
                            changed = true;
                        }
                    }
                }
                if changed {
                    persist_jobs(&self.inner).await;
                    self.inner.wake.notify_one();
                }
            }
            TransferAction::Recheck => unreachable!(),
            TransferAction::Remove => {
                let removed = {
                    let mut guard = self.inner.jobs.write().await;
                    let rec = guard.remove(info_hash);
                    if let Some(ref r) = rec {
                        r.job_cancel.cancel();
                    }
                    rec
                };
                if let Some(rec) = removed {
                    if rec.active {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            rec.done_notify.notified(),
                        )
                        .await;
                    }
                    cleanup_job_files(&rec.tracked_paths(), delete_policy).await;
                    persist_jobs(&self.inner).await;
                }
            }
        }
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl Module for UsenetEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Usenet
    }

    fn display_name(&self) -> &'static str {
        "Usenet / NZB Engine"
    }

    fn description(&self) -> &'static str {
        "Experimental NNTP/NZB parser, pure-Rust yEnc decoder, and Usenet download queue (PAR2 repair, archive extraction, and bandwidth limiting unsupported)"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        if let Err(e) = self.ensure_jobs_loaded().await {
            warn!(error = %e, "failed to reload persisted usenet jobs on startup");
        }
        debug!(servers = self.inner.servers.len(), "usenet module active");
        let mut workers = JoinSet::new();

        loop {
            while workers.try_join_next().is_some() {}

            self.dispatch_queued_jobs(&cancel, &mut workers).await;

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = self.inner.wake.notified() => {}
                Some(_) = workers.join_next(), if !workers.is_empty() => {}
            }
        }

        while workers.join_next().await.is_some() {}
        Ok(())
    }
}

impl UsenetEngine {
    async fn dispatch_queued_jobs(
        &self,
        module_cancel: &CancellationToken,
        workers: &mut JoinSet<()>,
    ) {
        let to_spawn: Vec<(String, CancellationToken)> = {
            let mut guard = self.inner.jobs.write().await;
            let mut items = Vec::new();
            for (id, rec) in guard.iter_mut() {
                if rec.info.state == TransferState::Queued && !rec.active {
                    rec.active = true;
                    rec.info.state = TransferState::Downloading;
                    items.push((id.clone(), rec.job_cancel.clone()));
                }
            }
            items
        };

        for (job_id, job_cancel) in &to_spawn {
            let inner = Arc::clone(&self.inner);
            let mod_cancel = module_cancel.clone();
            let jid = job_id.clone();
            let jcan = job_cancel.clone();
            workers.spawn(async move {
                run_download_job(inner, jid, jcan, mod_cancel).await;
            });
        }
        if !to_spawn.is_empty() {
            persist_jobs(&self.inner).await;
        }
    }
}

async fn run_download_job(
    inner: Arc<EngineInner>,
    job_id: String,
    job_cancel: CancellationToken,
    module_cancel: CancellationToken,
) {
    let combined_cancel = CancellationToken::new();
    let job_c = job_cancel.clone();
    let mod_c = module_cancel.clone();
    let comb_c = combined_cancel.clone();
    let cancel_bridge = tokio::spawn(async move {
        tokio::select! {
            _ = job_c.cancelled() => comb_c.cancel(),
            _ = mod_c.cancelled() => comb_c.cancel(),
            _ = comb_c.cancelled() => {}
        }
    });

    let outcome = execute_download_job(&inner, &job_id, &combined_cancel).await;
    combined_cancel.cancel();
    let _ = cancel_bridge.await;

    let mut rewake = false;
    let mut done_notify: Option<Arc<Notify>> = None;
    {
        let mut guard = inner.jobs.write().await;
        if let Some(rec) = guard.get_mut(&job_id) {
            rec.active = false;
            done_notify = Some(Arc::clone(&rec.done_notify));
            match outcome {
                Ok(JobOutcome::Completed) => {
                    rec.info.state = TransferState::Completed;
                    rec.info.progress = 1.0;
                    rec.info.download_rate_bps = 0;
                    rec.info.completed_at = Some(Utc::now());
                    rec.info.tracker_status = Some("completed".into());
                    rec.rebuild_transfer_files();
                }
                Ok(JobOutcome::Cancelled) => {
                    rec.info.download_rate_bps = 0;
                    if rec.info.state == TransferState::Queued {
                        // Resumed while winding down from a prior Pause.
                        rewake = true;
                    } else if rec.info.state == TransferState::Downloading {
                        rec.info.state = TransferState::Paused;
                    }
                }
                Err(err) => {
                    warn!(job_id = %job_id, error = %err, "usenet download failed");
                    rec.info.state = TransferState::Error;
                    rec.info.download_rate_bps = 0;
                    rec.info.tracker_status = Some(err.to_string());
                }
            }
        }
    }
    if let Some(notify) = done_notify {
        notify.notify_waiters();
    }
    persist_jobs(&inner).await;
    if rewake {
        inner.wake.notify_one();
    }
}

enum JobOutcome {
    Completed,
    Cancelled,
}

struct SegmentTaskResult {
    file_idx: usize,
    seg_idx: usize,
    decoded: YencSegment,
}

async fn execute_download_job(
    inner: &Arc<EngineInner>,
    job_id: &str,
    cancel: &CancellationToken,
) -> Result<JobOutcome> {
    if inner.servers.is_empty() {
        return Err(MonarrError::Transfer {
            backend: "usenet".into(),
            message: "no NNTP servers configured".into(),
        });
    }

    let (save_path, pending, file_count, total_segments) = {
        let guard = inner.jobs.read().await;
        let Some(rec) = guard.get(job_id) else {
            return Ok(JobOutcome::Cancelled);
        };
        let mut pending = Vec::new();
        for (file_idx, file) in rec.doc.files.iter().enumerate() {
            for (seg_idx, seg) in file.segments.iter().enumerate() {
                if !rec.completed_segments.contains(&(file_idx, seg_idx)) {
                    pending.push((file_idx, seg_idx, seg.message_id.clone()));
                }
            }
        }
        (
            rec.info.save_path.clone(),
            pending,
            rec.doc.files.len(),
            rec.total_segment_count(),
        )
    };

    tokio::fs::create_dir_all(&save_path).await?;

    if pending.is_empty() || total_segments == 0 {
        return Ok(JobOutcome::Completed);
    }

    let file_locks: Vec<Arc<Mutex<()>>> =
        (0..file_count).map(|_| Arc::new(Mutex::new(()))).collect();
    let total_conns: usize = inner.servers.iter().map(|s| s.cfg.connections.max(1)).sum();
    let max_in_flight = total_conns.clamp(1, MAX_IN_FLIGHT_SEGMENTS);

    let servers = inner.servers.clone();
    let mut join_set: JoinSet<std::result::Result<Option<SegmentTaskResult>, MonarrError>> =
        JoinSet::new();
    let mut next_idx = 0usize;
    let session_start = Instant::now();
    let mut session_bytes = 0u64;

    loop {
        while join_set.len() < max_in_flight && next_idx < pending.len() && !cancel.is_cancelled() {
            let (file_idx, seg_idx, msg_id) = pending[next_idx].clone();
            next_idx += 1;
            let servers_cloned = servers.clone();
            let seg_cancel = cancel.clone();
            join_set.spawn(async move {
                download_and_decode_segment(
                    &servers_cloned,
                    file_idx,
                    seg_idx,
                    &msg_id,
                    &seg_cancel,
                )
                .await
            });
        }

        if join_set.is_empty() {
            break;
        }

        let joined = tokio::select! {
            _ = cancel.cancelled() => {
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                return Ok(JobOutcome::Cancelled);
            }
            res = join_set.join_next() => res,
        };

        let Some(join_res) = joined else {
            break;
        };

        let task_res = join_res.map_err(|e| {
            MonarrError::Internal(format!("usenet segment worker panicked or cancelled: {e}"))
        })?;

        let Some(seg_out) = task_res? else {
            return Ok(JobOutcome::Cancelled);
        };

        if cancel.is_cancelled() {
            join_set.abort_all();
            while join_set.join_next().await.is_some() {}
            return Ok(JobOutcome::Cancelled);
        }

        let file_idx = seg_out.file_idx;
        let seg_idx = seg_out.seg_idx;
        let decoded = seg_out.decoded;
        let write_len = decoded.data.len() as u64;
        let offset = decoded.write_offset();

        // Persist decoded bytes directly to disk at =ypart begin - 1 (or 0) under the per-file lock.
        let file_lock = Arc::clone(&file_locks[file_idx]);
        let finalized_file = {
            let _disk_guard = file_lock.lock().await;

            // Check if job was removed or cancelled while waiting for disk lock.
            let (need_truncate, expected_name) = {
                let guard = inner.jobs.read().await;
                let Some(rec) = guard.get(job_id) else {
                    return Ok(JobOutcome::Cancelled);
                };
                let fs = &rec.file_states[file_idx];
                if let Some(ref existing_name) = fs.sanitized_name {
                    if existing_name != &decoded.name {
                        return Err(MonarrError::Parse(format!(
                            "yEnc filename mismatch across segments: {:?} vs {:?}",
                            existing_name, decoded.name
                        )));
                    }
                }
                (
                    !fs.part_truncated && fs.completed_segments == 0,
                    decoded.name.clone(),
                )
            };

            let part_path = part_file_path(&save_path, job_id, file_idx, &expected_name);
            let final_path = save_path.join(&expected_name);

            write_segment_at_offset(&part_path, offset, &decoded.data, need_truncate).await?;

            session_bytes = session_bytes.saturating_add(write_len);
            let elapsed_secs = session_start.elapsed().as_secs_f64().max(0.001);
            let rate_bps = ((session_bytes as f64) / elapsed_secs) as u64;

            let mut guard = inner.jobs.write().await;
            let Some(rec) = guard.get_mut(job_id) else {
                // Job was removed concurrently; clean up our partial file.
                let _ = tokio::fs::remove_file(&part_path).await;
                return Ok(JobOutcome::Cancelled);
            };

            let should_finalize = {
                let fs = &mut rec.file_states[file_idx];
                fs.sanitized_name = Some(expected_name);
                fs.expected_size = decoded.file_size;
                fs.part_truncated = true;
                if rec.completed_segments.insert((file_idx, seg_idx)) {
                    fs.completed_segments += 1;
                    fs.downloaded_bytes = fs.downloaded_bytes.saturating_add(write_len);
                    rec.info.downloaded_bytes = rec.info.downloaded_bytes.saturating_add(write_len);
                }
                !fs.finalized && fs.completed_segments == fs.total_segments
            };

            rec.info.download_rate_bps = rate_bps;
            rec.info.progress =
                (rec.completed_segments.len() as f64 / total_segments as f64).min(1.0);
            rec.rebuild_transfer_files();

            if should_finalize {
                Some((part_path, final_path))
            } else {
                None
            }
        };

        if let Some((part_path, final_path)) = finalized_file {
            let _disk_guard = file_lock.lock().await;
            tokio::fs::rename(&part_path, &final_path).await?;
            let mut guard = inner.jobs.write().await;
            if let Some(rec) = guard.get_mut(job_id) {
                rec.file_states[file_idx].finalized = true;
                rec.rebuild_transfer_files();
            }
        }
        persist_jobs(inner).await;
    }

    if cancel.is_cancelled() {
        return Ok(JobOutcome::Cancelled);
    }

    Ok(JobOutcome::Completed)
}

async fn write_segment_at_offset(
    part_path: &Path,
    offset: u64,
    data: &[u8],
    truncate_first: bool,
) -> Result<()> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if truncate_first {
        opts.truncate(true);
    }
    let mut file = opts.open(part_path).await?;
    file.seek(SeekFrom::Start(offset)).await?;
    file.write_all(data).await?;
    file.flush().await?;
    Ok(())
}

async fn download_and_decode_segment(
    servers: &[Arc<ServerPool>],
    file_idx: usize,
    seg_idx: usize,
    message_id: &str,
    cancel: &CancellationToken,
) -> Result<Option<SegmentTaskResult>> {
    let mut last_err: Option<MonarrError> = None;

    for server in servers {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        match server.fetch_body_with_cancel(message_id, cancel).await {
            Ok(None) => return Ok(None),
            Ok(Some(raw_body)) => match decode_yenc_segment(&raw_body) {
                Ok(decoded) => {
                    return Ok(Some(SegmentTaskResult {
                        file_idx,
                        seg_idx,
                        decoded,
                    }));
                }
                Err(e) => {
                    debug!(
                        server = %server.cfg.name,
                        priority = server.cfg.priority,
                        message_id = %message_id,
                        error = %e,
                        "yEnc decode failed; trying backup NNTP server if available"
                    );
                    last_err = Some(e);
                }
            },
            Err(NntpError::ArticleNotFound(id)) => {
                debug!(
                    server = %server.cfg.name,
                    priority = server.cfg.priority,
                    message_id = %id,
                    "NNTP 430 article not found; failing over to next server"
                );
                last_err = Some(MonarrError::from(NntpError::ArticleNotFound(id)));
            }
            Err(e) => {
                debug!(
                    server = %server.cfg.name,
                    priority = server.cfg.priority,
                    error = %e,
                    "NNTP fetch error; trying next server if available"
                );
                last_err = Some(MonarrError::from(e));
            }
        }
    }

    Err(last_err.unwrap_or_else(|| MonarrError::Transfer {
        backend: "usenet".into(),
        message: format!("all NNTP servers failed for <{message_id}>"),
    }))
}

async fn cleanup_job_files(paths: &[(PathBuf, PathBuf)], delete_policy: DeletePolicy) {
    if delete_policy == DeletePolicy::TorrentOnly {
        return;
    }
    for (part_path, final_path) in paths {
        let _ = tokio::fs::remove_file(part_path).await;
        match delete_policy {
            DeletePolicy::ForceDelete => {
                let _ = tokio::fs::remove_file(final_path).await;
            }
            DeletePolicy::SafeHardlink => {
                if !has_multiple_hardlinks(final_path).await {
                    let _ = tokio::fs::remove_file(final_path).await;
                }
            }
            DeletePolicy::TorrentOnly => {}
        }
    }
}

#[cfg(unix)]
async fn has_multiple_hardlinks(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match tokio::fs::metadata(path).await {
        Ok(meta) => meta.nlink() > 1,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
async fn has_multiple_hardlinks(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tempfile::tempdir;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpListener;
    use yenc::{crc32, encode_yenc_bytes};

    type ArticleMap = HashMap<String, Vec<u8>>;

    async fn spawn_mock_nntp_server(
        articles: ArticleMap,
        delay_per_body: Option<std::time::Duration>,
    ) -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>, CancellationToken) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let body_calls = Arc::new(AtomicUsize::new(0));
        let active_conns = Arc::new(AtomicUsize::new(0));
        let stop = CancellationToken::new();

        let articles = Arc::new(articles);
        let calls_ref = Arc::clone(&body_calls);
        let conns_ref = Arc::clone(&active_conns);
        let stop_ref = stop.clone();

        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = stop_ref.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((socket, _)) = accepted else { break };
                let arts = Arc::clone(&articles);
                let calls = Arc::clone(&calls_ref);
                let conns = Arc::clone(&conns_ref);
                let conn_stop = stop_ref.clone();
                tokio::spawn(async move {
                    conns.fetch_add(1, Ordering::SeqCst);
                    let (r, mut w) = socket.into_split();
                    let mut lines = BufReader::new(r).lines();
                    let _ = w.write_all(b"200 Mock NNTP ready\r\n").await;

                    loop {
                        let line = tokio::select! {
                            _ = conn_stop.cancelled() => break,
                            res = lines.next_line() => match res {
                                Ok(Some(l)) => l,
                                _ => break,
                            }
                        };
                        if let Some(rest) = line.strip_prefix("AUTHINFO USER ") {
                            let _ = rest;
                            let _ = w.write_all(b"381 Password required\r\n").await;
                        } else if line.starts_with("AUTHINFO PASS ") {
                            let _ = w.write_all(b"281 OK\r\n").await;
                        } else if let Some(rest) = line.strip_prefix("BODY ") {
                            calls.fetch_add(1, Ordering::SeqCst);
                            if let Some(d) = delay_per_body {
                                tokio::time::sleep(d).await;
                            }
                            let key = rest.trim().trim_start_matches('<').trim_end_matches('>');
                            if let Some(payload) = arts.get(key) {
                                let header = format!("222 0 <{key}> body\r\n");
                                let _ = w.write_all(header.as_bytes()).await;
                                let _ = w.write_all(payload).await;
                                let _ = w.write_all(b".\r\n").await;
                            } else {
                                let _ = w.write_all(b"430 No such article\r\n").await;
                            }
                        } else if line.eq_ignore_ascii_case("QUIT") {
                            let _ = w.write_all(b"205 Bye\r\n").await;
                            break;
                        } else {
                            let _ = w.write_all(b"500 Unknown command\r\n").await;
                        }
                    }
                    conns.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });

        (port, body_calls, active_conns, stop)
    }

    fn make_yenc_part(
        name: &str,
        total_size: usize,
        part: u32,
        total_parts: u32,
        begin_1based: usize,
        chunk: &[u8],
    ) -> Vec<u8> {
        let end_1based = begin_1based + chunk.len() - 1;
        let pcrc = crc32(chunk);
        let mut out = format!(
            "=ybegin part={part} total={total_parts} line=128 size={total_size} name={name}\r\n=ypart begin={begin_1based} end={end_1based}\r\n"
        )
        .into_bytes();
        // NNTP dot-stuff lines starting with '.'
        let encoded = encode_yenc_bytes(chunk, 128);
        for line in encoded.split_inclusive(|&b| b == b'\n') {
            if line.starts_with(b".") {
                out.push(b'.');
            }
            out.extend_from_slice(line);
        }
        out.extend_from_slice(
            format!(
                "=yend size={} part={part} pcrc32={pcrc:08x}\r\n",
                chunk.len()
            )
            .as_bytes(),
        );
        out
    }

    fn make_nzb(subject: &str, segments: &[(u32, usize, &str)]) -> Vec<u8> {
        let mut segs_xml = String::new();
        for (num, bytes, id) in segments {
            segs_xml.push_str(&format!(
                r#"<segment bytes="{bytes}" number="{num}">{id}</segment>"#
            ));
        }
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
            <nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
              <file poster="poster@example.com" subject="{subject}">
                <groups><group>alt.binaries.test</group></groups>
                <segments>{segs_xml}</segments>
              </file>
            </nzb>"#
        )
        .into_bytes()
    }

    async fn wait_for_state(
        engine: &UsenetEngine,
        id: &str,
        target: TransferState,
    ) -> TransferInfo {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let info = engine.get_transfer(id).await.unwrap().unwrap();
            if info.state == target {
                return info;
            }
            if matches!(info.state, TransferState::Error) && target != TransferState::Error {
                panic!(
                    "transfer entered unexpected Error state: {:?}",
                    info.tracker_status
                );
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for state {target:?}, last={:?}",
                info.state
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn parses_nzb_and_decodes_yenc() {
        let nzb = r#"<?xml version="1.0" encoding="utf-8"?>
        <nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
          <file poster="user@example.com" subject="Test.Release.mkv (1/1)">
            <groups><group>alt.binaries.test</group></groups>
            <segments><segment bytes="12345" number="1">seg1@example.com</segment></segments>
          </file>
        </nzb>"#;
        let doc = parse_nzb(nzb).unwrap();
        assert_eq!(doc.files.len(), 1);
        assert_eq!(doc.total_bytes, 12345);
        assert_eq!(doc.files[0].segments[0].message_id, "seg1@example.com");

        let encoded = b"=ybegin line=128 size=2 name=test.bin\r\nr\x93\r\n=yend size=2\r\n";
        assert_eq!(decode_yenc(encoded).unwrap(), b"Hi");
    }

    #[tokio::test]
    async fn downloads_multipart_yenc_positionally_and_verifies_disk_contents() {
        let dir = tempdir().unwrap();
        let data: Vec<u8> = (0..1500u32).map(|i| ((i * 31 + 7) % 251) as u8).collect();
        let p1 = make_yenc_part("sample.bin", data.len(), 1, 3, 1, &data[0..500]);
        let p2 = make_yenc_part("sample.bin", data.len(), 2, 3, 501, &data[500..1000]);
        let p3 = make_yenc_part("sample.bin", data.len(), 3, 3, 1001, &data[1000..1500]);

        let mut articles = HashMap::new();
        articles.insert("p1@test".into(), p1);
        articles.insert("p2@test".into(), p2);
        articles.insert("p3@test".into(), p3);

        let (port, _calls, _conns, stop) = spawn_mock_nntp_server(articles, None).await;
        let cfg = UsenetConfig {
            servers: vec![NntpServerConfig {
                name: "primary".into(),
                host: "127.0.0.1".into(),
                port,
                use_tls: false,
                username: Some("user".into()),
                password: Some(monarr_core::SecretString::new("pass")),
                connections: 2,
                priority: 0,
            }],
            download_dir: dir.path().to_path_buf(),
            verify_par2: false,
        };

        let engine = UsenetEngine::new(cfg);
        let mod_cancel = CancellationToken::new();
        let eng_run = engine.clone();
        let run_tok = mod_cancel.clone();
        let mod_handle = tokio::spawn(async move { eng_run.run(run_tok).await });

        // Deliberately order segments out of order in NZB XML to exercise positional seeks.
        let nzb = make_nzb(
            "Sample Release",
            &[
                (3, 500, "p3@test"),
                (1, 500, "p1@test"),
                (2, 500, "p2@test"),
            ],
        );
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb),
                save_path: None,
                category: Some("movies".into()),
                tags: vec!["usenet".into()],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();

        let done = wait_for_state(&engine, &added.id, TransferState::Completed).await;
        assert_eq!(done.progress, 1.0);
        assert_eq!(done.downloaded_bytes, data.len() as u64);
        assert!(done.completed_at.is_some());
        assert_eq!(done.files.len(), 1);
        assert_eq!(done.files[0].path, dir.path().join("sample.bin"));
        assert_eq!(done.files[0].size_bytes, data.len() as u64);
        assert_eq!(done.files[0].progress, 1.0);

        let on_disk = tokio::fs::read(dir.path().join("sample.bin"))
            .await
            .unwrap();
        assert_eq!(on_disk, data);
        assert!(!dir.path().join("sample.bin.part").exists());

        mod_cancel.cancel();
        stop.cancel();
        let _ = mod_handle.await;
    }

    #[tokio::test]
    async fn fails_over_to_backup_fill_server_on_430() {
        let dir = tempdir().unwrap();
        let data = b"PRIMARY_AND_FILL_ASSEMBLED_PAYLOAD";
        let p1 = make_yenc_part("fill.bin", data.len(), 1, 2, 1, &data[..16]);
        let p2 = make_yenc_part("fill.bin", data.len(), 2, 2, 17, &data[16..]);

        let mut primary_arts = HashMap::new();
        primary_arts.insert("s1@test".into(), p1);
        // s2@test intentionally missing on primary -> 430!

        let mut backup_arts = HashMap::new();
        backup_arts.insert("s2@test".into(), p2);

        let (p_port, p_calls, _, p_stop) = spawn_mock_nntp_server(primary_arts, None).await;
        let (b_port, b_calls, _, b_stop) = spawn_mock_nntp_server(backup_arts, None).await;

        let cfg = UsenetConfig {
            servers: vec![
                NntpServerConfig {
                    name: "backup-fill".into(),
                    host: "127.0.0.1".into(),
                    port: b_port,
                    use_tls: false,
                    username: None,
                    password: None,
                    connections: 1,
                    priority: 10, // lower priority (higher number) listed first to verify sorting
                },
                NntpServerConfig {
                    name: "primary".into(),
                    host: "127.0.0.1".into(),
                    port: p_port,
                    use_tls: false,
                    username: None,
                    password: None,
                    connections: 1,
                    priority: 1,
                },
            ],
            download_dir: dir.path().to_path_buf(),
            verify_par2: false,
        };

        let engine = UsenetEngine::new(cfg);
        let mod_cancel = CancellationToken::new();
        let eng_run = engine.clone();
        let run_tok = mod_cancel.clone();
        let mod_handle = tokio::spawn(async move { eng_run.run(run_tok).await });

        let nzb = make_nzb("Fill Test", &[(1, 16, "s1@test"), (2, 18, "s2@test")]);
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb),
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();

        let done = wait_for_state(&engine, &added.id, TransferState::Completed).await;
        assert_eq!(done.downloaded_bytes, data.len() as u64);
        assert_eq!(
            tokio::fs::read(dir.path().join("fill.bin")).await.unwrap(),
            data
        );
        // Primary tried both segments (2 calls); backup only filled the missing 1 segment.
        assert_eq!(p_calls.load(Ordering::SeqCst), 2);
        assert_eq!(b_calls.load(Ordering::SeqCst), 1);

        mod_cancel.cancel();
        p_stop.cancel();
        b_stop.cancel();
        let _ = mod_handle.await;
    }

    #[tokio::test]
    async fn rejects_corrupt_pcrc32_and_path_traversal() {
        let dir = tempdir().unwrap();

        // 1. Corrupt pcrc32
        let bad_crc_body = b"=ybegin part=1 total=1 line=128 size=2 name=corrupt.bin\r\n=ypart begin=1 end=2\r\nr\x93\r\n=yend size=2 part=1 pcrc32=deadbeef\r\n".to_vec();
        // 2. Path traversal filename
        let mut traversal_body =
            b"=ybegin line=128 size=2 name=../../evil.bin\r\nr\x93\r\n".to_vec();
        let good_crc = crc32(b"Hi");
        traversal_body
            .extend_from_slice(format!("=yend size=2 crc32={good_crc:08x}\r\n").as_bytes());

        let mut articles = HashMap::new();
        articles.insert("badcrc@test".into(), bad_crc_body);
        articles.insert("trav@test".into(), traversal_body);

        let (port, _, _, stop) = spawn_mock_nntp_server(articles, None).await;
        let cfg = UsenetConfig {
            servers: vec![NntpServerConfig {
                name: "primary".into(),
                host: "127.0.0.1".into(),
                port,
                use_tls: false,
                username: None,
                password: None,
                connections: 1,
                priority: 0,
            }],
            download_dir: dir.path().to_path_buf(),
            verify_par2: false,
        };

        let engine = UsenetEngine::new(cfg);
        let mod_cancel = CancellationToken::new();
        let eng_run = engine.clone();
        let run_tok = mod_cancel.clone();
        let mod_handle = tokio::spawn(async move { eng_run.run(run_tok).await });

        let nzb_crc = make_nzb("Bad CRC", &[(1, 2, "badcrc@test")]);
        let added_crc = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb_crc),
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();

        let err_crc = wait_for_state(&engine, &added_crc.id, TransferState::Error).await;
        assert!(err_crc
            .tracker_status
            .as_deref()
            .unwrap_or("")
            .contains("pcrc32 mismatch"));

        let nzb_trav = make_nzb("Traversal", &[(1, 2, "trav@test")]);
        let added_trav = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb_trav),
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();

        let err_trav = wait_for_state(&engine, &added_trav.id, TransferState::Error).await;
        assert!(err_trav
            .tracker_status
            .as_deref()
            .unwrap_or("")
            .contains("unsafe or invalid yEnc filename"));
        assert!(!dir.path().join("evil.bin").exists());

        mod_cancel.cancel();
        stop.cancel();
        let _ = mod_handle.await;
    }

    #[tokio::test]
    async fn pause_resume_and_remove_lifecycle() {
        let dir = tempdir().unwrap();
        let data = b"0123456789ABCDEF";
        let p1 = make_yenc_part("lifecycle.bin", data.len(), 1, 2, 1, &data[..8]);
        let p2 = make_yenc_part("lifecycle.bin", data.len(), 2, 2, 9, &data[8..]);

        // Use a custom mock that serves p1 immediately and gates p2 until released,
        // so Pause happens deterministically mid-download.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let allow_p2 = Arc::new(AtomicBool::new(false));
        let p1_served = Arc::new(Notify::new());
        let stop = CancellationToken::new();

        {
            let allow_p2 = Arc::clone(&allow_p2);
            let p1_served = Arc::clone(&p1_served);
            let stop_srv = stop.clone();
            tokio::spawn(async move {
                loop {
                    let accepted = tokio::select! {
                        _ = stop_srv.cancelled() => break,
                        res = listener.accept() => res,
                    };
                    let Ok((socket, _)) = accepted else { break };
                    let p1 = p1.clone();
                    let p2 = p2.clone();
                    let allow = Arc::clone(&allow_p2);
                    let served = Arc::clone(&p1_served);
                    let conn_stop = stop_srv.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = socket.into_split();
                        let mut lines = BufReader::new(r).lines();
                        let _ = w.write_all(b"200 Ready\r\n").await;
                        loop {
                            let line = tokio::select! {
                                _ = conn_stop.cancelled() => break,
                                res = lines.next_line() => match res {
                                    Ok(Some(l)) => l,
                                    _ => break,
                                }
                            };
                            if let Some(rest) = line.strip_prefix("BODY ") {
                                let key = rest.trim().trim_start_matches('<').trim_end_matches('>');
                                if key == "l1@test" {
                                    let _ = w.write_all(b"222 0 <l1@test>\r\n").await;
                                    let _ = w.write_all(&p1).await;
                                    let _ = w.write_all(b".\r\n").await;
                                    served.notify_waiters();
                                } else if key == "l2@test" {
                                    while !allow.load(Ordering::SeqCst) {
                                        if conn_stop.is_cancelled() {
                                            return;
                                        }
                                        tokio::time::sleep(std::time::Duration::from_millis(15))
                                            .await;
                                    }
                                    let _ = w.write_all(b"222 0 <l2@test>\r\n").await;
                                    let _ = w.write_all(&p2).await;
                                    let _ = w.write_all(b".\r\n").await;
                                } else {
                                    let _ = w.write_all(b"430 Missing\r\n").await;
                                }
                            } else if line.eq_ignore_ascii_case("QUIT") {
                                let _ = w.write_all(b"205 Bye\r\n").await;
                                break;
                            }
                        }
                    });
                }
            });
        }

        let cfg = UsenetConfig {
            servers: vec![NntpServerConfig {
                name: "primary".into(),
                host: "127.0.0.1".into(),
                port,
                use_tls: false,
                username: None,
                password: None,
                connections: 2,
                priority: 0,
            }],
            download_dir: dir.path().to_path_buf(),
            verify_par2: false,
        };

        let engine = UsenetEngine::new(cfg);
        let mod_cancel = CancellationToken::new();
        let eng_run = engine.clone();
        let run_tok = mod_cancel.clone();
        let mod_handle = tokio::spawn(async move { eng_run.run(run_tok).await });

        let nzb = make_nzb("Lifecycle", &[(1, 8, "l1@test"), (2, 8, "l2@test")]);
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb),
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();

        // Wait until part 1 is written to disk.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let info = engine.get_transfer(&added.id).await.unwrap().unwrap();
            if info.downloaded_bytes >= 8 {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }

        engine
            .control_transfer(&added.id, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        let paused = engine.get_transfer(&added.id).await.unwrap().unwrap();
        assert_eq!(paused.state, TransferState::Paused);
        assert!(part_file_path(dir.path(), &added.id, 0, "lifecycle.bin").exists());
        assert!(!dir.path().join("lifecycle.bin.part").exists());

        allow_p2.store(true, Ordering::SeqCst);
        engine
            .control_transfer(&added.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();

        let done = wait_for_state(&engine, &added.id, TransferState::Completed).await;
        assert_eq!(done.downloaded_bytes, data.len() as u64);
        assert_eq!(
            tokio::fs::read(dir.path().join("lifecycle.bin"))
                .await
                .unwrap(),
            data
        );

        engine
            .control_transfer(&added.id, TransferAction::Remove, DeletePolicy::ForceDelete)
            .await
            .unwrap();
        assert!(engine.get_transfer(&added.id).await.unwrap().is_none());
        assert!(!dir.path().join("lifecycle.bin").exists());

        mod_cancel.cancel();
        stop.cancel();
        let _ = mod_handle.await;
    }

    #[tokio::test]
    async fn respects_per_server_connection_semaphore_limit() {
        let dir = tempdir().unwrap();
        let data = b"AAAABBBBCCCCDDDD";
        let mut articles = HashMap::new();
        for i in 0..4usize {
            let start = i * 4;
            articles.insert(
                format!("c{i}@test"),
                make_yenc_part(
                    "capped.bin",
                    data.len(),
                    (i + 1) as u32,
                    4,
                    start + 1,
                    &data[start..start + 4],
                ),
            );
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cur_conns = Arc::new(AtomicUsize::new(0));
        let max_seen_conns = Arc::new(AtomicUsize::new(0));
        let stop = CancellationToken::new();

        {
            let arts = Arc::new(articles);
            let cur = Arc::clone(&cur_conns);
            let max_seen = Arc::clone(&max_seen_conns);
            let stop_srv = stop.clone();
            tokio::spawn(async move {
                loop {
                    let accepted = tokio::select! {
                        _ = stop_srv.cancelled() => break,
                        res = listener.accept() => res,
                    };
                    let Ok((socket, _)) = accepted else { break };
                    let arts = Arc::clone(&arts);
                    let cur = Arc::clone(&cur);
                    let max_seen = Arc::clone(&max_seen);
                    let conn_stop = stop_srv.clone();
                    tokio::spawn(async move {
                        let active = cur.fetch_add(1, Ordering::SeqCst) + 1;
                        max_seen.fetch_max(active, Ordering::SeqCst);
                        let (r, mut w) = socket.into_split();
                        let mut lines = BufReader::new(r).lines();
                        let _ = w.write_all(b"200 Ready\r\n").await;
                        loop {
                            let line = tokio::select! {
                                _ = conn_stop.cancelled() => break,
                                res = lines.next_line() => match res {
                                    Ok(Some(l)) => l,
                                    _ => break,
                                }
                            };
                            if let Some(rest) = line.strip_prefix("BODY ") {
                                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                                let key = rest.trim().trim_start_matches('<').trim_end_matches('>');
                                if let Some(payload) = arts.get(key) {
                                    let _ =
                                        w.write_all(format!("222 0 <{key}>\r\n").as_bytes()).await;
                                    let _ = w.write_all(payload).await;
                                    let _ = w.write_all(b".\r\n").await;
                                } else {
                                    let _ = w.write_all(b"430 Missing\r\n").await;
                                }
                            } else if line.eq_ignore_ascii_case("QUIT") {
                                break;
                            }
                        }
                        cur.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            });
        }

        let cfg = UsenetConfig {
            servers: vec![NntpServerConfig {
                name: "capped".into(),
                host: "127.0.0.1".into(),
                port,
                use_tls: false,
                username: None,
                password: None,
                connections: 2,
                priority: 0,
            }],
            download_dir: dir.path().to_path_buf(),
            verify_par2: false,
        };

        let engine = UsenetEngine::new(cfg);
        let mod_cancel = CancellationToken::new();
        let eng_run = engine.clone();
        let run_tok = mod_cancel.clone();
        let mod_handle = tokio::spawn(async move { eng_run.run(run_tok).await });

        let nzb = make_nzb(
            "Capped",
            &[
                (1, 4, "c0@test"),
                (2, 4, "c1@test"),
                (3, 4, "c2@test"),
                (4, 4, "c3@test"),
            ],
        );
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb),
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();

        let done = wait_for_state(&engine, &added.id, TransferState::Completed).await;
        assert_eq!(done.downloaded_bytes, data.len() as u64);
        assert!(
            max_seen_conns.load(Ordering::SeqCst) <= 2,
            "exceeded configured connections=2: saw {}",
            max_seen_conns.load(Ordering::SeqCst)
        );
        assert_eq!(
            tokio::fs::read(dir.path().join("capped.bin"))
                .await
                .unwrap(),
            data
        );

        mod_cancel.cancel();
        stop.cancel();
        let _ = mod_handle.await;
    }

    #[test]
    fn parses_non_utf8_latin1_nzb_without_panicking_or_corrupting_bytes() {
        let mut raw = Vec::new();
        raw.extend_from_slice(
            b"<?xml version=\"1.0\" encoding=\"iso-8859-1\"?>\n\
              <nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\">\n\
                <file poster=\"Jos\xe9@example.com\" subject=\"Caf\xe9 \xdcber \xf1.mkv (1/1)\">\n\
                  <groups><group>alt.binaries.test</group></groups>\n\
                  <segments><segment bytes=\"42\" number=\"1\">seg1@latin1</segment></segments>\n\
                </file>\n\
              </nzb>",
        );
        let doc = parse_nzb_bytes(&raw).unwrap();
        assert_eq!(doc.files.len(), 1);
        assert_eq!(doc.files[0].poster, "José@example.com");
        assert_eq!(doc.files[0].subject, "Café Über ñ.mkv (1/1)");
        assert!(!doc.files[0].subject.contains('\u{FFFD}'));
        assert_eq!(doc.total_bytes, 42);
    }

    #[tokio::test]
    async fn namespaces_part_files_across_concurrent_jobs_and_duplicate_filenames() {
        let dir = tempdir().unwrap();
        let p_a1 = make_yenc_part("shared.bin", 8, 1, 2, 1, b"AAAA");
        let p_a2 = make_yenc_part("shared.bin", 8, 2, 2, 5, b"BBBB");
        let p_b1 = make_yenc_part("shared.bin", 4, 1, 1, 1, b"CCCC");

        // Job A writes part 1 and pauses before part 2; Job B uses the exact same yEnc name
        // `shared.bin` in the same download_dir and must use a distinct .part file.
        let part_a = part_file_path(dir.path(), "job_alpha_0123456789abcdef", 0, "shared.bin");
        let part_b = part_file_path(dir.path(), "job_beta__0123456789abcdef", 0, "shared.bin");
        let part_a_file1 =
            part_file_path(dir.path(), "job_alpha_0123456789abcdef", 1, "shared.bin");
        assert_ne!(part_a, part_b);
        assert_ne!(part_a, part_a_file1);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let allow_a2 = Arc::new(AtomicBool::new(false));
        let stop = CancellationToken::new();

        {
            let allow_a2 = Arc::clone(&allow_a2);
            let stop_srv = stop.clone();
            tokio::spawn(async move {
                loop {
                    let accepted = tokio::select! {
                        _ = stop_srv.cancelled() => break,
                        res = listener.accept() => res,
                    };
                    let Ok((socket, _)) = accepted else { break };
                    let p_a1 = p_a1.clone();
                    let p_a2 = p_a2.clone();
                    let p_b1 = p_b1.clone();
                    let allow = Arc::clone(&allow_a2);
                    let conn_stop = stop_srv.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = socket.into_split();
                        let mut lines = BufReader::new(r).lines();
                        let _ = w.write_all(b"200 Ready\r\n").await;
                        loop {
                            let line = tokio::select! {
                                _ = conn_stop.cancelled() => break,
                                res = lines.next_line() => match res {
                                    Ok(Some(l)) => l,
                                    _ => break,
                                }
                            };
                            if let Some(rest) = line.strip_prefix("BODY ") {
                                let key = rest.trim().trim_start_matches('<').trim_end_matches('>');
                                let payload = match key {
                                    "a1@test" => Some(&p_a1),
                                    "b1@test" => Some(&p_b1),
                                    "a2@test" => {
                                        while !allow.load(Ordering::SeqCst) {
                                            if conn_stop.is_cancelled() {
                                                return;
                                            }
                                            tokio::time::sleep(std::time::Duration::from_millis(
                                                15,
                                            ))
                                            .await;
                                        }
                                        Some(&p_a2)
                                    }
                                    _ => None,
                                };
                                if let Some(body) = payload {
                                    let _ =
                                        w.write_all(format!("222 0 <{key}>\r\n").as_bytes()).await;
                                    let _ = w.write_all(body).await;
                                    let _ = w.write_all(b".\r\n").await;
                                } else {
                                    let _ = w.write_all(b"430 Missing\r\n").await;
                                }
                            } else if line.eq_ignore_ascii_case("QUIT") {
                                break;
                            }
                        }
                    });
                }
            });
        }

        let cfg = UsenetConfig {
            servers: vec![NntpServerConfig {
                name: "primary".into(),
                host: "127.0.0.1".into(),
                port,
                use_tls: false,
                username: None,
                password: None,
                connections: 2,
                priority: 0,
            }],
            download_dir: dir.path().to_path_buf(),
            verify_par2: false,
        };

        let engine = UsenetEngine::new(cfg);
        let mod_cancel = CancellationToken::new();
        let eng_run = engine.clone();
        let run_tok = mod_cancel.clone();
        let mod_handle = tokio::spawn(async move { eng_run.run(run_tok).await });

        let nzb_a = make_nzb(
            "Duplicate Subject A",
            &[(1, 4, "a1@test"), (2, 4, "a2@test")],
        );
        let added_a = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb_a),
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if engine
                .get_transfer(&added_a.id)
                .await
                .unwrap()
                .unwrap()
                .downloaded_bytes
                >= 4
            {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        engine
            .control_transfer(
                &added_a.id,
                TransferAction::Pause,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();

        let a_part = part_file_path(dir.path(), &added_a.id, 0, "shared.bin");
        assert!(a_part.exists());

        // Now run Job B with the same yEnc filename `shared.bin` in the exact same dir;
        // Job B's .part file never overwrites or truncates Job A's .part file.
        let nzb_b = make_nzb("Duplicate Subject A", &[(1, 4, "b1@test")]);
        let added_b = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb_b),
                save_path: Some(dir.path().to_path_buf()),
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();
        let _ = wait_for_state(&engine, &added_b.id, TransferState::Completed).await;

        // Job A's partial file must still exist and hold A's bytes untouched!
        assert!(a_part.exists());
        assert_eq!(&tokio::fs::read(&a_part).await.unwrap()[..4], b"AAAA");

        allow_a2.store(true, Ordering::SeqCst);
        engine
            .control_transfer(
                &added_a.id,
                TransferAction::Resume,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();
        let done_a = wait_for_state(&engine, &added_a.id, TransferState::Completed).await;
        assert_eq!(done_a.downloaded_bytes, 8);
        assert_eq!(
            tokio::fs::read(dir.path().join("shared.bin"))
                .await
                .unwrap(),
            b"AAAABBBB"
        );

        mod_cancel.cancel();
        stop.cancel();
        let _ = mod_handle.await;
    }

    #[test]
    fn parse_nzb_enforces_caps_and_saturates_total_bytes() {
        // Saturating total_bytes avoids u64 overflow panic.
        let overflow_xml = format!(
            r#"<nzb><file subject="a"><segments>
                <segment bytes="{}" number="1">s1@test</segment>
                <segment bytes="10" number="2">s2@test</segment>
            </segments></file></nzb>"#,
            u64::MAX
        );
        let doc = parse_nzb(&overflow_xml).unwrap();
        assert_eq!(doc.total_bytes, u64::MAX);

        // Exceeding MAX_NZB_FILES is rejected cleanly.
        let mut too_many_files = String::from("<nzb>");
        for i in 0..=MAX_NZB_FILES {
            too_many_files.push_str(&format!(
                r#"<file subject="f{i}"><segments><segment bytes="1" number="1">id{i}@t</segment></segments></file>"#
            ));
        }
        too_many_files.push_str("</nzb>");
        let err = parse_nzb(&too_many_files).unwrap_err();
        assert!(err.to_string().contains("maximum file cap"));
    }

    #[tokio::test]
    async fn add_transfer_confines_save_path_within_download_dir() {
        let dir = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let cfg = UsenetConfig {
            download_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let engine = UsenetEngine::new(cfg);
        let nzb = make_nzb("Test", &[(1, 4, "s1@test")]);

        // Traversal and outside absolute path are rejected.
        for bad in [PathBuf::from("../outside"), outside.path().to_path_buf()] {
            let err = engine
                .add_transfer(AddTransferRequest {
                    source: TransferSource::NzbBytes(nzb.clone()),
                    save_path: Some(bad),
                    category: None,
                    tags: Vec::new(),
                    paused: true,
                    skip_hash_check: false,
                    preferred_backend: None,
                    tracker_hint: None,
                    auto_tmm: None,
                    content_layout: None,
                    preferred_backend_name: None,
                    initial_file_priorities: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,
                    ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
                })
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error, got {err}"
            );
        }

        // Relative subdirectory inside download_dir succeeds and resolves inside download_dir.
        let ok = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb),
                save_path: Some(PathBuf::from("movies/sub")),
                category: None,
                tags: Vec::new(),
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();
        let expected_prefix = normalize_with_existing_prefix(dir.path());
        assert!(ok.save_path.starts_with(&expected_prefix));
    }

    #[tokio::test]
    async fn download_and_decode_segment_fails_over_on_corrupt_yenc() {
        let mut articles_primary = HashMap::new();
        articles_primary.insert(
            "seg1@test".to_string(),
            b"not-valid-yenc-payload\r\n".to_vec(),
        );
        let (p1, _calls1, _c1, stop1) = spawn_mock_nntp_server(articles_primary, None).await;

        let mut articles_backup = HashMap::new();
        let good_part = make_yenc_part("ok.bin", 4, 1, 1, 1, b"GOOD");
        articles_backup.insert("seg1@test".to_string(), good_part);
        let (p2, _calls2, _c2, stop2) = spawn_mock_nntp_server(articles_backup, None).await;

        let s1 = Arc::new(ServerPool::new(NntpServerConfig {
            name: "primary".into(),
            host: "127.0.0.1".into(),
            port: p1,
            use_tls: false,
            username: Some("user".into()),
            password: Some(monarr_core::SecretString::new("pass")),
            connections: 1,
            priority: 0,
        }));
        let s2 = Arc::new(ServerPool::new(NntpServerConfig {
            name: "backup".into(),
            host: "127.0.0.1".into(),
            port: p2,
            use_tls: false,
            username: Some("user".into()),
            password: Some(monarr_core::SecretString::new("pass")),
            connections: 1,
            priority: 1,
        }));

        let cancel = CancellationToken::new();
        let res = download_and_decode_segment(&[s1, s2], 0, 0, "seg1@test", &cancel)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(res.decoded.data, b"GOOD");

        stop1.cancel();
        stop2.cancel();
    }

    #[tokio::test]
    async fn usenet_jobs_persist_and_reload_across_restart_and_recheck_returns_policy_err() {
        let dir = tempdir().unwrap();
        let db_dir = tempdir().unwrap();
        let db_path = db_dir.path().join("monarr.db");

        let data = b"FIRST_PART_DATA_SECOND_PART_DATA";
        let split = 16usize;
        let p1 = make_yenc_part("resume.bin", data.len(), 1, 2, 1, &data[..split]);
        let p2 = make_yenc_part("resume.bin", data.len(), 2, 2, split + 1, &data[split..]);

        // Server 1 has ONLY p1@test so p2@test fails with 430 after p1 completes and persists.
        let mut arts1 = HashMap::new();
        arts1.insert("p1@test".to_string(), p1);
        let (port1, calls1, _, stop1) = spawn_mock_nntp_server(arts1, None).await;

        let cfg1 = UsenetConfig {
            servers: vec![NntpServerConfig {
                name: "s1".into(),
                host: "127.0.0.1".into(),
                port: port1,
                use_tls: false,
                username: None,
                password: None,
                connections: 1,
                priority: 0,
            }],
            download_dir: dir.path().to_path_buf(),
            verify_par2: false,
        };

        let db1 = Database::open(&db_path).unwrap();
        let engine1 = UsenetEngine::new(cfg1).with_db(db1.clone());

        let status = engine1.status().await;
        assert_eq!(status.maturity, "experimental");
        assert!(status.experimental);
        assert!(!status.par2_repair);
        assert!(!status.archive_extract);
        assert!(!status.bandwidth_limit);
        assert!(status.persistence_enabled);

        let nzb = make_nzb(
            "Resume Test",
            &[(1, split, "p1@test"), (2, data.len() - split, "p2@test")],
        );
        let added = engine1
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb),
                save_path: None,
                category: Some("tv".into()),
                tags: vec!["usenet".into()],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();

        let recheck_err = engine1
            .control_transfer(
                &added.id,
                TransferAction::Recheck,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(recheck_err, MonarrError::Policy(ref m) if m == "usenet Recheck unsupported without PAR2"),
            "unexpected Recheck error: {recheck_err:?}"
        );

        let mod_cancel1 = CancellationToken::new();
        let eng1_run = engine1.clone();
        let run_tok1 = mod_cancel1.clone();
        let h1 = tokio::spawn(async move { eng1_run.run(run_tok1).await });

        let err_state = wait_for_state(&engine1, &added.id, TransferState::Error).await;
        assert_eq!(err_state.downloaded_bytes, split as u64);
        assert_eq!(calls1.load(Ordering::SeqCst), 2);
        mod_cancel1.cancel();
        let _ = h1.await;
        stop1.cancel();
        drop(engine1);
        drop(db1);

        // Restart: reopen DB and attach to a fresh UsenetEngine backed by Server 2 which ONLY has p2@test!
        let mut arts2 = HashMap::new();
        arts2.insert("p2@test".to_string(), p2);
        let (port2, calls2, _, stop2) = spawn_mock_nntp_server(arts2, None).await;

        let cfg2 = UsenetConfig {
            servers: vec![NntpServerConfig {
                name: "s2".into(),
                host: "127.0.0.1".into(),
                port: port2,
                use_tls: false,
                username: None,
                password: None,
                connections: 1,
                priority: 0,
            }],
            download_dir: dir.path().to_path_buf(),
            verify_par2: false,
        };
        let db2 = Database::open(&db_path).unwrap();
        let engine2 = UsenetEngine::new(cfg2);
        engine2.attach_db(db2).await.unwrap();

        let reloaded = engine2.get_transfer(&added.id).await.unwrap().unwrap();
        assert_eq!(reloaded.state, TransferState::Error);
        assert_eq!(reloaded.downloaded_bytes, split as u64);

        engine2
            .control_transfer(&added.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();

        let mod_cancel2 = CancellationToken::new();
        let eng2_run = engine2.clone();
        let run_tok2 = mod_cancel2.clone();
        let h2 = tokio::spawn(async move { eng2_run.run(run_tok2).await });

        let done = wait_for_state(&engine2, &added.id, TransferState::Completed).await;
        assert_eq!(done.progress, 1.0);
        // Only p2@test was fetched on server 2 (p1@test came from persisted completed_segments)!
        assert_eq!(calls2.load(Ordering::SeqCst), 1);
        let on_disk = tokio::fs::read(dir.path().join("resume.bin"))
            .await
            .unwrap();
        assert_eq!(on_disk, data);

        mod_cancel2.cancel();
        let _ = h2.await;
        stop2.cancel();
    }

    #[test]
    fn parse_nzb_enforces_raw_size_and_field_length_caps() {
        // 1. Raw NZB exceeding MAX_NZB_BYTES is rejected before XML parsing.
        let oversized = vec![b' '; MAX_NZB_BYTES + 1];
        let err_raw = parse_nzb_bytes(&oversized).unwrap_err();
        assert!(
            err_raw.to_string().contains("raw size cap"),
            "got {err_raw}"
        );

        // 2. Oversized subject rejected.
        let big_subject = "A".repeat(MAX_NZB_FIELD_BYTES + 1);
        let nzb_sub = format!(
            r#"<nzb><file poster="u@test" subject="{big_subject}"><segments><segment bytes="10" number="1">m1@test</segment></segments></file></nzb>"#
        );
        assert!(parse_nzb(&nzb_sub)
            .unwrap_err()
            .to_string()
            .contains("subject"));

        // 3. Oversized poster rejected.
        let big_poster = "p".repeat(MAX_NZB_FIELD_BYTES + 1);
        let nzb_poster = format!(
            r#"<nzb><file poster="{big_poster}" subject="ok.bin"><segments><segment bytes="10" number="1">m1@test</segment></segments></file></nzb>"#
        );
        assert!(parse_nzb(&nzb_poster)
            .unwrap_err()
            .to_string()
            .contains("poster"));

        // 4. Oversized group rejected.
        let big_group = "g".repeat(MAX_NZB_FIELD_BYTES + 1);
        let nzb_group = format!(
            r#"<nzb><file poster="u@test" subject="ok.bin"><groups><group>{big_group}</group></groups><segments><segment bytes="10" number="1">m1@test</segment></segments></file></nzb>"#
        );
        assert!(parse_nzb(&nzb_group)
            .unwrap_err()
            .to_string()
            .contains("group"));

        // 5. Oversized segment message-id rejected.
        let big_mid = "m".repeat(MAX_NZB_FIELD_BYTES + 1);
        let nzb_mid = format!(
            r#"<nzb><file poster="u@test" subject="ok.bin"><segments><segment bytes="10" number="1">{big_mid}</segment></segments></file></nzb>"#
        );
        assert!(parse_nzb(&nzb_mid)
            .unwrap_err()
            .to_string()
            .contains("message-id"));
    }
}
